//! Explicit, account-bound reset attempts. No path here retries a consume.
use super::super::resets::{ConsumeOutcome, ConsumeStatus, ResetActor, may_act_for, unrefilled};
use super::*;
use crate::digest::sha256_hex;

/// Claude's weekly session reset, whose request carries no key.
const SESSION_RESET: &str = "juniper_tide";

const ALREADY_APPLIED: &str = "The original reset was already applied.";

/// How long after a reset was sent a reading may still show it unspent. A
/// provider can take a few minutes to show what a reset did.
const SETTLING: u64 = 10 * 60_000;

pub async fn consume(
    account: Account,
    reset_id: String,
    idempotency_key: String,
    expected_identity: Option<Identity>,
    cache: Option<Cache>,
    actor: Option<ResetActor>,
) -> ConsumeOutcome {
    if idempotency_key.is_empty()
        || idempotency_key.len() > 64
        || !idempotency_key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return ConsumeOutcome::unavailable(
            "Use a reset idempotency key of 1–64 letters, digits, hyphens or underscores",
        );
    }
    let Some(expected) =
        expected_identity.filter(|identity| may_act_for(Some(identity), Some(identity)))
    else {
        return ConsumeOutcome::unavailable("Refresh this account before confirming a reset");
    };
    let binding = binding(&account, &reset_id, &idempotency_key, &expected, actor);
    let prior = match read_attempt(&binding) {
        Ok(prior) => prior,
        Err(message) => return ConsumeOutcome::unavailable(message),
    };
    let search = search_path().await;
    let Some(program) = find_executable(account.provider.executable(), search.as_deref()) else {
        return unsent(prior, "The provider CLI is not installed", None);
    };
    // This operation's lock is distinct from the probe's lock. Hold it through
    // refresh so concurrent views cannot spend twice from the same observation.
    let Some(dirs) = crate::instance::project_dirs() else {
        return unsent(prior, "Reset attempt storage is unavailable", None);
    };
    let directory = dirs.data_local_dir().join("reset-attempts");
    if crate::secure_file::prepare_private_directory(&directory).is_err() {
        return unsent(prior, "Reset attempt storage could not be prepared", None);
    }
    let lock_path = directory.join(format!("{}.lock", account.lock_name()));
    let _lock = match crate::instance::owned_lock(&lock_path, libc::LOCK_EX | libc::LOCK_NB) {
        Ok(lock) => lock,
        Err(_) => {
            return unsent(prior, "Another reset attempt is still being checked", None);
        }
    };
    // Accounts signed in to the same login share its resets, so only one may
    // act on what was read of them. Always taken after the account's lock.
    let _login_lock = match login_lock(&directory, account.provider, &expected) {
        Ok(lock) => lock,
        Err(_) => {
            return unsent(prior, "Another reset attempt is still being checked", None);
        }
    };
    // Another request using this key may have recorded it while we looked
    // up the executable. Check again under the lock before requiring credit.
    let prior = if prior {
        prior
    } else {
        match read_attempt(&binding) {
            Ok(prior) => prior,
            Err(message) => return ConsumeOutcome::unavailable(message),
        }
    };
    let load = || reset_transport::Client::load(&account, &program, search.as_deref());
    let mut recent = (!prior)
        .then(|| recent_reading(&account, &reset_id, &expected, cache.as_ref()))
        .flatten();
    let mut client = None;
    if recent.is_some() && account.provider == Provider::Claude {
        // A check also refreshes a token that has run out.
        match load().await {
            Ok(loaded) => client = Some(loaded),
            Err(_) => recent = None,
        }
    }
    let checked = recent.is_none();
    let before = if let Some(recent) = recent {
        recent
    } else {
        match run(account.clone(), cache.clone(), true).await {
            Outcome::Answered {
                identity: Some(identity),
                snapshot,
                ..
            } if may_act_for(Some(&identity), Some(&expected)) => *snapshot,
            Outcome::Answered { .. } => {
                return unsent(
                    prior,
                    "This account's login changed; refresh and confirm again",
                    None,
                );
            }
            _ => {
                return unsent(
                    prior,
                    "Usage could not be refreshed; no new reset request was sent",
                    None,
                );
            }
        }
    };
    let reset = before.resets.iter().find(|reset| reset.id == reset_id);
    // A reset this check read as usable can be spent whatever else it could
    // not read. Any other is unknown, which is neither gone nor spendable,
    // also where an earlier check found it usable.
    let usable = reset.is_some_and(|reset| {
        reset.is_available((now_ms() / 1000) as i64) && !(checked && reset.read_at.is_some())
    });
    if !prior
        && !usable
        && let Some(reason) = &before.resets_unread
    {
        return ConsumeOutcome {
            status: ConsumeStatus::Unavailable,
            message: Some(format!(
                "The reset couldn't be checked, so none was used. {reason}"
            )),
            snapshot: Some(before),
        };
    }
    if account.provider == Provider::Claude && reset.is_some_and(|reset| reset.scopes.is_empty()) {
        return unsent(
            prior,
            "Claude did not report every limit this reset clears",
            Some(before),
        );
    }
    if !prior && !usable {
        return ConsumeOutcome {
            status: ConsumeStatus::NoCredit,
            message: Some("This reset is no longer available; usage has been refreshed".into()),
            snapshot: Some(before),
        };
    }
    if prior && reset_id == SESSION_RESET {
        return ConsumeOutcome { status: ConsumeStatus::Unconfirmed,
            message: Some("This session reset was already submitted. Claude cannot safely retry it; usage has been refreshed".into()), snapshot: Some(before) };
    }
    let cleared: Vec<_> = reset
        .map(|reset| {
            before
                .windows
                .iter()
                .filter(|window| reset.clears(window))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    // Preparing Claude's client verifies the recorded organization and login
    // again after the ordinary CLI probe may have refreshed its bearer.
    let claude = if account.provider == Provider::Claude {
        let loaded = match client {
            Some(client) => Ok(client),
            None => load().await,
        };
        match loaded {
            Ok(client) => {
                if let Err(message) = client.verify_identity(&expected).await {
                    let message = if prior {
                        message
                    } else {
                        format!("This account couldn't be verified, so none was used. {message}")
                    };
                    return unsent(prior, message, None);
                }
                Some(client)
            }
            Err(message) => {
                return unsent(prior, message, Some(before));
            }
        }
    } else {
        None
    };
    let sending = now_ms();
    if let Err(message) = record_sent(account.provider, &expected, sending) {
        return unsent(prior, message, Some(before));
    }
    let replay = match write_attempt(&binding) {
        Ok(false) if reset_id == SESSION_RESET => {
            return ConsumeOutcome {
                status: ConsumeStatus::Unconfirmed,
                message: Some(
                    "This session reset was already submitted; it cannot safely be retried".into(),
                ),
                snapshot: Some(before),
            };
        }
        Err(message) => {
            return unsent(prior, message, Some(before));
        }
        Ok(created) => !created,
    };
    let submitted = tokio::time::timeout(TIMEOUT, async {
        match account.provider {
            Provider::Claude => claude
                .unwrap()
                .consume(&reset_id, &idempotency_key)
                .await
                .map(|body| claude_result(&body, replay)),
            Provider::Codex => {
                codex_consume(
                    &account,
                    &program,
                    search.as_deref(),
                    &reset_id,
                    &idempotency_key,
                    &expected,
                )
                .await
            }
            _ => Ok((ConsumeStatus::Unavailable, None)),
        }
    })
    .await;
    let (status, detail) = match submitted {
        Ok(Ok(result)) => result,
        _ => (ConsumeStatus::Unconfirmed, None),
    };
    if let Some(actor) = actor {
        tracing::info!(
            account = %account.id(),
            reset = %reset_id,
            lineage = %actor.lineage,
            session = ?actor.session,
            ?status,
            "Hosted usage reset request settled"
        );
    }
    if let Some(cache) = &cache {
        // Before the check below, which may fail and keep what is known. A
        // repeated request may be the first to arrive, unless the provider
        // says that the reset was applied before.
        let already = replay && status == ConsumeStatus::Reset && detail.is_some();
        let sent_at = match first_sent(&binding) {
            Some(first) if already => first,
            first => first.unwrap_or(0).max(sending),
        };
        if let Err(error) = cache.settle_reset(&expected, &reset_id, status, sent_at) {
            tracing::debug!(%error, "a sent reset could not be recorded in the usage cache");
        }
    }
    // Always observe the provider after submission, even after a disconnect.
    // Percentages are never optimistically cleared from the consume reply.
    let refreshed = run(account.clone(), cache, true).await;
    let snapshot = match refreshed {
        Outcome::Answered {
            identity: Some(identity),
            snapshot,
            ..
        } if may_act_for(Some(&identity), Some(&expected)) => Some(*snapshot),
        _ => None,
    };
    // The provider can confirm a reset minutes before its figures show it.
    let behind = status == ConsumeStatus::Reset
        && snapshot
            .as_ref()
            .is_none_or(|after| !unrefilled(&cleared, &after.windows).is_empty());
    let message = match (detail, status, snapshot.is_some()) {
        (Some(detail), _, _) if behind => Some(detail.to_owned()),
        (Some(detail), _, true) => Some(format!("{detail} Usage refreshed.")),
        (Some(detail), _, false) => Some(format!("{detail} Current usage could not be refreshed.")),
        (None, ConsumeStatus::Unconfirmed, true) => Some("The reset result is unconfirmed. Usage has been refreshed; retry only with the same reset and idempotency key".into()),
        (None, ConsumeStatus::Unconfirmed, false) => Some("The reset result and refreshed usage are unconfirmed. Retry only with the same reset and idempotency key".into()),
        (None, ConsumeStatus::Reset, false) => None,
        (None, _, false) => Some("The provider answered, but refreshed usage could not be read".into()),
        (None, ConsumeStatus::NoCredit, true) => Some("This reset is no longer available; usage has been refreshed".into()),
        (None, ConsumeStatus::NotLimited, true) => Some("No eligible window needs a reset".into()),
        (None, ConsumeStatus::Unavailable, true) => Some("The provider did not apply a reset; usage has been refreshed".into()),
        _ => None,
    };
    ConsumeOutcome {
        status,
        message,
        snapshot,
    }
}

/// The account's last reading, where it is enough to send `reset_id` without
/// another check: read moments ago for the login the person confirmed, and
/// showing the reset usable. The provider still decides, and the attempt's
/// key keeps it from spending two.
fn recent_reading(
    account: &Account,
    reset_id: &str,
    expected: &Identity,
    cache: Option<&Cache>,
) -> Option<UsageSnapshot> {
    // Without a key, only a check made just before guards against a second.
    if reset_id == SESSION_RESET {
        return None;
    }
    let entry = cache?.load(now_ms()).remove(&account.cache_key()?)?;
    let sent_at = last_sent(account.provider, Some(expected));
    vouches_for(&entry, reset_id, expected, sent_at, now_ms()).then_some(entry.snapshot)
}

/// Whether `entry` shows `reset_id` usable in a reading taken moments before
/// `now`, and well after this login last sent a reset, at `sent_at`. A limit
/// due to refill by itself since then leaves less for the reset to clear.
fn vouches_for(entry: &Entry, reset_id: &str, expected: &Identity, sent_at: u64, now: u64) -> bool {
    may_act_for(entry.identity.as_ref(), Some(expected))
        && entry.snapshot.resets.iter().any(|reset| {
            reset.id == reset_id
                && reset.is_available((now / 1000) as i64)
                && reset.read_recently(entry.inventory_observed_at, now)
                && reset
                    .last_read(entry.inventory_observed_at)
                    .is_some_and(|at| at > sent_at.saturating_add(SETTLING))
                && !entry.snapshot.windows.iter().any(|window| {
                    reset.clears(window) && window.reset_ms().is_some_and(|at| at <= now)
                })
        })
}

fn unsent(
    prior: bool,
    message: impl Into<String>,
    snapshot: Option<UsageSnapshot>,
) -> ConsumeOutcome {
    let message = message.into();
    ConsumeOutcome {
        status: if prior {
            ConsumeStatus::Unconfirmed
        } else {
            ConsumeStatus::Unavailable
        },
        message: Some(if prior {
            format!(
                "{message}. The earlier reset request remains unconfirmed; keep its original idempotency key"
            )
        } else {
            message
        }),
        snapshot,
    }
}

pub(super) fn claude_result(body: &Value, replay: bool) -> (ConsumeStatus, Option<&'static str>) {
    if matches!(
        body["reason"].as_str(),
        Some("stamp_indeterminate" | "reset_unconfirmed")
    ) {
        return (ConsumeStatus::Unconfirmed, None);
    }
    let status = match body["result"].as_str() {
        Some("reset") => ConsumeStatus::Reset,
        // Claude can also return already_used for a spent grant on a new
        // request. Only a replay carrying the original cleared scopes
        // confirms that this request applied the reset.
        Some("already_used") if replay => {
            return if body["cleared"].as_array().is_some_and(|cleared| {
                cleared
                    .iter()
                    .any(|scope| scope.as_str().is_some_and(|scope| !scope.is_empty()))
            }) {
                (ConsumeStatus::Reset, Some(ALREADY_APPLIED))
            } else {
                (
                    ConsumeStatus::NoCredit,
                    Some(
                        "The provider reports this reset was already used and could not confirm the original request.",
                    ),
                )
            };
        }
        Some("already_used") => ConsumeStatus::NoCredit,
        Some("not_limited") => ConsumeStatus::NotLimited,
        Some("ineligible") if body["reason"].as_str() == Some("no_grant") => {
            ConsumeStatus::NoCredit
        }
        Some("ineligible" | "cooldown") => ConsumeStatus::Unavailable,
        // Claude retains its unsettled claim for unavailable, even on 200.
        _ => ConsumeStatus::Unconfirmed,
    };
    (status, None)
}

pub(super) async fn codex_consume(
    account: &Account,
    program: &Path,
    search: Option<&OsStr>,
    reset_id: &str,
    key: &str,
    expected: &Identity,
) -> Result<(ConsumeStatus, Option<&'static str>), String> {
    let mut session = Session::spawn_codex(account, program, search).await?;
    let result = async {
        session.send(&json!({"id":1,"method":"initialize","params":{"clientInfo":{"name":"cagents","version":env!("CARGO_PKG_VERSION")}}})).await?;
        codex_response(&mut session, 1).await?.map_err(|_| "Codex refused to start")?;
        session.send(&json!({"method":"initialized"})).await?;
        session.send(&json!({"id":2,"method":"account/read","params":{}})).await?;
        let identity = codex_response(&mut session, 2).await?.map_err(|_| "Codex could not read this login")?;
        let identity = super::super::codex::parse_account(&identity).map_err(|_| "Codex's login is unavailable")?;
        if !may_act_for(Some(&identity), Some(expected)) { return Ok((ConsumeStatus::Unavailable, None)); }
        let mut params = json!({"idempotencyKey":key});
        if reset_id != "codex/next" { params["creditId"] = reset_id.into(); }
        session.send(&json!({"id":3,"method":"account/rateLimitResetCredit/consume","params":params})).await?;
        let response = codex_response(&mut session, 3).await?.map_err(|_| "Codex could not confirm this reset")?;
        Ok(match response["outcome"].as_str() {
            Some("reset") => (ConsumeStatus::Reset, None),
            Some("alreadyRedeemed") => (ConsumeStatus::Reset, Some(ALREADY_APPLIED)),
            Some("nothingToReset") => (ConsumeStatus::NotLimited, None),
            Some("noCredit") => (ConsumeStatus::NoCredit, None),
            _ => (ConsumeStatus::Unconfirmed, None),
        })
    }.await;
    after_close(result, session.close()).await
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Attempt {
    account: String,
    reset_id: String,
    identity: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    actor: Option<ResetActor>,
}
struct Binding {
    path: PathBuf,
    attempt: Attempt,
}
fn binding(
    account: &Account,
    reset_id: &str,
    key: &str,
    expected: &Identity,
    actor: Option<ResetActor>,
) -> Binding {
    let identity = sha256_hex(
        format!(
            "{}\n{}",
            expected
                .email
                .as_deref()
                .unwrap_or_default()
                .trim()
                .to_lowercase(),
            expected
                .organization
                .as_deref()
                .unwrap_or_default()
                .trim()
                .to_lowercase()
        )
        .as_bytes(),
    );
    let key = sha256_hex(key.as_bytes());
    let directory =
        crate::instance::project_dirs().map(|dirs| dirs.data_local_dir().join("reset-attempts"));
    Binding {
        path: directory.unwrap_or_default().join(format!("{key}.json")),
        attempt: Attempt {
            account: account.id().to_string(),
            reset_id: reset_id.into(),
            identity,
            actor,
        },
    }
}

/// What names a login's files here. Every account signed in to it shares
/// them, as they share its resets. An organization is not always known, so it
/// is left out.
fn login_digest(provider: Provider, identity: &Identity) -> Option<String> {
    let email = identity
        .email
        .as_deref()
        .map(str::trim)
        .filter(|email| !email.is_empty())?;
    Some(sha256_hex(
        format!("{}\n{}", provider.executable(), email.to_lowercase()).as_bytes(),
    ))
}

/// Keeps another account of the same login from sending a reset meanwhile.
/// Fails at once while one is.
pub(super) fn login_lock(
    directory: &Path,
    provider: Provider,
    identity: &Identity,
) -> io::Result<crate::instance::OwnedLock> {
    let login = login_digest(provider, identity)
        .ok_or_else(|| io::Error::other("The login has no address"))?;
    crate::instance::owned_lock(
        &directory.join(format!("{login}.lock")),
        libc::LOCK_EX | libc::LOCK_NB,
    )
}

/// Where this login's last sent reset is dated.
fn sent_path(provider: Provider, identity: &Identity) -> Option<PathBuf> {
    let login = login_digest(provider, identity)?;
    let directory = crate::instance::project_dirs()?
        .data_local_dir()
        .join("reset-attempts");
    Some(directory.join(format!("{login}.sent")))
}

/// When this login last sent a reset, in Unix milliseconds: 0 where it never
/// did, and `u64::MAX`, so that no reading counts as later, where that can't
/// be told.
fn last_sent(provider: Provider, identity: Option<&Identity>) -> u64 {
    identity
        .and_then(|identity| sent_path(provider, identity))
        .map_or(u64::MAX, |path| read_sent(&path))
}

fn read_sent(path: &Path) -> u64 {
    use std::os::unix::fs::FileExt;

    let mut bytes = [0; 8];
    match crate::secure_file::open_existing_private_file_readonly(path)
        .and_then(|file| file.read_exact_at(&mut bytes, 0))
    {
        Ok(()) => u64::from_le_bytes(bytes),
        Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
        Err(_) => u64::MAX,
    }
}

/// Dates a request about to be sent, a repeated one too. Written first, so
/// that no reading from before it can pass for one from after it.
pub(super) fn record_sent(provider: Provider, identity: &Identity, now: u64) -> Result<(), String> {
    let path = sent_path(provider, identity).ok_or("Reset attempt storage is unavailable")?;
    write_sent(&path, now).map_err(|_| "The reset attempt could not be recorded".into())
}

fn write_sent(path: &Path, now: u64) -> io::Result<()> {
    use std::os::unix::fs::{FileExt, OpenOptionsExt};

    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("Reset attempt storage is unavailable"))?;
    crate::secure_file::prepare_private_directory(parent)?;
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    file.write_all_at(&now.to_le_bytes(), 0)?;
    file.sync_all()?;
    std::fs::File::open(parent)?.sync_all()
}

fn read_attempt(binding: &Binding) -> Result<bool, String> {
    match crate::secure_file::open_existing_private_file_readonly(&binding.path) {
        Ok(file) => {
            let mut bytes = Vec::new();
            std::io::Read::read_to_end(&mut std::io::Read::take(file, 4097), &mut bytes)
                .map_err(|_| "The previous reset attempt could not be read")?;
            if bytes.len() > 4096 {
                return Err("The previous reset attempt is too large".into());
            }
            let previous: Attempt = serde_json::from_slice(&bytes)
                .map_err(|_| "The previous reset attempt cannot be verified")?;
            // A person can resolve an agent's unconfirmed attempt using its
            // exact key. Keep the original submitter on disk across recovery.
            if previous.account != binding.attempt.account
                || previous.reset_id != binding.attempt.reset_id
                || previous.identity != binding.attempt.identity
            {
                return Err("This idempotency key belongs to another reset or login".into());
            }
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err("The previous reset attempt cannot be read".into()),
    }
}
/// When this attempt was first sent, in Unix milliseconds. Its record is
/// written just before and never again.
fn first_sent(binding: &Binding) -> Option<u64> {
    let written = std::fs::symlink_metadata(&binding.path)
        .and_then(|metadata| metadata.modified())
        .ok()?;
    let since = written.duration_since(std::time::UNIX_EPOCH).ok()?;
    u64::try_from(since.as_millis()).ok()
}

fn write_attempt(binding: &Binding) -> Result<bool, String> {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    let parent = binding
        .path
        .parent()
        .filter(|p| p.is_absolute())
        .ok_or("Reset attempt storage is unavailable")?;
    crate::secure_file::prepare_private_directory(parent)
        .map_err(|_| "Reset attempt storage could not be created")?;
    let mut file = match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&binding.path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            return read_attempt(binding).map(|_| false);
        }
        Err(_) => return Err("The reset attempt could not be recorded".into()),
    };
    let bytes = serde_json::to_vec(&binding.attempt)
        .map_err(|_| "The reset attempt could not be encoded")?;
    file.write_all(&bytes)
        .and_then(|_| file.sync_all())
        .map_err(|_| "The reset attempt could not be saved")?;
    std::fs::File::open(parent)
        .and_then(|directory| directory.sync_all())
        .map_err(|_| "The reset attempt directory could not be saved")?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn server_unconfirmed_claims_keep_uncertainty_and_scope_specific_no_credit() {
        for body in [
            json!({"result":"unavailable"}),
            json!({"result":"unavailable","reason":"reset_unconfirmed"}),
            json!({"result":"ineligible","reason":"stamp_indeterminate"}),
        ] {
            assert_eq!(
                claude_result(&body, true),
                (ConsumeStatus::Unconfirmed, None)
            );
        }
        assert_eq!(
            claude_result(&json!({"result":"already_used"}), false),
            (ConsumeStatus::NoCredit, None)
        );
    }

    #[test]
    fn an_already_used_grant_only_confirms_a_replay_with_cleared_scopes() {
        let applied = json!({"result":"already_used","cleared":["seven_day"]});
        assert_eq!(
            claude_result(&applied, false),
            (ConsumeStatus::NoCredit, None)
        );
        assert_eq!(claude_result(&applied, true).0, ConsumeStatus::Reset);
        for cleared in [Value::Null, json!([]), json!([null, ""])] {
            let spent = json!({"result":"already_used","cleared":cleared});
            let (status, detail) = claude_result(&spent, true);
            assert_eq!(status, ConsumeStatus::NoCredit);
            assert!(detail.unwrap().contains("already used"));
        }
    }

    #[test]
    fn only_a_recent_reading_of_the_same_login_that_shows_the_reset_usable_is_enough() {
        const NOW: u64 = 1_800_000_000_000;
        let login = |email: &str| Identity {
            email: Some(email.into()),
            organization: Some("fixture".into()),
            ..Identity::default()
        };
        let expected = login("fixture@example.test");
        let entry = |change: &dyn Fn(&mut Entry)| {
            let mut snapshot = UsageSnapshot::state(UsageStatus::Limited, "", NOW);
            snapshot.resets.push(super::super::super::UsageReset {
                id: "weekly".into(),
                kind: super::super::super::ResetKind::Granted,
                scopes: vec![super::super::super::ResetScope::AccountWeekly],
                available_count: 1,
                expires_at: Some((NOW / 1000) as i64 + 60),
                usable: true,
                unused_limit_hold: None,
                restriction: None,
                claude_usage: None,
                read_at: None,
            });
            let mut entry = Entry {
                identity: Some(expected.clone()),
                snapshot,
                inventory_observed_at: Some(NOW - 5 * 60_000),
            };
            change(&mut entry);
            entry
        };
        let weekly_resets_at = |entry: &mut Entry, at: u64| {
            entry
                .snapshot
                .windows
                .push(super::super::super::UsageWindow {
                    key: "weekly_all".into(),
                    kind: super::super::super::WindowKind::Weekly,
                    label: "Weekly".into(),
                    used: 1.0,
                    resets_at: Some((at / 1000) as i64),
                    span_secs: None,
                    binding: true,
                });
        };
        let vouches = |sent_at, change: &dyn Fn(&mut Entry)| {
            vouches_for(&entry(change), "weekly", &expected, sent_at, NOW)
        };
        assert!(vouches(0, &|_| ()));
        assert!(vouches(NOW - 60 * 60_000, &|_| ()));
        assert!(vouches(0, &|entry| weekly_resets_at(entry, NOW + 60_000)));
        // Sent after the reading, just before it, or at an unknown time.
        for sent_at in [NOW - 60_000, NOW - 6 * 60_000, u64::MAX] {
            assert!(!vouches(sent_at, &|_| ()), "{sent_at}");
        }
        // A failed check since then leaves the reading as good as it was.
        assert!(vouches(0, &|entry| {
            entry.snapshot.resets[0].read_at = Some(NOW - 5 * 60_000);
            entry.inventory_observed_at = Some(NOW);
        }));
        let refused: [(&str, &dyn Fn(&mut Entry)); 10] = [
            ("old", &|entry| {
                entry.inventory_observed_at = Some(NOW - 10 * 60_000);
            }),
            ("old, though a failed check followed", &|entry| {
                entry.snapshot.resets[0].read_at = Some(NOW - 10 * 60_000);
                entry.inventory_observed_at = Some(NOW);
            }),
            ("undated", &|entry| entry.inventory_observed_at = None),
            ("from the future", &|entry| {
                entry.inventory_observed_at = Some(NOW + 60_000);
            }),
            ("spent", &|entry| {
                entry.snapshot.resets[0].available_count = 0
            }),
            ("expired", &|entry| {
                entry.snapshot.resets[0].expires_at = Some((NOW / 1000) as i64);
            }),
            ("not usable", &|entry| {
                entry.snapshot.resets[0].usable = false
            }),
            ("unrecognized scope", &|entry| {
                entry.snapshot.resets[0].scopes.clear();
            }),
            ("its limit refilled by itself since", &|entry| {
                weekly_resets_at(entry, NOW - 60_000);
            }),
            ("another login", &|entry| {
                entry.identity = Some(login("other@example.test"));
            }),
        ];
        for (why, change) in refused {
            assert!(!vouches(0, change), "{why}");
        }
        assert!(!vouches_for(&entry(&|_| ()), "other", &expected, 0, NOW));
    }

    #[test]
    fn accounts_of_one_login_send_one_reset_at_a_time() {
        let root = tempfile::tempdir().unwrap();
        let login = |email: &str, organization: Option<&str>| Identity {
            email: Some(email.into()),
            organization: organization.map(Into::into),
            ..Identity::default()
        };
        let lock = |provider, identity: Identity| login_lock(root.path(), provider, &identity);
        let held = lock(
            Provider::Claude,
            login("fixture@example.test", Some("fixture")),
        )
        .unwrap();
        let again = || lock(Provider::Claude, login(" Fixture@Example.test", None));
        assert!(again().is_err());
        assert!(lock(Provider::Claude, login("other@example.test", None)).is_ok());
        assert!(lock(Provider::Codex, login("fixture@example.test", None)).is_ok());
        drop(held);
        assert!(again().is_ok());
        assert!(lock(Provider::Claude, Identity::default()).is_err());
    }

    #[test]
    fn a_sent_reset_is_dated_and_an_unreadable_date_is_not_never() {
        let root = tempfile::tempdir().unwrap();
        let path = root
            .path()
            .canonicalize()
            .unwrap()
            .join("reset-attempts/login.sent");
        assert_eq!(read_sent(&path), 0);
        for at in [5, 1_800_000_000_000] {
            write_sent(&path, at).unwrap();
            assert_eq!(read_sent(&path), at);
        }
        std::fs::write(&path, "").unwrap();
        assert_eq!(read_sent(&path), u64::MAX);
    }

    #[test]
    fn reset_attempt_preserves_the_original_authenticated_actor_during_recovery() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().canonicalize().unwrap().join("attempt.json");
        let session = crate::model::TerminalId::new();
        let actor = ResetActor {
            lineage: crate::agent_execution::Lineage(session),
            session: Some(session),
        };
        let mut binding = Binding {
            path,
            attempt: Attempt {
                account: "claude/system".into(),
                reset_id: "cedar_ember/grant".into(),
                identity: "identity-digest".into(),
                actor: Some(actor),
            },
        };
        assert!(write_attempt(&binding).unwrap());
        binding.attempt.actor = None;
        assert!(read_attempt(&binding).unwrap());
        assert!(!write_attempt(&binding).unwrap());
        let recorded: Attempt =
            serde_json::from_slice(&std::fs::read(&binding.path).unwrap()).unwrap();
        assert_eq!(recorded.actor, Some(actor));
        let legacy: Attempt = serde_json::from_value(json!({
            "account": "claude/system",
            "reset_id": "cedar_ember/grant",
            "identity": "identity-digest",
        }))
        .unwrap();
        assert_eq!(legacy.actor, None);
    }

    #[test]
    fn same_key_record_is_created_once_and_cannot_change_account_or_grant() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().canonicalize().unwrap().join("attempt.json");
        let binding = Binding {
            path: path.clone(),
            attempt: Attempt {
                account: "claude/system".into(),
                reset_id: "cedar_ember/grant".into(),
                identity: "identity-digest".into(),
                actor: None,
            },
        };
        assert!(write_attempt(&binding).unwrap());
        assert!(!write_attempt(&binding).unwrap());
        for (account, reset_id) in [
            ("codex/system", "cedar_ember/grant"),
            ("claude/system", "cedar_ember/other"),
        ] {
            let wrong = Binding {
                path: path.clone(),
                attempt: Attempt {
                    account: account.into(),
                    reset_id: reset_id.into(),
                    identity: "identity-digest".into(),
                    actor: None,
                },
            };
            assert!(write_attempt(&wrong).is_err());
        }
    }
}
