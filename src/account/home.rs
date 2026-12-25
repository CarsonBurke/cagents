//! The directories managed accounts keep their logins in.
//!
//! A managed account is a provider CLI pointed at a home cagents created for
//! it, `<data dir>/accounts/<provider>/<key>`, through the CLI's home selector
//! (`CLAUDE_CONFIG_DIR`, `CODEX_HOME`, or Antigravity's `--gemini_dir`). The CLI owns everything inside: its
//! login, its history, its caches. cagents creates the directory, links the
//! reader's own instructions and extensions into it, and preserves it when
//! a pending sign-in is abandoned. Managed account deletion is unsupported.
//!
//! # What a managed home shares with the system home
//!
//! A home the CLI starts from nothing knows none of the reader's global
//! instructions, skills or agents, so a second account would behave unlike
//! the first in every conversation. A fixed list of entries the reader
//! authors is therefore linked from the system home into each new managed
//! home ([`shared_entries`]); everything else - the login above all, but also
//! history, caches and per-account state - stays the account's own. Claude
//! settings and user MCP definitions are seeded as independent copies, the
//! settings without what would charge the account's work elsewhere
//! ([`super::claude_settings`]).
//!
//! An entry is only on the list once the CLI has been seen to keep the link:
//!
//! - Codex writes `config.toml` through a link (verified with `codex features
//!   enable` on codex-cli 0.155.1: the link stayed and its target changed),
//!   so an account's configuration edits land in the reader's one file. Where
//!   that file names another model provider or address, a new account gets a
//!   copy without it instead ([`super::codex_settings`]).
//! - Claude Code 2.1.280 refuses to write its settings through a link (its
//!   atomic writer opens the destination with `O_NOFOLLOW` and does not fall
//!   back), so `settings.json` is *not* linked: a linked copy would make every
//!   settings change in that account fail. A new home instead gets a copy.
//!   Its instruction file and
//!   extension directories are linked, because the CLI only ever writes
//!   inside those directories, which a link to a directory does not affect.
//!
//! A link is only ever created where the system home has the entry and the
//! managed home does not, and never replaces anything, so the reader can
//! unlink an entry to give one account its own copy.
//!
//! # Removal
//!
//! Product lifecycle operations retain managed homes and old parked removal
//! evidence. Discovery and registry absence never grant cleanup authority.
//! Linked homes are only forgotten through the daemon's scoped admission;
//! their files remain untouched. The legacy rename/delete helpers below are
//! compiled only for historical destructive fixtures, not production paths.

use std::{
    fs, io,
    io::{Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use uuid::Uuid;

use crate::agent::Provider;

mod creation;
pub use creation::NewHomeCreationReceipt;

// Legacy destructive fixtures only. Product discovery preserves old parked
// homes; their names grant no authority to finish a deletion.
#[cfg(any(test, feature = "test-support"))]
pub const REMOVING_PREFIX: &str = ".removing-";
const CONFIG_LIMIT: u64 = 8 * 1024 * 1024;
/// Claude's own file of user-scoped state, MCP servers among it.
const CLAUDE_GLOBAL_FILE: &str = ".claude.json";

/// The daemon declined to enroll a new home before anything was written
/// into it. Creation withdraws the empty directory it just made and returns
/// this error as it is, so the request leaves nothing behind.
#[cfg(any(test, feature = "host"))]
#[derive(Debug, thiserror::Error)]
pub enum EnrollmentRefused {
    /// The control gate was busy, or another account operation changed the
    /// reservations meanwhile. The same request can be sent again.
    #[error("{}", crate::terminal_ipc::DAEMON_BUSY)]
    Busy,
    /// The daemon stopped admitting changes.
    #[error("{0}")]
    Closed(String),
}

#[cfg(any(test, feature = "host"))]
impl EnrollmentRefused {
    pub fn into_error(self) -> io::Error {
        let kind = match self {
            Self::Busy => io::ErrorKind::WouldBlock,
            Self::Closed(_) => io::ErrorKind::Other,
        };
        io::Error::new(kind, self)
    }

    /// This refusal, if `error` is one, unwrapped.
    pub fn of(error: &io::Error) -> Option<&Self> {
        error.get_ref()?.downcast_ref()
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CodexConfig {
    #[default]
    Shared,
    Copy,
}
/// How long a pending sign-in is left alone before a home that turns out to
/// be signed in to nothing is taken for the remains of one that never
/// finished. Long enough that no sign-in in progress - in this window or
/// another - is mistaken for one.
pub const ORPHAN_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// Entries of the system home a new managed home links to. See the module
/// documentation for why each is, or is not, on the list. None of them holds
/// a credential.
pub fn shared_entries(provider: Provider) -> &'static [&'static str] {
    match provider {
        Provider::Claude => &["CLAUDE.md", "skills", "agents", "commands"],
        Provider::Codex => &["AGENTS.md", "config.toml", "skills", "prompts", "rules"],
        Provider::Omp | Provider::Antigravity | Provider::Muse => &[],
    }
}

/// The directory every managed home of an installation lives under.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Homes {
    root: PathBuf,
}

impl Homes {
    /// The running installation's homes, under its data directory, which the
    /// development runner isolates along with the rest of its state.
    pub fn installation() -> Option<Self> {
        crate::instance::project_dirs().map(|dirs| Self::at(dirs.data_dir().join("accounts")))
    }

    pub fn at(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Recognizes only this installation's managed namespace. A UUID in an
    /// arbitrary linked or system home never makes that directory ours.
    pub fn managed_identity(&self, path: &Path) -> Option<(Provider, Uuid)> {
        super::managed_home_identity(&self.root, path)
    }

    /// Serializes account creation/removal with the actual child-spawn
    /// boundary. Never wait for this while holding the daemon's state lock.
    pub fn lifecycle_lock(&self) -> io::Result<crate::instance::OwnedLock> {
        crate::secure_file::prepare_private_directory(&self.root)?;
        crate::instance::owned_lock(&self.root.join(".lifecycle.lock"), libc::LOCK_EX)
    }

    /// Host short admission must never wait behind another process's flock:
    /// a held lock refuses with [`ListHeld::Lifecycle`](super::remote::ListHeld).
    pub fn try_lifecycle_lock(&self) -> io::Result<crate::instance::OwnedLock> {
        crate::secure_file::prepare_private_directory(&self.root)?;
        crate::instance::owned_lock(
            &self.root.join(".lifecycle.lock"),
            libc::LOCK_EX | libc::LOCK_NB,
        )
        .map_err(|error| super::remote::ListHeld::Lifecycle.flock_error(error))
    }

    fn provider_directory(&self, provider: Provider) -> PathBuf {
        self.root.join(provider.executable())
    }

    /// Where the account `key` of `provider` keeps its login. Derived from
    /// the key alone, which is a UUID and so cannot name anything outside
    /// its provider's directory.
    pub fn path(&self, provider: Provider, key: Uuid) -> PathBuf {
        self.provider_directory(provider)
            .join(key.hyphenated().to_string())
    }

    fn released_marker(&self, provider: Provider, key: Uuid) -> PathBuf {
        self.provider_directory(provider)
            .join(format!(".released-{}", key.hyphenated()))
    }

    /// Records that this home's sign-in was given up beside the home rather
    /// than in the account list, so it survives that list's loss. The marker
    /// is never removed while the home exists.
    #[cfg(any(feature = "host", test))]
    pub fn mark_released(&self, provider: Provider, key: Uuid) -> io::Result<()> {
        use std::os::unix::fs::OpenOptionsExt;

        self.mark_released_with_sync(provider, key, |file, directory| {
            file.sync_all()?;
            fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(directory)?
                .sync_all()
        })
    }

    #[cfg(any(feature = "host", test))]
    fn mark_released_with_sync(
        &self,
        provider: Provider,
        key: Uuid,
        sync: impl FnOnce(&fs::File, &Path) -> io::Result<()>,
    ) -> io::Result<()> {
        use std::os::unix::fs::OpenOptionsExt;

        let directory = self.provider_directory(provider);
        crate::secure_file::prepare_private_directory(&directory)?;
        let marker = self.released_marker(provider, key);
        match fs::OpenOptions::new()
            .write(true)
            // Never open an existing entry, even if it is a FIFO with a reader.
            .create_new(true)
            .mode(0o600)
            .open(&marker)
        {
            Ok(file) => sync(&file, &directory),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                if !fs::symlink_metadata(&marker)?.is_file() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "expected a regular released-home marker",
                    ));
                }
                let file = fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
                    .open(&marker)?;
                if !file.metadata()?.is_file() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "expected a regular released-home marker",
                    ));
                }
                sync(&file, &directory)
            }
            Err(error) => Err(error),
        }
    }

    /// Whether a regular marker beside the home records that its sign-in
    /// was given up, even if the account list was lost.
    pub fn is_released(&self, provider: Provider, key: Uuid) -> bool {
        fs::symlink_metadata(self.released_marker(provider, key))
            .is_ok_and(|metadata| metadata.is_file())
    }

    /// The list and the home marker can each establish that the sign-in
    /// was given up. The marker survives a reset of the list.
    pub fn sign_in_was_released(
        &self,
        registry: &super::registry::Registry,
        provider: Provider,
        key: Uuid,
    ) -> bool {
        registry.is_released(key) || self.is_released(provider, key)
    }

    /// Whether `key` names a home of `provider` that exists as this user's
    /// own real directory, reached through no link. A removed home is parked
    /// and then deleted, so it never is.
    pub fn is_kept(&self, provider: Provider, key: Uuid) -> bool {
        let path = self.path(provider, key);
        crate::secure_file::reject_symlink_components(&path).is_ok()
            && crate::secure_file::validate_owned_directory(&path).is_ok()
    }

    /// Whether `key` names a kept home of `provider` that `registry` does not
    /// name. Only such a home can be restored to the registry.
    pub fn is_unregistered(
        &self,
        registry: &super::registry::Registry,
        provider: Provider,
        key: Uuid,
    ) -> bool {
        !registry.contains_managed_home(self, provider, key) && self.is_kept(provider, key)
    }

    /// Whether a kept home may be added back to the account list.
    pub fn is_restorable(
        &self,
        registry: &super::registry::Registry,
        provider: Provider,
        key: Uuid,
    ) -> bool {
        self.is_unregistered(registry, provider, key)
            && !self.sign_in_was_released(registry, provider, key)
    }

    /// The managed homes `registry` does not name, oldest first, with when
    /// each directory was created where the filesystem records it.
    ///
    /// A registry that was lost or reset leaves its homes here with their
    /// logins and histories. Only directories named exactly by a key are
    /// candidates: a parked removal (`.removing-<key>`) is on its way out,
    /// and anything else in the directory is not a home cagents made. A home
    /// with a released-sign-in marker (`.released-<key>`) is not offered.
    #[cfg(any(feature = "host", test))]
    pub fn unregistered(
        &self,
        registry: &super::registry::Registry,
    ) -> Vec<(Provider, Uuid, Option<std::time::SystemTime>)> {
        let mut found = Vec::new();
        for provider in super::Account::PROVIDERS {
            let directory = self.provider_directory(provider);
            if crate::secure_file::reject_symlink_components(&directory).is_err()
                || crate::secure_file::validate_owned_directory(&directory).is_err()
            {
                continue;
            }
            let Ok(entries) = fs::read_dir(&directory) else {
                continue;
            };
            for entry in entries.flatten() {
                let Some(key) = entry
                    .file_name()
                    .to_str()
                    .and_then(|name| Uuid::parse_str(name).ok())
                else {
                    continue;
                };
                // `parse_str` also accepts braced, simple and URN spellings,
                // which are not the name cagents gives a home.
                if entry.path() != self.path(provider, key)
                    || self.is_released(provider, key)
                    || !self.is_unregistered(registry, provider, key)
                {
                    continue;
                }
                let created = entry
                    .metadata()
                    .and_then(|metadata| metadata.created())
                    .ok();
                found.push((provider, key, created));
            }
        }
        found.sort_by_key(|(provider, key, created)| (*created, *provider, *key));
        found
    }

    /// Creates a new, empty home for `provider`, private to this user, and
    /// links the reader's shared entries from `system_home` into it.
    ///
    /// The directory is created without `recursive`, so an existing entry of
    /// that name - which a fresh UUID makes practically impossible - is an
    /// error rather than something adopted.
    pub fn create(
        &self,
        provider: Provider,
        system_home: Option<&Path>,
    ) -> io::Result<(Uuid, PathBuf)> {
        self.create_with_config(provider, system_home, CodexConfig::Shared)
    }

    pub fn create_with_config(
        &self,
        provider: Provider,
        system_home: Option<&Path>,
        codex_config: CodexConfig,
    ) -> io::Result<(Uuid, PathBuf)> {
        self.create_with_config_initialized(provider, system_home, codex_config, |_| Ok(()))
    }

    /// Genuine fresh mkdir provenance, before seeded configuration, shared
    /// links or publication. Existing directories are never adopted here.
    /// Store callers hold registry/lifecycle leases: initialize must not
    /// reenter Store::load/update or acquire export federation locks. The host
    /// callback only enrolls its actual directory in the existing reservation;
    /// no production export bootstrap or read grant is enabled here.
    pub(crate) fn create_with_config_initialized(
        &self,
        provider: Provider,
        system_home: Option<&Path>,
        codex_config: CodexConfig,
        initialize: impl FnOnce(&NewHomeCreationReceipt) -> io::Result<()>,
    ) -> io::Result<(Uuid, PathBuf)> {
        self.create_planned_with_config_initialized(
            provider,
            Uuid::new_v4(),
            system_home,
            codex_config,
            initialize,
        )
    }

    /// Host admission chooses the fresh UUID before mkdir so its exact future
    /// home can be reserved. This argument grants no creation/read authority;
    /// the nonrecursive mkdir must still succeed and mint the actual receipt.
    pub fn create_planned_with_config_initialized(
        &self,
        provider: Provider,
        key: Uuid,
        system_home: Option<&Path>,
        codex_config: CodexConfig,
        initialize: impl FnOnce(&NewHomeCreationReceipt) -> io::Result<()>,
    ) -> io::Result<(Uuid, PathBuf)> {
        // Settings that can't be copied refuse the account before it has a
        // home, so trying again doesn't leave one behind each time.
        let seed = Seed::read(provider, system_home, codex_config)?;
        let parent = self.provider_directory(provider);
        crate::secure_file::prepare_private_directory(&self.root)?;
        crate::secure_file::prepare_private_directory(&parent)?;
        let path = self.path(provider, key);
        let created = creation::create(&parent, provider, key)?;
        if let Err(error) = initialize(&created).and_then(|()| created.revalidate()) {
            // A refused enrollment changed nothing, so the empty directory
            // this call made is withdrawn. Anything else, or a directory
            // that is no longer exactly that, stays for explicit recovery.
            #[cfg(any(test, feature = "host"))]
            if EnrollmentRefused::of(&error).is_some() && created.withdraw().is_ok() {
                return Err(error);
            }
            return Err(io::Error::new(
                error.kind(),
                format!(
                    "Account initialization failed; files were retained at {} for explicit recovery: {error}",
                    path.display(),
                ),
            ));
        }
        if let Some(system_home) = system_home {
            seed.write(&path).map_err(|error| {
                io::Error::other(format!(
                    "{error}; the new home was retained at {} for recovery",
                    path.display()
                ))
            })?;
            link_shared(provider, system_home, &path, seed.codex_config);
        }
        created.revalidate()?;
        #[cfg(feature = "host")]
        if let Err(error) =
            crate::model::agent_recovery::reports::install_in_new_home(provider, &path)
        {
            tracing::debug!(%error, "Could not install the managed conversation hook");
        }
        Ok((key, path))
    }

    // Legacy destructive fixture support. Product callers must use scoped
    // daemon lifecycle operations, which retain managed and pending homes.
    #[cfg(test)]
    pub fn remove(&self, provider: Provider, key: Uuid) -> io::Result<()> {
        if let Some(parked) = self.park(provider, key)? {
            remove_parked(&parked)?;
        }
        Ok(())
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn park(&self, provider: Provider, key: Uuid) -> io::Result<Option<PathBuf>> {
        let path = self.path(provider, key);
        match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
            Ok(_) => {}
        }
        crate::secure_file::reject_symlink_components(&path)?;
        crate::secure_file::validate_owned_directory(&path)?;
        let parked = self
            .provider_directory(provider)
            // An interrupted removal may still hold a parked tree when an
            // older CLI recreates the original home. Each retirement gets a
            // unique name, so neither tree prevents the other being removed.
            .join(format!("{REMOVING_PREFIX}{}", Uuid::new_v4().hyphenated()));
        fs::rename(&path, &parked)?;
        Ok(Some(parked))
    }

    // Legacy destructive fixture support only. Never sweep parked evidence
    // from discovery, sign-in cleanup, or any product lifecycle request.
    #[cfg(any(test, feature = "test-support"))]
    pub fn finish_removals(&self) {
        for provider in super::Account::PROVIDERS {
            let directory = self.provider_directory(provider);
            if crate::secure_file::reject_symlink_components(&directory).is_err()
                || crate::secure_file::validate_owned_directory(&directory).is_err()
            {
                continue;
            }
            let Ok(entries) = fs::read_dir(&directory) else {
                continue;
            };
            for entry in entries.flatten() {
                let name = entry.file_name();
                let Some(key) = name
                    .to_str()
                    .and_then(|name| name.strip_prefix(REMOVING_PREFIX))
                    .and_then(|key| Uuid::parse_str(key).ok())
                else {
                    continue;
                };
                let _ = remove_parked(
                    &directory.join(format!("{REMOVING_PREFIX}{}", key.hyphenated())),
                );
            }
        }
    }
}

/// Configuration is user-authored and can contain MCP environment/header
/// values. It is copied only into the new private home, never logged.
fn open_configuration(path: &Path) -> io::Result<Option<fs::File>> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Configuration must be a regular file",
        ));
    }
    if metadata.len() > CONFIG_LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Configuration exceeds the 8 MiB limit",
        ));
    }
    Ok(Some(file))
}

pub(super) fn read_configuration(path: &Path) -> io::Result<Option<Vec<u8>>> {
    let Some(file) = open_configuration(path)? else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    file.take(CONFIG_LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > CONFIG_LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Configuration exceeds the 8 MiB limit",
        ));
    }
    Ok(Some(bytes))
}

fn write_configuration(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(bytes)
}

/// The settings a new home starts with, read and checked before it is made.
struct Seed {
    /// Each file's name in the home, with what it holds.
    files: Vec<(&'static str, Vec<u8>)>,
    /// Whether a Codex home links the reader's own settings.
    codex_config: CodexConfig,
}

impl Seed {
    fn read(
        provider: Provider,
        system_home: Option<&Path>,
        codex_config: CodexConfig,
    ) -> io::Result<Self> {
        match (provider, system_home) {
            (Provider::Claude, Some(system)) => Ok(Self {
                files: claude_files(system)?,
                codex_config,
            }),
            (Provider::Codex, Some(system)) => Self::codex(system, codex_config),
            _ => Ok(Self {
                files: Vec::new(),
                codex_config,
            }),
        }
    }

    /// A new Codex home has its own settings where the reader asked for that,
    /// or where the shared ones would take its work off its login.
    fn codex(system_home: &Path, codex_config: CodexConfig) -> io::Result<Self> {
        use super::codex_settings::{FILE, for_new_account, redirects};
        let settings = read_settings(&system_home.join(FILE), "Codex's config.toml")?;
        let shared = codex_config == CodexConfig::Shared
            && match &settings {
                Some(bytes) => !redirects(bytes)?,
                None => true,
            };
        if shared {
            return Ok(Self {
                files: Vec::new(),
                codex_config: CodexConfig::Shared,
            });
        }
        Ok(Self {
            files: match settings {
                Some(bytes) => vec![(FILE, for_new_account(bytes)?)],
                None => Vec::new(),
            },
            codex_config: CodexConfig::Copy,
        })
    }

    fn write(&self, home: &Path) -> io::Result<()> {
        for (name, bytes) in &self.files {
            write_configuration(&home.join(name), bytes)?;
        }
        Ok(())
    }
}

/// [`read_configuration`], with an error that says which file it is about.
fn read_settings(path: &Path, file: &str) -> io::Result<Option<Vec<u8>>> {
    read_configuration(path).map_err(unreadable(file))
}

fn unreadable(file: &str) -> impl Fn(io::Error) -> io::Error {
    move |error| io::Error::new(error.kind(), format!("{file} can't be read: {error}"))
}

/// The settings file that kept an account from being added and that the reader
/// has to correct first, told from the `error` of that, which a device sends as
/// text alone.
pub fn settings_to_correct(error: &str) -> Option<&'static str> {
    [
        ("Claude's settings.json", "settings.json"),
        ("Claude's .claude.json", CLAUDE_GLOBAL_FILE),
        ("Codex's config.toml", "config.toml"),
    ]
    .into_iter()
    .find(|(named, _)| {
        ["can't be read", "is not valid"]
            .iter()
            .any(|fault| error.contains(&format!("{named} {fault}")))
    })
    .map(|(_, file)| file)
}

/// The names of the settings that decide who pays or where requests go, which
/// `system_home` has and the new account at `home` was made without. Reads
/// their files, so never on the interface thread.
pub fn left_out(provider: Provider, system_home: Option<&Path>, home: &Path) -> Vec<&'static str> {
    match (provider, system_home) {
        (Provider::Claude, Some(system)) => super::claude_settings::left_out(system, home),
        (Provider::Codex, Some(system)) => super::codex_settings::left_out(system, home),
        _ => Vec::new(),
    }
}

/// What kinds of setting `names`, from [`left_out`], are, as they read in a
/// sentence: "an API key and a gateway address".
pub fn kinds_left_out(names: &[String]) -> String {
    let mut kinds: Vec<&str> = Vec::new();
    for name in names {
        let kind = match name.as_str() {
            "ANTHROPIC_API_KEY" | "apiKeyHelper" => "an API key",
            "ANTHROPIC_AUTH_TOKEN" => "an access token",
            "ANTHROPIC_BASE_URL"
            | "openai_base_url"
            | "chatgpt_base_url"
            | "forceLoginGatewayUrl" => "a gateway address",
            "forceLoginMethod" | "forced_login_method" => "a required sign-in method",
            "forceLoginOrgUUID" => "a required organization",
            "ANTHROPIC_CUSTOM_HEADERS" | "customHeadersHelper" => "request headers",
            "model_provider" | "model_providers" => "another model provider",
            name if name.starts_with("CLAUDE_CODE_USE_") => "a cloud provider",
            _ => "another sign-in",
        };
        if !kinds.contains(&kind) {
            kinds.push(kind);
        }
    }
    match kinds.as_slice() {
        [] => String::new(),
        [only] => (*only).to_owned(),
        [first @ .., last] => format!("{} and {last}", first.join(", ")),
    }
}

fn claude_files(system_home: &Path) -> io::Result<Vec<(&'static str, Vec<u8>)>> {
    use super::claude_settings::{FILE, for_new_account};
    let mut files = Vec::new();
    if let Some(bytes) = read_settings(&system_home.join(FILE), "Claude's settings.json")? {
        files.push((FILE, for_new_account(bytes)?));
    }
    let global = claude_global_path(
        system_home,
        std::env::var_os("CLAUDE_CONFIG_DIR").is_some_and(|value| !value.is_empty()),
    );
    if let Some(bytes) = claude_mcp(&global)? {
        files.push((CLAUDE_GLOBAL_FILE, bytes));
    }
    Ok(files)
}

fn claude_global_path(system_home: &Path, overridden: bool) -> PathBuf {
    if overridden {
        system_home.join(CLAUDE_GLOBAL_FILE)
    } else {
        system_home
            .parent()
            .unwrap_or(system_home)
            .join(CLAUDE_GLOBAL_FILE)
    }
}

/// The file of MCP servers a new home starts with, if `source` has any.
fn claude_mcp(source: &Path) -> io::Result<Option<Vec<u8>>> {
    // Deserialize only user-scoped server definitions. Serde skips every
    // other field, including login and project trust state; none is copied.
    #[derive(serde::Deserialize, serde::Serialize)]
    struct UserServers {
        #[serde(rename = "mcpServers", default)]
        servers: serde_json::Map<String, serde_json::Value>,
    }
    let Some(file) = open_configuration(source).map_err(unreadable("Claude's .claude.json"))?
    else {
        return Ok(None);
    };
    let servers: UserServers =
        serde_json::from_reader(io::BufReader::new(file.take(CONFIG_LIMIT + 1))).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "Claude's .claude.json is not valid JSON with an MCP server map",
            )
        })?;
    if servers.servers.is_empty() {
        return Ok(None);
    }
    serde_json::to_vec(&servers)
        .map(Some)
        .map_err(io::Error::other)
}

/// Deletes a home that has been renamed aside, after checking it is still a
/// real directory of this user's.
#[cfg(any(test, feature = "test-support"))]
pub fn remove_parked(parked: &Path) -> io::Result<()> {
    crate::secure_file::reject_symlink_components(parked)?;
    crate::secure_file::validate_owned_directory(parked)?;
    fs::remove_dir_all(parked)
}

/// Links each of `provider`'s shared entries that `system_home` has and
/// `home` does not. Best effort: an entry that cannot be linked leaves the
/// account without it, which is how every managed home started before, and
/// is not worth refusing the account over.
fn link_shared(provider: Provider, system_home: &Path, home: &Path, codex_config: CodexConfig) {
    if system_home == home {
        return;
    }
    for name in shared_entries(provider) {
        // Copy is a policy choice, including when the source was absent or
        // changed after seeding. Never fall back to a shared configuration.
        if provider == Provider::Codex
            && codex_config == CodexConfig::Copy
            && *name == "config.toml"
        {
            continue;
        }
        let source = system_home.join(name);
        if fs::symlink_metadata(&source).is_err() {
            continue;
        }
        let destination = home.join(name);
        if fs::symlink_metadata(&destination).is_ok() {
            continue;
        }
        let _ = std::os::unix::fs::symlink(&source, &destination);
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

    use super::*;

    #[test]
    fn a_new_home_is_private_and_links_only_the_shared_entries_that_exist() {
        let directory = tempfile::tempdir().unwrap();
        let system = directory.path().join("system");
        fs::create_dir_all(system.join("skills")).unwrap();
        fs::write(system.join("CLAUDE.md"), "be brief").unwrap();
        fs::write(system.join("settings.json"), "{}").unwrap();
        let homes = Homes::at(directory.path().join("accounts"));
        let (key, home) = homes.create(Provider::Claude, Some(&system)).unwrap();
        assert_eq!(home, homes.path(Provider::Claude, key));
        assert!(home.starts_with(directory.path().join("accounts/claude")));
        let metadata = fs::symlink_metadata(&home).unwrap();
        assert!(metadata.is_dir());
        assert_eq!(metadata.permissions().mode() & 0o777, 0o700);
        assert_eq!(
            fs::read_link(home.join("CLAUDE.md")).unwrap(),
            system.join("CLAUDE.md")
        );
        assert_eq!(
            fs::read_link(home.join("skills")).unwrap(),
            system.join("skills")
        );
        // Claude can atomically replace its independent settings copy.
        assert!(
            !fs::symlink_metadata(home.join("settings.json"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        fs::write(home.join("settings.json"), "{\"theme\":\"dark\"}").unwrap();
        assert_eq!(
            fs::read_to_string(system.join("settings.json")).unwrap(),
            "{}"
        );
        assert!(fs::symlink_metadata(home.join("agents")).is_err());
        // Nothing that holds a login is ever on the list.
        for provider in Provider::ALL {
            for name in shared_entries(provider) {
                assert!(
                    !name.contains("cred") && !name.starts_with("auth"),
                    "{name}"
                );
            }
        }
    }

    #[test]
    fn claude_mcp_seed_excludes_account_and_project_state() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source.json");
        let home = directory.path().join("managed");
        fs::create_dir(&home).unwrap();
        fs::write(
            &source,
            include_str!("../../tests/fixtures/claude-user-config.json"),
        )
        .unwrap();
        let seed = Seed {
            files: vec![(CLAUDE_GLOBAL_FILE, claude_mcp(&source).unwrap().unwrap())],
            codex_config: CodexConfig::Shared,
        };
        seed.write(&home).unwrap();
        let copied = fs::read_to_string(home.join(".claude.json")).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&copied).unwrap();
        assert_eq!(parsed.as_object().unwrap().len(), 1);
        assert_eq!(parsed["mcpServers"]["example"]["command"], "example-mcp");
        assert!(!copied.contains("fixture-do-not-copy"));
        assert_eq!(
            fs::metadata(home.join(".claude.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert!(
            seed.write(&home).is_err(),
            "never overwrite an existing provider file"
        );
    }

    #[test]
    fn claude_mcp_source_matches_default_and_overridden_homes() {
        assert_eq!(
            claude_global_path(Path::new("/user/.claude"), false),
            Path::new("/user/.claude.json")
        );
        assert_eq!(
            claude_global_path(Path::new("/custom"), true),
            Path::new("/custom/.claude.json")
        );
        assert_eq!(
            claude_global_path(Path::new("/user/.claude"), true),
            Path::new("/user/.claude/.claude.json")
        );
    }

    #[test]
    fn codex_copy_is_independent_and_shared_remains_a_link() {
        let directory = tempfile::tempdir().unwrap();
        let system = directory.path().join("system");
        fs::create_dir(&system).unwrap();
        fs::write(
            system.join("config.toml"),
            "cli_auth_credentials_store = \"keyring\"\n",
        )
        .unwrap();
        let homes = Homes::at(directory.path().join("accounts"));
        let (_, copied) = homes
            .create_with_config(Provider::Codex, Some(&system), CodexConfig::Copy)
            .unwrap();
        let (_, shared) = homes.create(Provider::Codex, Some(&system)).unwrap();
        assert!(
            !fs::symlink_metadata(copied.join("config.toml"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(
            fs::symlink_metadata(shared.join("config.toml"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        fs::write(copied.join("config.toml"), "model = \"fixture\"\n").unwrap();
        assert!(
            fs::read_to_string(system.join("config.toml"))
                .unwrap()
                .contains("keyring")
        );
        assert_ne!(
            fs::canonicalize(copied).unwrap(),
            fs::canonicalize(shared).unwrap(),
            "Codex derives its keyring key from each canonical home"
        );
    }

    #[test]
    fn codex_copy_never_links_a_dangling_configuration_or_its_later_target() {
        let directory = tempfile::tempdir().unwrap();
        let system = directory.path().join("system");
        fs::create_dir_all(system.join("skills")).unwrap();
        fs::write(system.join("AGENTS.md"), "fixture instructions").unwrap();
        let target = directory.path().join("later-config.toml");
        symlink(&target, system.join("config.toml")).unwrap();
        let homes = Homes::at(directory.path().join("accounts"));
        let (_, copied) = homes
            .create_with_config(Provider::Codex, Some(&system), CodexConfig::Copy)
            .unwrap();
        let (_, shared) = homes.create(Provider::Codex, Some(&system)).unwrap();
        let config = copied.join("config.toml");
        assert_eq!(
            fs::symlink_metadata(&config).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(
            fs::read_link(copied.join("AGENTS.md")).unwrap(),
            system.join("AGENTS.md")
        );
        assert_eq!(
            fs::read_link(copied.join("skills")).unwrap(),
            system.join("skills")
        );
        assert_eq!(
            fs::read_link(shared.join("config.toml")).unwrap(),
            system.join("config.toml")
        );

        let original = b"approval_policy = \"on-request\"\n";
        fs::write(&target, original).unwrap();
        assert_eq!(
            fs::symlink_metadata(&config).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(fs::read(shared.join("config.toml")).unwrap(), original);
        write_configuration(&config, b"model = \"managed-fixture\"\n").unwrap();
        assert!(fs::symlink_metadata(&config).unwrap().is_file());
        assert_eq!(fs::read(&target).unwrap(), original);
        assert_eq!(fs::read_link(system.join("config.toml")).unwrap(), target);
    }

    #[test]
    fn codex_copy_policy_survives_changes_between_seeding_and_linking() {
        for remove_copy in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let system = directory.path().join("system");
            let copied = directory.path().join("copied");
            let shared = directory.path().join("shared");
            for path in [&system, &copied, &shared] {
                fs::create_dir(path).unwrap();
            }
            let source = system.join("config.toml");
            let destination = copied.join("config.toml");
            if remove_copy {
                fs::write(&source, b"model = \"original\"").unwrap();
            }
            let seed = Seed::codex(&system, CodexConfig::Copy).unwrap();
            assert_eq!(seed.codex_config, CodexConfig::Copy);
            seed.write(&copied).unwrap();
            if remove_copy {
                fs::remove_file(&destination).unwrap();
            } else {
                fs::write(&source, b"fixture arrived after copy").unwrap();
            }
            // Exercise the actual phase boundary without sleeps or a race hook.
            link_shared(Provider::Codex, &system, &copied, CodexConfig::Copy);
            assert_eq!(
                fs::symlink_metadata(&destination).unwrap_err().kind(),
                io::ErrorKind::NotFound
            );
            link_shared(Provider::Codex, &system, &shared, CodexConfig::Shared);
            assert_eq!(fs::read_link(shared.join("config.toml")).unwrap(), source);
        }
    }

    #[test]
    fn what_was_left_out_is_named_by_kind_once() {
        let kinds = |names: &[&str]| {
            kinds_left_out(
                &names
                    .iter()
                    .map(|name| (*name).to_owned())
                    .collect::<Vec<_>>(),
            )
        };
        assert_eq!(kinds(&[]), "");
        assert_eq!(kinds(&["ANTHROPIC_API_KEY", "apiKeyHelper"]), "an API key");
        assert_eq!(
            kinds(&[
                "CLAUDE_CODE_USE_VERTEX",
                "ANTHROPIC_PROFILE",
                "ANTHROPIC_BASE_URL",
                "forceLoginGatewayUrl"
            ]),
            "a cloud provider, another sign-in and a gateway address"
        );
        assert_eq!(kinds(&["forced_login_method"]), "a required sign-in method");
        assert_eq!(
            kinds(&["ANTHROPIC_CUSTOM_HEADERS", "customHeadersHelper"]),
            "request headers"
        );
    }

    #[test]
    fn codex_copy_of_a_source_symlink_preserves_its_bytes_privately() {
        let directory = tempfile::tempdir().unwrap();
        let system = directory.path().join("system");
        fs::create_dir(&system).unwrap();
        let target = directory.path().join("source-config.toml");
        let original = b"# why  \r\n\tmodel   =   'fixture'\r\n\r\n";
        fs::write(&target, original).unwrap();
        symlink(&target, system.join("config.toml")).unwrap();
        let homes = Homes::at(directory.path().join("accounts"));
        let (_, copied) = homes
            .create_with_config(Provider::Codex, Some(&system), CodexConfig::Copy)
            .unwrap();
        let config = copied.join("config.toml");
        let metadata = fs::symlink_metadata(&config).unwrap();
        assert!(metadata.is_file());
        assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
        assert_ne!(metadata.ino(), fs::metadata(&target).unwrap().ino());
        assert_eq!(fs::read(&config).unwrap(), original);
        fs::write(&config, b"independent fixture edit").unwrap();
        assert_eq!(fs::read(&target).unwrap(), original);
    }

    #[test]
    fn an_invalid_mcp_source_does_not_leak_its_contents() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source.json");
        fs::write(&source, r#"{"mcpServers":"private-fixture"}"#).unwrap();
        let error = claude_mcp(&source).unwrap_err();
        assert!(!error.to_string().contains("private-fixture"));
        assert_eq!(
            settings_to_correct(&error.to_string()),
            Some(".claude.json")
        );
        assert_eq!(settings_to_correct("disk full"), None);
    }

    #[test]
    fn settings_that_cannot_be_copied_leave_no_home() {
        let directory = tempfile::tempdir().unwrap();
        let system = directory.path().join("system");
        fs::create_dir_all(system.join("settings.json")).unwrap();
        let homes = Homes::at(directory.path().join("accounts"));
        for _ in 0..2 {
            let error = homes.create(Provider::Claude, Some(&system)).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("Claude's settings.json can't be read"),
                "{error}"
            );
            assert_eq!(
                settings_to_correct(&error.to_string()),
                Some("settings.json")
            );
        }
        assert!(!directory.path().join("accounts").exists());
    }

    #[test]
    fn a_seed_that_cannot_be_written_retains_the_home_for_proved_recovery() {
        let directory = tempfile::tempdir().unwrap();
        let system = directory.path().join("system");
        fs::create_dir(&system).unwrap();
        fs::write(system.join("settings.json"), "{}").unwrap();
        let homes = Homes::at(directory.path().join("accounts"));
        let key = Uuid::new_v4();
        let home = homes.path(Provider::Claude, key);
        let error = homes
            .create_planned_with_config_initialized(
                Provider::Claude,
                key,
                Some(&system),
                CodexConfig::Shared,
                |_| fs::write(home.join("settings.json"), "present"),
            )
            .unwrap_err();
        assert!(error.to_string().contains("retained at"), "{error}");
        assert_eq!(fs::read(home.join("settings.json")).unwrap(), b"present");
    }

    #[test]
    fn removing_a_home_unlinks_shared_entries_without_touching_their_targets() {
        let directory = tempfile::tempdir().unwrap();
        let system = directory.path().join("system");
        fs::create_dir_all(system.join("skills/review")).unwrap();
        fs::write(system.join("skills/review/SKILL.md"), "keep me").unwrap();
        fs::write(system.join("config.toml"), "model = \"x\"").unwrap();
        let homes = Homes::at(directory.path().join("accounts"));
        let (key, home) = homes.create(Provider::Codex, Some(&system)).unwrap();
        fs::create_dir_all(home.join("sessions")).unwrap();
        fs::write(home.join("sessions/one.jsonl"), "{}").unwrap();
        // A link the CLI, or anyone, left inside the home is unlinked too.
        let outside = directory.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("precious"), "x").unwrap();
        symlink(&outside, home.join("escape")).unwrap();

        homes.remove(Provider::Codex, key).unwrap();
        assert!(fs::symlink_metadata(&home).is_err());
        assert_eq!(
            fs::read_to_string(system.join("skills/review/SKILL.md")).unwrap(),
            "keep me"
        );
        assert!(system.join("config.toml").exists());
        assert!(outside.join("precious").exists());
        // Removing it again is not an error.
        homes.remove(Provider::Codex, key).unwrap();
        let parent = directory.path().join("accounts/codex");
        assert_eq!(fs::read_dir(parent).unwrap().count(), 0);
    }

    #[test]
    fn a_home_replaced_by_a_link_is_refused_and_its_target_survives() {
        let directory = tempfile::tempdir().unwrap();
        let homes = Homes::at(directory.path().join("accounts"));
        let (key, home) = homes.create(Provider::Claude, None).unwrap();
        fs::rename(&home, directory.path().join("original-home")).unwrap();
        let target = directory.path().join("target");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("file"), "x").unwrap();
        symlink(&target, &home).unwrap();
        assert!(homes.remove(Provider::Claude, key).is_err());
        assert!(target.join("file").exists());
        assert!(
            fs::symlink_metadata(&home)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[test]
    fn a_provider_directory_behind_a_link_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let real = directory.path().join("real");
        fs::create_dir_all(&real).unwrap();
        fs::create_dir_all(directory.path().join("accounts")).unwrap();
        symlink(&real, directory.path().join("accounts/claude")).unwrap();
        let homes = Homes::at(directory.path().join("accounts"));
        assert!(homes.create(Provider::Claude, None).is_err());
        assert_eq!(fs::read_dir(&real).unwrap().count(), 0);
    }

    #[test]
    fn only_interrupted_removals_are_finished_on_their_own() {
        let directory = tempfile::tempdir().unwrap();
        let homes = Homes::at(directory.path().join("accounts"));
        let (_, unknown_home) = homes.create(Provider::Claude, None).unwrap();
        let (_, codex_home) = homes.create(Provider::Codex, None).unwrap();
        let parked = directory.path().join(format!(
            "accounts/codex/{REMOVING_PREFIX}{}",
            Uuid::new_v4()
        ));
        fs::create_dir_all(parked.join("inner")).unwrap();
        let foreign = directory.path().join("accounts/claude/notes");
        fs::create_dir_all(&foreign).unwrap();

        homes.finish_removals();
        assert!(!parked.exists(), "an interrupted removal is finished");
        assert!(
            unknown_home.exists() && codex_home.exists(),
            "a home no registry names is never taken for garbage"
        );
        assert!(foreign.exists());
        assert_eq!(fs::metadata(&unknown_home).unwrap().uid(), unsafe {
            libc::geteuid()
        });
    }

    #[test]
    fn mark_released_syncs_marker_and_parent_directory_before_returning() {
        let directory = tempfile::tempdir().unwrap();
        let homes = Homes::at(directory.path().join("accounts"));
        let key = Uuid::new_v4();
        let mut synced_parent = None;
        homes
            .mark_released_with_sync(Provider::Claude, key, |file, parent| {
                file.sync_all()?;
                fs::File::open(parent)?.sync_all()?;
                synced_parent = Some(parent.to_path_buf());
                Ok(())
            })
            .unwrap();
        assert_eq!(
            synced_parent,
            Some(directory.path().join("accounts/claude"))
        );
        assert!(homes.is_released(Provider::Claude, key));

        let direct_key = Uuid::new_v4();
        homes.mark_released(Provider::Codex, direct_key).unwrap();
        homes.mark_released(Provider::Codex, direct_key).unwrap();
        assert!(homes.is_released(Provider::Codex, direct_key));

        let failed_key = Uuid::new_v4();
        let error = homes
            .mark_released_with_sync(Provider::Claude, failed_key, |_, _| {
                Err(io::Error::other("injected sync failure"))
            })
            .unwrap_err();
        assert!(error.to_string().contains("injected sync failure"));

        // Retrying after a sync failure hits AlreadyExists, reopens the regular
        // marker, and must still invoke sync and propagate errors.
        let retry_error = homes
            .mark_released_with_sync(Provider::Claude, failed_key, |_, _| {
                Err(io::Error::other("injected retry sync failure"))
            })
            .unwrap_err();
        assert!(
            retry_error
                .to_string()
                .contains("injected retry sync failure")
        );

        let mut retried_parent = None;
        homes
            .mark_released_with_sync(Provider::Claude, failed_key, |file, parent| {
                file.sync_all()?;
                fs::File::open(parent)?.sync_all()?;
                retried_parent = Some(parent.to_path_buf());
                Ok(())
            })
            .unwrap();
        assert_eq!(
            retried_parent,
            Some(directory.path().join("accounts/claude"))
        );
        assert!(homes.is_released(Provider::Claude, failed_key));
    }
}
