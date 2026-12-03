//! Explicit, account-bound reset attempts. No path here retries a consume.
use super::super::{
    AccountId,
    resets::{
        ConsumeOutcome, ConsumeStatus, ResetActivity, ResetActor, ResetAttemptResult, may_act_for,
    },
};
use super::*;
use sha2::{Digest, Sha256};

mod audit;
pub use audit::reset_activity;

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
    let mut binding = binding(&account, &reset_id, &idempotency_key, &expected, actor);
    let prior = match read_attempt(&binding) {
        Ok(prior) => prior.is_some(),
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
    // Another request using this key may have recorded it while we looked
    // up the executable. Check again under the lock before requiring credit.
    let prior = if prior {
        prior
    } else {
        match read_attempt(&binding) {
            Ok(prior) => prior.is_some(),
            Err(message) => return ConsumeOutcome::unavailable(message),
        }
    };
    let (observed_login, before) = match run(account.clone(), cache.clone(), true).await {
        Outcome::Answered {
            identity: Some(identity),
            snapshot,
            ..
        } if may_act_for(Some(&identity), Some(&expected)) => (identity, *snapshot),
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
    };
    if !prior && before.detail.as_deref() == Some("Reset availability could not be refreshed") {
        return ConsumeOutcome {
            status: ConsumeStatus::Unavailable,
            message: Some("Reset availability could not be refreshed; no reset was sent".into()),
            snapshot: Some(before),
        };
    }
    let now = (now_ms() / 1000) as i64;
    let reset = before
        .resets
        .iter()
        .find(|reset| reset.id == reset_id && (prior || reset.is_available(now)));
    if !prior && reset.is_none() {
        return ConsumeOutcome {
            status: ConsumeStatus::NoCredit,
            message: Some("This reset is no longer available; usage has been refreshed".into()),
            snapshot: Some(before),
        };
    }
    if prior && reset_id == "juniper_tide" {
        return ConsumeOutcome { status: ConsumeStatus::Unconfirmed,
            message: Some("This session reset was already submitted. Claude cannot safely retry it; usage has been refreshed".into()), snapshot: Some(before) };
    }
    // Preparing Claude's client verifies the recorded organization and login
    // again after the ordinary CLI probe may have refreshed its bearer.
    let claude = if account.provider == Provider::Claude {
        match reset_transport::Client::load(&account, &program, search.as_deref()).await {
            Ok(client) => {
                if let Err(message) = client.verify_identity(&expected).await {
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
    let observed_digest = identity_digest(&observed_login);
    binding.attempt.audit_identity = Some(observed_digest.clone());
    binding.attempt.activity.submitted_at = Some(now_ms());
    binding.attempt.activity.scopes = reset.map(|reset| reset.scopes.clone()).unwrap_or_default();
    binding.attempt.activity.result = ResetAttemptResult::Unconfirmed;
    let existing = match write_attempt(&binding) {
        Ok(Some(_)) if reset_id == "juniper_tide" => {
            return ConsumeOutcome {
                status: ConsumeStatus::Unconfirmed,
                message: Some(
                    "This session reset was already submitted; it cannot safely be retried".into(),
                ),
                snapshot: Some(before),
            };
        }
        Ok(Some(previous))
            if previous
                .audit_identity
                .as_ref()
                .is_some_and(|login| *login != observed_digest) =>
        {
            return unsent(
                true,
                "This account's login changed; refresh and confirm again",
                None,
            );
        }
        Err(message) => {
            return unsent(prior, message, Some(before));
        }
        Ok(existing) => existing,
    };
    let replay = existing.is_some();
    let original = existing.unwrap_or(binding.attempt);
    let submitted = tokio::time::timeout(TIMEOUT, async {
        match account.provider {
            Provider::Claude => claude
                .unwrap()
                .consume(&reset_id, &idempotency_key)
                .await
                .map(|body| {
                    let (status, detail) = claude_result(&body, replay);
                    let repeat = body["result"].as_str() == Some("already_used");
                    (status, detail, repeat)
                }),
            Provider::Codex => codex_consume(
                &account,
                &program,
                search.as_deref(),
                &reset_id,
                &idempotency_key,
                &expected,
            )
            .await
            .map(|result| (result.status, None, result.already_redeemed)),
            _ => Ok((ConsumeStatus::Unavailable, None, false)),
        }
    })
    .await;
    let (status, detail, repeated_redemption) = match submitted {
        Ok(Ok(result)) => result,
        _ => (ConsumeStatus::Unconfirmed, None, false),
    };
    let result = audit::observed_result(
        original.activity.result,
        status,
        replay,
        repeated_redemption,
    );
    if result != original.activity.result
        && let Err(error) = audit::record_result(&binding.path, &original, result)
    {
        tracing::warn!(%error, "Could not save the usage reset result");
    }
    if let Some(actor) = original.activity.actor {
        tracing::info!(
            account = %account.id(),
            reset = %reset_id,
            lineage = %actor.lineage,
            session = ?actor.session,
            ?status,
            "Hosted usage reset request settled"
        );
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
    let message = match (detail, status, snapshot.is_some()) {
        (Some(detail), _, true) => Some(format!("{detail} Usage refreshed.")),
        (Some(detail), _, false) => Some(format!("{detail} Current usage could not be refreshed.")),
        (None, ConsumeStatus::Unconfirmed, true) => Some("The reset result is unconfirmed. Usage has been refreshed; retry only with the same reset and idempotency key".into()),
        (None, ConsumeStatus::Unconfirmed, false) => Some("The reset result and refreshed usage are unconfirmed. Retry only with the same reset and idempotency key".into()),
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
                (
                    ConsumeStatus::Reset,
                    Some("The original reset was already applied."),
                )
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

#[derive(Debug)]
pub(super) struct CodexRedemption {
    pub(super) status: ConsumeStatus,
    already_redeemed: bool,
}

pub(super) async fn codex_consume(
    account: &Account,
    program: &Path,
    search: Option<&OsStr>,
    reset_id: &str,
    key: &str,
    expected: &Identity,
) -> Result<CodexRedemption, String> {
    let mut session = Session::spawn_codex(account, program, search).await?;
    let result = async {
        session.send(&json!({"id":1,"method":"initialize","params":{"clientInfo":{"name":"cagents","version":env!("CARGO_PKG_VERSION")}}})).await?;
        codex_response(&mut session, 1).await?.map_err(|_| "Codex refused to start")?;
        session.send(&json!({"method":"initialized"})).await?;
        session.send(&json!({"id":2,"method":"account/read","params":{}})).await?;
        let identity = codex_response(&mut session, 2).await?.map_err(|_| "Codex could not read this login")?;
        let identity = super::super::codex::parse_account(&identity).map_err(|_| "Codex's login is unavailable")?;
        if !may_act_for(Some(&identity), Some(expected)) {
            return Ok(CodexRedemption { status: ConsumeStatus::Unavailable, already_redeemed: false });
        }
        let mut params = json!({"idempotencyKey":key});
        if reset_id != "codex/next" { params["creditId"] = reset_id.into(); }
        session.send(&json!({"id":3,"method":"account/rateLimitResetCredit/consume","params":params})).await?;
        let response = codex_response(&mut session, 3).await?.map_err(|_| "Codex could not confirm this reset")?;
        let outcome = response["outcome"].as_str();
        let status = match outcome {
            Some("reset" | "alreadyRedeemed") => ConsumeStatus::Reset,
            Some("nothingToReset") => ConsumeStatus::NotLimited,
            Some("noCredit") => ConsumeStatus::NoCredit,
            _ => ConsumeStatus::Unconfirmed,
        };
        Ok(CodexRedemption { status, already_redeemed: outcome == Some("alreadyRedeemed") })
    }.await;
    after_close(result, session.close()).await
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct Attempt {
    account: AccountId,
    reset_id: String,
    identity: String,
    // Idempotency preserves the caller's original expectation. Audit visibility
    // uses the verified login, which may include an organization the caller omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    audit_identity: Option<String>,
    #[serde(flatten)]
    activity: ResetActivity,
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
    let identity = identity_digest(expected);
    let key = format!("{:x}", Sha256::digest(key.as_bytes()));
    let directory =
        crate::instance::project_dirs().map(|dirs| dirs.data_local_dir().join("reset-attempts"));
    Binding {
        path: directory.unwrap_or_default().join(format!("{key}.json")),
        attempt: Attempt {
            account: account.id(),
            reset_id: reset_id.into(),
            identity,
            audit_identity: None,
            activity: ResetActivity {
                actor,
                ..Default::default()
            },
        },
    }
}

fn identity_digest(identity: &Identity) -> String {
    format!(
        "{:x}",
        Sha256::digest(
            format!(
                "{}\n{}",
                identity
                    .email
                    .as_deref()
                    .unwrap_or_default()
                    .trim()
                    .to_lowercase(),
                identity
                    .organization
                    .as_deref()
                    .unwrap_or_default()
                    .trim()
                    .to_lowercase()
            )
            .as_bytes()
        )
    )
}
fn read_attempt(binding: &Binding) -> Result<Option<Attempt>, String> {
    let previous = audit::read_record(&binding.path)
        .map_err(|_| "The previous reset attempt cannot be read")?;
    if previous.as_ref().is_some_and(|previous| {
        previous.account != binding.attempt.account
            || previous.reset_id != binding.attempt.reset_id
            || previous.identity != binding.attempt.identity
    }) {
        return Err("This idempotency key belongs to another reset or login".into());
    }
    Ok(previous)
}
fn write_attempt(binding: &Binding) -> Result<Option<Attempt>, String> {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    let parent = binding
        .path
        .parent()
        .filter(|p| p.is_absolute())
        .ok_or("Reset attempt storage is unavailable")?;
    crate::secure_file::prepare_private_directory(parent)
        .map_err(|_| "Reset attempt storage could not be created")?;
    let bytes =
        audit::encode(&binding.attempt).map_err(|_| "The reset attempt could not be encoded")?;
    let mut file = match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&binding.path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let previous = read_attempt(binding)?
                .ok_or("The previous reset attempt disappeared before it could be verified")?;
            return Ok(Some(previous));
        }
        Err(_) => return Err("The reset attempt could not be recorded".into()),
    };
    file.write_all(&bytes)
        .and_then(|_| file.sync_all())
        .map_err(|_| "The reset attempt could not be saved")?;
    std::fs::File::open(parent)
        .and_then(|directory| directory.sync_all())
        .map_err(|_| "The reset attempt directory could not be saved")?;
    Ok(None)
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
                account: "claude/system".parse().unwrap(),
                reset_id: "cedar_ember/grant".into(),
                identity: "identity-digest".into(),
                audit_identity: None,
                activity: ResetActivity {
                    actor: Some(actor),
                    ..Default::default()
                },
            },
        };
        assert!(write_attempt(&binding).unwrap().is_none());
        binding.attempt.activity.actor = None;
        assert_eq!(
            read_attempt(&binding).unwrap().unwrap().activity.actor,
            Some(actor)
        );
        assert_eq!(
            write_attempt(&binding).unwrap().unwrap().activity.actor,
            Some(actor)
        );
        let recorded: Attempt =
            serde_json::from_slice(&std::fs::read(&binding.path).unwrap()).unwrap();
        assert_eq!(recorded.activity.actor, Some(actor));
        let legacy: Attempt = serde_json::from_value(json!({
            "account": "claude/system",
            "reset_id": "cedar_ember/grant",
            "identity": "identity-digest",
        }))
        .unwrap();
        assert_eq!(legacy.activity, ResetActivity::default());
    }

    #[test]
    fn same_key_record_is_created_once_and_cannot_change_account_or_grant() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().canonicalize().unwrap().join("attempt.json");
        let binding = Binding {
            path: path.clone(),
            attempt: Attempt {
                account: "claude/system".parse().unwrap(),
                reset_id: "cedar_ember/grant".into(),
                identity: "identity-digest".into(),
                audit_identity: None,
                activity: ResetActivity::default(),
            },
        };
        assert!(write_attempt(&binding).unwrap().is_none());
        assert!(write_attempt(&binding).unwrap().is_some());
        for (account, reset_id) in [
            ("codex/system", "cedar_ember/grant"),
            ("claude/system", "cedar_ember/other"),
        ] {
            let wrong = Binding {
                path: path.clone(),
                attempt: Attempt {
                    account: account.parse().unwrap(),
                    reset_id: reset_id.into(),
                    identity: "identity-digest".into(),
                    audit_identity: None,
                    activity: ResetActivity::default(),
                },
            };
            assert!(write_attempt(&wrong).is_err());
        }
    }
}
