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
    io::{self, Read, Write},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{Account, AccountHome, AccountId, Identity, home::Homes, remote::ListHeld};
use crate::agent::Provider;
use crate::model::ProjectId;

const FILE_NAME: &str = "accounts.toml";
const LOCK_NAME: &str = "accounts.toml.lock";
const VERSION_WITHOUT_SIGN_OUT: u32 = 5;
// Older writers would discard pending and confirmed sign-out records.
const VERSION_WITH_SIGN_OUT: u32 = 6;
// Older writers cannot preserve the separate Antigravity records.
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
        }
    }

    /// Whether `reported` is a different login from the one this account
    /// was added with. A home cagents keeps for one login that reports
    /// another has had its credentials replaced, which is never a change
    /// to take quietly.
    pub fn conflicts_with(&self, reported: &Identity) -> bool {
        self.email.is_some() && reported.email.is_some() && !self.identity().same_login(reported)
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
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "RegistryRecordsDocument", into = "RegistryRecordsDocument")]
struct RegistryRecords {
    accounts: Vec<Registered>,
    pending: Vec<Pending>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct RegistryRecordsDocument {
    #[serde(rename = "account", skip_serializing_if = "Vec::is_empty")]
    accounts: Vec<Registered>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pending: Vec<Pending>,
    #[serde(rename = "antigravity_account", skip_serializing_if = "Vec::is_empty")]
    antigravity_accounts: Vec<IndexedRecord<Registered>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    antigravity_pending: Vec<IndexedRecord<Pending>>,
}

/// Keep Antigravity rows out of the tables consumed by older readers, while
/// retaining their original position when a current reader joins the tables.
#[derive(Serialize, Deserialize)]
struct IndexedRecord<T> {
    position: usize,
    #[serde(flatten)]
    record: T,
}

fn restore_order<T>(mut records: Vec<T>, separate: Vec<IndexedRecord<T>>) -> Vec<T> {
    for IndexedRecord { position, record } in separate {
        records.insert(position.min(records.len()), record);
    }
    records
}

fn separate_antigravity<T>(
    records: Vec<T>,
    provider: impl Fn(&T) -> Provider,
) -> (Vec<T>, Vec<IndexedRecord<T>>) {
    let mut legacy = Vec::new();
    let mut antigravity = Vec::new();
    for (position, record) in records.into_iter().enumerate() {
        if provider(&record) == Provider::Antigravity {
            antigravity.push(IndexedRecord { position, record });
        } else {
            legacy.push(record);
        }
    }
    (legacy, antigravity)
}

impl From<RegistryRecordsDocument> for RegistryRecords {
    fn from(document: RegistryRecordsDocument) -> Self {
        Self {
            accounts: restore_order(document.accounts, document.antigravity_accounts),
            pending: restore_order(document.pending, document.antigravity_pending),
        }
    }
}

impl From<RegistryRecords> for RegistryRecordsDocument {
    fn from(records: RegistryRecords) -> Self {
        let (accounts, antigravity_accounts) =
            separate_antigravity(records.accounts, |account| account.provider);
        let (pending, antigravity_pending) =
            separate_antigravity(records.pending, |pending| pending.provider);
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
    let digest = Sha256::digest(repository.as_os_str().as_bytes());
    let mut key = String::with_capacity(5 + digest.len() * 2);
    key.push_str("repo:");
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut key, "{byte:02x}");
    }
    key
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

    pub fn find(&self, key: Uuid) -> Option<&Registered> {
        self.records
            .accounts
            .iter()
            .find(|account| account.key == key)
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
        self.chosen_account(provider, self.defaults.get(provider.executable()), homes)
            .unwrap_or_else(|| Account::system(provider))
    }

    /// The account a new agent of `provider` in `repository` runs on when
    /// nobody names one, if that is settled before it launches: the
    /// project's default, unless automatic switching may move it to another
    /// account at launch, as it does when the person chose no account for
    /// the project and left switching on.
    pub fn fixed_account(
        &self,
        repository: &Path,
        provider: Provider,
        homes: Option<&Homes>,
    ) -> Option<Account> {
        (!self.automatic(provider) || self.project_choice(repository, provider).is_some())
            .then(|| self.project_default_account(repository, provider, homes))
    }

    /// The account used for new work in `project`, inheriting the global
    /// choice when this project has no usable explicit choice.
    pub fn project_default_account(
        &self,
        repository: &Path,
        provider: Provider,
        homes: Option<&Homes>,
    ) -> Account {
        self.project_defaults
            .get(&project_key(repository))
            .and_then(|choices| choices.get(provider.executable()))
            .and_then(|chosen| self.chosen_account(provider, Some(chosen), homes))
            .unwrap_or_else(|| self.default_account(provider, homes))
    }

    fn chosen_account(
        &self,
        provider: Provider,
        chosen: Option<&String>,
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

    pub fn is_project_default(&self, repository: &Path, account: &Account) -> bool {
        let Some(chosen) = self.project_choice(repository, account.provider) else {
            return false;
        };
        match account.registry_key() {
            Some(key) => !self.is_archived(key) && Uuid::parse_str(chosen).ok() == Some(key),
            None => account.is_system() && chosen == SYSTEM,
        }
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
    /// restores its row.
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
            self.clear_archive(key);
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
        self.clear_archive(key);
        self.clear_routing_choices(key);
        Some(removed)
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
    pub(crate) fn archive_signed_out(&mut self, key: Uuid) {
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
pub(crate) struct RestoreProbe {
    provider: Provider,
    key: Uuid,
}

#[cfg(any(feature = "host", test))]
impl RestoreProbe {
    /// `None` while another restoration in this process is probing the
    /// same home.
    pub(crate) fn begin(provider: Provider, key: Uuid) -> Option<Self> {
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
                write(&self.directory, &self.path(), &registry)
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
    pub(crate) fn try_register_pending_reserved(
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
    pub(crate) fn try_update_reserved_then<T>(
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
            registry.written = write(&self.directory, &path, &registry)?;
        }
        after_write(&registry);
        Ok((registry, result))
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
fn write(directory: &Path, path: &Path, registry: &Registry) -> io::Result<Written> {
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
    let mut temporary = tempfile::Builder::new()
        .prefix(".accounts.toml.")
        .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600))
        .tempfile_in(directory)?;
    temporary.write_all(document.as_bytes())?;
    temporary.as_file().sync_all()?;
    // The rename replaces whatever is at `path` - a link included - rather
    // than writing through it.
    let file = temporary.persist(path).map_err(|error| error.error)?;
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
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn antigravity_records_round_trip_without_entering_older_provider_tables() {
        #[derive(Deserialize)]
        struct OlderDocument {
            version: u32,
            account: Vec<OlderAccount>,
        }

        #[derive(Deserialize)]
        struct OlderAccount {
            provider: OlderProvider,
        }

        #[derive(Debug, PartialEq, Deserialize)]
        #[serde(rename_all = "lowercase")]
        enum OlderProvider {
            Claude,
            Codex,
        }

        let root = tempfile::tempdir().unwrap();
        let store = Store::at(root.path().join("registry"));
        let (registry, ()) = store
            .update(|registry| {
                registry
                    .register(managed(Provider::Antigravity, "agy@fixture.invalid"), &[])
                    .unwrap();
                registry
                    .register(managed(Provider::Codex, "codex@fixture.invalid"), &[])
                    .unwrap();
                registry.begin(Provider::Antigravity, Uuid::new_v4(), 1);
                registry.begin(Provider::Codex, Uuid::new_v4(), 2);
            })
            .unwrap();
        let document = fs::read_to_string(store.path()).unwrap();
        let older: OlderDocument = toml::from_str(&document).unwrap();
        assert!(older.version > VERSION_WITH_SIGN_OUT);
        assert_eq!(older.account.len(), 1);
        assert_eq!(older.account[0].provider, OlderProvider::Codex);
        assert_eq!(store.load().unwrap(), registry);

        let wire = serde_json::to_string(&registry).unwrap();
        let older: OlderDocument = serde_json::from_str(&wire).unwrap();
        assert_eq!(older.account.len(), 1);
        assert_eq!(serde_json::from_str::<Registry>(&wire).unwrap(), registry);
    }

    #[test]
    fn antigravity_launch_admission_tracks_the_selected_home() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let store = Store::at(root.join("registry"));
        let homes = Homes::at(root.join("accounts"));
        let provider = Provider::Antigravity;
        let (key, managed) = homes.create(provider, None).unwrap();
        let system = root.join(".gemini");
        let linked = root.join("linked");
        fs::create_dir(&system).unwrap();
        fs::create_dir(&linked).unwrap();
        let authorize = |path: Option<&Path>| {
            let mut recipe = crate::model::LaunchRecipe {
                program: "agy".into(),
                arguments: vec![],
                working_directory: root.clone(),
                environment: Default::default(),
                unset_environment: Default::default(),
            };
            crate::agent::antigravity::bind_home(&mut recipe.arguments, path).unwrap();
            store.authorize_launch(&homes, &recipe, Some(provider))
        };
        assert!(authorize(None).unwrap().is_none());
        assert!(authorize(Some(&managed)).is_err());
        let linked_key = Uuid::new_v4();
        store
            .update(|registry| {
                registry.begin(provider, key, 1);
                assert!(
                    registry
                        .link(
                            provider,
                            Uuid::new_v4(),
                            system.clone(),
                            Some(&system),
                            None,
                            2
                        )
                        .is_err()
                );
                registry
                    .link(provider, linked_key, linked.clone(), Some(&system), None, 2)
                    .unwrap();
            })
            .unwrap();
        assert_eq!(store.load().unwrap().pending()[0].provider, provider);
        assert!(authorize(Some(&managed)).unwrap().is_some());
        assert!(authorize(Some(&linked)).unwrap().is_some());
        assert!(authorize(Some(&system)).is_err());
        store
            .update(|registry| {
                registry.unregister(linked_key);
                registry.release(key, &homes);
            })
            .unwrap();
        store
            .update(|registry| {
                registry
                    .link(
                        Provider::Claude,
                        Uuid::new_v4(),
                        managed.clone(),
                        None,
                        Some(&homes),
                        3,
                    )
                    .unwrap();
            })
            .unwrap();
        assert!(authorize(Some(&managed)).is_err());
        assert!(matches!(
            authorize(Some(&linked)),
            Err(LaunchAccountError::UnregisteredAntigravityHome)
        ));
        assert!(managed.is_dir() && linked.is_dir());
        // Relinking is admission to the exact original history, even after
        // giving the linked row a different key or releasing the managed one.
        store
            .update(|registry| {
                for home in [&managed, &linked] {
                    registry
                        .link(
                            provider,
                            Uuid::new_v4(),
                            home.clone(),
                            Some(&system),
                            Some(&homes),
                            4,
                        )
                        .unwrap();
                }
            })
            .unwrap();
        assert!(authorize(Some(&managed)).unwrap().is_some());
        assert!(authorize(Some(&linked)).unwrap().is_some());
    }

    #[test]
    fn ordinary_account_writes_remain_readable_by_v024() {
        // The tagged reader checks this version before authorizing a managed
        // launch. These are its persisted fields, with the tagged defaults.
        #[derive(Debug, Default, Deserialize, PartialEq, Eq)]
        #[serde(default)]
        struct ReleasedRegistry {
            version: u32,
            revision: u64,
            defaults: BTreeMap<String, String>,
            project_defaults: BTreeMap<String, BTreeMap<String, String>>,
            system_labels: BTreeMap<String, String>,
            #[serde(rename = "account")]
            accounts: Vec<Registered>,
            archived: Vec<Uuid>,
            pending: Vec<Pending>,
            released: Vec<Uuid>,
        }

        let root = tempfile::tempdir().unwrap();
        let store = Store::at(root.path().join("registry"));
        let homes = Homes::at(root.path().join("homes"));
        let managed = managed(Provider::Codex, "managed@example.com");
        let read_released = || {
            let text = fs::read_to_string(store.path()).unwrap();
            let registry: ReleasedRegistry = toml::from_str(&text).unwrap();
            assert!(registry.version <= 5, "v0.2.4 refuses newer registries");
            registry
        };

        store
            .update(|registry| {
                registry.register(managed.clone(), &[]).unwrap();
                registry.set_default(&Account::system(Provider::Claude));
            })
            .unwrap();
        let released = read_released();
        assert_eq!(released.accounts.as_slice(), std::slice::from_ref(&managed));
        assert_eq!(released.defaults.get("claude").unwrap(), "system");

        let (key, _) = store
            .create_pending(&homes, Provider::Claude, 1, || {
                homes.create(Provider::Claude, None)
            })
            .unwrap();
        let released = read_released();
        assert_eq!(
            released.pending,
            [Pending {
                key,
                provider: Provider::Claude,
                started_at: 1,
            }]
        );
        let mut saved = store.load().unwrap();
        assert_eq!(saved.version, 5);

        // Some versions before the release stamped every registry edit as v6.
        saved.version = 6;
        write(&store.directory, &store.path(), &saved).unwrap();
        store.update(|_| ()).unwrap();
        assert_eq!(store.load().unwrap(), saved);

        let codex = Account::system(Provider::Codex);
        store
            .update(|registry| registry.set_default(&codex))
            .unwrap();
        saved.set_default(&codex);
        saved.version = 5;
        saved.revision += 1;
        assert_eq!(store.load().unwrap(), saved);
    }

    #[cfg(feature = "host")]
    #[test]
    fn only_logout_can_spawn_in_its_exact_pending_managed_home() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::at(root.path().join("registry"));
        let homes = Homes::at(root.path().join(std::ffi::OsStr::from_bytes(b"homes-\xff")));
        let provider = Provider::Codex;
        let key = Uuid::new_v4();
        let home = homes.path(provider, key);
        let authorize = |signing_out| {
            store.authorize_homes(
                &homes,
                |name| (name == "CODEX_HOME").then_some(home.as_path()),
                None,
                signing_out,
                None,
                false,
            )
        };
        let identity = Some((provider, key));

        store
            .update(|registry| {
                let mut account = managed(provider, "source@example.com");
                account.key = key;
                registry.register(account, &[]).unwrap();
            })
            .unwrap();
        assert!(authorize(None).unwrap().is_some());
        assert!(authorize(identity).is_err());

        store
            .update(|registry| registry.record_sign_out_pending(key))
            .unwrap();
        assert_eq!(store.load().unwrap().version, 6);
        assert!(matches!(
            authorize(None),
            Err(LaunchAccountError::Archived { .. })
        ));
        assert!(authorize(Some((provider, Uuid::new_v4()))).is_err());
        assert!(
            store
                .authorize_homes(
                    &homes,
                    |name| (name == "CLAUDE_CONFIG_DIR").then_some(home.as_path()),
                    None,
                    identity,
                    None,
                    false,
                )
                .is_err()
        );
        assert!(authorize(identity).unwrap().is_some());

        store
            .update(|registry| registry.archive_signed_out(key))
            .unwrap();
        assert_eq!(store.load().unwrap().version, 6);
        assert!(matches!(
            authorize(None),
            Err(LaunchAccountError::Archived { .. })
        ));
        assert!(authorize(identity).is_err());

        store.update(|registry| registry.unregister(key)).unwrap();
        assert_eq!(store.load().unwrap().version, 5);
    }

    #[cfg(feature = "host")]
    #[test]
    fn a_held_lock_refuses_in_its_own_words_and_only_it_is_asked_for_again() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::at(root.path().join("registry"));
        let homes = Homes::at(root.path().join("homes"));
        let held = store.lock().unwrap();
        let error = store.try_load().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        assert_eq!(ListHeld::of(&error), Some(ListHeld::Registry));
        assert_eq!(error.to_string(), ListHeld::Registry.to_string());
        drop(held);
        let held = homes.lifecycle_lock().unwrap();
        let error = homes.try_lifecycle_lock().unwrap_err();
        assert_eq!(ListHeld::of(&error), Some(ListHeld::Lifecycle));
        drop(held);
        assert!(store.try_load().is_ok() && homes.try_lifecycle_lock().is_ok());
    }

    #[cfg(feature = "host")]
    #[test]
    fn antigravity_probe_admission_yields_while_either_account_lock_is_held() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let store = Store::at(root.join("registry"));
        let homes = Homes::at(root.join("homes"));
        let home = root.join("linked-antigravity");
        fs::create_dir(&home).unwrap();
        let key = Uuid::new_v4();
        store
            .update(|registry| {
                registry
                    .link(
                        Provider::Antigravity,
                        key,
                        home.clone(),
                        None,
                        Some(&homes),
                        0,
                    )
                    .unwrap();
            })
            .unwrap();

        let authorize = || {
            store
                .authorize_homes(
                    &homes,
                    |_| None,
                    Some(Provider::Antigravity),
                    None,
                    Some(&home),
                    true,
                )
                .map_err(LaunchAccountError::into_io)
        };
        let while_held = |held| {
            std::thread::scope(|scope| {
                let (send, receive) = std::sync::mpsc::sync_channel(1);
                scope.spawn(move || {
                    let _ = send.send(authorize().map(|lease| lease.is_some()));
                });
                let result = receive.recv_timeout(std::time::Duration::from_secs(2));
                drop(held);
                result.expect("probe admission waited for a held account lock")
            })
        };
        let lifecycle = while_held(homes.lifecycle_lock().unwrap()).unwrap_err();
        assert_eq!(ListHeld::of(&lifecycle), Some(ListHeld::Lifecycle));
        let registry = while_held(store.lock().unwrap()).unwrap_err();
        assert_eq!(ListHeld::of(&registry), Some(ListHeld::Registry));
        assert!(authorize().unwrap().is_some());
        store.update(|registry| registry.unregister(key)).unwrap();
        let unlinked = authorize()
            .err()
            .expect("the original home is no longer linked");
        assert!(matches!(
            unlinked
                .get_ref()
                .and_then(|error| error.downcast_ref::<LaunchAccountError>()),
            Some(LaunchAccountError::UnregisteredAntigravityHome)
        ));
    }

    #[cfg(feature = "host")]
    #[test]
    fn patience_asks_again_only_for_a_held_lock_and_until_its_deadline() {
        use std::time::{Duration, Instant};
        let patience = Duration::from_millis(40);
        let mut attempts = 0;
        let started = Instant::now();
        let error = patiently(patience, || -> io::Result<()> {
            attempts += 1;
            Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                ListHeld::Lifecycle,
            ))
        })
        .unwrap_err();
        assert_eq!(ListHeld::of(&error), Some(ListHeld::Lifecycle));
        assert!(started.elapsed() >= patience);
        assert!(attempts > 1);
        // A failure that is not a held lock is answered at once, even one
        // that would block for another reason.
        for other in [
            io::Error::other("damaged"),
            io::Error::from(io::ErrorKind::WouldBlock),
        ] {
            let mut other = Some(other);
            let mut attempts = 0;
            patiently(Duration::from_secs(30), || -> io::Result<()> {
                attempts += 1;
                Err(other.take().unwrap())
            })
            .unwrap_err();
            assert_eq!(attempts, 1);
        }
        // A lock released meanwhile is taken.
        let mut refusals = 3;
        patiently(Duration::from_secs(30), || {
            if refusals == 0 {
                return Ok(());
            }
            refusals -= 1;
            Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                ListHeld::Registry,
            ))
        })
        .unwrap();
    }

    #[test]
    fn a_copy_supersedes_by_revision_or_by_a_later_file() {
        let copy = |revision: u64, written: Option<u64>| {
            let mut registry: Registry = toml::from_str(&format!("revision = {revision}")).unwrap();
            registry.written =
                Written(written.map(|seconds| {
                    std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds)
                }));
            registry
        };
        // One file's copies are ordered by its revisions.
        assert!(supersedes(&copy(5, Some(20)), &copy(4, Some(10))));
        assert!(supersedes(&copy(5, Some(10)), &copy(5, Some(10))));
        assert!(!supersedes(&copy(4, Some(10)), &copy(5, Some(20))));
        // A file written from scratch after the one held replaces it.
        assert!(supersedes(&copy(1, Some(30)), &copy(5, Some(20))));
        // A clock set back cannot hold back a later revision.
        assert!(supersedes(&copy(6, Some(5)), &copy(5, Some(20))));
        // Without both write times, only revisions can say.
        assert!(!supersedes(&copy(1, None), &copy(5, Some(20))));
        assert!(!supersedes(&copy(1, Some(30)), &copy(5, None)));
        // The write time is no part of what the registry holds.
        assert_eq!(copy(5, Some(10)), copy(5, None));
    }

    #[test]
    fn a_read_or_written_registry_knows_when_its_file_was_written() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::at(directory.path());
        assert_eq!(store.load().unwrap().written.0, None);
        let (written, ()) = store
            .update(|registry| {
                registry.set_label(&Account::system(Provider::Codex), Some("A".into()))
            })
            .unwrap();
        let modified = fs::metadata(store.path()).unwrap().modified().unwrap();
        assert_eq!(written.written.0, Some(modified));
        assert_eq!(store.load().unwrap().written.0, Some(modified));
    }

    fn account_recipe(home: &Path) -> crate::model::LaunchRecipe {
        let mut recipe = crate::model::LaunchRecipe::shell("/".into()).unwrap();
        recipe
            .environment
            .insert("CLAUDE_CONFIG_DIR".into(), home.to_str().unwrap().into());
        recipe
    }

    #[test]
    fn oversized_update_preserves_the_readable_registry() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::at(directory.path());
        let (before, ()) = store
            .update(|registry| {
                registry.set_default(&Account::system(Provider::Claude));
            })
            .unwrap();
        let bytes = fs::read(store.path()).unwrap();
        let result = store.update(|registry| {
            for index in 0..5000 {
                registry.set_project_default(
                    &PathBuf::from(format!("/projects/repository-{index}/.git")),
                    &Account::system(Provider::Codex),
                );
            }
        });
        assert!(
            result.is_err(),
            "an update cannot write a registry this build rejects"
        );
        assert_eq!(fs::read(store.path()).unwrap(), bytes);
        assert_eq!(store.load().unwrap(), before);
        store
            .update(|registry| registry.set_automatic(Provider::Claude))
            .unwrap();
        assert!(store.load().unwrap().automatic(Provider::Claude));
    }

    #[test]
    fn removal_waits_for_spawn_lease_and_prevents_later_launch_or_registration() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::at(directory.path().join("config"));
        let homes = Homes::at(directory.path().join("accounts"));
        let (key, home) = store
            .create_pending(&homes, Provider::Claude, 1, || {
                homes.create(Provider::Claude, None)
            })
            .unwrap();
        let recipe = account_recipe(&home);
        let lease = store
            .authorize_launch(&homes, &recipe, None)
            .unwrap()
            .unwrap();
        let (started, starts) = std::sync::mpsc::channel();
        let (done, result) = std::sync::mpsc::channel();
        let removal_store = store.clone();
        let removal_homes = homes.clone();
        let removal = std::thread::spawn(move || {
            started.send(()).unwrap();
            done.send(removal_store.remove_home(&removal_homes, Provider::Claude, key, false))
                .unwrap();
        });
        starts.recv().unwrap();
        assert!(
            result
                .recv_timeout(std::time::Duration::from_millis(100))
                .is_err()
        );
        assert!(home.is_dir());
        drop(lease);
        result
            .recv_timeout(std::time::Duration::from_secs(3))
            .unwrap()
            .unwrap();
        removal.join().unwrap();
        assert!(!home.exists());
        assert!(
            matches!(store.authorize_launch(&homes, &recipe, None), Err(LaunchAccountError::Removed { key: removed, .. }) if removed == key)
        );
        let mut account = managed(Provider::Claude, "fixture@example.com");
        account.key = key;
        assert!(store.register_pending(&homes, account, &[]).is_err());
        assert!(store.load().unwrap().find(key).is_none());
        assert!(!home.exists());
    }

    #[test]
    fn discovery_preserves_pending_registered_linked_recent_and_unproved_orphan_homes() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::at(directory.path().join("config"));
        let homes = Homes::at(directory.path().join("accounts"));
        let mut homes_created = Vec::new();
        for _ in 0..5 {
            homes_created.push(homes.create(Provider::Claude, None).unwrap());
        }
        for (_, path) in &homes_created[..4] {
            fs::File::open(path)
                .unwrap()
                .set_times(fs::FileTimes::new().set_modified(std::time::SystemTime::UNIX_EPOCH))
                .unwrap();
        }
        store
            .update(|registry| {
                registry.begin(Provider::Claude, homes_created[0].0, 1);
                let mut account = managed(Provider::Claude, "registered@example.com");
                account.key = homes_created[1].0;
                registry.records.accounts.push(account);
                let mut linked = managed(Provider::Claude, "linked@example.com");
                linked.linked_home = Some(homes_created[2].1.clone());
                registry.records.accounts.push(linked);
            })
            .unwrap();
        store.load_and_sweep(&homes).unwrap();
        for index in [0, 1, 2, 3, 4] {
            assert!(homes_created[index].1.is_dir());
        }
        assert!(
            homes_created[3].1.is_dir(),
            "orphan status grants no deletion proof"
        );
        let recipe = account_recipe(&directory.path().join("unmanaged"));
        assert!(
            store
                .authorize_launch(&homes, &recipe, None)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn discovery_retains_interrupted_removal_and_recreated_home_without_permit() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::at(directory.path().join("config"));
        let homes = Homes::at(directory.path().join("accounts"));
        let (key, home) = homes.create(Provider::Codex, None).unwrap();
        fs::write(home.join("old-history"), "fixture").unwrap();
        let parked = home.parent().unwrap().join(format!(".removing-{key}"));
        fs::rename(&home, &parked).unwrap();
        fs::create_dir(&home).unwrap();
        fs::write(home.join("recreated"), "fixture").unwrap();
        fs::File::open(&home)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(std::time::SystemTime::UNIX_EPOCH))
            .unwrap();
        // A supported registry still provides no actor/reader retirement proof.
        store.load().unwrap();
        write(&store.directory, &store.path(), &Registry::default()).unwrap();
        store.load_and_sweep(&homes).unwrap();
        assert_eq!(fs::read(home.join("recreated")).unwrap(), b"fixture");
        assert_eq!(fs::read(parked.join("old-history")).unwrap(), b"fixture");
    }

    #[test]
    fn unreadable_newer_or_missing_registry_never_sweeps_unknown_homes() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::at(directory.path().join("config"));
        let homes = Homes::at(directory.path().join("accounts"));
        let (_, home) = homes.create(Provider::Claude, None).unwrap();
        fs::File::open(&home)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(std::time::SystemTime::UNIX_EPOCH))
            .unwrap();
        store.load_and_sweep(&homes).unwrap();
        assert!(home.is_dir());
        let newer = Registry {
            version: VERSION + 1,
            ..Registry::default()
        };
        write(&store.directory, &store.path(), &newer).unwrap();
        store.load_and_sweep(&homes).unwrap();
        assert!(home.is_dir());
        fs::write(store.path(), "invalid = [").unwrap();
        assert!(store.load_and_sweep(&homes).is_err());
        assert!(home.is_dir());
    }

    fn managed(provider: Provider, email: &str) -> Registered {
        Registered {
            key: Uuid::new_v4(),
            provider,
            linked_home: None,
            label: None,
            email: Some(email.into()),
            organization: None,
            added_at: 1,
        }
    }

    #[test]
    fn a_registry_round_trips_through_a_private_file() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::at(directory.path().join("config"));
        assert_eq!(store.load().unwrap(), Registry::default());
        let work = managed(Provider::Claude, "work@example.com");
        let key = work.key;
        let (registry, registered) = store
            .update(|registry| {
                let registered = registry.register(work.clone(), &[]);
                let account = Account::managed(Provider::Claude, key, PathBuf::new());
                registry.set_default(&account);
                registry.set_label(&account, Some("  Work ".into()));
                registered
            })
            .unwrap();
        assert_eq!(registered, Ok(()));
        let path = directory.path().join("config").join(FILE_NAME);
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let reloaded = store.load().unwrap();
        assert_eq!(reloaded, registry);
        let homes = Homes::at("/data/accounts");
        let default = reloaded.default_account(Provider::Claude, Some(&homes));
        assert_eq!(default.registry_key(), Some(key));
        assert_eq!(
            default.resolved_home(),
            Some(homes.path(Provider::Claude, key))
        );
        assert_eq!(reloaded.label(&default), Some("Work"));
        assert!(reloaded.is_default(&default));
        assert!(!reloaded.is_default(&Account::system(Provider::Claude)));
        assert!(reloaded.is_default(&Account::system(Provider::Codex)));
        // The system accounts and the one registered here.
        assert_eq!(
            reloaded.accounts(Some(&homes)).len(),
            Account::system_accounts().len() + 1
        );
    }

    #[test]
    fn linked_home_is_selected_by_path_and_unlinking_keeps_its_files() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().join("existing-codex");
        fs::create_dir(&home).unwrap();
        // The interactive linker supplies the checked, canonical home.
        let home = home.canonicalize().unwrap();
        let history = home.join("session_index.jsonl");
        fs::write(&history, "saved session").unwrap();
        let store = Store::at(directory.path().join("config"));
        let homes = Homes::at(directory.path().join("managed"));
        let key = Uuid::new_v4();
        store
            .update(|registry| {
                registry
                    .link(Provider::Codex, key, home.clone(), None, Some(&homes), 1)
                    .unwrap();
                // A second home with the same login identity may have a
                // different history; only the path is unique.
                registry
                    .register(managed(Provider::Codex, "same@example.com"), &[])
                    .unwrap();
                registry.set_default(&Account::linked(Provider::Codex, key, home.clone()));
            })
            .unwrap();
        let mut registry = store.load().unwrap();
        let default = registry.default_account(Provider::Codex, Some(&homes));
        assert_eq!(default.resolved_home(), Some(home.clone()));
        assert!(default.is_linked());
        assert_eq!(
            registry.link(
                Provider::Codex,
                Uuid::new_v4(),
                home.clone(),
                None,
                Some(&homes),
                2
            ),
            Ok(key)
        );
        registry.unregister(key).unwrap();
        assert!(history.is_file());
    }

    #[test]
    fn repeating_a_link_recovers_its_key_without_rewriting_registry_metadata() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().join("selected");
        let other = directory.path().join("other");
        fs::create_dir(&home).unwrap();
        fs::create_dir(&other).unwrap();
        let home = fs::canonicalize(home).unwrap();
        let other = fs::canonicalize(other).unwrap();
        let store = Store::at(directory.path().join("config"));
        let homes = Homes::at(directory.path().join("managed"));
        let key = Uuid::new_v4();
        let account = Account::linked(Provider::Codex, key, home.clone());
        let (before, ()) = store
            .update(|registry| {
                assert_eq!(
                    registry.link(Provider::Codex, key, home.clone(), None, Some(&homes), 7),
                    Ok(key)
                );
                registry.set_label(&account, Some("Selected home".into()));
                registry.observe_identity(
                    key,
                    &Identity {
                        email: Some("selected@example.test".into()),
                        organization: Some("Fixture organization".into()),
                        plan: None,
                        disputed_by: None,
                    },
                );
                registry.set_default(&account);
                registry.set_project_default(directory.path(), &account);
                registry.begin(Provider::Claude, Uuid::new_v4(), 8);
            })
            .unwrap();
        let bytes = fs::read(store.path()).unwrap();
        // The first response was lost: repeat explicitly with a fresh request
        // key, as the real Link callers do. No transport/provider is exercised.
        let requested = Uuid::new_v4();
        let (after, result) = store
            .update(|registry| {
                registry.link(
                    Provider::Codex,
                    requested,
                    home.clone(),
                    None,
                    Some(&homes),
                    99,
                )
            })
            .unwrap();
        assert_eq!(result, Ok(key));
        assert_eq!(after, before);
        assert_eq!(fs::read(store.path()).unwrap(), bytes);
        assert_eq!(after.revision(), before.revision());
        assert_eq!(after.registered().len(), 1);
        assert!(after.find(requested).is_none());
        assert_eq!(after.find(key).unwrap().added_at, 7);
        assert_eq!(after.label(&account), Some("Selected home"));
        assert_eq!(
            after.default_account(Provider::Codex, Some(&homes)),
            account
        );
        assert_eq!(
            after.project_default_account(directory.path(), Provider::Codex, Some(&homes)),
            account
        );

        // Identity alone cannot merge a different home. It remains a separate
        // registration with the independently requested key.
        let other_key = Uuid::new_v4();
        let (after, result) = store
            .update(|registry| {
                let result = registry.link(
                    Provider::Codex,
                    other_key,
                    other.clone(),
                    None,
                    Some(&homes),
                    100,
                );
                registry.observe_identity(other_key, &before.find(key).unwrap().identity());
                result
            })
            .unwrap();
        assert_eq!(result, Ok(other_key));
        assert_eq!(after.registered().len(), 2);
        assert_eq!(after.find(key), before.find(key));
        assert_eq!(
            after.default_account(Provider::Codex, Some(&homes)),
            account
        );
    }

    #[test]
    fn link_recovery_refuses_conflicting_home_kinds_and_ambiguous_registrations() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().join("selected");
        fs::create_dir(&home).unwrap();
        let home = fs::canonicalize(home).unwrap();
        let key = Uuid::new_v4();
        let mut registry = Registry::default();
        registry
            .link(Provider::Codex, key, home.clone(), None, None, 1)
            .unwrap();
        let original = registry.clone();
        let listed: Result<Uuid, String> = Err("That account home is already listed".into());
        assert_eq!(
            registry.link(
                Provider::Codex,
                Uuid::new_v4(),
                home.clone(),
                Some(&home),
                None,
                2
            ),
            listed
        );
        assert_eq!(
            registry, original,
            "System conflict wins over linked recovery"
        );

        // A stored linked path can alias a managed home. Retain the managed
        // registration's existing refusal even when the linked row is first.
        let homes = Homes::at(directory.path().join("managed"));
        let managed_key = Uuid::new_v4();
        let managed_home = homes.path(Provider::Codex, managed_key);
        fs::create_dir_all(&managed_home).unwrap();
        registry.records.accounts[0].linked_home = Some(managed_home.clone());
        let selected = managed_home.canonicalize().unwrap();
        registry.records.accounts.push(Registered {
            key: managed_key,
            provider: Provider::Codex,
            linked_home: None,
            label: None,
            email: None,
            organization: None,
            added_at: 2,
        });
        let before = registry.clone();
        assert_eq!(
            registry.link(
                Provider::Codex,
                Uuid::new_v4(),
                selected,
                None,
                Some(&homes),
                3
            ),
            listed
        );
        assert_eq!(registry, before);

        // Multiple linked registrations must not choose the first row as the
        // recovered identity, even when both registrations are archived.
        for (first_archived, duplicate_archived) in
            [(false, false), (false, true), (true, false), (true, true)]
        {
            registry = original.clone();
            let duplicate_key = Uuid::new_v4();
            let mut duplicate = registry.records.accounts[0].clone();
            duplicate.key = duplicate_key;
            registry.records.accounts.push(duplicate);
            if first_archived {
                registry.archived.push(key);
            }
            if duplicate_archived {
                registry.archived.push(duplicate_key);
            }
            let before = registry.clone();
            assert_eq!(
                registry.link(Provider::Codex, Uuid::new_v4(), home.clone(), None, None, 4),
                listed
            );
            assert_eq!(registry, before);
        }

        registry = original.clone();
        registry.archived.push(key);
        let before = registry.clone();
        assert_eq!(
            registry.link(Provider::Codex, Uuid::new_v4(), home.clone(), None, None, 5),
            Ok(key)
        );
        let mut restored = before;
        restored.archived.clear();
        assert_eq!(
            registry, restored,
            "archive restoration keeps all row metadata"
        );
        let other_provider_key = Uuid::new_v4();
        assert_eq!(
            registry.link(Provider::Claude, other_provider_key, home, None, None, 6),
            Ok(other_provider_key),
            "path uniqueness remains scoped to the chosen provider"
        );
    }

    #[test]
    fn a_new_managed_login_cannot_duplicate_a_linked_identity() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().join("existing");
        fs::create_dir(&home).unwrap();
        let mut registry = Registry::default();
        let linked = Uuid::new_v4();
        registry
            .link(Provider::Codex, linked, home.clone(), None, None, 1)
            .unwrap();
        registry.observe_identity(
            linked,
            &Identity {
                email: Some("same@example.com".into()),
                ..Identity::default()
            },
        );
        assert_eq!(
            registry.register(managed(Provider::Codex, "same@example.com"), &[]),
            Err(Account::linked(Provider::Codex, linked, home).id())
        );
        assert_eq!(registry.registered().len(), 1);
    }

    #[test]
    fn archiving_preserves_home_launches_and_defaults_and_can_be_restored() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::at(directory.path().join("config"));
        let homes = Homes::at(directory.path().join("accounts"));
        let (key, home) = homes.create(Provider::Claude, None).unwrap();
        let selected = home.canonicalize().unwrap();
        let history = home.join("history.jsonl");
        fs::write(&history, "saved conversation").unwrap();
        fs::File::open(&home)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(std::time::SystemTime::UNIX_EPOCH))
            .unwrap();
        let duplicate = Account::managed(Provider::Claude, key, home.clone());
        let retained = Account::system(Provider::Claude);
        let repository = directory.path().join("project");
        store
            .update(|registry| {
                let mut registered = managed(Provider::Claude, "same@example.com");
                registered.key = key;
                registry.register(registered, &[]).unwrap();
                registry.set_default(&duplicate);
                registry.set_project_default(&repository, &duplicate);
                assert!(registry.archive_duplicate(key, &retained));
            })
            .unwrap();
        let mut registry = store.load_and_sweep(&homes).unwrap();
        assert_eq!(registry.archive_state(key), Some(ArchiveState::Duplicate));
        assert!(registry.find(key).is_some());
        assert!(registry.contains_managed_home(&homes, Provider::Claude, key));
        assert!(!registry.accounts(Some(&homes)).contains(&duplicate));
        assert!(registry.all_accounts(Some(&homes)).contains(&duplicate));
        assert_eq!(
            registry.default_account(Provider::Claude, Some(&homes)),
            retained
        );
        assert_eq!(
            registry.project_default_account(&repository, Provider::Claude, Some(&homes)),
            retained
        );
        registry.set_default(&duplicate);
        registry.set_project_default(&repository, &duplicate);
        assert!(registry.is_default(&retained));
        assert_eq!(fs::read_to_string(&history).unwrap(), "saved conversation");
        assert!(
            store
                .authorize_homes(
                    &homes,
                    |name| (name == "CLAUDE_CONFIG_DIR").then_some(home.as_path()),
                    Some(Provider::Claude),
                    None,
                    None,
                    false,
                )
                .unwrap()
                .is_some()
        );
        assert_eq!(
            registry.link(
                Provider::Claude,
                Uuid::new_v4(),
                selected.clone(),
                Some(&home),
                Some(&homes),
                2
            ),
            Err("That account home is already listed".into())
        );
        assert!(registry.is_archived(key));
        assert_eq!(
            registry.link(
                Provider::Claude,
                Uuid::new_v4(),
                selected,
                None,
                Some(&homes),
                2
            ),
            Ok(key)
        );
        assert!(!registry.is_archived(key));
        assert!(registry.accounts(Some(&homes)).contains(&duplicate));
        assert_eq!(registry.registered().len(), 1);
    }

    #[test]
    fn archiving_requires_a_distinct_active_account_of_the_same_provider() {
        let mut registry = Registry::default();
        let registered = managed(Provider::Claude, "me@example.com");
        let key = registered.key;
        registry.register(registered, &[]).unwrap();
        assert!(!registry.archive_duplicate(key, &Account::system(Provider::Codex)));
        assert!(!registry.archive_duplicate(
            key,
            &Account::managed(Provider::Claude, key, PathBuf::new())
        ));
        assert!(!registry.archive_duplicate(
            key,
            &Account::managed(Provider::Claude, Uuid::new_v4(), PathBuf::new())
        ));
        assert!(registry.archive_duplicate(key, &Account::system(Provider::Claude)));
        assert!(!registry.archive_duplicate(key, &Account::system(Provider::Claude)));
    }

    #[test]
    fn a_home_reporting_another_login_keeps_the_login_it_was_added_with() {
        let reported = |email: &str, organization: Option<&str>| Identity {
            email: Some(email.into()),
            organization: organization.map(str::to_owned),
            plan: None,
            disputed_by: None,
        };
        let mut registry = Registry::default();
        let added = managed(Provider::Claude, "work@example.com");
        let key = added.key;
        registry.register(added, &[]).unwrap();

        // What the registry lacked is learned; the same login is no change.
        assert_eq!(
            registry.observe_identity(key, &reported("work@example.com", Some("Acme"))),
            Observed::Recorded
        );
        assert_eq!(
            registry.observe_identity(key, &reported(" WORK@example.com", None)),
            Observed::Unchanged
        );
        // Another login - or the same address in another organization - is
        // a home whose credentials were replaced, never a quiet rename.
        for other in [
            reported("personal@example.com", Some("Acme")),
            reported("work@example.com", Some("Personal")),
        ] {
            assert!(registry.find(key).unwrap().conflicts_with(&other));
            assert_eq!(registry.observe_identity(key, &other), Observed::Conflict);
            assert_eq!(
                registry.find(key).unwrap().identity(),
                reported("work@example.com", Some("Acme"))
            );
        }
        // A home that names nobody says nothing about who it is.
        assert!(
            !registry
                .find(key)
                .unwrap()
                .conflicts_with(&Identity::default())
        );

        // Signing that account in again is the reader's choice of login.
        assert!(registry.adopt_identity(key, &reported("personal@example.com", None)));
        assert_eq!(
            registry.find(key).unwrap().identity(),
            reported("personal@example.com", None)
        );
        assert!(!registry.adopt_identity(key, &reported("personal@example.com", None)));
        assert!(!registry.adopt_identity(key, &Identity::default()));
    }

    #[test]
    fn antigravity_project_choices_override_the_system_default() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let store = Store::at(root.join("registry"));
        let provider = Provider::Antigravity;
        let key = Uuid::new_v4();
        let home = root.join("linked");
        let project = root.join("project");
        let account = Account::linked(provider, key, home.clone());
        let system = Account::system(provider);
        store
            .update(|registry| {
                registry.link(provider, key, home, None, None, 1).unwrap();
                registry.set_default(&system);
                registry.set_project_default(&project, &account);
            })
            .unwrap();
        let registry = store.load().unwrap();
        assert_eq!(
            registry.project_default_account(&project, provider, None),
            account
        );
        assert_eq!(
            registry.project_default_account(&root.join("other"), provider, None),
            system
        );
    }

    #[test]
    fn project_choices_override_global_defaults_and_survive_reload() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::at(directory.path().join("config"));
        let homes = Homes::at(directory.path().join("managed"));
        let project = Path::new("/projects/redact/.git");
        let other = Path::new("/projects/other/.git");
        let home = directory.path().join("history");
        fs::create_dir(&home).unwrap();
        let key = Uuid::new_v4();
        let linked = Account::linked(Provider::Codex, key, home.clone());
        store
            .update(|registry| {
                registry
                    .link(Provider::Codex, key, home, None, Some(&homes), 1)
                    .unwrap();
                registry.set_project_default(project, &linked);
            })
            .unwrap();
        let mut registry = store.load().unwrap();
        assert_eq!(
            registry.project_default_account(project, Provider::Codex, Some(&homes)),
            linked
        );
        assert!(registry.is_project_default(project, &linked));
        assert_eq!(
            registry.project_default_account(other, Provider::Codex, Some(&homes)),
            Account::system(Provider::Codex)
        );
        registry.clear_project_default(project, Provider::Codex);
        assert_eq!(registry.project_choice(project, Provider::Codex), None);
        registry.set_project_default(project, &linked);
        registry.unregister(key).unwrap();
        assert_eq!(registry.project_choice(project, Provider::Codex), None);
        assert_eq!(
            registry.project_default_account(project, Provider::Codex, Some(&homes)),
            Account::system(Provider::Codex)
        );
    }

    #[test]
    fn legacy_window_project_ids_migrate_to_the_shared_repository_identity() {
        let mut registry = Registry::default();
        let old_window_id = ProjectId::new();
        let other_window_id = ProjectId::new();
        let repository = PathBuf::from("/projects/redact/.git");
        registry.project_defaults.insert(
            old_window_id.to_string(),
            BTreeMap::from([("codex".into(), SYSTEM.into())]),
        );

        assert!(registry.migrate_project_ids(&[(old_window_id, repository.clone())]));
        assert!(!registry.migrate_project_ids(&[(other_window_id, repository.clone())]));
        assert_eq!(
            registry.project_choice(&repository, Provider::Codex),
            Some(SYSTEM)
        );
        assert!(
            !registry
                .project_defaults
                .contains_key(&old_window_id.to_string())
        );
    }

    /// A home cagents creates records display metadata only, never CLI
    /// credentials or a path to its files.
    #[test]
    fn the_file_holds_display_metadata_and_nothing_token_shaped() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::at(directory.path());
        let mut work = managed(Provider::Codex, "work@example.com");
        work.label = Some("Work".into());
        work.organization = Some("Acme".into());
        store
            .update(|registry| {
                registry.register(work.clone(), &[]).unwrap();
                registry.set_default(&Account::system(Provider::Codex));
                registry.set_label(&Account::system(Provider::Claude), Some("Personal".into()));
                registry.begin(Provider::Claude, Uuid::from_u128(9), 2);
            })
            .unwrap();
        let text = fs::read_to_string(directory.path().join(FILE_NAME)).unwrap();
        let document: toml::Table = toml::from_str(&text).unwrap();
        let allowed = [
            "version",
            "revision",
            "defaults",
            "project_defaults",
            "system_labels",
            "account",
            "linked_home",
            "key",
            "provider",
            "label",
            "email",
            "organization",
            "added_at",
            "pending",
            "started_at",
            // Provider names, as keys of the two maps.
            "claude",
            "codex",
        ];
        fn keys(value: &toml::Value, out: &mut Vec<String>) {
            match value {
                toml::Value::Table(table) => {
                    for (key, value) in table {
                        out.push(key.clone());
                        keys(value, out);
                    }
                }
                toml::Value::Array(values) => values.iter().for_each(|value| keys(value, out)),
                _ => {}
            }
        }
        let mut found = Vec::new();
        keys(&toml::Value::Table(document), &mut found);
        for key in &found {
            assert!(allowed.contains(&key.as_str()), "unexpected field {key:?}");
            let lower = key.to_ascii_lowercase();
            for shape in [
                "token",
                "secret",
                "auth",
                "credential",
                "password",
                "key_",
                "path",
                "home",
            ] {
                assert!(!lower.contains(shape), "{key:?} looks like {shape}");
            }
        }
        assert!(!text.contains('/'), "no path is ever written: {text}");
    }

    #[test]
    fn a_sign_in_stays_pending_until_it_is_registered_or_abandoned() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::at(directory.path());
        let work = managed(Provider::Claude, "work@example.com");
        let (first, second) = (work.key, Uuid::from_u128(77));
        let (registry, ()) = store
            .update(|registry| {
                registry.begin(Provider::Claude, first, 10);
                registry.begin(Provider::Codex, second, 20);
                registry.begin(Provider::Codex, second, 30);
            })
            .unwrap();
        assert_eq!(registry.pending().len(), 2, "a sign-in is recorded once");
        assert_eq!(store.load().unwrap().pending(), registry.pending());
        let (registry, registered) = store
            .update(|registry| registry.register(work.clone(), &[]))
            .unwrap();
        assert_eq!(registered, Ok(()));
        assert_eq!(registry.pending().len(), 1, "registering ends its sign-in");
        let (registry, ()) = store.update(|registry| registry.abandon(second)).unwrap();
        assert!(registry.pending().is_empty());
    }

    #[test]
    fn a_second_home_for_the_same_login_is_refused() {
        let mut registry = Registry::default();
        let first = managed(Provider::Claude, "me@example.com");
        registry.register(first.clone(), &[]).unwrap();
        let again = managed(Provider::Claude, "ME@example.com");
        assert_eq!(
            registry.register(again, &[]),
            Err(Account::managed(Provider::Claude, first.key, PathBuf::new()).id())
        );
        // The same address at the other provider is another account.
        registry
            .register(managed(Provider::Codex, "me@example.com"), &[])
            .unwrap();
        // And the system account counts too.
        let system = [(
            Provider::Codex,
            Identity {
                email: Some("sys@example.com".into()),
                ..Identity::default()
            },
        )];
        assert_eq!(
            registry.register(managed(Provider::Codex, "sys@example.com"), &system),
            Err(Account::system(Provider::Codex).id())
        );
        assert_eq!(registry.registered().len(), 2);
    }

    #[test]
    fn removing_an_account_forgets_it_as_a_default() {
        let mut registry = Registry::default();
        let work = managed(Provider::Claude, "w@example.com");
        registry.register(work.clone(), &[]).unwrap();
        let account = Account::managed(Provider::Claude, work.key, PathBuf::new());
        registry.set_default(&account);
        assert!(registry.unregister(work.key).is_some());
        assert!(registry.is_default(&Account::system(Provider::Claude)));
        assert!(registry.unregister(work.key).is_none());
        assert_eq!(
            registry.default_account(Provider::Claude, Some(&Homes::at("/a"))),
            Account::system(Provider::Claude)
        );
    }

    #[test]
    fn a_damaged_or_newer_file_is_never_overwritten() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::at(directory.path());
        let path = directory.path().join(FILE_NAME);
        fs::write(&path, "not = [toml").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(store.load().is_err());
        assert!(store.update(|_| ()).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "not = [toml");
        fs::write(&path, "version = 99\n").unwrap();
        assert!(
            store
                .update(|registry| registry.set_default(&Account::system(Provider::Claude)))
                .is_err()
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "version = 99\n");
    }

    #[test]
    fn a_registry_behind_a_link_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("elsewhere.toml");
        fs::write(&target, "").unwrap();
        std::os::unix::fs::symlink(&target, directory.path().join(FILE_NAME)).unwrap();
        assert!(Store::at(directory.path()).load().is_err());
    }

    fn identity(email: &str) -> Identity {
        Identity {
            email: Some(email.into()),
            organization: None,
            plan: None,
            disputed_by: None,
        }
    }

    fn restorable(key: Uuid, email: &str) -> Registered {
        let mut account = managed(Provider::Claude, email);
        account.key = key;
        account
    }

    #[test]
    fn a_lost_home_is_restored_under_its_original_key() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::at(directory.path().join("config"));
        let homes = Homes::at(directory.path().join("accounts"));
        let (key, home) = homes.create(Provider::Claude, None).unwrap();
        fs::write(home.join("history.jsonl"), "kept").unwrap();
        // The configuration directory was wiped: no registry file at all.
        let before = store.load().unwrap();
        assert_eq!(
            homes
                .unregistered(&before)
                .into_iter()
                .map(|(provider, key, _)| (provider, key))
                .collect::<Vec<_>>(),
            [(Provider::Claude, key)]
        );
        let (registry, restored) = store
            .restore_home(&homes, restorable(key, "plan2@example.com"), &[])
            .unwrap();
        assert_eq!(restored, Restored::Listed);
        assert!(registry.revision() > before.revision());
        assert_eq!(
            registry.find(key).unwrap().email.as_deref(),
            Some("plan2@example.com")
        );
        assert!(registry.accounts(Some(&homes)).iter().any(|account| {
            account.registry_key() == Some(key) && account.resolved_home() == Some(home.clone())
        }));
        assert!(homes.unregistered(&registry).is_empty());
        assert_eq!(
            fs::read_to_string(home.join("history.jsonl")).unwrap(),
            "kept"
        );
        // Restoring again changes nothing.
        let (again, restored) = store
            .restore_home(&homes, restorable(key, "plan2@example.com"), &[])
            .unwrap();
        assert_eq!(restored, Restored::AlreadyRegistered);
        assert_eq!(again.revision(), registry.revision());
    }

    #[test]
    fn a_sign_in_given_up_as_a_duplicate_is_not_restored_later() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::at(directory.path().join("config"));
        let homes = Homes::at(directory.path().join("accounts"));
        let (listed, _) = homes.create(Provider::Claude, None).unwrap();
        store
            .restore_home(&homes, restorable(listed, "plan2@example.com"), &[])
            .unwrap();
        // A second sign-in reached the same login; it was not kept, but its
        // home and login stay on disk.
        let (copy, _) = homes.create(Provider::Claude, None).unwrap();
        store
            .update(|registry| registry.begin(Provider::Claude, copy, 1))
            .unwrap();
        let (_, duplicate) = store
            .update(|registry| registry.register(restorable(copy, "plan2@example.com"), &[]))
            .unwrap();
        assert!(duplicate.is_err());
        let (registry, ()) = store
            .update(|registry| registry.release(copy, &homes))
            .unwrap();
        assert!(registry.pending().is_empty() && registry.is_released(copy));
        assert!(homes.is_unregistered(&registry, Provider::Claude, copy));
        let error = store
            .restore_home(&homes, restorable(copy, "plan2@example.com"), &[])
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(store.load().unwrap().find(copy).is_none());
        // Its record goes once its home has, with the next release.
        fs::remove_dir_all(homes.path(Provider::Claude, copy)).unwrap();
        let (gone, _) = homes.create(Provider::Claude, None).unwrap();
        let (registry, ()) = store
            .update(|registry| registry.release(gone, &homes))
            .unwrap();
        assert!(!registry.is_released(copy) && registry.is_released(gone));
    }

    #[test]
    fn a_released_home_is_not_offered_for_restore_after_the_list_is_lost() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::at(directory.path().join("config"));
        let homes = Homes::at(directory.path().join("accounts"));
        let provider = Provider::Claude;
        let (key, home) = homes.create(provider, None).unwrap();
        homes.mark_released(provider, key).unwrap();

        let registry = Registry::default();
        assert!(!registry.is_released(key));
        assert!(
            homes
                .unregistered(&registry)
                .iter()
                .all(|(_, found, _)| *found != key)
        );
        let error = store
            .restore_home(&homes, restorable(key, "plan2@example.com"), &[])
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(home.is_dir() && homes.is_released(provider, key));
        assert!(store.load().unwrap().find(key).is_none());
    }

    #[cfg(feature = "host")]
    #[test]
    fn backfill_uses_current_releases_and_skips_registered_or_pending_homes() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::at(directory.path().join("config"));
        let homes = Homes::at(directory.path().join("accounts"));
        let provider = Provider::Claude;
        let (key, _) = homes.create(provider, None).unwrap();
        let (previous, ()) = store
            .update(|registry| registry.release(key, &homes))
            .unwrap();
        assert!(previous.is_released(key));
        assert!(!homes.is_released(provider, key));

        // A release an earlier snapshot saw is no longer in the list.
        store.update(|registry| registry.released.clear()).unwrap();
        store.load_for_restore(&homes).unwrap();
        assert!(!homes.is_released(provider, key));

        store
            .update(|registry| {
                registry.release(key, &homes);
                registry.begin(provider, key, 1);
            })
            .unwrap();
        store.load_for_restore(&homes).unwrap();
        assert!(!homes.is_released(provider, key));

        let (registered, _) = homes.create(provider, None).unwrap();
        let (current, ()) = store
            .update(|registry| {
                registry.release(key, &homes);
                registry.release(registered, &homes);
                registry
                    .register(
                        Registered {
                            provider: Provider::Codex,
                            ..restorable(registered, "other@example.com")
                        },
                        &[],
                    )
                    .unwrap();
            })
            .unwrap();
        let loaded = store.load_for_restore(&homes).unwrap();
        assert!(homes.is_released(provider, key));
        assert!(!homes.is_released(provider, registered));
        assert_eq!(loaded.revision(), current.revision());
        fs::remove_file(store.path()).unwrap();
        assert!(
            homes
                .unregistered(&store.load().unwrap())
                .iter()
                .all(|&(_, candidate, _)| candidate != key)
        );
    }

    #[test]
    fn marking_a_home_released_is_idempotent_and_ignores_a_symlink() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let directory = tempfile::tempdir().unwrap();
        let homes = Homes::at(directory.path().join("accounts"));
        let provider = Provider::Claude;
        let (key, home) = homes.create(provider, None).unwrap();
        homes.mark_released(provider, key).unwrap();
        homes.mark_released(provider, key).unwrap();
        assert!(homes.is_released(provider, key));
        let marker = home.with_file_name(format!(".released-{}", key.hyphenated()));
        let metadata = fs::symlink_metadata(&marker).unwrap();
        assert_eq!(metadata.len(), 0);
        assert_eq!(metadata.permissions().mode() & 0o777, 0o600);

        let (linked, linked_home) = homes.create(provider, None).unwrap();
        let link = linked_home.with_file_name(format!(".released-{}", linked.hyphenated()));
        symlink(&marker, &link).unwrap();
        assert!(!homes.is_released(provider, linked));
        assert!(homes.mark_released(provider, linked).is_err());
        assert!(fs::symlink_metadata(link).unwrap().file_type().is_symlink());
    }

    #[test]
    fn marking_a_home_released_refuses_a_fifo_even_with_a_reader() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};

        let directory = tempfile::tempdir().unwrap();
        let homes = Homes::at(directory.path().join("accounts"));
        let provider = Provider::Claude;
        let (key, home) = homes.create(provider, None).unwrap();
        let marker = home.with_file_name(format!(".released-{}", key.hyphenated()));
        let name = CString::new(marker.as_os_str().as_bytes()).unwrap();
        // SAFETY: `name` is an owned, NUL-terminated path in the fixture.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let _reader = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&marker)
            .unwrap();
        assert!(homes.mark_released(provider, key).is_err());
        assert!(!homes.is_released(provider, key));
        assert!(fs::symlink_metadata(marker).unwrap().file_type().is_fifo());
    }

    #[cfg(feature = "host")]
    #[test]
    fn backfill_retries_a_blocked_marker_without_rewriting_the_list() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::at(directory.path().join("config"));
        let homes = Homes::at(directory.path().join("accounts"));
        let provider = Provider::Codex;
        let (blocked, home) = homes.create(provider, None).unwrap();
        let (other, _) = homes.create(provider, None).unwrap();
        let marker = home.with_file_name(format!(".released-{}", blocked.hyphenated()));
        fs::create_dir(&marker).unwrap();
        let (before, ()) = store
            .update(|registry| {
                registry.release(blocked, &homes);
                registry.release(other, &homes);
            })
            .unwrap();

        assert_eq!(store.load_for_restore(&homes).unwrap(), before);
        assert!(marker.is_dir());
        assert!(!homes.is_released(provider, blocked));
        assert!(homes.is_released(provider, other));

        fs::remove_dir(&marker).unwrap();
        assert_eq!(store.load_for_restore(&homes).unwrap(), before);
        assert!(homes.is_released(provider, blocked));
    }

    #[test]
    fn an_unmarked_home_is_still_restorable_from_a_lost_list() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::at(directory.path().join("config"));
        let homes = Homes::at(directory.path().join("accounts"));
        let provider = Provider::Claude;
        let (key, _) = homes.create(provider, None).unwrap();
        let registry = Registry::default();
        assert_eq!(
            homes
                .unregistered(&registry)
                .into_iter()
                .map(|(provider, key, _)| (provider, key))
                .collect::<Vec<_>>(),
            [(provider, key)]
        );
        let (registry, restored) = store
            .restore_home(&homes, restorable(key, "plan2@example.com"), &[])
            .unwrap();
        assert_eq!(restored, Restored::Listed);
        assert!(registry.find(key).is_some());
    }

    #[test]
    fn a_restored_duplicate_login_is_archived_not_listed_twice() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::at(directory.path().join("config"));
        let homes = Homes::at(directory.path().join("accounts"));
        let (active, _) = homes.create(Provider::Claude, None).unwrap();
        let (copy, _) = homes.create(Provider::Claude, None).unwrap();
        let (of_system, _) = homes.create(Provider::Claude, None).unwrap();
        let system = [(Provider::Claude, identity("system@example.com"))];
        let (_, first) = store
            .restore_home(&homes, restorable(active, "plan2@example.com"), &system)
            .unwrap();
        assert_eq!(first, Restored::Listed);
        let (_, second) = store
            .restore_home(&homes, restorable(copy, "PLAN2@example.com"), &system)
            .unwrap();
        assert_eq!(
            second,
            Restored::Archived {
                duplicate_of: Account::managed(Provider::Claude, active, PathBuf::new()).id()
            }
        );
        let (registry, third) = store
            .restore_home(&homes, restorable(of_system, "system@example.com"), &system)
            .unwrap();
        assert_eq!(
            third,
            Restored::Archived {
                duplicate_of: Account::system(Provider::Claude).id()
            }
        );
        // Archived homes stay registered, so their saved sessions resume and
        // nothing takes them for unregistered again, but new work skips them.
        assert!(registry.is_archived(copy) && registry.is_archived(of_system));
        assert!(!registry.is_archived(active));
        let listed: Vec<_> = registry
            .accounts(Some(&homes))
            .into_iter()
            .filter_map(|account| account.registry_key())
            .collect();
        assert_eq!(listed, [active]);
        assert!(homes.unregistered(&registry).is_empty());
        for key in [active, copy, of_system] {
            assert!(
                store
                    .authorize_launch(
                        &homes,
                        &account_recipe(&homes.path(Provider::Claude, key)),
                        None
                    )
                    .unwrap()
                    .is_some()
            );
        }
    }

    #[test]
    fn only_real_key_named_homes_are_candidates_for_restoration() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::at(directory.path().join("config"));
        let homes = Homes::at(directory.path().join("accounts"));
        let (registered, _) = homes.create(Provider::Claude, None).unwrap();
        let (pending, _) = homes.create(Provider::Codex, None).unwrap();
        let (linked, linked_path) = homes.create(Provider::Claude, None).unwrap();
        let (lost, _) = homes.create(Provider::Codex, None).unwrap();
        let parent = directory.path().join("accounts/claude");
        // A removal that was interrupted is on its way out, whatever it holds.
        let parked = parent.join(format!(".removing-{}", Uuid::new_v4()));
        fs::create_dir(&parked).unwrap();
        fs::write(parked.join("login"), "still signed in").unwrap();
        // Other spellings of a UUID are not names cagents gives a home.
        fs::create_dir(parent.join(Uuid::new_v4().simple().to_string())).unwrap();
        let outside = directory.path().join("outside");
        fs::create_dir(&outside).unwrap();
        let aliased = Uuid::new_v4();
        std::os::unix::fs::symlink(&outside, parent.join(aliased.to_string())).unwrap();
        fs::write(parent.join(Uuid::new_v4().to_string()), "not a directory").unwrap();
        let (registry, ()) = store
            .update(|registry| {
                registry
                    .records
                    .accounts
                    .push(restorable(registered, "a@example.com"));
                registry.begin(Provider::Codex, pending, 1);
                let mut link = managed(Provider::Claude, "linked@example.com");
                link.linked_home = Some(linked_path.clone());
                registry.records.accounts.push(link);
            })
            .unwrap();
        let _ = linked;
        assert_eq!(
            homes
                .unregistered(&registry)
                .into_iter()
                .map(|(provider, key, _)| (provider, key))
                .collect::<Vec<_>>(),
            [(Provider::Codex, lost)]
        );
        assert!(!homes.is_unregistered(&registry, Provider::Claude, aliased));
        let mut through_link = restorable(aliased, "x@example.com");
        through_link.provider = Provider::Claude;
        assert_eq!(
            store
                .restore_home(&homes, through_link, &[])
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
        assert!(parked.join("login").exists());
    }

    #[test]
    fn a_newer_registry_is_never_restored_into() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::at(directory.path().join("config"));
        let homes = Homes::at(directory.path().join("accounts"));
        let (key, _) = homes.create(Provider::Claude, None).unwrap();
        let newer = Registry {
            version: VERSION + 1,
            ..Registry::default()
        };
        fs::create_dir_all(&store.directory).unwrap();
        write(&store.directory, &store.path(), &newer).unwrap();
        let bytes = fs::read(store.path()).unwrap();
        let error = store
            .restore_home(&homes, restorable(key, "a@example.com"), &[])
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        assert_eq!(fs::read(store.path()).unwrap(), bytes);
    }

    #[test]
    fn restoration_waits_for_the_lifecycle_lock_and_keeps_a_concurrent_registration() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::at(directory.path().join("config"));
        let homes = Homes::at(directory.path().join("accounts"));
        let (key, _) = homes.create(Provider::Claude, None).unwrap();
        let lifecycle = homes.lifecycle_lock().unwrap();
        let (done, result) = std::sync::mpsc::channel();
        let (restore_store, restore_homes) = (store.clone(), homes.clone());
        let restoring = std::thread::spawn(move || {
            done.send(restore_store.restore_home(
                &restore_homes,
                restorable(key, "probe@example.com"),
                &[],
            ))
            .unwrap();
        });
        assert!(
            result
                .recv_timeout(std::time::Duration::from_millis(150))
                .is_err(),
            "restoration waits for an account lifecycle change in progress"
        );
        // Meanwhile another window registers the same home.
        store
            .update(|registry| {
                registry
                    .records
                    .accounts
                    .push(restorable(key, "window@example.com"))
            })
            .unwrap();
        drop(lifecycle);
        let (registry, restored) = result
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap()
            .unwrap();
        restoring.join().unwrap();
        assert_eq!(restored, Restored::AlreadyRegistered);
        assert_eq!(
            registry.find(key).unwrap().email.as_deref(),
            Some("window@example.com")
        );
        assert_eq!(registry.registered().len(), 1);
    }

    #[test]
    fn a_kept_home_with_a_released_sign_in_is_not_restorable() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::at(directory.path().join("config"));
        let homes = Homes::at(directory.path().join("accounts"));
        let provider = Provider::Claude;
        let (listed_release, listed_home) = homes.create(provider, None).unwrap();
        let (marked_release, marked_home) = homes.create(provider, None).unwrap();
        store
            .update(|registry| registry.release(listed_release, &homes))
            .unwrap();
        homes.mark_released(provider, marked_release).unwrap();

        let registry = store.load().unwrap();
        assert!(!homes.is_released(provider, listed_release));
        assert!(!registry.is_released(marked_release));
        for (key, home) in [(listed_release, listed_home), (marked_release, marked_home)] {
            assert!(homes.is_unregistered(&registry, provider, key));
            assert!(matches!(
                store.authorize_launch(&homes, &account_recipe(&home), Some(provider)),
                Err(LaunchAccountError::Removed { key: refused, restorable_home: false, .. })
                    if refused == key
            ));
        }
    }

    #[test]
    fn a_launch_on_a_kept_unregistered_home_says_it_can_be_restored() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::at(directory.path().join("config"));
        let homes = Homes::at(directory.path().join("accounts"));
        let (kept, kept_home) = homes.create(Provider::Claude, None).unwrap();
        let gone = Uuid::new_v4();
        let gone_home = homes.path(Provider::Claude, gone);
        let refused =
            |home: &Path| match store.authorize_launch(&homes, &account_recipe(home), None) {
                Err(error @ LaunchAccountError::Removed { .. }) => error,
                other => panic!(
                    "expected a refusal, got {:?}",
                    other.map(|lease| lease.is_some())
                ),
            };
        let kept_error = refused(&kept_home);
        assert!(matches!(
            kept_error,
            LaunchAccountError::Removed { key, restorable_home: true, .. } if key == kept
        ));
        let message = kept_error.to_string();
        assert!(message.contains("isn't in the account list") && !message.contains("removed"));
        let gone_error = refused(&gone_home);
        assert!(matches!(
            gone_error,
            LaunchAccountError::Removed { key, restorable_home: false, .. } if key == gone
        ));
        assert!(gone_error.to_string().contains("was removed"));
        // Only while its restoration asks the provider is the home launchable.
        {
            let _probe = RestoreProbe::begin(Provider::Claude, kept).unwrap();
            assert!(RestoreProbe::begin(Provider::Claude, kept).is_none());
            assert!(
                store
                    .authorize_launch(&homes, &account_recipe(&kept_home), None)
                    .unwrap()
                    .is_some()
            );
        }
        refused(&kept_home);
    }
}
