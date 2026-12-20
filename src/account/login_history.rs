//! Local account sign-in observations. This data contains account IDs,
//! timestamps, and provider process identities, with no provider output.

use std::{
    collections::BTreeMap,
    io::{self, Read},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{AccountId, UsageSource, login_activity::ProcessActivity};

const VERSION: u32 = 1;
#[cfg(any(feature = "ui", feature = "host"))]
const MAX_EVENTS: usize = 32;
#[cfg(any(feature = "ui", feature = "host"))]
const MAX_HOMES: usize = 32;
#[cfg(any(feature = "ui", feature = "host"))]
const MAX_PROCESSES: usize = 128;
const MAX_BYTES: u64 = 1024 * 1024;
const DIRECTORY: &str = "account-login-history";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Change {
    SignInRequired,
    LoginLost,
    LoginRecovered,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Event {
    pub observed_at_ms: u64,
    pub change: Change,
    pub source: UsageSource,
    pub processes: Vec<ProcessActivity>,
    #[serde(default)]
    pub omitted_processes: usize,
}

#[derive(Debug, Serialize)]
pub struct AccountHistory {
    pub account: AccountId,
    pub events: Vec<Event>,
}

#[derive(Serialize, Deserialize)]
struct Record {
    version: u32,
    account: AccountId,
    homes: BTreeMap<String, KnownLogin>,
    events: Vec<Event>,
}

#[derive(Serialize, Deserialize)]
struct KnownLogin {
    signed_in: bool,
    changed_at_ms: u64,
}

pub(super) fn installation_directory() -> Option<PathBuf> {
    crate::instance::project_dirs().map(|dirs| at(dirs.data_dir()))
}

fn record_path(directory: &Path, account: &AccountId) -> PathBuf {
    directory.join(format!(
        "{}.json",
        base16ct::lower::encode_string(&Sha256::digest(account.as_str()))
    ))
}

fn read_record(path: &Path) -> io::Result<Record> {
    let file = crate::secure_file::open_existing_private_file_readonly(path)?;
    if file.metadata()?.len() > MAX_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Sign-in history is too large",
        ));
    }
    let record: Record = serde_json::from_reader(file.take(MAX_BYTES)).map_err(io::Error::other)?;
    if record.version != VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Unrecognized sign-in history version",
        ));
    }
    Ok(record)
}

/// Reads only this installation's diagnostic data. This never starts a
/// daemon, runs a provider, or opens a provider home.
pub fn read_installation(account: Option<&AccountId>) -> io::Result<Vec<AccountHistory>> {
    let directory = installation_directory()
        .ok_or_else(|| io::Error::other("The installation has no data directory"))?;
    read(&directory, account)
}

fn read(directory: &Path, account: Option<&AccountId>) -> io::Result<Vec<AccountHistory>> {
    crate::secure_file::reject_symlink_components(directory)?;
    let paths = match account {
        Some(account) => vec![record_path(directory, account)],
        None => {
            let entries = match std::fs::read_dir(directory) {
                Ok(entries) => entries,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
                Err(error) => return Err(error),
            };
            entries
                .map(|entry| entry.map(|entry| entry.path()))
                .collect::<io::Result<Vec<_>>>()?
        }
    };
    let mut histories = Vec::new();
    for path in paths
        .iter()
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
    {
        let record = match read_record(path) {
            Ok(record) => record,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if *path != record_path(directory, &record.account) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Sign-in history account does not match its file",
            ));
        }
        if !record.events.is_empty() {
            histories.push(AccountHistory {
                account: record.account,
                events: record.events,
            });
        }
    }
    histories.sort_by(|a, b| a.account.cmp(&b.account));
    Ok(histories)
}

pub(super) fn at(root: &Path) -> PathBuf {
    root.join(DIRECTORY)
}

#[cfg(any(feature = "ui", feature = "host"))]
pub(super) fn login_state(entry: &super::observations::Entry) -> Option<bool> {
    match entry.snapshot.status {
        super::UsageStatus::NeedsLogin => Some(false),
        status => super::probe::confirms_login(entry.identity.as_ref(), status).then_some(true),
    }
}

#[cfg(any(feature = "ui", feature = "host"))]
pub(super) fn record(
    directory: &Path,
    key: &str,
    account: &AccountId,
    previous: Option<(u64, bool)>,
    entry: &super::observations::Entry,
    now: u64,
) -> io::Result<()> {
    use std::{io::Write, os::unix::fs::PermissionsExt};

    let Some(signed_in) = login_state(entry) else {
        return Ok(());
    };
    let observed_at_ms = entry.snapshot.observed_at;
    let future = now.saturating_add(super::schedule::CLOCK_SLACK);
    if observed_at_ms > future {
        return Ok(());
    }
    crate::secure_file::reject_symlink_components(directory)?;
    let path = record_path(directory, account);
    let home = base16ct::lower::encode_string(&Sha256::digest(key));
    let mut record = match read_record(&path) {
        Ok(record) if record.account == *account => record,
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Sign-in history account does not match its file",
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Record {
            version: VERSION,
            account: account.clone(),
            homes: BTreeMap::new(),
            events: Vec::new(),
        },
        Err(error) => return Err(error),
    };
    let known = record.homes.get(&home);
    if known.is_some_and(|known| {
        known.signed_in == signed_in
            || known.changed_at_ms > observed_at_ms && known.changed_at_ms <= future
    }) {
        return Ok(());
    }
    let previous_state = known.map(|known| known.signed_in).or_else(|| {
        previous
            .filter(|(observed_at, _)| *observed_at <= future)
            .map(|(_, signed_in)| signed_in)
    });
    let change = match (previous_state, signed_in) {
        (Some(true), false) => Some(Change::LoginLost),
        (None | Some(false), false) => Some(Change::SignInRequired),
        (Some(false), true) => Some(Change::LoginRecovered),
        _ => None,
    };
    if known.is_none()
        && record.homes.len() >= MAX_HOMES
        && let Some(oldest) = record
            .homes
            .iter()
            .min_by_key(|(_, state)| state.changed_at_ms)
            .map(|(key, _)| key.clone())
    {
        record.homes.remove(&oldest);
    }
    record.homes.insert(
        home,
        KnownLogin {
            signed_in,
            changed_at_ms: observed_at_ms,
        },
    );

    if let Some(change) = change {
        let mut processes = if signed_in {
            Vec::new()
        } else {
            super::login_activity::at(key, observed_at_ms)
        };
        let omitted_processes = processes.len().saturating_sub(MAX_PROCESSES);
        processes.truncate(MAX_PROCESSES);
        record.events.push(Event {
            observed_at_ms,
            change,
            source: entry.snapshot.source,
            processes,
            omitted_processes,
        });
        if record.events.len() > MAX_EVENTS {
            record.events.drain(..record.events.len() - MAX_EVENTS);
        }
    }
    crate::secure_file::prepare_private_directory(directory)?;
    let mut temporary = tempfile::Builder::new()
        .prefix(".history-")
        .permissions(PermissionsExt::from_mode(0o600))
        .tempfile_in(directory)?;
    serde_json::to_writer(&mut temporary, &record).map_err(io::Error::other)?;
    if temporary.as_file().metadata()?.len() > MAX_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Sign-in history is too large",
        ));
    }
    temporary.flush()?;
    temporary.as_file().sync_all()?;
    temporary.persist(path).map_err(|error| error.error)?;
    Ok(())
}

#[cfg(all(test, any(feature = "ui", feature = "host")))]
mod tests {
    use super::*;
    use crate::{
        account::{
            Account, UsageSnapshot, UsageStatus,
            cache::{Cache, Entry},
        },
        agent::Provider,
    };

    fn reading(status: UsageStatus, at: u64) -> Entry {
        Entry {
            identity: None,
            snapshot: UsageSnapshot::state(status, "", at),
            inventory_observed_at: None,
        }
    }

    #[test]
    fn history_keeps_accepted_transitions_and_ignores_unknown_readings() {
        let root = tempfile::tempdir().unwrap();
        let cache = Cache::at(root.path());
        let account = Account::managed(
            Provider::Claude,
            uuid::Uuid::new_v4(),
            root.path().join("home"),
        );
        let directory = at(root.path());
        let key = account.cache_key().unwrap();

        // An installation upgraded with a prior usage reading has a baseline.
        cache.store(&key, reading(UsageStatus::Ok, 10)).unwrap();
        cache
            .store_account(&account, reading(UsageStatus::NeedsLogin, 20))
            .unwrap();
        cache
            .store_account(&account, reading(UsageStatus::Ok, 15))
            .unwrap();
        cache
            .store_account(&account, reading(UsageStatus::Unavailable, 30))
            .unwrap();
        cache
            .store_account(&account, reading(UsageStatus::NeedsLogin, 40))
            .unwrap();

        let cache = Cache::at(root.path());
        cache
            .store_account(&account, reading(UsageStatus::Ok, 50))
            .unwrap();
        cache
            .store_account(&account, reading(UsageStatus::NeedsLogin, 60))
            .unwrap();

        let histories = read(&directory, Some(&account.id())).unwrap();
        assert_eq!(histories[0].account, account.id());
        assert_eq!(
            histories[0]
                .events
                .iter()
                .map(|event| (event.observed_at_ms, event.change))
                .collect::<Vec<_>>(),
            [
                (20, Change::LoginLost),
                (50, Change::LoginRecovered),
                (60, Change::LoginLost)
            ]
        );
        assert!(!account.resolved_home().unwrap().exists());
    }

    #[test]
    fn a_first_signed_out_reading_does_not_claim_a_loss() {
        let root = tempfile::tempdir().unwrap();
        let cache = Cache::at(root.path());
        let account = Account::managed(
            Provider::Codex,
            uuid::Uuid::new_v4(),
            root.path().join("home"),
        );
        cache
            .store_account(&account, reading(UsageStatus::NeedsLogin, 20))
            .unwrap();
        let histories = read(&at(root.path()), None).unwrap();
        assert_eq!(histories.len(), 1);
        assert_eq!(histories[0].events[0].change, Change::SignInRequired);
    }
}
