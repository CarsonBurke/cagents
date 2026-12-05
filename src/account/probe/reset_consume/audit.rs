//! Display-safe views of the same private records that bind reset replays.
use std::{
    collections::BTreeMap,
    io::{self, Read, Write},
    os::unix::fs::PermissionsExt,
    path::Path,
};

use super::{AccountId, Attempt, ConsumeStatus, Identity, ResetActivity, ResetAttemptResult};
use super::{identity_digest, may_act_for};

pub(super) const MAX_ATTEMPT_BYTES: usize = 4096;
const RECENT_ATTEMPTS_PER_ACCOUNT: usize = 8;

/// Loads up to eight recent attempts per selected account and observed login.
/// This scans the local attempt directory, so call from background account I/O.
pub fn reset_activity(
    logins: &BTreeMap<AccountId, &Identity>,
) -> io::Result<BTreeMap<AccountId, Vec<ResetActivity>>> {
    let Some(dirs) = crate::instance::project_dirs() else {
        return Ok(BTreeMap::new());
    };
    activity_in(&dirs.data_local_dir().join("reset-attempts"), logins)
}

fn activity_in(
    directory: &Path,
    logins: &BTreeMap<AccountId, &Identity>,
) -> io::Result<BTreeMap<AccountId, Vec<ResetActivity>>> {
    let logins: BTreeMap<_, _> = logins
        .iter()
        .filter(|&(_, identity)| may_act_for(Some(identity), Some(identity)))
        .map(|(account, identity)| (account, identity_digest(identity)))
        .collect();
    if logins.is_empty() {
        return Ok(BTreeMap::new());
    }
    crate::secure_file::reject_symlink_components(directory)?;
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(error),
    };
    crate::secure_file::validate_owned_directory(directory)?;
    let mut activity: BTreeMap<AccountId, Vec<ResetActivity>> = BTreeMap::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let is_attempt = name
            .to_str()
            .and_then(|name| name.strip_suffix(".json"))
            .is_some_and(|key| key.len() == 64 && key.bytes().all(|byte| byte.is_ascii_hexdigit()));
        if !is_attempt {
            continue;
        }
        let Ok(Some(attempt)) = read_record(&entry.path()) else {
            continue;
        };
        let observed = attempt.audit_identity.as_ref().unwrap_or(&attempt.identity);
        if logins.get(&attempt.account) != Some(observed) {
            continue;
        }
        let mut item = attempt.activity;
        item.retry_with_same_key =
            item.result == ResetAttemptResult::Unconfirmed && attempt.reset_id != "juniper_tide";
        let recent = activity.entry(attempt.account).or_default();
        let position = recent.partition_point(|entry| entry.submitted_at >= item.submitted_at);
        if position < RECENT_ATTEMPTS_PER_ACCOUNT {
            recent.insert(position, item);
            recent.truncate(RECENT_ATTEMPTS_PER_ACCOUNT);
        }
    }
    Ok(activity)
}

pub(super) fn read_record(path: &Path) -> io::Result<Option<Attempt>> {
    let file = match crate::secure_file::open_existing_private_file_readonly(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut bytes = Vec::new();
    (&file)
        .take((MAX_ATTEMPT_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_ATTEMPT_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "The previous reset attempt is too large",
        ));
    }
    let mut attempt: Attempt = serde_json::from_slice(&bytes)?;
    if attempt.activity.submitted_at.is_none() {
        attempt.activity.submitted_at = file
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
            .and_then(|duration| duration.as_millis().try_into().ok());
    }
    Ok(Some(attempt))
}

pub(super) fn observed_result(
    previous: ResetAttemptResult,
    status: ConsumeStatus,
    replay: bool,
    repeated_redemption: bool,
) -> ResetAttemptResult {
    use ResetAttemptResult::{Confirmed, NotSpent, Unconfirmed, Unknown};
    match (previous, status) {
        (Confirmed, _) => Confirmed,
        // A first local request can hit a key redeemed by another client.
        // Keep its replay from attributing that outside spend to this attempt.
        (NotSpent, ConsumeStatus::Reset) if repeated_redemption => NotSpent,
        (_, ConsumeStatus::Reset) if repeated_redemption && !replay => NotSpent,
        (_, ConsumeStatus::Reset) => Confirmed,
        (Unknown, ConsumeStatus::Unconfirmed) => Unconfirmed,
        (_, ConsumeStatus::Unconfirmed) => previous,
        (_, _) if !replay => NotSpent,
        // A retry's refusal doesn't settle whether the original request spent.
        (_, _) => previous,
    }
}

/// The caller holds the reset lock. Readers see the initial attempt or the
/// complete updated result, and the original actor survives exact-key recovery.
pub(super) fn record_result(
    path: &Path,
    original: &Attempt,
    result: ResetAttemptResult,
) -> io::Result<()> {
    let mut updated = original.clone();
    updated.activity.result = result;
    let directory = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Invalid reset attempt path"))?;
    let mut temporary = tempfile::Builder::new()
        .prefix(".reset.")
        .permissions(std::fs::Permissions::from_mode(0o600))
        .tempfile_in(directory)?;
    temporary.write_all(&encode(&updated)?)?;
    temporary.as_file().sync_all()?;
    temporary.persist(path).map_err(|error| error.error)?;
    std::fs::File::open(directory)?.sync_all()
}

pub(super) fn encode(attempt: &Attempt) -> io::Result<Vec<u8>> {
    let bytes = serde_json::to_vec(attempt)?;
    if bytes.len() > MAX_ATTEMPT_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "The reset attempt is too large",
        ));
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        account::resets::{ResetActor, ResetScope},
        model::TerminalId,
    };

    fn account(provider: &str) -> AccountId {
        format!("{provider}/system").parse().unwrap()
    }

    fn login(email: &str) -> Identity {
        Identity {
            email: Some(email.into()),
            organization: Some("Fixtures".into()),
            ..Identity::default()
        }
    }

    fn put(directory: &Path, sequence: u64, attempt: &Attempt) -> std::path::PathBuf {
        use std::os::unix::fs::OpenOptionsExt;

        let path = directory.join(format!("{sequence:064x}.json"));
        std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&path)
            .unwrap()
            .write_all(&encode(attempt).unwrap())
            .unwrap();
        path
    }

    #[test]
    fn activity_is_scoped_to_the_selected_login_and_preserves_each_attempt() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().canonicalize().unwrap();
        let account = account("claude");
        let identity = login("fixture@example.invalid");
        let other = login("other@example.invalid");
        let expected = Identity {
            organization: None,
            ..identity.clone()
        };
        let logins = BTreeMap::from([(account.clone(), &identity)]);
        let session = TerminalId::new();
        let submitter = ResetActor {
            lineage: crate::agent_execution::Lineage(session),
            session: Some(session),
        };
        let mut attempt = Attempt {
            account: account.clone(),
            identity: identity_digest(&expected),
            audit_identity: Some(identity_digest(&identity)),
            reset_id: "opaque-grant-fixture".into(),
            activity: ResetActivity {
                actor: Some(submitter),
                scopes: vec![ResetScope::AccountWeekly],
                submitted_at: Some(10),
                result: ResetAttemptResult::Unconfirmed,
                ..Default::default()
            },
        };
        let original = put(&directory, 1, &attempt);
        let verify = || {
            activity_in(&directory, &logins)
                .unwrap()
                .remove(&account)
                .unwrap()
        };
        assert!(verify()[0].retry_with_same_key);
        record_result(&original, &attempt, ResetAttemptResult::Confirmed).unwrap();

        attempt.activity.submitted_at = Some(20);
        attempt.reset_id = "juniper_tide".into();
        attempt.activity.scopes = vec![ResetScope::AccountSession];
        put(&directory, 2, &attempt);
        attempt.activity.submitted_at = Some(30);
        attempt.audit_identity = Some(identity_digest(&other));
        put(&directory, 3, &attempt);
        attempt.account = "codex/system".parse().unwrap();
        attempt.audit_identity = Some(identity_digest(&identity));
        put(&directory, 4, &attempt);

        let activities = verify();
        assert_eq!(activities.len(), 2);
        let unverified = BTreeMap::from([(account.clone(), &expected)]);
        assert!(activity_in(&directory, &unverified).unwrap().is_empty());
        assert_eq!(activities[0].result, ResetAttemptResult::Unconfirmed);
        assert_eq!(activities[0].scopes, [ResetScope::AccountSession]);
        assert!(!activities[0].retry_with_same_key);
        assert_eq!(activities[1].result, ResetAttemptResult::Confirmed);
        assert_eq!(activities[1].actor, Some(submitter));
        assert_eq!(activities[1].scopes, [ResetScope::AccountWeekly]);
        assert!(!activities[1].retry_with_same_key);
        let display = serde_json::to_string(&activities).unwrap();
        assert!(!display.contains("opaque-grant-fixture"));
        assert!(!display.contains("juniper_tide"));
        assert!(!display.contains(&identity_digest(&identity)));
    }

    #[test]
    fn prior_attempts_keep_unknown_results_and_absent_actors() {
        use std::os::unix::fs::OpenOptionsExt;

        let root = tempfile::tempdir().unwrap();
        let directory = root.path().canonicalize().unwrap();
        let account = account("codex");
        let identity = login("fixture@example.invalid");
        let encoded = serde_json::json!({
            "account": account.clone(),
            "identity": identity_digest(&identity),
            "reset_id": "older-opaque-credit",
        });
        std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(directory.join(format!("{:064x}.json", 1)))
            .unwrap()
            .write_all(&serde_json::to_vec(&encoded).unwrap())
            .unwrap();
        let logins = BTreeMap::from([(account.clone(), &identity)]);
        let activity = activity_in(&directory, &logins)
            .unwrap()
            .remove(&account)
            .unwrap()
            .remove(0);
        assert_eq!(activity.result, ResetAttemptResult::Unknown);
        assert_eq!(activity.actor, None);
        assert!(activity.scopes.is_empty());
        assert!(activity.submitted_at.is_some());
    }

    #[test]
    fn a_declined_replay_cannot_overwrite_an_unconfirmed_or_confirmed_attempt() {
        use ResetAttemptResult::{Confirmed, NotSpent, Unconfirmed};
        assert_eq!(
            observed_result(Unconfirmed, ConsumeStatus::NoCredit, true, false),
            Unconfirmed
        );
        assert_eq!(
            observed_result(Confirmed, ConsumeStatus::NoCredit, true, false),
            Confirmed
        );
        assert_eq!(
            observed_result(Unconfirmed, ConsumeStatus::Reset, true, true),
            Confirmed
        );
        assert_eq!(
            observed_result(Unconfirmed, ConsumeStatus::Reset, false, true),
            NotSpent
        );
        assert_eq!(
            observed_result(NotSpent, ConsumeStatus::Reset, true, true),
            NotSpent
        );
    }
}
