//! The accounts an installation has added, and which one each provider uses
//! for a new conversation.
//!
//! `accounts.toml` in the instance's configuration directory holds only
//! what the reader chose and what the provider's CLI reported as display
//! metadata: a key per registered account, its provider, the name the reader
//! gave it, the email and organization its CLI named, when it was added, and
//! the default account per provider. It never holds a token, a key or a
//! path for homes cagents created. A linked account records the absolute path
//! the reader explicitly chose; cagents never deletes or signs out that home.
//!
//! Every window of the installation shares the file. A change takes an
//! advisory lock, reads the file afresh, applies itself, and writes the whole
//! file to a temporary sibling that is renamed over the original, so two
//! windows never lose each other's changes and a reader never sees half a
//! file.

pub use super::remote::Restored;

use std::{
    collections::BTreeMap,
    fs,
    io::{self, Read},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{
    Account, AccountHome, AccountId, Identity,
    home::Homes,
    remote::ListHeld,
    routing::{Hold, Reach},
};
use crate::agent::Provider;
use crate::model::ProjectId;

const FILE_NAME: &str = "accounts.toml";
const LOCK_NAME: &str = "accounts.toml.lock";
const VERSION_WITHOUT_SIGN_OUT: u32 = 5;
// Older writers would discard pending and confirmed sign-out records.
const VERSION_WITH_SIGN_OUT: u32 = 6;
// Older writers cannot preserve the separate Antigravity records.
//
// After an update is undone, the version from before it starts no agent if this
// one saved the accounts under a number it doesn't know. So a new number is
// written only once the versions that can be returned to read it, and what is
// added until then goes into a key of its own, which they keep.
const VERSION: u32 = 7;
/// A registry larger than this is not one cagents wrote.
const MAX_BYTES: u64 = 256 * 1024;

#[cfg(all(any(test, feature = "test-support"), feature = "host"))]
thread_local! {
    static FAIL_WRITE: std::cell::RefCell<Option<(PathBuf, usize)>> =
        const { std::cell::RefCell::new(None) };
}

/// How long the daemon keeps asking for a held account-list lock before it
/// refuses with [`ListHeld`]. The locks are held for the moment it takes to
/// write the list or start a process, and the person who asked is waiting
/// for the answer either way.
#[cfg(feature = "host")]
pub const LIST_PATIENCE: std::time::Duration = std::time::Duration::from_secs(2);

/// Makes `attempt` again while it fails with [`ListHeld`], until `patience`
/// has passed. Each attempt must take its locks without waiting and release
/// them all when it fails, so nothing is held between attempts: a request
/// already admitted to the daemon can wait on these locks.
#[cfg(feature = "host")]
pub fn patiently<T>(
    patience: std::time::Duration,
    mut attempt: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    use std::time::{Duration, Instant};
    let deadline = Instant::now() + patience;
    let mut pause = Duration::from_millis(5);
    loop {
        let result = attempt();
        let now = Instant::now();
        match result {
            // The last attempt is made at the deadline itself.
            Err(error) if ListHeld::of(&error).is_some() && now < deadline => {
                std::thread::sleep(pause.min(deadline - now));
                pause = (pause * 2).min(Duration::from_millis(100));
            }
            result => return result,
        }
    }
}

/// One account cagents added, as the registry records it. An account with
/// `linked_home` belongs to another application or the reader, not cagents.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Registered {
    pub key: Uuid,
    #[serde(with = "provider_name")]
    pub provider: Provider,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linked_home: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organization: Option<String>,
    /// Unix milliseconds.
    #[serde(default)]
    pub added_at: u64,
}

impl Registered {
    pub fn identity(&self) -> Identity {
        Identity {
            email: self.email.clone(),
            organization: self.organization.clone(),
            plan: None,
            disputed_by: None,
            sign_in_address: None,
        }
    }

    /// Whether `reported` is a different login from the one this account
    /// was added with. A home cagents keeps for one login that reports
    /// another has had its credentials replaced, which is never a change
    /// to take quietly.
    pub fn conflicts_with(&self, reported: &Identity) -> bool {
        self.email.is_some() && reported.email.is_some() && !self.identity().same_login(reported)
    }

    /// Whether the home reports what this account wasn't added as: another
    /// login or, for Codex, an API key, where each use is billed.
    pub fn replaced_by(&self, reported: &Identity) -> bool {
        self.conflicts_with(reported)
            || self.provider == Provider::Codex && self.email.is_some() && reported.email.is_none()
    }
}

/// How an account's reported login compares with the one it was added with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Observed {
    /// Nothing new to record.
    Unchanged,
    /// Details the registry lacked were recorded.
    Recorded,
    /// The home reports a different login. The recorded one is kept.
    Conflict,
}

/// A home created for a sign-in that has not finished: registered before the
/// provider's login runs in it, so that no window, and no later run, takes it
/// for a directory nothing knows about.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pending {
    pub key: Uuid,
    #[serde(with = "provider_name")]
    pub provider: Provider,
    /// Unix milliseconds.
    #[serde(default)]
    pub started_at: u64,
}

/// The archive state of a registration. A duplicate still admits saved launches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveState {
    /// Includes legacy archive rows that recorded no sign-out state.
    Duplicate,
    SignOutPending,
    SignedOut,
}

/// What of the registry decides which accounts work may go to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choosable {
    /// Each with its login, whose allowance is the one it has.
    accounts: BTreeMap<Uuid, (Identity, Option<ArchiveState>)>,
    defaults: BTreeMap<String, String>,
    project_defaults: BTreeMap<String, BTreeMap<String, String>>,
}

/// The whole registry.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Registry {
    #[serde(default)]
    version: u32,
    /// Monotonic file revision. Async window callbacks may arrive out of
    /// order; an older snapshot must never replace a newer account choice.
    #[serde(default)]
    revision: u64,
    /// When the file this copy was read from or written to was last
    /// written, which no file records of itself.
    #[serde(skip)]
    written: Written,
    /// The account each provider starts new conversations on, by provider
    /// executable name: `"system"` or a registered account's key. A provider
    /// with no entry, or an entry naming an account that is gone, uses its
    /// system account.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    defaults: BTreeMap<String, String>,
    /// A project's explicit provider choice, keyed by the canonical Git
    /// directory's path bytes. ProjectId is local to one window and cannot
    /// name the same project in another window. Version 3 entries used that
    /// local ID and are migrated when the window's project catalog loads.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    project_defaults: BTreeMap<String, BTreeMap<String, String>>,
    /// Names the reader gave the system accounts, by provider executable.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    system_labels: BTreeMap<String, String>,
    #[serde(flatten)]
    records: RegistryRecords,
    /// Hidden homes remain registered and keep their provider files.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    archived: Vec<Uuid>,
    /// Explicit archives awaiting a successful provider logout and confirmation.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    sign_out_pending: Vec<Uuid>,
    /// Explicit archives signed out through the provider CLI. Older duplicate
    /// archives continue to use their original login for saved sessions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    signed_out: Vec<Uuid>,
    /// Managed homes whose sign-in was given up - it duplicated an account
    /// already listed, or was cancelled - and whose files are kept. They are
    /// not accounts, so restoring the rows a lost list no longer names
    /// leaves them alone even when they hold a working login.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    released: Vec<Uuid>,
    /// What a later version saved beside these, kept for when it is back.
    #[serde(flatten)]
    others: ExtraFields,
}

type ExtraFields = BTreeMap<String, serde_json::Value>;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "RegistryRecordsDocument", into = "RegistryRecordsDocument")]
struct RegistryRecords {
    accounts: Vec<Registered>,
    pending: Vec<Pending>,
    /// What a later version saved on each registered account, kept for when it
    /// is back.
    account_others: BTreeMap<Uuid, ExtraFields>,
    /// What a later version saved on each pending sign-in, kept for when it is
    /// back.
    pending_others: BTreeMap<Uuid, ExtraFields>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct RegistryRecordsDocument {
    #[serde(rename = "account", skip_serializing_if = "Vec::is_empty")]
    accounts: Vec<SavedRecord<Registered>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pending: Vec<SavedRecord<Pending>>,
    #[serde(rename = "antigravity_account", skip_serializing_if = "Vec::is_empty")]
    antigravity_accounts: Vec<IndexedRecord<Registered>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    antigravity_pending: Vec<IndexedRecord<Pending>>,
}

/// One record as the file stores it, keeping fields a later version added.
#[derive(Serialize, Deserialize)]
struct SavedRecord<T> {
    #[serde(flatten)]
    record: T,
    #[serde(flatten)]
    others: ExtraFields,
}

/// Keep Antigravity rows out of the tables consumed by older readers, while
/// retaining their original position and any fields a later version added when
/// a current reader joins the tables.
#[derive(Serialize, Deserialize)]
struct IndexedRecord<T> {
    position: usize,
    #[serde(flatten)]
    record: T,
    #[serde(flatten)]
    others: ExtraFields,
}

fn restore_order<T>(
    records: Vec<SavedRecord<T>>,
    separate: Vec<IndexedRecord<T>>,
    key: impl Fn(&T) -> Uuid,
) -> (Vec<T>, BTreeMap<Uuid, ExtraFields>) {
    let mut extra = BTreeMap::new();
    let mut restored: Vec<T> = records
        .into_iter()
        .map(|SavedRecord { record, others }| {
            if !others.is_empty() {
                extra.insert(key(&record), others);
            }
            record
        })
        .collect();
    for IndexedRecord {
        position,
        record,
        others,
    } in separate
    {
        if !others.is_empty() {
            extra.insert(key(&record), others);
        }
        restored.insert(position.min(restored.len()), record);
    }
    (restored, extra)
}

fn separate_antigravity<T>(
    records: Vec<T>,
    mut extra: BTreeMap<Uuid, ExtraFields>,
    key: impl Fn(&T) -> Uuid,
    provider: impl Fn(&T) -> Provider,
) -> (Vec<SavedRecord<T>>, Vec<IndexedRecord<T>>) {
    let mut legacy = Vec::new();
    let mut antigravity = Vec::new();
    for (position, record) in records.into_iter().enumerate() {
        let others = extra.remove(&key(&record)).unwrap_or_default();
        if provider(&record) == Provider::Antigravity {
            antigravity.push(IndexedRecord {
                position,
                record,
                others,
            });
        } else {
            legacy.push(SavedRecord { record, others });
        }
    }
    (legacy, antigravity)
}

impl From<RegistryRecordsDocument> for RegistryRecords {
    fn from(document: RegistryRecordsDocument) -> Self {
        let (accounts, account_others) = restore_order(
            document.accounts,
            document.antigravity_accounts,
            |account| account.key,
        );
        let (pending, pending_others) =
            restore_order(document.pending, document.antigravity_pending, |pending| {
                pending.key
            });
        Self {
            accounts,
            pending,
            account_others,
            pending_others,
        }
    }
}

impl From<RegistryRecords> for RegistryRecordsDocument {
    fn from(records: RegistryRecords) -> Self {
        let (accounts, antigravity_accounts) = separate_antigravity(
            records.accounts,
            records.account_others,
            |account| account.key,
            |account| account.provider,
        );
        let (pending, antigravity_pending) = separate_antigravity(
            records.pending,
            records.pending_others,
            |pending| pending.key,
            |pending| pending.provider,
        );
        Self {
            accounts,
            pending,
            antigravity_accounts,
            antigravity_pending,
        }
    }
}

/// When an accounts file was last written, as its modification time says.
/// Two copies of the registry are the same registry whenever they were read,
/// so it is not compared.
#[derive(Debug, Clone, Copy, Default)]
struct Written(Option<std::time::SystemTime>);

impl PartialEq for Written {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for Written {}

impl Written {
    fn of(file: &std::fs::File) -> Self {
        Self(
            file.metadata()
                .and_then(|metadata| metadata.modified())
                .ok(),
        )
    }
}

/// Whether a window holding `current` takes `incoming`, a copy of the
/// accounts file whose answer may have arrived out of order.
///
/// A copy with a lower revision is older, and never replaces a newer
/// choice - unless the file it was read from was written after the one the
/// window holds. Then the file was replaced: deleted and written from
/// scratch, or restored by hand, at revisions that say nothing about the
/// file before it, and what is on disk now is what every other window and
/// command sees. A clock set back can make a later write look earlier, but
/// not lower its revision, so either one being later is enough.
pub fn supersedes(incoming: &Registry, current: &Registry) -> bool {
    incoming.revision >= current.revision
        || incoming
            .written
            .0
            .zip(current.written.0)
            .is_some_and(|(incoming, current)| incoming > current)
}

const SYSTEM: &str = "system";

fn project_key(repository: &Path) -> String {
    format!(
        "repo:{}",
        crate::digest::sha256_hex(repository.as_os_str().as_bytes())
    )
}

impl Registry {
    pub fn contains_managed_home(&self, homes: &Homes, provider: Provider, key: Uuid) -> bool {
        let path = homes.path(provider, key);
        self.records.accounts.iter().any(|account| {
            account.provider == provider
                && match account.linked_home.as_deref() {
                    Some(linked) => linked == path,
                    None => account.key == key,
                }
        }) || self
            .records
            .pending
            .iter()
            .any(|pending| pending.provider == provider && pending.key == key)
    }
    /// Credential homes affected by an externally proposed preference edit.
    /// Include physical aliases and both ends of changed routing preferences.
    #[cfg(feature = "host")]
    pub fn changed_account_homes(&self, next: &Self, homes: Option<&Homes>) -> Vec<PathBuf> {
        let mut keys = std::collections::BTreeSet::new();
        for account in self.records.accounts.iter().chain(&next.records.accounts) {
            if self.find(account.key) != next.find(account.key)
                || self.archive_state(account.key) != next.archive_state(account.key)
            {
                keys.insert(account.key);
            }
        }
        let mut paths = Vec::new();
        for registry in [self, next] {
            paths.extend(
                registry
                    .all_accounts(homes)
                    .into_iter()
                    .filter(|account| {
                        account
                            .registry_key()
                            .is_some_and(|key| keys.contains(&key))
                    })
                    .filter_map(|account| account.resolved_home()),
            );
        }
        for provider in Account::PROVIDERS {
            let name = provider.executable();
            if self.defaults.get(name) != next.defaults.get(name)
                || self.system_labels.get(name) != next.system_labels.get(name)
            {
                paths.extend(
                    [
                        self.default_account(provider, homes),
                        next.default_account(provider, homes),
                    ]
                    .into_iter()
                    .filter_map(|account| account.resolved_home()),
                );
            }
            for repository in self
                .project_defaults
                .keys()
                .chain(next.project_defaults.keys())
            {
                let old = self
                    .project_defaults
                    .get(repository)
                    .and_then(|choices| choices.get(name));
                let new = next
                    .project_defaults
                    .get(repository)
                    .and_then(|choices| choices.get(name));
                if old != new {
                    for value in [old, new].into_iter().flatten() {
                        paths.extend(
                            self.all_accounts(homes)
                                .into_iter()
                                .chain(next.all_accounts(homes))
                                .filter(|account| {
                                    account.provider == provider
                                        && (account
                                            .registry_key()
                                            .map(|key| key.to_string())
                                            .as_ref()
                                            == Some(value)
                                            || (value == "system" && account.is_system()))
                                })
                                .filter_map(|account| account.resolved_home()),
                        );
                    }
                }
            }
        }
        paths
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn registered(&self) -> &[Registered] {
        &self.records.accounts
    }

    pub fn choosable(&self) -> Choosable {
        let accounts = self.records.accounts.iter();
        Choosable {
            accounts: accounts
                .map(|account| {
                    let state = self.archive_state(account.key);
                    (account.key, (account.identity(), state))
                })
                .collect(),
            defaults: self.defaults.clone(),
            project_defaults: self.project_defaults.clone(),
        }
    }

    pub fn find(&self, key: Uuid) -> Option<&Registered> {
        self.records
            .accounts
            .iter()
            .find(|account| account.key == key)
    }

    /// Whether new work may move to `account` by who its last reading `reported`
    /// as signed in. A registered account needs a report, and one that doesn't
    /// name another login than it was added with.
    pub fn takes_work_as(&self, account: &Account, reported: Option<&Identity>) -> bool {
        account
            .registry_key()
            .and_then(|key| self.find(key))
            .is_none_or(|registered| {
                reported.is_some_and(|identity| !registered.conflicts_with(identity))
            })
    }

    /// Every account, system accounts first and then registered ones in the
    /// order they were added.
    pub fn accounts(&self, homes: Option<&Homes>) -> Vec<Account> {
        self.all_accounts(homes)
            .into_iter()
            .filter(|account| {
                !account
                    .registry_key()
                    .is_some_and(|key| self.is_archived(key))
            })
            .collect()
    }

    pub fn is_archived(&self, key: Uuid) -> bool {
        self.archive_state(key).is_some()
    }

    pub fn is_signed_out(&self, key: Uuid) -> bool {
        self.archive_state(key) == Some(ArchiveState::SignedOut)
    }

    pub fn archive_state(&self, key: Uuid) -> Option<ArchiveState> {
        if self.signed_out.contains(&key) {
            Some(ArchiveState::SignedOut)
        } else if self.sign_out_pending.contains(&key) {
            Some(ArchiveState::SignOutPending)
        } else if self.archived.contains(&key) {
            Some(ArchiveState::Duplicate)
        } else {
            None
        }
    }

    /// Includes preserved homes for resolving existing session recipes.
    pub fn all_accounts(&self, homes: Option<&Homes>) -> Vec<Account> {
        let mut accounts: Vec<Account> = Account::system_accounts().into();
        accounts.extend(self.records.accounts.iter().filter_map(|registered| {
            if let Some(path) = &registered.linked_home {
                Some(Account::linked(
                    registered.provider,
                    registered.key,
                    path.clone(),
                ))
            } else {
                let homes = homes?;
                Some(Account::managed(
                    registered.provider,
                    registered.key,
                    homes.path(registered.provider, registered.key),
                ))
            }
        }));
        accounts
    }

    /// The account `provider` starts new conversations on.
    pub fn default_account(&self, provider: Provider, homes: Option<&Homes>) -> Account {
        self.chosen_account(
            provider,
            self.defaults.get(provider.executable()).map(String::as_str),
            homes,
        )
        .unwrap_or_else(|| Account::system(provider))
    }

    /// The account a new agent of `provider` in `repository` runs on when
    /// nobody names one, if that is settled before it launches: the one the
    /// person chose for the project. The provider's default is only where
    /// new work starts first; it goes to another account once that one can
    /// take no more.
    pub fn fixed_account(
        &self,
        repository: &Path,
        provider: Provider,
        homes: Option<&Homes>,
    ) -> Option<Account> {
        self.project_choice(repository, provider)
            .is_some()
            .then(|| self.project_default_account(repository, provider, homes))
    }

    /// Where a conversation of `provider` in `repository` can go on once its
    /// account is out, given what its launch `recorded`. `account` is the one
    /// it runs on, if that is listed.
    ///
    /// An account chosen for the project is the only one its conversations
    /// can go to: one that started before that choice may still be on
    /// another.
    pub fn reach(
        &self,
        repository: Option<&Path>,
        provider: Provider,
        account: Option<&Account>,
        recorded: Option<Hold>,
        homes: Option<&Homes>,
    ) -> Reach {
        let project = repository.filter(|path| self.project_choice(path, provider).is_some());
        let Some(project) = project else {
            return match self.hold(provider, account, recorded) {
                Hold::Preferred => Reach::Anywhere,
                Hold::Pinned => Reach::Stays,
            };
        };
        if recorded == Some(Hold::Pinned)
            || account.is_some_and(|account| self.is_project_default(project, account))
        {
            return Reach::Stays;
        }
        self.chosen_account(provider, self.project_choice(project, provider), homes)
            .map_or(Reach::Stays, Reach::Only)
    }

    /// How firmly a conversation of `provider` outside a project with an
    /// account of its own holds to the one it runs on, given what its launch
    /// `recorded`. `account` is that account, if it is listed.
    pub fn hold(
        &self,
        provider: Provider,
        account: Option<&Account>,
        recorded: Option<Hold>,
    ) -> Hold {
        recorded.unwrap_or_else(|| {
            // Launched before cagents kept this. Only the reader's default
            // can be told from an account picked for the conversation.
            if !self.automatic(provider) && account.is_some_and(|account| self.is_default(account))
            {
                Hold::Preferred
            } else {
                Hold::Pinned
            }
        })
    }

    /// The account used for new work in `project`, inheriting the global
    /// choice when this project has no usable explicit choice.
    pub fn project_default_account(
        &self,
        repository: &Path,
        provider: Provider,
        homes: Option<&Homes>,
    ) -> Account {
        self.project_choice(repository, provider)
            .and_then(|chosen| self.chosen_account(provider, Some(chosen), homes))
            .unwrap_or_else(|| self.default_account(provider, homes))
    }

    fn chosen_account(
        &self,
        provider: Provider,
        chosen: Option<&str>,
        homes: Option<&Homes>,
    ) -> Option<Account> {
        let chosen = chosen?;
        if chosen == SYSTEM {
            return Some(Account::system(provider));
        }
        let registered = Some(chosen)
            .and_then(|key| Uuid::parse_str(key).ok())
            .and_then(|key| self.find(key))
            .filter(|managed| managed.provider == provider && !self.is_archived(managed.key));
        match registered {
            Some(Registered {
                key,
                linked_home: Some(path),
                ..
            }) => Some(Account::linked(provider, *key, path.clone())),
            Some(registered) => homes.map(|homes| {
                Account::managed(
                    provider,
                    registered.key,
                    homes.path(provider, registered.key),
                )
            }),
            None => None,
        }
    }

    pub fn project_choice(&self, repository: &Path, provider: Provider) -> Option<&str> {
        self.project_defaults
            .get(&project_key(repository))?
            .get(provider.executable())
            .map(String::as_str)
    }

    /// Whether any project chose an account of `provider` for its own work.
    pub fn projects_choose(&self, provider: Provider) -> bool {
        self.project_defaults
            .values()
            .any(|choices| choices.contains_key(provider.executable()))
    }

    pub fn is_project_default(&self, repository: &Path, account: &Account) -> bool {
        let Some(chosen) = self.project_choice(repository, account.provider) else {
            return false;
        };
        match account.registry_key() {
            Some(key) => !self.is_archived(key) && Uuid::parse_str(chosen).ok() == Some(key),
            None => account.is_system() && chosen == SYSTEM,
        }
    }

    /// How many projects have chosen `account` for its provider's new work.
    pub fn project_default_count(&self, account: &Account) -> usize {
        let Some(chosen) = (match account.registry_key() {
            Some(key) if !self.is_archived(key) => Some(key.hyphenated().to_string()),
            None if account.is_system() => Some(SYSTEM.to_owned()),
            _ => None,
        }) else {
            return 0;
        };
        let provider = account.provider.executable();
        self.project_defaults
            .values()
            .filter(|choices| choices.get(provider).is_some_and(|value| *value == chosen))
            .count()
    }

    pub fn set_project_default(&mut self, repository: &Path, account: &Account) {
        if account
            .registry_key()
            .is_some_and(|key| self.is_archived(key))
        {
            return;
        }
        let chosen = match account.registry_key() {
            Some(key) => key.hyphenated().to_string(),
            None if account.is_system() => SYSTEM.to_owned(),
            None => return,
        };
        self.project_defaults
            .entry(project_key(repository))
            .or_default()
            .insert(account.provider.executable().to_owned(), chosen);
    }

    pub fn clear_project_default(&mut self, repository: &Path, provider: Provider) {
        let project = project_key(repository);
        if let Some(choices) = self.project_defaults.get_mut(&project) {
            choices.remove(provider.executable());
            if choices.is_empty() {
                self.project_defaults.remove(&project);
            }
        }
    }

    /// Convert version 3 choices once the window knows the repository behind
    /// each of its old local IDs. A newer path-based choice wins per provider.
    pub fn migrate_project_ids(&mut self, projects: &[(ProjectId, PathBuf)]) -> bool {
        let mut changed = false;
        for (id, repository) in projects {
            let Some(choices) = self.project_defaults.remove(&id.to_string()) else {
                continue;
            };
            let current = self
                .project_defaults
                .entry(project_key(repository))
                .or_default();
            for (provider, chosen) in choices {
                current.entry(provider).or_insert(chosen);
            }
            changed = true;
        }
        changed
    }

    /// Whether new conversations of `account`'s provider start on it. A
    /// brokered account never is: its CLI picks between its accounts itself.
    pub fn is_default(&self, account: &Account) -> bool {
        let chosen = self.defaults.get(account.provider.executable());
        match &account.home {
            AccountHome::System | AccountHome::SystemAt { .. } => chosen.is_none_or(|chosen| {
                chosen == SYSTEM
                    || Uuid::parse_str(chosen)
                        .ok()
                        .and_then(|key| self.find(key))
                        .filter(|account| !self.is_archived(account.key))
                        .is_none()
            }),
            AccountHome::Managed { key, .. } | AccountHome::Linked { key, .. } => {
                !self.is_archived(*key)
                    && chosen.is_some_and(|chosen| Uuid::parse_str(chosen).ok() == Some(*key))
            }
            AccountHome::Brokered { .. } => false,
        }
    }

    pub fn set_default(&mut self, account: &Account) {
        if account
            .registry_key()
            .is_some_and(|key| self.is_archived(key))
        {
            return;
        }
        let value = match &account.home {
            AccountHome::System | AccountHome::SystemAt { .. } => SYSTEM.to_owned(),
            AccountHome::Managed { key, .. } | AccountHome::Linked { key, .. } => {
                key.hyphenated().to_string()
            }
            AccountHome::Brokered { .. } => return,
        };
        self.defaults
            .insert(account.provider.executable().to_owned(), value);
    }

    pub fn automatic(&self, provider: Provider) -> bool {
        !self.defaults.contains_key(provider.executable())
    }

    pub fn set_automatic(&mut self, provider: Provider) {
        self.defaults.remove(provider.executable());
    }

    /// The name the reader gave `account`, if any. A brokered account is
    /// named by its CLI, not here.
    pub fn label(&self, account: &Account) -> Option<&str> {
        match &account.home {
            AccountHome::System | AccountHome::SystemAt { .. } => self
                .system_labels
                .get(account.provider.executable())
                .map(String::as_str),
            AccountHome::Managed { key, .. } | AccountHome::Linked { key, .. } => {
                self.find(*key)?.label.as_deref()
            }
            AccountHome::Brokered { .. } => None,
        }
    }

    /// Names `account`, or clears its name with `None`.
    pub fn set_label(&mut self, account: &Account, label: Option<String>) {
        let label = label.as_deref().and_then(super::clean_label);
        match &account.home {
            AccountHome::Brokered { .. } => {}
            AccountHome::System | AccountHome::SystemAt { .. } => {
                let provider = account.provider.executable().to_owned();
                match label {
                    Some(label) => {
                        self.system_labels.insert(provider, label);
                    }
                    None => {
                        self.system_labels.remove(&provider);
                    }
                }
            }
            AccountHome::Managed { key, .. } | AccountHome::Linked { key, .. } => {
                if let Some(managed) = self
                    .records
                    .accounts
                    .iter_mut()
                    .find(|managed| managed.key == *key)
                {
                    managed.label = label;
                }
            }
        }
    }

    /// Records a managed account that has signed in, unless one already
    /// names the same login; returns the account it duplicates, if any.
    pub fn register(
        &mut self,
        managed: Registered,
        system: &[(Provider, Identity)],
    ) -> Result<(), AccountId> {
        if let Some(retained) = self.duplicated(&managed, system, None) {
            return Err(retained.id());
        }
        self.abandon(managed.key);
        match self
            .records
            .accounts
            .iter_mut()
            .find(|existing| existing.key == managed.key)
        {
            Some(existing) => *existing = managed,
            None => self.records.accounts.push(managed),
        }
        Ok(())
    }

    /// The account already in use for the login `managed` reports: the
    /// system account of its provider, or another active registered one.
    fn duplicated(
        &self,
        managed: &Registered,
        system: &[(Provider, Identity)],
        homes: Option<&Homes>,
    ) -> Option<Account> {
        let identity = managed.identity();
        if system
            .iter()
            .any(|(provider, known)| *provider == managed.provider && known.same_login(&identity))
        {
            return Some(Account::system(managed.provider));
        }
        let existing = self.records.accounts.iter().find(|existing| {
            existing.key != managed.key
                && !self.is_archived(existing.key)
                && existing.provider == managed.provider
                && existing.identity().same_login(&identity)
        })?;
        Some(match &existing.linked_home {
            Some(path) => Account::linked(existing.provider, existing.key, path.clone()),
            None => Account::managed(
                existing.provider,
                existing.key,
                homes
                    .map(|homes| homes.path(existing.provider, existing.key))
                    .unwrap_or_default(),
            ),
        })
    }

    /// Records a managed home that was signed in but lost its registry row -
    /// a reset or deleted configuration directory - under its original key.
    /// A home whose login another active account already uses is recorded
    /// archived instead, so it is not offered twice but its saved
    /// conversations still resume. Returns that retained account, if any.
    ///
    /// Callers verify the login with the provider first; this records only
    /// what it reported, and never replaces or edits an existing row.
    #[cfg(any(feature = "host", test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn restore(
        &mut self,
        managed: Registered,
        system: &[(Provider, Identity)],
        homes: &Homes,
    ) -> Option<Account> {
        if self.find(managed.key).is_some() || managed.linked_home.is_some() {
            return None;
        }
        let retained = self.duplicated(&managed, system, Some(homes));
        let key = managed.key;
        self.abandon(key);
        self.records.accounts.push(managed);
        if let Some(retained) = &retained {
            self.archive_duplicate(key, retained);
        }
        retained
    }

    /// Records an existing provider home without taking ownership of it.
    /// Its canonical path, not its reported email, determines whether it is
    /// already registered: separate homes can hold the same login but have
    /// different histories. Repeating an unambiguous active linked home returns
    /// its original key without changing metadata. Linking an archived home
    /// restores its row unless its sign-out is still pending.
    pub fn link(
        &mut self,
        provider: Provider,
        key: Uuid,
        path: PathBuf,
        system_home: Option<&Path>,
        homes: Option<&Homes>,
        added_at: u64,
    ) -> Result<Uuid, String> {
        if !path.is_absolute() {
            return Err("Choose an absolute account home path".into());
        }
        if system_home
            .and_then(|home| fs::canonicalize(home).ok())
            .is_some_and(|home| home == path)
        {
            return Err("That account home is already listed".into());
        }
        let matching = self
            .all_accounts(homes)
            .into_iter()
            .filter(|account| {
                account.provider == provider
                    && account
                        .resolved_home()
                        .and_then(|home| fs::canonicalize(home).ok())
                        .is_some_and(|home| home == path)
            })
            .collect::<Vec<_>>();
        // An archive retains its registration and conversation identity too.
        // Refuse ambiguous homes before restoring any one archived row.
        if matching.len() > 1 {
            return Err("That account home is already listed".into());
        }
        if matching.iter().any(|account| {
            !account
                .registry_key()
                .is_some_and(|key| self.is_archived(key))
        }) {
            // A reply may have been lost after the registration committed.
            // Recover only one exact linked home, never a System/managed home
            // or an ambiguous active/archived registration sharing its path.
            if let [account] = matching.as_slice()
                && let AccountHome::Linked { key, .. } = &account.home
            {
                return Ok(*key);
            }
            return Err("That account home is already listed".into());
        }
        if let Some(existing) = self.records.accounts.iter().find(|account| {
            account.provider == provider
                && self.is_archived(account.key)
                && account
                    .linked_home
                    .as_ref()
                    .cloned()
                    .or_else(|| homes.map(|homes| homes.path(provider, account.key)))
                    .and_then(|home| fs::canonicalize(home).ok())
                    .as_ref()
                    == Some(&path)
        }) {
            let key = existing.key;
            if !self.unarchive(key) {
                return Err(
                    "This account is still being signed out; finish archiving it first".into(),
                );
            }
            return Ok(key);
        }
        self.records.accounts.push(Registered {
            key,
            provider,
            linked_home: Some(path),
            label: None,
            email: None,
            organization: None,
            added_at,
        });
        Ok(key)
    }

    /// Records a home created for a sign-in that is about to start.
    pub fn begin(&mut self, provider: Provider, key: Uuid, started_at: u64) {
        if self.find(key).is_none()
            && !self
                .records
                .pending
                .iter()
                .any(|pending| pending.key == key)
        {
            self.records.pending.push(Pending {
                key,
                provider,
                started_at,
            });
        }
    }

    /// Sign-ins that have not finished, oldest first.
    pub fn pending(&self) -> &[Pending] {
        &self.records.pending
    }

    /// Forgets a sign-in whose home is gone.
    pub fn abandon(&mut self, key: Uuid) {
        self.records.pending.retain(|pending| pending.key != key);
        self.records.pending_others.remove(&key);
    }

    /// Forgets a sign-in that was given up while its home is kept, and
    /// records that its home is not an account the list lost. Released homes
    /// that have since gone are forgotten too.
    pub fn release(&mut self, key: Uuid, homes: &Homes) {
        self.abandon(key);
        if self.find(key).is_none() && !self.released.contains(&key) {
            self.released.push(key);
        }
        self.released.retain(|released| {
            super::Account::PROVIDERS
                .iter()
                .any(|provider| homes.is_kept(*provider, *released))
        });
    }

    /// Whether this managed home's sign-in was given up rather than lost.
    pub fn is_released(&self, key: Uuid) -> bool {
        self.released.contains(&key)
    }

    /// Records what the provider reported about a managed account that the
    /// registry does not know yet, so the table and the dedupe of the next
    /// sign-in know who it is.
    ///
    /// The login an account was added with is its identity: a home that
    /// later reports a different one is a [`Observed::Conflict`], and the
    /// recorded login is kept for the reader to see. Only an explicit sign-in
    /// to that account changes it (see [`Self::adopt_identity`]).
    pub fn observe_identity(&mut self, key: Uuid, identity: &Identity) -> Observed {
        let Some(managed) = self
            .records
            .accounts
            .iter_mut()
            .find(|managed| managed.key == key)
        else {
            return Observed::Unchanged;
        };
        if managed.conflicts_with(identity) {
            return Observed::Conflict;
        }
        let email = managed.email.clone().or_else(|| identity.email.clone());
        let organization = managed
            .organization
            .clone()
            .or_else(|| identity.organization.clone());
        if managed.email == email && managed.organization == organization {
            return Observed::Unchanged;
        }
        managed.email = email;
        managed.organization = organization;
        Observed::Recorded
    }

    /// Replaces the login recorded for a managed account with the one the
    /// reader just signed it in to.
    pub fn adopt_identity(&mut self, key: Uuid, identity: &Identity) -> bool {
        let Some(managed) = self
            .records
            .accounts
            .iter_mut()
            .find(|managed| managed.key == key)
        else {
            return false;
        };
        if identity.email.is_none() || managed.identity().same_login(identity) {
            return false;
        }
        managed.email = identity.email.clone();
        managed.organization = identity.organization.clone();
        true
    }

    /// Forgets a managed account, and its place as a default.
    pub fn unregister(&mut self, key: Uuid) -> Option<Registered> {
        let index = self
            .records
            .accounts
            .iter()
            .position(|managed| managed.key == key)?;
        let removed = self.records.accounts.remove(index);
        self.records.account_others.remove(&key);
        self.clear_archive(key);
        self.clear_routing_choices(key);
        Some(removed)
    }

    /// Lists an archived account again under its original key, so it keeps
    /// its home and saved conversations. `false`, changing nothing, for one
    /// that isn't archived or is still being signed out.
    pub fn unarchive(&mut self, key: Uuid) -> bool {
        match self.archive_state(key) {
            Some(ArchiveState::Duplicate | ArchiveState::SignedOut) => {
                self.clear_archive(key);
                true
            }
            Some(ArchiveState::SignOutPending) | None => false,
        }
    }

    fn clear_archive(&mut self, key: Uuid) {
        self.archived.retain(|archived| *archived != key);
        self.sign_out_pending.retain(|pending| *pending != key);
        self.signed_out.retain(|signed_out| *signed_out != key);
    }

    fn clear_routing_choices(&mut self, key: Uuid) {
        let key = key.hyphenated().to_string();
        self.defaults.retain(|_, chosen| *chosen != key);
        self.project_defaults.retain(|_, choices| {
            choices.retain(|_, chosen| *chosen != key);
            !choices.is_empty()
        });
    }

    /// Blocks launches before the provider can remove the credentials.
    #[cfg(feature = "host")]
    pub fn record_sign_out_pending(&mut self, key: Uuid) {
        if !self.sign_out_pending.contains(&key) {
            self.sign_out_pending.push(key);
        }
        // Keep the routing flag readable to earlier clients.
        if !self.archived.contains(&key) {
            self.archived.push(key);
        }
        self.clear_routing_choices(key);
    }

    /// Retains the registration after the managed home has been signed out.
    #[cfg(feature = "host")]
    #[doc(hidden)]
    pub fn archive_signed_out(&mut self, key: Uuid) {
        self.sign_out_pending.retain(|pending| *pending != key);
        if !self.is_signed_out(key) {
            self.signed_out.push(key);
        }
    }

    /// Hides a redundant home while preserving its files and saved-session
    /// identity. New work uses the retained account instead.
    pub fn archive_duplicate(&mut self, key: Uuid, retained: &Account) -> bool {
        let Some(duplicate) = self.find(key) else {
            return false;
        };
        if duplicate.provider != retained.provider
            || self.is_archived(key)
            || retained.registry_key() == Some(key)
            || retained.is_brokered()
        {
            return false;
        }
        let replacement = match retained.registry_key() {
            Some(keep)
                if self
                    .find(keep)
                    .is_some_and(|account| account.provider == retained.provider)
                    && !self.is_archived(keep) =>
            {
                keep.hyphenated().to_string()
            }
            None if retained.is_system() => SYSTEM.to_owned(),
            _ => return false,
        };
        let removed = key.hyphenated().to_string();
        for chosen in self.defaults.values_mut().chain(
            self.project_defaults
                .values_mut()
                .flat_map(|choices| choices.values_mut()),
        ) {
            if *chosen == removed {
                *chosen = replacement.clone();
            }
        }
        self.archived.push(key);
        true
    }

    /// Whether a newer cagents wrote this registry, in which case this one
    /// changes nothing it does not understand.
    pub fn is_newer(&self) -> bool {
        self.version > VERSION
    }

    fn version_for_write(&self) -> u32 {
        if self
            .records
            .accounts
            .iter()
            .any(|account| account.provider == Provider::Antigravity)
            || self
                .records
                .pending
                .iter()
                .any(|pending| pending.provider == Provider::Antigravity)
        {
            VERSION
        } else if self.sign_out_pending.is_empty() && self.signed_out.is_empty() {
            VERSION_WITHOUT_SIGN_OUT
        } else {
            VERSION_WITH_SIGN_OUT
        }
    }
}

/// The registry file of one installation.
#[derive(Debug, Clone)]
pub struct Store {
    directory: PathBuf,
}

#[derive(Debug)]
pub enum LaunchAccountError {
    /// The registry does not name the selected managed home. `restorable_home`
    /// says the directory still holds a sign-in that can be checked for
    /// restoration under the same account key.
    Removed {
        provider: Provider,
        key: Uuid,
        restorable_home: bool,
        /// Whether its sign-in was given up, which
        /// [`Homes::sign_in_was_released`] says, rather than its account
        /// removed.
        released: bool,
    },
    Archived {
        provider: Provider,
    },
    /// An existing Antigravity directory outside the managed namespace is
    /// no longer listed. Its conversations can reopen once it is linked.
    UnregisteredAntigravityHome,
    Unreadable(io::Error),
}

impl std::fmt::Display for LaunchAccountError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Removed {
                provider,
                restorable_home: true,
                ..
            } => write!(
                formatter,
                "This {} account isn't in the account list, but its files and history are still on this device. It can be restored while its provider still reports a sign-in to it.",
                provider.label()
            ),
            Self::Removed { provider, released: true, .. } => {
                formatter.write_str(&released_sign_in(*provider))
            }
            Self::Removed { provider: Provider::Antigravity, .. } => formatter.write_str(
                "This Antigravity account was removed. Link its original home again to resume the conversation.",
            ),
            Self::Removed { provider, .. } => write!(
                formatter,
                "This {} account was removed. Choose another account before continuing.",
                provider.label()
            ),
            Self::Archived { provider } => write!(
                formatter,
                "This {} account was archived. Choose another account with this conversation's history.",
                provider.label()
            ),
            Self::UnregisteredAntigravityHome => formatter.write_str(
                "This Antigravity home isn't linked. Link it again to resume the conversation.",
            ),
            Self::Unreadable(error) => {
                write!(formatter, "Cannot verify the selected account: {error}")
            }
        }
    }
}

impl std::error::Error for LaunchAccountError {}

/// Why nothing starts on an account of `provider` whose sign-in was given up
/// while its home was kept.
pub fn released_sign_in(provider: Provider) -> String {
    format!(
        "This sign-in to {} wasn't kept: it wasn't finished, or its account was already in the list. Choose another account before continuing.",
        provider.label()
    )
}

impl LaunchAccountError {
    #[cfg(any(feature = "ui", feature = "host"))]
    pub(super) fn into_io(self) -> io::Error {
        match self {
            Self::Unreadable(error) if error.kind() == io::ErrorKind::WouldBlock => error,
            error => io::Error::other(error),
        }
    }
}

/// Unregistered managed homes this process is asking their provider about
/// before restoring them to the registry. While one is listed, a spawn in
/// that home is authorized as if it were registered, so the provider's own
/// status probe can confirm the login. The daemon holds its account
/// reservation on the home meanwhile, which refuses every other launch there.
static RESTORE_PROBES: std::sync::Mutex<Vec<(Provider, Uuid)>> = std::sync::Mutex::new(Vec::new());

fn restore_probe_active(provider: Provider, key: Uuid) -> bool {
    RESTORE_PROBES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .contains(&(provider, key))
}

/// Authorizes the identity probe of one unregistered home until dropped.
#[cfg(any(feature = "host", test))]
#[doc(hidden)]
pub struct RestoreProbe {
    provider: Provider,
    key: Uuid,
}

#[cfg(any(feature = "host", test))]
impl RestoreProbe {
    /// `None` while another restoration in this process is probing the
    /// same home.
    pub fn begin(provider: Provider, key: Uuid) -> Option<Self> {
        let mut probes = RESTORE_PROBES
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if probes.contains(&(provider, key)) {
            return None;
        }
        probes.push((provider, key));
        Some(Self { provider, key })
    }
}

#[cfg(any(feature = "host", test))]
impl Drop for RestoreProbe {
    fn drop(&mut self) {
        RESTORE_PROBES
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retain(|probe| *probe != (self.provider, self.key));
    }
}

/// Keep this lease only across the child-spawn step, never a provider turn or
/// handshake. Removal uses the same lifecycle lock before forgetting a home.
pub struct LaunchAccountLease {
    _lock: crate::instance::OwnedLock,
}

/// The value of [`super::SELECTION_MARKER`] for a process about to start
/// with the provider homes `home_of` names: each home that belongs to an
/// account this installation manages or links, as `VARIABLE=path` lines.
/// `None` when it runs on no such account - the system account included.
///
/// The registry is read without its lock: it is replaced by rename, and a
/// launch may already hold the account lifecycle lock.
#[cfg(feature = "host")]
pub fn selection_marker(home_of: impl Fn(&str) -> Option<String>) -> Option<String> {
    let linked: Vec<PathBuf> = Store::installation()
        .and_then(|store| read(&store.path()).ok())
        .map(|registry| {
            registry
                .records
                .accounts
                .into_iter()
                .filter_map(|account| account.linked_home)
                .collect()
        })
        .unwrap_or_default();
    let lines: Vec<String> = Account::PROVIDERS
        .into_iter()
        .filter_map(|provider| {
            let variable = super::home_variable(provider)?;
            let value = home_of(variable).filter(|value| !value.is_empty())?;
            let path = Path::new(&value);
            (super::is_account_namespace(provider, path) || linked.iter().any(|home| home == path))
                .then(|| format!("{variable}={value}"))
        })
        .collect();
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// Called immediately around an actual process creation, including probes.
/// Live attachment never needs this lease and remains usable after removal.
pub fn authorize_spawn(
    environment: &std::collections::BTreeMap<String, String>,
    provider: Option<Provider>,
    program: &str,
    arguments: &[String],
) -> Result<Option<LaunchAccountLease>, LaunchAccountError> {
    let agy_home = antigravity_home(
        provider.or_else(|| Provider::from_program(program)),
        arguments,
    )?;
    authorize_installation(
        |name| environment.get(name).map(Path::new),
        provider,
        None,
        agy_home,
        false,
    )
}

fn antigravity_home(
    provider: Option<Provider>,
    arguments: &[String],
) -> Result<Option<&Path>, LaunchAccountError> {
    if provider != Some(Provider::Antigravity) {
        return Ok(None);
    }
    crate::agent::antigravity::selected_home(arguments).map_err(|error| {
        LaunchAccountError::Unreadable(io::Error::new(io::ErrorKind::InvalidInput, error))
    })
}

/// Commands have already selected their explicit provider home. Inspect only
/// those non-secret path overrides; inherited credentials are never collected.
pub fn authorize_command(
    command: &std::process::Command,
) -> Result<Option<LaunchAccountLease>, LaunchAccountError> {
    authorize_command_for(command, None, false)
}

/// An async probe waits for account admission inside its own deadline.
#[cfg(any(feature = "ui", feature = "host"))]
pub(super) fn try_authorize_command(
    command: &std::process::Command,
) -> Result<Option<LaunchAccountLease>, LaunchAccountError> {
    authorize_command_for(command, None, true)
}

#[cfg(feature = "host")]
pub(super) fn authorize_sign_out_command(
    command: &std::process::Command,
    account: (Provider, Uuid),
) -> Result<Option<LaunchAccountLease>, LaunchAccountError> {
    authorize_command_for(command, Some(account), false)
}

fn authorize_command_for(
    command: &std::process::Command,
    signing_out: Option<(Provider, Uuid)>,
    nonblocking: bool,
) -> Result<Option<LaunchAccountLease>, LaunchAccountError> {
    let mut arguments = Vec::new();
    let provider = command
        .get_program()
        .to_str()
        .and_then(Provider::from_program);
    if provider == Some(Provider::Antigravity) {
        arguments.extend(
            command
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned()),
        );
    }
    let agy_home = antigravity_home(provider, &arguments)?;
    authorize_installation(
        |name| {
            command
                .get_envs()
                .find(|(key, _)| *key == name)
                .and_then(|(_, value)| value)
                .map(Path::new)
        },
        None,
        signing_out,
        agy_home,
        nonblocking,
    )
}

fn authorize_installation<'a>(
    home_of: impl Fn(&str) -> Option<&'a Path>,
    provider: Option<Provider>,
    signing_out: Option<(Provider, Uuid)>,
    agy_home: Option<&Path>,
    nonblocking: bool,
) -> Result<Option<LaunchAccountLease>, LaunchAccountError> {
    match (Store::installation(), Homes::installation()) {
        (Some(store), Some(homes)) => store.authorize_homes(
            &homes,
            home_of,
            provider,
            signing_out,
            agy_home,
            nonblocking,
        ),
        _ if signing_out.is_some() => Err(sign_out_not_pending()),
        _ if agy_home.is_some() => Err(unavailable_antigravity_home()),
        _ => Ok(None),
    }
}

/// The probe needs this short lease before it creates its scratch data.
#[cfg(any(feature = "ui", feature = "host"))]
pub(super) fn authorize_antigravity_probe(
    home: &Path,
) -> Result<Option<LaunchAccountLease>, LaunchAccountError> {
    authorize_installation(
        |_| None,
        Some(Provider::Antigravity),
        None,
        Some(home),
        false,
    )
}

#[cfg(any(feature = "ui", feature = "host"))]
pub(super) fn try_authorize_antigravity_probe(
    home: &Path,
) -> Result<Option<LaunchAccountLease>, LaunchAccountError> {
    authorize_installation(
        |_| None,
        Some(Provider::Antigravity),
        None,
        Some(home),
        true,
    )
}

fn sign_out_not_pending() -> LaunchAccountError {
    LaunchAccountError::Unreadable(io::Error::new(
        io::ErrorKind::PermissionDenied,
        "The selected managed account has no pending sign-out",
    ))
}

fn unavailable_antigravity_home() -> LaunchAccountError {
    LaunchAccountError::Unreadable(io::Error::new(
        io::ErrorKind::NotFound,
        "The selected Antigravity home is unavailable. Restore the account or link the home on this device.",
    ))
}

impl Store {
    pub fn authorize_launch(
        &self,
        homes: &Homes,
        recipe: &crate::model::LaunchRecipe,
        provider: Option<Provider>,
    ) -> Result<Option<LaunchAccountLease>, LaunchAccountError> {
        let agy_home = antigravity_home(
            provider.or_else(|| Provider::from_program(&recipe.program)),
            &recipe.arguments,
        )?;
        self.authorize_homes(
            homes,
            |name| recipe.environment.get(name).map(Path::new),
            provider,
            None,
            agy_home,
            false,
        )
    }

    fn authorize_homes<'a>(
        &self,
        homes: &Homes,
        home_of: impl Fn(&str) -> Option<&'a Path>,
        provider: Option<Provider>,
        signing_out: Option<(Provider, Uuid)>,
        agy_home: Option<&Path>,
        nonblocking: bool,
    ) -> Result<Option<LaunchAccountLease>, LaunchAccountError> {
        let mut selected: Vec<_> = Account::PROVIDERS
            .into_iter()
            .filter(|candidate| provider.is_none_or(|provider| provider == *candidate))
            .filter_map(|provider| {
                homes.managed_identity(home_of(super::home_variable(provider)?)?)
            })
            .collect();
        if let Some((provider, key)) = signing_out
            && super::home_variable(provider)
                .and_then(&home_of)
                .and_then(|path| homes.managed_identity(path))
                != Some((provider, key))
        {
            return Err(sign_out_not_pending());
        }
        if selected.is_empty() && agy_home.is_none() {
            return Ok(None);
        }
        let lock = if nonblocking {
            homes.try_lifecycle_lock()
        } else {
            homes.lifecycle_lock()
        }
        .map_err(LaunchAccountError::Unreadable)?;
        let registry = if nonblocking {
            self.try_load()
        } else {
            self.load()
        }
        .map_err(LaunchAccountError::Unreadable)?;
        if registry.is_newer() {
            return Err(LaunchAccountError::Unreadable(io::Error::new(
                io::ErrorKind::Unsupported,
                "the accounts were saved by a newer cagents",
            )));
        }
        if let Some(path) = agy_home {
            crate::secure_file::reject_symlink_components(&crate::agent::antigravity::oauth_token(
                path,
            ))
            .and_then(|()| crate::secure_file::validate_owned_directory(path))
            .map_err(LaunchAccountError::Unreadable)?;
            if let Some(identity @ (Provider::Antigravity, _)) = homes.managed_identity(path) {
                selected.push(identity);
            } else if !registry.registered().iter().any(|entry| {
                entry.provider == Provider::Antigravity
                    && entry.linked_home.as_deref() == Some(path)
                    && !registry.is_archived(entry.key)
            }) {
                return Err(LaunchAccountError::UnregisteredAntigravityHome);
            }
        }
        for (provider, key) in selected {
            let archive = registry.archive_state(key);
            if signing_out == Some((provider, key)) {
                if archive != Some(ArchiveState::SignOutPending)
                    || !registry.find(key).is_some_and(|account| {
                        account.provider == provider && account.linked_home.is_none()
                    })
                {
                    return Err(sign_out_not_pending());
                }
            } else if matches!(
                archive,
                Some(ArchiveState::SignOutPending | ArchiveState::SignedOut)
            ) {
                return Err(LaunchAccountError::Archived { provider });
            } else if !registry.contains_managed_home(homes, provider, key)
                && !restore_probe_active(provider, key)
            {
                return Err(LaunchAccountError::Removed {
                    provider,
                    key,
                    restorable_home: homes.is_restorable(&registry, provider, key),
                    released: homes.sign_in_was_released(&registry, provider, key),
                });
            }
        }
        Ok(Some(LaunchAccountLease { _lock: lock }))
    }
    pub fn installation() -> Option<Self> {
        crate::instance::project_dirs().map(|dirs| Self::at(dirs.config_dir()))
    }

    pub fn at(directory: impl Into<PathBuf>) -> Self {
        Self {
            directory: directory.into(),
        }
    }

    /// Creates and records a pending sign-in as one lifecycle transaction.
    /// The closure may seed bounded local configuration, never launch a CLI.
    pub fn create_pending(
        &self,
        homes: &Homes,
        provider: Provider,
        started_at: u64,
        create: impl FnOnce() -> io::Result<(Uuid, PathBuf)>,
    ) -> io::Result<(Uuid, PathBuf)> {
        self.create_pending_with_mode(homes, provider, started_at, create, false, |_| Ok(()))
    }

    #[cfg(feature = "host")]
    pub fn try_create_pending_reserved(
        &self,
        reservation: &impl super::remote::Reservation,
        homes: &Homes,
        provider: Provider,
        started_at: u64,
        create: impl FnOnce() -> io::Result<(Uuid, PathBuf)>,
    ) -> io::Result<(Uuid, PathBuf)> {
        self.create_pending_with_mode(homes, provider, started_at, create, true, |registry| {
            reservation
                .verify_registry(registry)
                .map_err(io::Error::other)
        })
    }

    fn create_pending_with_mode(
        &self,
        homes: &Homes,
        provider: Provider,
        started_at: u64,
        create: impl FnOnce() -> io::Result<(Uuid, PathBuf)>,
        nonblocking: bool,
        validate: impl FnOnce(&Registry) -> io::Result<()>,
    ) -> io::Result<(Uuid, PathBuf)> {
        let _lifecycle = if nonblocking {
            homes.try_lifecycle_lock()?
        } else {
            homes.lifecycle_lock()?
        };
        let _lock = if nonblocking {
            self.try_lock()?
        } else {
            self.lock()?
        };
        let mut registry = read(&self.path())?;
        if registry.is_newer() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "the accounts were saved by a newer cagents",
            ));
        }
        validate(&registry)?;
        let (key, home) = create()?;
        registry.begin(provider, key, started_at);
        registry.version = registry.version_for_write();
        let result = registry
            .revision
            .checked_add(1)
            .ok_or_else(|| io::Error::other("accounts revision exhausted"))
            .and_then(|revision| {
                registry.revision = revision;
                write(&self.path(), &registry)
            });
        if let Err(error) = result {
            return Err(io::Error::other(format!(
                "{error}; the new account home was retained at {} for recovery",
                home.display()
            )));
        }
        Ok((key, home))
    }

    // Legacy destructive fixture support only. Product lifecycle operations
    // require daemon admission and preserve managed/abandoned home files.
    // Registry absence or an old parked name grants no deletion authority.
    #[cfg(any(test, feature = "test-support"))]
    pub fn remove_home(
        &self,
        homes: &Homes,
        provider: Provider,
        key: Uuid,
        registered: bool,
    ) -> io::Result<(Registry, Option<String>)> {
        let (registry, error) = {
            let _lifecycle = homes.lifecycle_lock()?;
            let (registry, ()) = self.update(|registry| {
                if registered {
                    registry.unregister(key);
                } else {
                    registry.abandon(key);
                }
            })?;
            let error = if registry.contains_managed_home(homes, provider, key) {
                None
            } else {
                homes
                    .park(provider, key)
                    .err()
                    .map(|error| error.to_string())
            };
            (registry, error)
        };
        homes.finish_removals();
        Ok((registry, error))
    }

    pub fn register_pending(
        &self,
        homes: &Homes,
        account: Registered,
        system: &[(Provider, Identity)],
    ) -> io::Result<(Registry, Result<(), AccountId>)> {
        self.register_pending_with_mode(homes, account, system, false, |_| Ok(()))
    }

    #[cfg(feature = "host")]
    #[doc(hidden)]
    pub fn try_register_pending_reserved(
        &self,
        reservation: &impl super::remote::Reservation,
        homes: &Homes,
        account: Registered,
        system: &[(Provider, Identity)],
    ) -> io::Result<(Registry, Result<(), AccountId>)> {
        self.register_pending_with_mode(homes, account, system, true, |registry| {
            reservation
                .verify_registry(registry)
                .map_err(io::Error::other)
        })
    }

    fn register_pending_with_mode(
        &self,
        homes: &Homes,
        account: Registered,
        system: &[(Provider, Identity)],
        nonblocking: bool,
        validate: impl FnOnce(&Registry) -> io::Result<()>,
    ) -> io::Result<(Registry, Result<(), AccountId>)> {
        let _lifecycle = if nonblocking {
            homes.try_lifecycle_lock()?
        } else {
            homes.lifecycle_lock()?
        };
        self.update_checked_with_mode(
            |registry| {
                validate(registry)?;
                if registry.find(account.key).is_some_and(|existing| {
                    existing.provider == account.provider && existing.linked_home.is_none()
                }) {
                    return Ok(Ok(()));
                }
                if !registry.records.pending.iter().any(|pending| {
                    pending.key == account.key && pending.provider == account.provider
                }) {
                    return Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        "The pending sign-in was removed before it completed",
                    ));
                }
                Ok(registry.register(account, system))
            },
            nonblocking,
        )
    }

    /// Records an unregistered managed home whose login the provider has
    /// just confirmed, under the lifecycle and registry locks: nothing the
    /// probe could not see - a removal, a sign-in, a newer cagents writing
    /// the registry - can have changed in between unnoticed.
    #[cfg(feature = "host")]
    pub fn try_restore_reserved(
        &self,
        reservation: &impl super::remote::Reservation,
        homes: &Homes,
        account: Registered,
        system: &[(Provider, Identity)],
    ) -> io::Result<(Registry, Restored)> {
        self.restore_with_mode(homes, account, system, true, |registry| {
            reservation
                .verify_registry(registry)
                .map_err(io::Error::other)
        })
    }

    #[cfg(test)]
    fn restore_home(
        &self,
        homes: &Homes,
        account: Registered,
        system: &[(Provider, Identity)],
    ) -> io::Result<(Registry, Restored)> {
        self.restore_with_mode(homes, account, system, false, |_| Ok(()))
    }

    #[cfg(any(feature = "host", test))]
    fn restore_with_mode(
        &self,
        homes: &Homes,
        account: Registered,
        system: &[(Provider, Identity)],
        nonblocking: bool,
        validate: impl FnOnce(&Registry) -> io::Result<()>,
    ) -> io::Result<(Registry, Restored)> {
        let _lifecycle = if nonblocking {
            homes.try_lifecycle_lock()?
        } else {
            homes.lifecycle_lock()?
        };
        self.update_checked_with_mode(
            |registry| {
                validate(registry)?;
                let (provider, key) = (account.provider, account.key);
                if registry.contains_managed_home(homes, provider, key) {
                    return Ok(Restored::AlreadyRegistered);
                }
                if registry.find(key).is_some() {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        "Another account in the list already uses this account's key",
                    ));
                }
                if homes.sign_in_was_released(registry, provider, key) {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "This home is from a sign-in that was not kept, so it is not restored",
                    ));
                }
                if account.linked_home.is_some() || !homes.is_unregistered(registry, provider, key)
                {
                    return Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        "This account's files are no longer on this device",
                    ));
                }
                Ok(match registry.restore(account, system, homes) {
                    None => Restored::Listed,
                    Some(retained) => Restored::Archived {
                        duplicate_of: retained.id(),
                    },
                })
            },
            nonblocking,
        )
    }

    /// Path of the account registry file.
    pub fn path(&self) -> PathBuf {
        self.directory.join(FILE_NAME)
    }

    #[cfg(all(any(test, feature = "test-support"), feature = "host"))]
    pub fn fail_next_write_for_test(&self) {
        self.fail_write_after_for_test(0);
    }

    #[cfg(all(any(test, feature = "test-support"), feature = "host"))]
    pub fn fail_write_after_for_test(&self, writes: usize) {
        FAIL_WRITE.with(|failure| *failure.borrow_mut() = Some((self.path(), writes)));
    }

    pub fn lock(&self) -> io::Result<crate::instance::OwnedLock> {
        crate::secure_file::prepare_private_directory(&self.directory)?;
        crate::instance::owned_lock(&self.directory.join(LOCK_NAME), libc::LOCK_EX)
    }

    /// Refuses with [`ListHeld::Registry`] rather than wait for another
    /// process.
    fn try_lock(&self) -> io::Result<crate::instance::OwnedLock> {
        crate::secure_file::prepare_private_directory(&self.directory)?;
        crate::instance::owned_lock(
            &self.directory.join(LOCK_NAME),
            libc::LOCK_EX | libc::LOCK_NB,
        )
        .map_err(|error| ListHeld::Registry.flock_error(error))
    }

    pub fn try_load(&self) -> io::Result<Registry> {
        let _lock = self.try_lock()?;
        read(&self.path())
    }

    #[cfg(feature = "host")]
    pub(crate) fn try_update<T>(
        &self,
        change: impl FnOnce(&mut Registry) -> T,
    ) -> io::Result<(Registry, T)> {
        self.update_checked_with_mode(|registry| Ok(change(registry)), true)
    }

    #[cfg(feature = "host")]
    pub fn try_update_reserved<T>(
        &self,
        reservation: &impl super::remote::Reservation,
        change: impl FnOnce(&mut Registry) -> T,
    ) -> io::Result<(Registry, T)> {
        self.try_update_reserved_then(reservation, change, |_| {})
    }

    /// Runs `after_write` with the saved registry while its lock is still
    /// held, after a successful write or when `change` left it unchanged.
    #[cfg(feature = "host")]
    #[doc(hidden)]
    pub fn try_update_reserved_then<T>(
        &self,
        reservation: &impl super::remote::Reservation,
        change: impl FnOnce(&mut Registry) -> T,
        after_write: impl FnOnce(&Registry),
    ) -> io::Result<(Registry, T)> {
        self.update_checked_with_mode_then(
            |registry| {
                reservation
                    .verify_registry(registry)
                    .map_err(io::Error::other)?;
                Ok(change(registry))
            },
            true,
            after_write,
        )
    }

    /// The registry as it stands. A missing file is an empty registry; a
    /// damaged one is an error, so a change never replaces what it could not
    /// read.
    pub fn load(&self) -> io::Result<Registry> {
        let _lock = self.lock()?;
        read(&self.path())
    }

    /// Repairs missing markers for releases saved by earlier versions or
    /// interrupted before marking. Keep the lock through marking so a current
    /// registration takes precedence over an old release record. The next
    /// maintenance pass can retry failed writes.
    #[cfg(feature = "host")]
    pub fn load_for_restore(&self, homes: &Homes) -> io::Result<Registry> {
        let _lock = self.lock()?;
        let registry = read(&self.path())?;
        if registry.is_newer() {
            return Ok(registry);
        }
        for &key in &registry.released {
            if registry.find(key).is_some() {
                continue;
            }
            for provider in Account::PROVIDERS {
                if !homes.is_released(provider, key)
                    && homes.is_unregistered(&registry, provider, key)
                    && let Err(error) = homes.mark_released(provider, key)
                {
                    tracing::debug!(
                        provider = provider.executable(),
                        %key,
                        %error,
                        "could not mark a released sign-in's home"
                    );
                }
            }
        }
        Ok(registry)
    }

    /// Applies `change` to the registry as it stands on disk and writes the
    /// result, all under the lock; returns the registry written and what
    /// `change` returned.
    pub fn update<T>(&self, change: impl FnOnce(&mut Registry) -> T) -> io::Result<(Registry, T)> {
        self.update_checked(|registry| Ok(change(registry)))
    }

    fn update_checked<T>(
        &self,
        change: impl FnOnce(&mut Registry) -> io::Result<T>,
    ) -> io::Result<(Registry, T)> {
        self.update_checked_with_mode(change, false)
    }

    fn update_checked_with_mode<T>(
        &self,
        change: impl FnOnce(&mut Registry) -> io::Result<T>,
        nonblocking: bool,
    ) -> io::Result<(Registry, T)> {
        self.update_checked_with_mode_then(change, nonblocking, |_| {})
    }

    fn update_checked_with_mode_then<T>(
        &self,
        change: impl FnOnce(&mut Registry) -> io::Result<T>,
        nonblocking: bool,
        after_write: impl FnOnce(&Registry),
    ) -> io::Result<(Registry, T)> {
        let _lock = if nonblocking {
            self.try_lock()?
        } else {
            self.lock()?
        };
        let path = self.path();
        let mut registry = read(&path)?;
        if registry.version > VERSION {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "the accounts were saved by a newer cagents",
            ));
        }
        let before = registry.clone();
        let result = change(&mut registry)?;
        if registry != before {
            registry.version = registry.version_for_write();
            registry.revision = before
                .revision
                .checked_add(1)
                .ok_or_else(|| io::Error::other("accounts revision exhausted"))?;
            registry.written = write(&path, &registry)?;
        }
        after_write(&registry);
        Ok((registry, result))
    }

    /// Whether this version can use the accounts saved here, which is a copy
    /// of the original. It leaves them as its next change to them would, also
    /// where there were none.
    #[cfg(feature = "host")]
    pub fn try_out(&self) -> io::Result<()> {
        let _lock = self.lock()?;
        let path = self.path();
        let mut registry = read(&path)?;
        if registry.is_newer() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "the accounts were saved by a newer cagents",
            ));
        }
        registry.version = registry.version_for_write();
        write(&path, &registry).map(drop)
    }

    /// Discovery grants no authority to rename or delete orphan/parked homes.
    /// Explicit cleanup requires the separate complete deletion permit cut.
    pub fn load_and_sweep(&self, _homes: &Homes) -> io::Result<Registry> {
        self.load()
    }
}

fn read(path: &Path) -> io::Result<Registry> {
    let mut file = match crate::secure_file::open_existing_private_file(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Registry::default()),
        Err(error) => return Err(error),
    };
    if file.metadata()?.len() > MAX_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the accounts file is too large",
        ));
    }
    let mut text = String::new();
    Read::by_ref(&mut file)
        .take(MAX_BYTES)
        .read_to_string(&mut text)?;
    let mut registry: Registry =
        toml::from_str(&text).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    registry.written = Written::of(&file);
    Ok(registry)
}

/// Replaces the file at `path` with `registry`, and says when it was written.
/// The caller holds the registry's lock.
fn write(path: &Path, registry: &Registry) -> io::Result<Written> {
    #[cfg(all(any(test, feature = "test-support"), feature = "host"))]
    if FAIL_WRITE.with(|failure| {
        let mut failure = failure.borrow_mut();
        match failure.as_mut() {
            Some((saved_path, writes)) if saved_path == path => {
                if *writes == 0 {
                    failure.take();
                    true
                } else {
                    *writes -= 1;
                    false
                }
            }
            _ => false,
        }
    }) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "test account registry write failure",
        ));
    }
    let mut document = toml::to_string_pretty(registry).map_err(io::Error::other)?;
    if !document.ends_with('\n') {
        document.push('\n');
    }
    if document.len() as u64 > MAX_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the accounts update is too large; the existing registry was preserved",
        ));
    }
    let file = crate::secure_file::replace_private_file(path, document.as_bytes())?;
    Ok(Written::of(&file))
}

/// A provider written as its executable name, which is what a reader
/// looking at the file would call it.
mod provider_name {
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    use crate::agent::Provider;

    pub fn serialize<S: Serializer>(provider: &Provider, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(provider.executable())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Provider, D::Error> {
        let name = String::deserialize(deserializer)?;
        super::super::Account::PROVIDERS
            .into_iter()
            .find(|provider| provider.executable() == name)
            .ok_or_else(|| D::Error::custom(format!("unknown account provider {name:?}")))
    }
}

#[cfg(test)]
mod tests;
