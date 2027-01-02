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
mod acp_account;
#[cfg(feature = "host")]
pub use acp::{AntigravitySignInCheck, AntigravitySignInLaunch};
mod antigravity_usage;
pub mod conversations;
mod inputs;
pub mod login_path;
mod models;
pub use models::read_models;
mod muse;
mod reset_consume;
#[cfg(test)]
mod reset_contract_tests;
mod reset_transport;
pub mod shell_key;
mod sign_in;
pub use reset_consume::consume;

/// The standard deadline for one provider read or a bounded account operation.
pub const TIMEOUT: Duration = Duration::from_secs(30);
/// Total time account routing can wait for provider evidence.
pub use super::routing::ROUTING_TIMEOUT;
/// How much of a CLI's stdout a probe reads before giving up on it.
/// Omp's list of models, the longest answer there is, takes 2.5 MB.
pub const OUTPUT_LIMIT: u64 = 8 * 1024 * 1024;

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
/// How long the service may take to say whose credentials a disputed login
/// has: one version read and one request, each with its own shorter limit.
const VERIFY_TIMEOUT: Duration = Duration::from_secs(15);
/// What that leaves of a forced check's deadline to publish its reading.
const PUBLISH_GRACE: Duration = Duration::from_secs(1);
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
    crate::instance::UI_LAUNCH_FROM_APP_ENV,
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

pub use super::observations::{Failure, Outcome, cli_name};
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
///
/// Earlier figures outlive a check that couldn't read them, whether or not
/// it was `force`d: it is reported as failed.
pub async fn run(account: Account, cache: Option<Cache>, force: bool) -> Outcome {
    let second_home = second_home(&account, &|name| std::env::var(name).ok());
    if force {
        let timeout = probe_timeout(account.provider, Reuse::Refresh);
        run_forced(account, cache, Reuse::Refresh, second_home, timeout).await
    } else {
        run_reading(account, cache, Reuse::Reading, second_home, None).await
    }
}

/// A `force`d [`run`] for a login that may have changed. Its answer stands
/// even without figures, since the earlier ones may be another login's.
pub async fn run_after_sign_in(account: Account, cache: Option<Cache>) -> Outcome {
    sign_in::signed_in(&account);
    let second_home = second_home(&account, &|name| std::env::var(name).ok());
    let timeout = probe_timeout(account.provider, Reuse::Never);
    run_forced(account, cache, Reuse::Never, second_home, timeout).await
}

/// Refreshes one account inside a caller's budget for several account reads.
/// A `sign_in` that finished is read as by [`run_after_sign_in`]. One that is
/// only possible keeps nothing of an earlier answer either.
#[cfg(feature = "host")]
pub async fn run_with_standard_deadline(
    account: Account,
    cache: Option<Cache>,
    sign_in: crate::terminal_ipc::named::SignIn,
) -> Outcome {
    use crate::terminal_ipc::named::SignIn;
    let second_home = second_home(&account, &|name| std::env::var(name).ok());
    let reuse = match sign_in {
        SignIn::Finished => {
            sign_in::signed_in(&account);
            Reuse::Never
        }
        SignIn::Possible => Reuse::Never,
        SignIn::Unknown => Reuse::Refresh,
    };
    run_forced(account, cache, reuse, second_home, TIMEOUT).await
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
    /// None, and nothing of an earlier answer is kept: the login may have
    /// changed since.
    Never,
    /// None: the reader asked for a reading taken now.
    Refresh,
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

impl Reuse {
    /// Whether the CLI is asked however recent the cached answer is.
    fn asks_anyway(self) -> bool {
        matches!(self, Self::Never | Self::Refresh)
    }

    /// Whether figures read earlier stay when this check couldn't read them
    /// for a passing reason, which it then reports as its failure.
    fn keeps_figures(self) -> bool {
        matches!(self, Self::Reading | Self::Refresh | Self::Routing)
    }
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
    reuse: Reuse,
    second_home: Option<PathBuf>,
    timeout: Duration,
) -> Outcome {
    let deadline = Instant::now() + timeout;
    let reading = async {
        loop {
            let outcome = run_reading(
                account.clone(),
                cache.clone(),
                reuse,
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
            Outcome::Failed(
                format!(
                    "{} could not provide fresh usage within {} seconds",
                    cli_name(account.provider),
                    timeout.as_secs()
                )
                .into(),
            )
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
    let (program, key, mut lock, fingerprint, ran) = match setup {
        Ok(Prepared::Done(outcome)) => return outcome,
        Ok(Prepared::Probe {
            program,
            key,
            lock,
            fingerprint,
            ran,
        }) => (program, key, lock, fingerprint, ran),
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
            return Outcome::Failed(
                format!(
                    "{} did not answer within {} seconds",
                    cli_name(account.provider),
                    timeout.as_secs()
                )
                .into(),
            );
        }
    };
    let antigravity = result
        .as_mut()
        .ok()
        .and_then(|probed| probed.antigravity.take());
    let unread_resets = result
        .as_mut()
        .ok()
        .and_then(|probed| probed.unread_resets.take());
    let mut outcome = completed_probe(result);
    if let (Some(identity), Some(cache), Some(key), Some(home)) = (
        outcome.identity_mut(),
        cache.clone(),
        key.clone(),
        second_home,
    ) {
        let other = second_login(&account, &program, search_path.as_deref(), &home).await;
        let reported = identity.clone();
        let (disputed_by, ask) = {
            let (cache, key) = (cache.clone(), key.clone());
            tokio::task::spawn_blocking(move || {
                let now = now_ms();
                let disputed = dispute(other.clone(), &cache, &key, &reported, now);
                let ask = disputed
                    .clone()
                    .or_else(|| overdue(&other, cache.settled(&key)?, &reported, now));
                (disputed, ask)
            })
            .await
            .unwrap_or_default()
        };
        identity.disputed_by = disputed_by;
        if let Some(other) = ask {
            // Leave a forced check the time to publish what it already read.
            let limit = Instant::now() + VERIFY_TIMEOUT;
            let limit = force_deadline
                .and_then(|deadline| deadline.checked_sub(PUBLISH_GRACE))
                .map_or(limit, |deadline| limit.min(deadline));
            let confirmed = tokio::time::timeout_at(limit, async {
                reset_transport::Client::load(&account, &program, search_path.as_deref())
                    .await
                    .ok()?
                    .belongs_to(identity)
                    .await
            })
            .await
            .ok()
            .flatten();
            if let Some(confirmed) = confirmed {
                identity.disputed_by = (!confirmed).then(|| other.clone());
                let reported = identity.clone();
                // Unrecorded, the next check asks again.
                let _ = tokio::task::spawn_blocking(move || {
                    record_answer(&cache, &key, &reported, other, confirmed, now_ms())
                })
                .await;
            }
        }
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
    // A reset that could not be read is not gone, nor does it stop being
    // usable. Keep what an earlier check read of it.
    if let Outcome::Answered {
        identity, snapshot, ..
    } = &mut outcome
        && let Some(unread) = &unread_resets
        && let Some(previous) = cache.as_ref().and_then(|cache| {
            key.as_ref()
                .and_then(|key| cache.load(now_ms()).remove(key))
        })
        && super::resets::may_act_for(identity.as_ref(), previous.identity.as_ref())
    {
        unread.keep(snapshot, previous, now_ms());
    }
    // Previous quota outlives transient failures, which the check reports.
    // One after a sign-in reports its own answer instead.
    let retryable_quota_error = antigravity
        .as_ref()
        .and_then(|agy| agy.quota_error)
        .filter(|error| reuse.keeps_figures() && error.retryable());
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
        let catalog = catalog.as_deref().cloned();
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
                    entry
                        .identity
                        .as_ref()
                        .and_then(|identity| identity.sign_in_name.clone()),
                    ran.as_deref(),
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
                cache.store_probe(
                    &key,
                    entry,
                    fingerprint,
                    ran.as_deref(),
                    &account,
                    catalog,
                    quota,
                );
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
            // The figures keep the login they were read for. A name found
            // since only names the account.
            let identity = outcome.identity_mut().map(|identity| Identity {
                sign_in_name: identity.sign_in_name.take(),
                ..Identity::default()
            });
            return Outcome::Failed(Failure::after(error.detail(), identity, None));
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
        /// The CLI it runs, taken before it starts for the same reason.
        ran: Option<String>,
    },
}

/// Identifies the file `program` runs, through any links to it, so that
/// replacing or repointing it reads as another program.
pub(super) fn program_fingerprint(program: &Path) -> Option<String> {
    use sha2::{Digest, Sha256};
    use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};

    let program = std::fs::canonicalize(program).ok()?;
    let metadata = std::fs::metadata(&program).ok()?;
    let mut digest = Sha256::new();
    digest.update(program.as_os_str().as_bytes());
    for value in [
        metadata.dev(),
        metadata.ino(),
        metadata.len(),
        metadata.mtime() as u64,
        metadata.mtime_nsec() as u64,
    ] {
        digest.update(value.to_le_bytes());
    }
    Some(crate::digest::hex(&digest.finalize()[..16]))
}

/// Identifies the CLI `provider`'s conversations run, found on `path`, so that
/// one version of it can be told from the next.
#[cfg(feature = "host")]
pub(crate) fn installed_program(provider: Provider, path: Option<&str>) -> Option<String> {
    let program = provider
        .programs()
        .find_map(|program| find_executable(program, path.map(OsStr::new)))?;
    program_fingerprint(&program)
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
    let set_up = account.is_set_up();
    if !set_up && !account.provider.speaks_acp() {
        return unavailable(format!(
            "{} has not been set up",
            cli_name(account.provider)
        ));
    }
    let Some(program) = find_executable(account.provider.executable(), search_path) else {
        return unavailable(format!("{} is not installed", cli_name(account.provider)));
    };
    let ran = program_fingerprint(&program);
    let key = account.cache_key();
    // An ACP agent writes that home the first time it runs, so one
    // installed without it has never been signed in, which is what the
    // reader needs to do; there is nothing to start it for. A refresh the
    // reader asked for, or the check after a sign-in, asks the agent all
    // the same, in case it signed in without writing there; once the agent
    // has answered, its answer is what stands.
    if !set_up
        && !reuse.asks_anyway()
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
            ran,
        };
    };
    #[cfg(feature = "host")]
    if reuse == Reuse::Background {
        return background::prepare(account, cache, program, key, ran, now);
    }
    let lock = match cache.try_account_probe_lock(account, key.as_deref()) {
        Ok(Some(lock)) => Some(lock),
        Ok(None) => return Prepared::Done(Outcome::Busy),
        Err(error) if reuse == Reuse::Routing => {
            return Prepared::Done(Outcome::Failed(
                format!("Could not reserve the account usage probe: {error}").into(),
            ));
        }
        // Without a lock directory the probe still runs; it only loses the
        // guarantee that another window is not running the same one.
        Err(_) => None,
    };
    // A routing reply still goes through the ordinary inventory owner.
    // Reuse a complete reading if the routing freshness test accepts it.
    if !reuse.asks_anyway()
        && let Some(entry) = key.as_ref().and_then(|key| cache.load(now).remove(key))
        && match reuse {
            Reuse::Routing => {
                entry.inventory_observed_at == Some(entry.snapshot.observed_at)
                    && super::routing::needs_no_read(&entry.snapshot, now)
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
                return Prepared::Done(Outcome::Failed(
                    format!("Could not reserve the account usage probe: {error}").into(),
                ));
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
        ran,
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
    /// The resets this check could not read, for which an earlier check's
    /// rows are kept. The snapshot says why.
    unread_resets: Option<reset_transport::UnreadResets>,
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
            unread_resets: None,
        }
    }

    /// Record and log why resets could not be read. `reason` comes from
    /// fixed words and statuses, never from a request or an answer.
    fn resets_unread(
        &mut self,
        account: &Account,
        unread: reset_transport::UnreadResets,
        reason: String,
    ) {
        tracing::warn!(account = %account.id(), %reason, "Claude resets could not be read");
        // The CLI's own usage answer can list resets too, but not in the
        // context they are offered in, so it can't stand in for the read.
        if unread == reset_transport::UnreadResets::ALL {
            self.snapshot.resets.clear();
        }
        self.snapshot.set_resets_unread(reason);
        self.unread_resets = Some(unread);
    }

    fn into_outcome(self) -> Outcome {
        Outcome::Answered {
            identity: self.identity,
            snapshot: Box::new(self.snapshot),
            catalog: self.catalog.map(Box::new),
        }
    }
}

/// Share the production success/failure mapping with collector regressions.
/// Only Answered reaches the cache-publication branch in `run`.
fn completed_probe(result: Result<Probed, Failure>) -> Outcome {
    match result {
        Ok(probed) => probed.into_outcome(),
        Err(failure) => Outcome::Failed(failure),
    }
}

/// The local observation of one matched answer, before unrelated awaits.
/// This is neither request-start nor the provider's internal sampling time.
struct Observed<T> {
    value: T,
    observed_at: u64,
}

/// What the installed CLI, run by a probe, listed at `observed_at`.
fn observed_catalog(models: Vec<Model>, observed_at: u64) -> Option<CatalogObservation> {
    (!models.is_empty()).then(|| CatalogObservation {
        probed: true,
        ..Catalog {
            models,
            observed_at,
            default_model: None,
            reasoning_defaults: Default::default(),
            effort_descriptions: Default::default(),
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
    account_first: bool,
) -> Result<Probed, Failure> {
    match account.provider {
        Provider::Claude => {
            let probed = probe_claude_with_path(account, program, search_path, cache).await;
            let own = key_setting(account).await;
            let shell = prepared_command(account, program, search_path).1;
            match own.filter(|own| !shell.outranks(own)) {
                Some(setting) => {
                    let mut probed = if super::redirects(setting) {
                        name_redirect(probed, setting)
                    } else {
                        charge_to_setting(probed, Some(setting))
                    }?;
                    probed.snapshot.shell_key = shell.beside_own();
                    Ok(probed)
                }
                None => note_shell_key(probed, &shell),
            }
        }
        Provider::Codex => {
            let probed = probe_codex_with_path(account, program, search_path, account_first).await;
            match key_setting(account).await {
                Some(setting) => name_redirect(probed, setting),
                None => probed,
            }
        }
        Provider::Omp => Err("Omp does not report account usage".into()),
        Provider::Antigravity => {
            Ok(acp::probe_antigravity(account, program, search_path, cache, deadline).await?)
        }
        Provider::Muse => {
            let (probed, reading) =
                muse::probe_muse(account, program, search_path, deadline).await?;
            Ok(sign_in::name(
                probed,
                reading,
                sign_in::Earlier::read(cache).await,
            ))
        }
        Provider::OpenCode | Provider::Vibe => {
            let (probed, reading) =
                acp_account::probe(account, program, search_path, deadline).await?;
            Ok(sign_in::name(
                probed,
                reading,
                sign_in::Earlier::read(cache).await,
            ))
        }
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
    shell_search_path().or_else(|| std::env::var_os("PATH").map(with_own_programs))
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

/// The `PATH` for what Git runs in the person's name, such as a hook: what
/// only this process's own names, then the shell's, if it has been read.
pub fn shell_tool_path() -> Option<OsString> {
    login_path::added_to_own(std::env::var_os("PATH").as_deref(), &shell_search_path()?)
}

/// Reads the shell's `PATH` unless it has been, for [`shell_tool_path`].
/// Waits seconds for a shell that hangs, and panics when called from async
/// code, so call it only on a thread of its own or in `spawn_blocking`.
pub fn ask_shell() {
    // What a test's Git runs is found on the `PATH` the test was given.
    if shell_asked() || crate::test_binary::is_test_binary() {
        return;
    }
    match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => {
            runtime.block_on(search_path());
        }
        Err(error) => tracing::warn!(%error, "could not ask the shell for its PATH"),
    }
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
        shell_path(Path::new(&shell), SHELL_TIMEOUT)
            .await
            .map(with_own_programs)
    }
}

/// `path`, then `~/.local/bin`, where every provider's installer puts its CLI.
/// Some leave adding it to a shell's startup files to the person, whose agent
/// would be installed and still not found.
fn with_own_programs(path: OsString) -> OsString {
    match std::env::var_os("HOME") {
        Some(home) if Path::new(&home).is_absolute() => {
            with_directory(path, &Path::new(&home).join(".local/bin"))
        }
        _ => path,
    }
}

/// `path` with `directory` searched last, unless it already is somewhere.
fn with_directory(path: OsString, directory: &Path) -> OsString {
    if std::env::split_paths(&path).any(|listed| listed == directory) {
        return path;
    }
    std::env::join_paths(std::env::split_paths(&path).chain([directory.to_owned()])).unwrap_or(path)
}

#[cfg(target_os = "linux")]
async fn read_linux_search_path(
    inherited: Option<OsString>,
    config_home: Option<OsString>,
) -> Option<OsString> {
    tokio::task::spawn_blocking(move || {
        login_path::discovery_path(inherited.as_deref(), config_home.as_deref())
            .map(with_own_programs)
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
            let path = path.map(OsStr::to_owned);
            return read_linux_search_path(path.clone(), config.map(OsStr::to_owned))
                .await
                .or_else(|| path.map(with_own_programs));
        }
    }
    if refresh {
        refresh_search_path().await;
    } else {
        search_path().await;
    }
    current_search_path()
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
    for name in login_path::TERMINAL_INTEGRATION_ENVIRONMENT {
        command.env_remove(name);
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

/// Whether `provider`'s CLI is where a terminal here finds it, as far as the
/// shell has said, or on this process's own `PATH`.
#[cfg(feature = "host")]
pub fn finds_cli(provider: Provider) -> bool {
    let found = |path: Option<OsString>| {
        provider
            .programs()
            .any(|program| find_executable(program, path.as_deref()).is_some())
    };
    found(current_search_path()) || found(std::env::var_os("PATH"))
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
    prepared_command(account, program, search_path).0
}

/// Whether an added account's own key is for the address that the environment
/// sets.
fn follows_environment(account: &Account) -> bool {
    account
        .resolved_home()
        .is_some_and(|home| super::shell_route::follows(&super::shell_route::inherited, &home))
}

/// A command of `account`'s CLI, and what became of the credentials that it
/// would have taken from this process's environment. A check goes without the
/// ones a chat does, or they would hide the plan that chats use.
fn prepared_command(
    account: &Account,
    program: &Path,
    search_path: Option<&OsStr>,
) -> (Command, shell_key::Decision) {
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
    let added = !account.credential_overrides().is_empty();
    let shell = if account.provider != Provider::Claude {
        shell_key::Decision::default()
    } else if added && !follows_environment(account) {
        let inherited = &super::shell_route::inherited;
        for variable in super::shell_route::belonging(inherited) {
            command.env_remove(variable);
        }
        super::shell_route::route(inherited)
            .map(shell_key::Decision::of_added)
            .unwrap_or_default()
    } else {
        shell_key::decide(&|name| {
            let set = command
                .as_std()
                .get_envs()
                .find(|(variable, _)| *variable == OsStr::new(name));
            match set {
                Some((_, value)) => value?.to_str().map(str::to_owned),
                None => std::env::var(name).ok(),
            }
        })
    };
    for variable in shell.withheld() {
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
    (command, shell)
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
        Provider::OpenCode => {
            command.env(crate::agent::opencode::DISABLE_AUTOUPDATE_ENV, "1");
        }
        Provider::Omp | Provider::Codex | Provider::Antigravity | Provider::Vibe => {}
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
        if let Some(temp) = self.temp_dir.take() {
            temp.close_after_check();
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
            temp.close_after_check();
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

    #[cfg(feature = "host")]
    async fn spawn_codex_for(
        account: &Account,
        program: &Path,
        search_path: Option<&OsStr>,
        admission: AccountAdmission,
        kind: Option<super::login_activity::ProcessKind>,
    ) -> Result<Self, String> {
        let mut command = command_with_path(account, program, search_path);
        command.arg("app-server");
        let group = Group::spawn_inner(command, true, true, admission, kind).await?;
        Self::from_group(group)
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
    run_json_with_admission(
        command,
        AccountAdmission::Launch,
        Some(super::login_activity::ProcessKind::LoginStatus),
    )
    .await
}

async fn run_json_with_admission(
    command: Command,
    admission: AccountAdmission,
    kind: Option<super::login_activity::ProcessKind>,
) -> Result<Observed<Value>, String> {
    run_and_read(command, admission, kind, |output| {
        observed_json(output, now_ms)
    })
    .await
}

/// Runs a CLI that prints something and exits, and has `read` take what it
/// printed.
async fn run_and_read<T>(
    command: Command,
    admission: AccountAdmission,
    kind: Option<super::login_activity::ProcessKind>,
    read: impl FnOnce(&[u8]) -> Result<T, String>,
) -> Result<T, String> {
    let mut group = Group::spawn_inner(command, false, false, admission, kind).await?;
    let mut output = Vec::new();
    // The output is dropped once read, so a CLI that writes past the limit
    // meets a closed pipe rather than blocking until the timeout.
    let result = group
        .stdout()?
        .read_to_end(&mut output)
        .await
        .map_err(|_| "The CLI's output could not be read".to_owned())
        .and_then(|_| read(&output));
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
#[doc(hidden)]
pub async fn logout(account: Account) -> Result<(), String> {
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
        // A prior archive attempt may have signed the provider out before
        // saving its confirmation, making a repeated logout exit non-zero.
        // Settle only when the provider explicitly reports no stored login.
        let admission = AccountAdmission::SignOut((account.provider, key));
        if confirm_signed_out(&account, &program, search_path.as_deref(), admission).await {
            return Ok(());
        }
        return Err(format!(
            "{} could not confirm sign-out ({status})",
            cli_name(account.provider)
        ));
    }
    Ok(())
}

#[cfg(feature = "host")]
async fn confirm_signed_out(
    account: &Account,
    program: &Path,
    search_path: Option<&OsStr>,
    admission: AccountAdmission,
) -> bool {
    let kind = Some(super::login_activity::ProcessKind::SignOut);
    match account.provider {
        Provider::Claude => {
            let mut status = command_with_path(account, program, search_path);
            status.args(["auth", "status", "--json"]);
            let observed = run_json_with_admission(status, admission, kind);
            let read = tokio::time::timeout(TIMEOUT, observed).await;
            matches!(read, Ok(Ok(observed)) if claude_confirms_signed_out(&observed.value))
        }
        Provider::Codex => {
            codex_confirm_signed_out(account, program, search_path, admission, kind).await
        }
        _ => false,
    }
}

#[cfg(feature = "host")]
async fn codex_confirm_signed_out(
    account: &Account,
    program: &Path,
    search_path: Option<&OsStr>,
    admission: AccountAdmission,
    kind: Option<super::login_activity::ProcessKind>,
) -> bool {
    let read = tokio::time::timeout(TIMEOUT, async {
        let mut session =
            Session::spawn_codex_for(account, program, search_path, admission, kind).await?;
        let read = codex_read_account(&mut session).await;
        after_close(read, session.close()).await
    })
    .await;
    matches!(read, Ok(Ok(Ok(value))) if codex_confirms_signed_out(&value))
}

#[cfg(feature = "host")]
async fn codex_read_account(session: &mut Session) -> Result<RpcResult, String> {
    codex_initialize(session).await?;
    session
        .send(&json!({"id": 2, "method": "account/read", "params": {}}))
        .await?;
    codex_response(session, 2).await
}

#[cfg(feature = "host")]
fn claude_confirms_signed_out(status: &Value) -> bool {
    status.get("loggedIn").and_then(Value::as_bool) == Some(false)
}

#[cfg(feature = "host")]
fn codex_confirms_signed_out(result: &Value) -> bool {
    result.get("account").is_some_and(Value::is_null)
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
async fn probe_claude(account: &Account, program: &Path) -> Result<Probed, Failure> {
    probe_claude_with_path(account, program, current_search_path().as_deref(), None).await
}

async fn probe_claude_with_path(
    account: &Account,
    program: &Path,
    search_path: Option<&OsStr>,
    cache: Option<(&Cache, &str)>,
) -> Result<Probed, Failure> {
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
                if let (Ok(inventory), Some(previous)) = (&inventory, previous)
                    && super::resets::may_act_for(
                        probed.identity.as_ref(),
                        previous.identity.as_ref(),
                    )
                    && reset_inventory_decreased(&previous.snapshot.resets, inventory)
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
                    Ok(inventory) => {
                        probed.snapshot.resets = inventory.resets;
                        if let Some(unread) = inventory.unread {
                            probed.resets_unread(account, unread.resets, unread.reason);
                        }
                    }
                    Err(reason) => {
                        probed.resets_unread(account, reset_transport::UnreadResets::ALL, reason)
                    }
                }
            }
            Err(reason) => {
                if reset_transport::login_was_removed(account).await {
                    invalidate_claude_plan(cache).await?;
                }
                probed.resets_unread(account, reset_transport::UnreadResets::ALL, reason);
            }
        }
    }
    Ok(probed)
}

/// The setting in the account's own settings file that its work goes to
/// ahead of its login, or that sends its requests elsewhere. Claude's usage
/// session leaves the settings out, and Codex doesn't say where one came from.
async fn key_setting(account: &Account) -> Option<&'static str> {
    let home = account.resolved_home()?;
    let provider = account.provider;
    tokio::task::spawn_blocking(move || match provider {
        // Settings that can't be read say nothing either way.
        Provider::Claude => super::claude_settings::deciding(&home).ok().flatten(),
        Provider::Codex => super::codex_settings::deciding(&home).ok().flatten(),
        Provider::Omp
        | Provider::Antigravity
        | Provider::Muse
        | Provider::OpenCode
        | Provider::Vibe => None,
    })
    .await
    .ok()
    .flatten()
}

/// Puts `setting` in place of the figures read for the login it outranks. An
/// account whose usage couldn't be read says so too, since that usage would
/// not apply. One Claude calls signed out even with its settings stays so.
fn charge_to_setting(
    probed: Result<Probed, Failure>,
    setting: Option<&str>,
) -> Result<Probed, Failure> {
    let Some(setting) = setting else {
        return probed;
    };
    let mut probed = match probed {
        Ok(probed) => probed,
        Err(failure) => match failure.learned {
            Some(learned) if learned.identity.is_some() => Probed {
                identity: learned.identity,
                ..Probed::state(UsageStatus::Unavailable, "", now_ms(), learned.catalog)
            },
            learned => return Err(Failure { learned, ..failure }),
        },
    };
    if probed.identity.is_some() || probed.snapshot.status != UsageStatus::NeedsLogin {
        probed.snapshot.charge_to_setting(setting);
        probed.unread_resets = None;
    }
    Ok(probed)
}

/// Names `setting`, which [sends the account's requests
/// elsewhere](super::redirects) or other credentials with them. Whether its
/// login still pays isn't known. A check may have failed for it.
fn name_redirect(probed: Result<Probed, Failure>, setting: &str) -> Result<Probed, Failure> {
    let file = if super::codex_settings::sends_elsewhere(setting) {
        super::codex_settings::FILE
    } else {
        super::claude_settings::FILE
    };
    match probed {
        Ok(mut probed) => {
            probed.snapshot.key_setting = Some(setting.to_owned());
            Ok(probed)
        }
        Err(failure) => Err(Failure {
            message: format!(
                "{}. Its {file} sets {setting}, which changes how its requests are sent",
                failure.message
            ),
            ..failure
        }),
    }
}

/// Has the reading say what became of the credentials cagents was started
/// with: that the account's work is charged to one, or goes without them.
fn note_shell_key(
    probed: Result<Probed, Failure>,
    shell: &shell_key::Decision,
) -> Result<Probed, Failure> {
    // A plan's own token draws on a plan, whose figures the check has read.
    let billed = shell
        .charged()
        .filter(|name| *name != super::claude_settings::PLAN_TOKEN);
    let Some(name) = billed else {
        let mut probed = probed?;
        probed.snapshot.shell_key = shell.recorded();
        return Ok(probed);
    };
    // Its login may still pay, so what that has left stays.
    if super::redirects(name) {
        let mut probed = probed.map_err(|failure| Failure {
            message: format!(
                "{}. {name} is set where cagents was started, which changes how its requests are sent",
                failure.message
            ),
            ..failure
        })?;
        probed.snapshot.key_setting = Some(name.to_owned());
        probed.snapshot.shell_key = shell.recorded();
        return Ok(probed);
    }
    let mut probed = charge_to_setting(probed, Some(name))?;
    let snapshot = &mut probed.snapshot;
    if snapshot.key_setting.is_some() {
        snapshot.detail = Some(format!(
            "{name} is set where cagents was started. Claude uses that, so plan limits don't apply."
        ));
        snapshot.shell_key = shell.recorded();
    }
    Ok(probed)
}

// Compare by provider selection. Changes in availability or eligibility
// alone (for example, moving off the limit) do not imply a reset was spent,
// and neither does a reset this check could not read.
fn reset_inventory_decreased(
    before: &[super::UsageReset],
    after: &reset_transport::Inventory,
) -> bool {
    before.iter().any(|prior| {
        let unread = after
            .unread
            .as_ref()
            .is_some_and(|unread| unread.resets.contains(prior.kind));
        prior.available_count > 0
            && !unread
            && after
                .resets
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
) -> Result<Probed, Failure> {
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
        let ran = program_fingerprint(program);
        let catalog = models::claude(account, program, search_path)
            .await?
            .ok_or("Claude Code did not list available models")?;
        cache
            .store_managed_claude_catalog(key.as_deref(), ran.as_deref(), catalog, version)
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

/// Records that a sign-in cagents ran for `account` has just finished, so the
/// check that follows settles a disagreement between two records of its login
/// in favour of the one that sign-in wrote. Returns whether `account` can
/// have a second record at all; for any other there is nothing to settle.
pub fn record_sign_in(account: &Account, cache: &Cache) -> io::Result<bool> {
    record_sign_in_at(account, cache, now_ms(), &|name| std::env::var(name).ok())
}

fn record_sign_in_at(
    account: &Account,
    cache: &Cache,
    at: u64,
    environment: &dyn Fn(&str) -> Option<String>,
) -> io::Result<bool> {
    if second_home(account, environment).is_none() {
        return Ok(false);
    }
    let Some(key) = account.cache_key() else {
        return Ok(false);
    };
    cache.settle(&key, Some(super::cache::Settled::SignedIn { at }))?;
    Ok(true)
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

/// The login `other` names, where `settled` covers its disagreement with
/// `reported` but was last known to be right too long before `now`.
fn overdue(
    other: &super::claude::RecordedLogin,
    settled: super::cache::Settled,
    reported: &Identity,
    now: u64,
) -> Option<String> {
    use super::{cache::Settled, claude};
    let claude::RecordedLogin::Login(other) = other else {
        return None;
    };
    let Settled::Reported {
        reported: settled_reported,
        other: settled_other,
        checked_at,
    } = settled
    else {
        return None;
    };
    let same = |a: &str, b: &str| a.trim().eq_ignore_ascii_case(b.trim());
    let covered = same(&settled_other, other)
        && reported
            .email
            .as_deref()
            .is_some_and(|email| same(&settled_reported, email));
    let recent = checked_at <= now.saturating_add(super::schedule::CLOCK_SLACK)
        && now.saturating_sub(checked_at) <= claude::SETTLED_FOR;
    (covered && !recent).then(|| other.clone())
}

/// Records what the service said of `reported`, which the record naming
/// `other` disagrees with: settled where it `confirmed` that login, and
/// otherwise not. A sign-in that finished meanwhile stays on record, for the
/// check that follows it to settle whatever disagreement it left.
fn record_answer(
    cache: &Cache,
    key: &str,
    reported: &Identity,
    other: String,
    confirmed: bool,
    now: u64,
) {
    use super::cache::Settled;
    let Some(email) = reported.email.as_deref() else {
        return;
    };
    let written = cache.settle_with(key, |settled, _| {
        let settle = (!matches!(settled, Some(Settled::SignedIn { .. }))).then(|| {
            confirmed.then(|| Settled::Reported {
                reported: email.trim().to_owned(),
                other,
                checked_at: now,
            })
        });
        ((), settle)
    });
    if let Err(error) = written {
        tracing::debug!(%error, "cannot record how the login's records were settled");
    }
}

async fn read_claude_observations(
    status: impl std::future::Future<Output = Result<Observed<Value>, String>>,
    usage: impl std::future::Future<Output = Result<ClaudeSession, String>>,
) -> Result<Probed, Failure> {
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
) -> Result<Probed, Failure> {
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
    // answer remains the original failure, which keeps what else was said.
    let usage = match usage {
        Ok(usage) => usage,
        Err(message) => return Err(Failure::after(message, identity, catalog)),
    };
    let plan_metadata = usage
        .value
        .as_ref()
        .ok()
        .map(super::claude::plan_metadata)
        .unwrap_or_default()
        .or(auth_metadata);
    let observed_at = usage.observed_at;
    let read = match usage.value {
        Ok(response) => super::claude::probe_usage(&response, observed_at),
        Err(message) => match super::claude::error_status(&message) {
            Some(UsageStatus::NeedsLogin) => Ok(UsageSnapshot::state(
                UsageStatus::NeedsLogin,
                "Signed out of Claude Code",
                observed_at,
            )),
            Some(state) => Ok(UsageSnapshot::state(
                state,
                "This version of Claude Code does not report usage",
                observed_at,
            )),
            // Most likely the service, not the account: retried with
            // backoff while the figures already on screen stay.
            None => Err(super::claude::USAGE_UNREAD),
        },
    };
    let mut snapshot = match read {
        Ok(snapshot) => snapshot,
        Err(message) => return Err(Failure::after(message, identity, catalog)),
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
        unread_resets: None,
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
async fn probe_codex(account: &Account, program: &Path) -> Result<Probed, Failure> {
    probe_codex_with_path(account, program, current_search_path().as_deref(), false).await
}

async fn probe_codex_with_path(
    account: &Account,
    program: &Path,
    search_path: Option<&OsStr>,
    account_first: bool,
) -> Result<Probed, Failure> {
    let mut session = Session::spawn_codex(account, program, search_path).await?;
    let result = codex_exchange(&mut session, account_first).await;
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
        let described: std::collections::BTreeMap<_, _> = entry["supportedReasoningEfforts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|level| {
                let description = level["description"].as_str()?.trim();
                (!description.is_empty())
                    .then(|| {
                        Some((
                            level["reasoningEffort"].as_str()?.into(),
                            description.into(),
                        ))
                    })
                    .flatten()
            })
            .collect();
        if !described.is_empty() {
            catalog
                .catalog
                .effort_descriptions
                .insert(id.to_owned(), described);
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

fn finish_codex_probe(result: Result<CodexSession, String>) -> Result<Probed, Failure> {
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
            // Asked for a plan's limits, Codex answers a key with an error,
            // which would read as a check that failed.
            Ok(identity) if !super::codex::on_a_plan(&result) => {
                let mut probed = Probed::state(
                    UsageStatus::Unavailable,
                    "Codex isn't using a ChatGPT plan here, so there are no plan limits to show",
                    account_read.observed_at,
                    catalog,
                );
                probed.identity = Some(identity);
                probed.snapshot.off_plan = true;
                return Ok(probed);
            }
            Ok(identity) => Some(identity),
            Err(state) => {
                let detail = match state {
                    UsageStatus::NeedsLogin => "Signed out of Codex",
                    _ => "Codex is not signed in to a ChatGPT plan",
                };
                let mut probed = Probed::state(state, detail, account_read.observed_at, catalog);
                // It asks for no login, so another provider takes the work.
                probed.snapshot.off_plan = state == UsageStatus::Unavailable;
                return Ok(probed);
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
            return Err(Failure::after(
                "Codex could not verify the account's sign-in",
                None,
                catalog,
            ));
        }
        Err(_) => None,
    };
    let Some(limits_read) = limits_read else {
        return Err(Failure::after(
            "Codex did not provide account usage",
            identity,
            catalog,
        ));
    };
    let observed_at = limits_read.observed_at;
    let read = match limits_read.value {
        Ok(result) => super::codex::probe_rate_limits(&result, observed_at),
        Err(error) => match super::codex::error_status(&error) {
            Some(UsageStatus::NeedsLogin) => Ok(UsageSnapshot::state(
                UsageStatus::NeedsLogin,
                "Codex needs you to sign in again",
                observed_at,
            )),
            Some(state) => Ok(UsageSnapshot::state(
                state,
                "This version of Codex does not report usage",
                observed_at,
            )),
            None => Err(super::codex::USAGE_UNREAD),
        },
    };
    let mut snapshot = match read {
        Ok(snapshot) => snapshot,
        Err(message) => return Err(Failure::after(message, identity, catalog)),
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
        unread_resets: None,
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

async fn codex_initialize(session: &mut Session) -> Result<(), String> {
    session
        .send(&json!({"id": 1, "method": "initialize", "params": {
            "clientInfo": {"name": "cagents", "title": "cagents", "version": env!("CARGO_PKG_VERSION")},
        }}))
        .await?;
    codex_response(session, 1)
        .await?
        .map_err(|_| "Codex refused to start".to_owned())?;
    session.send(&json!({"method": "initialized"})).await
}

/// Asks for the models and for the configuration that picks among them,
/// which [`CodexAnswers`] keeps.
async fn codex_request_models(session: &mut Session) -> Result<(), String> {
    session
        .send(&json!({"id": 4, "method": "model/list", "params": {"limit": 100}}))
        .await?;
    session
        .send(&json!({"id": 5, "method": "config/read", "params": {}}))
        .await
}

async fn codex_exchange(
    session: &mut Session,
    account_first: bool,
) -> Result<CodexSession, String> {
    codex_initialize(session).await?;
    // Never ask for a renewal: Codex spends its saved refresh token before it
    // saves the next one, so a probe killed in between, as any may be, could
    // leave the account signed out. Codex renews a login that needs it.
    session
        .send(&json!({"id": 2, "method": "account/read", "params": {}}))
        .await?;
    let mut answers = CodexAnswers::default();
    if account_first {
        // Get this answer before quota so a signed-out or unverifiable
        // account cannot look usable.
        let value = codex_response(session, 2).await?;
        let observed_at = now_ms();
        // A key or a cloud account names nobody, and has no limits to ask for.
        let planless = value
            .as_ref()
            .is_ok_and(|read| !super::codex::on_a_plan(read));
        match value.as_ref().ok().map(super::codex::parse_account) {
            Some(Ok(identity)) if identity.email.is_some() => {}
            Some(Ok(_)) if !planless => {
                return Err("Codex did not identify the signed-in account".into());
            }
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
    codex_request_models(session).await?;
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
    ) -> Result<Outcome, Failure> {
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
            Err(failure) => completed_probe(Err(failure)),
        }
    }
}

#[cfg(test)]
mod tests;
