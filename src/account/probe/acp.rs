//! Asking an Agent Client Protocol agent how its sign-in stands, and what
//! it offers, by opening a session and asking nothing of it.
//!
//! `initialize` alone succeeds signed out, so only `session/new` tells: it
//! fails with the protocol's `auth_required` error, or answers with the
//! session's models, reasoning levels and modes. Such a session is saved by
//! the agent like any other, so a provider's probe has to keep it out of the
//! reader's conversations; Antigravity's keeps it in a data directory of its
//! own (see [`probe_antigravity`]).
use std::{
    ffi::{CString, OsStr},
    io,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    time::Duration,
};

use serde_json::{Value, json};
use tokio::{process::Command, time::Instant};

use super::{
    AntigravityProbe, CatalogObservation, Identity, Observed, Probed, Session, UsageSnapshot,
    UsageStatus,
    antigravity_usage::{Quota, ReadError},
};
use crate::{
    account::{
        Account,
        cache::{AntigravitySignIn, Cache},
        status_for,
    },
    agent::antigravity::{SignInAddress, sign_in_address},
    chat::{Model, acp_levels},
    fs_safety::{self, Root},
};

/// ACP's `auth_required` error code.
pub(super) const AUTH_REQUIRED: i64 = -32000;
pub(super) const METHOD_NOT_FOUND: i64 = -32601;
const PROBE_REFUSAL: &str = "cagents is only probing";
/// Where Antigravity keeps the probe's sessions: apart from the conversations
/// `agy` lists, beside the sign-in they share. `agy acp --app-data-dir` takes
/// only a path relative to the account's home, `~/.gemini`.
const ANTIGRAVITY_PROBE_DATA: &str = "antigravity-cli/cagents-probe";

/// What an ACP server's `initialize` reply reported.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Initialized {
    pub capabilities: Value,
    pub version: Option<String>,
}

/// What a session opened for the probe said.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Opened {
    pub signed_in: bool,
    pub session: Option<String>,
    pub catalog: Option<CatalogObservation>,
    /// Antigravity's name for the plan the sign-in is on.
    pub tier: Option<String>,
    /// The version the agent's `initialize` reply names it by.
    pub version: Option<String>,
}

/// The account's home and the `agy acp` that opens a probe's session in it.
async fn antigravity_session(
    account: &Account,
    program: &Path,
    search_path: Option<&OsStr>,
) -> Result<(PathBuf, Command), String> {
    if !account.is_system() {
        super::require_antigravity_account_home(program, search_path).await?;
    }
    let home = account
        .resolved_home()
        .filter(|home| home.is_absolute())
        .ok_or("Antigravity's data directory could not be found")?;
    // A system login may live under a symlink. Resolve that established root
    // before validating the probe-owned subtree; a linked path is already pinned.
    let home = if account.is_system() {
        tokio::fs::canonicalize(&home).await.unwrap_or(home)
    } else {
        home
    };
    let mut command = super::antigravity_command(account, program, search_path)?;
    command
        .args(["acp", "--disable-telemetry", "--app-data-dir"])
        .arg(ANTIGRAVITY_PROBE_DATA);
    Ok((home, command))
}

/// The models a session offers the selected Antigravity sign-in, without
/// asking for its quota.
pub(super) async fn list_antigravity(
    account: &Account,
    program: &Path,
    search_path: Option<&OsStr>,
) -> Result<Option<CatalogObservation>, String> {
    let (home, command) = antigravity_session(account, program, search_path).await?;
    let data = home.join(ANTIGRAVITY_PROBE_DATA);
    let scoped_home = (!account.is_system()).then_some(home.as_path());
    let opened = open_antigravity_in(data, command, scoped_home, || Ok(())).await?;
    Ok(opened.value.catalog)
}

/// Probes the selected Antigravity sign-in. `cache` is the account's entry
/// in the shared record, for the address an earlier probe found.
pub(super) async fn probe_antigravity(
    account: &Account,
    program: &Path,
    search_path: Option<&OsStr>,
    cache: Option<(&Cache, &str)>,
    deadline: Instant,
) -> Result<Probed, String> {
    let (home, command) = antigravity_session(account, program, search_path).await?;
    let scoped = !account.is_system();
    let original_sign_in = {
        let home = home.clone();
        tokio::task::spawn_blocking(move || {
            with_private_sign_in(&home, scoped, AntigravitySignIn::read)
        })
        .await
        .ok()
        .flatten()
        .flatten()
    };
    let data = home.join(ANTIGRAVITY_PROBE_DATA);
    let usage = super::antigravity_command(account, program, search_path)?;
    let probed = probe_antigravity_in(
        data,
        command,
        usage,
        deadline,
        scoped.then_some(home.as_path()),
    )
    .await;
    // A probe follows every sign-in, so the sign-in it made is private by
    // the time anyone is told it worked. Whose it is, its file says.
    let cache = cache.map(|(cache, key)| (cache.clone(), key.to_owned()));
    let named = tokio::task::spawn_blocking(move || {
        let sign_in = with_private_sign_in(&home, scoped, |home| {
            (AntigravitySignIn::read(home), sign_in_address(home))
        });
        let (mut probed, version) = probed?;
        let (stamp, address) = sign_in.unwrap_or((None, SignInAddress::Unread));
        if let Some(antigravity) = &mut probed.antigravity {
            antigravity.sign_in = stamp.filter(|stamp| Some(*stamp) == original_sign_in);
        }
        name_sign_in(&mut probed, version.as_deref(), address, || {
            let (cache, key) = cache?;
            let entry = cache.load(super::now_ms()).remove(&key)?;
            entry.identity?.sign_in_address
        });
        Ok(probed)
    });
    named
        .await
        .map_err(|_| "The probe could not finish".to_owned())?
}

/// Reads something of the sign-in in `home`, an account's own home when
/// `scoped`, once the file is private to its owner.
fn with_private_sign_in<T>(home: &Path, scoped: bool, read: impl FnOnce(&Path) -> T) -> Option<T> {
    let _account = if scoped {
        super::super::registry::authorize_antigravity_probe(home).ok()?
    } else {
        None
    };
    keep_sign_in_private(home);
    Some(read(home))
}

/// Names whose sign-in an Antigravity of `version` answered for, by the
/// address its sign-in file gives or else the `recorded` one, where that is
/// still the account's.
fn name_sign_in(
    probed: &mut Probed,
    version: Option<&str>,
    address: SignInAddress,
    recorded: impl FnOnce() -> Option<String>,
) {
    let signed_out = probed.snapshot.status == UsageStatus::NeedsLogin;
    // An older Antigravity signs in from the desktop keyring, so a file it
    // finds in its home can be another login's.
    let in_keyring = crate::agent::antigravity::keyring_version(version).is_some();
    let address = match address {
        SignInAddress::Given(address) if !in_keyring => Some(address),
        // Someone is signed in, and who can't be told. It may be somebody
        // other than last time.
        SignInAddress::Given(_) | SignInAddress::NotGiven if !signed_out => None,
        // Nobody signed in since the address was recorded, or `agy` is
        // saving the sign-in just now.
        _ => recorded(),
    };
    if address.is_some() || probed.identity.is_some() {
        probed
            .identity
            .get_or_insert_with(Identity::default)
            .sign_in_address = address;
    }
}

/// Keeps the sign-in Antigravity holds in `home`, its `~/.gemini`, for the
/// agents cagents starts readable by its owner alone, as Claude Code's and
/// Codex's are, whatever mode `agy` gave it. Only the file's mode changes,
/// and a link or a file someone else owns is left alone.
fn keep_sign_in_private(home: &Path) {
    use std::os::unix::fs::MetadataExt;
    let path = crate::agent::antigravity::oauth_token(home);
    if std::fs::symlink_metadata(&path)
        .is_ok_and(|metadata| metadata.file_type().is_file() && metadata.mode() & 0o077 != 0)
    {
        // Opened without following a link, its owner checked, then its mode
        // set through that descriptor.
        let _ = crate::secure_file::open_existing_private_file(&path);
    }
}

/// Has the probe's data directory, `data`, read the sign-in the agents
/// cagents starts read. Antigravity looks for its file sign-in only in the
/// data directory it runs with, so without this a probe reports signed out
/// while every conversation is signed in. The sign-in is a link to theirs,
/// `../antigravity-oauth-token`, never a copy: cagents doesn't move
/// credentials, and reads no more of them than whose they are. Anything else
/// in its place, such as a file `agy` saved over the link when it renewed the
/// sign-in, is replaced by the link again; a directory there is left alone.
fn share_sign_in(data: &Root) -> io::Result<()> {
    let link = OsStr::new(super::inputs::ANTIGRAVITY_SIGN_IN);
    let target = Path::new("..").join(super::inputs::ANTIGRAVITY_SIGN_IN);
    if fs_safety::read_link_beneath(data, Path::new(link)).is_ok_and(|found| found == target) {
        return Ok(());
    }
    let staged = c".cagents-probe-sign-in";
    let staged_name = OsStr::from_bytes(staged.to_bytes());
    if let Err(error) = fs_safety::unlink_within(data, staged_name)
        && !error.is_not_found()
    {
        return Err(io::Error::other(error));
    }
    let target = CString::new(target.as_os_str().as_bytes())?;
    // SAFETY: the descriptor is held, with both names live. The new
    // symlink has a single-component name inside the held probe directory.
    if unsafe { libc::symlinkat(target.as_ptr(), data.descriptor(), staged.as_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let published = fs_safety::rename_within(data, staged_name, link).map_err(io::Error::other);
    if published.is_err() {
        let _ = fs_safety::unlink_within(data, staged_name);
    }
    published
}

/// Probes with `command`, an `agy acp` keeping its data in `data`.
///
/// One probe of `data` runs at a time, so none removes another's session
/// while it is open. Whatever the agent saved of a probe's session is
/// removed afterwards, whether the probe finished, failed or was abandoned by
/// its timeout, and again before the next probe, for anything a probe cut
/// short at a moment no cleanup could follow: nothing in `data` is anyone's
/// conversation. The answer comes with the version the agent names itself by.
async fn probe_antigravity_in(
    data: PathBuf,
    command: Command,
    mut usage: Command,
    deadline: Instant,
    scoped_home: Option<&Path>,
) -> Result<(Probed, Option<String>), String> {
    let workspace = data.join("workspace");
    let result = open_antigravity_in(data, command, scoped_home, || Ok(())).await;
    let Observed {
        value: opened,
        observed_at,
    } = result?;
    if !opened.signed_in {
        let probed = signed_out(opened.version.as_deref(), observed_at);
        return Ok((probed, opened.version));
    }
    usage.current_dir(&workspace);
    // Keep time to return the sign-in and catalog if quota stalls, including
    // on a forced refresh that used part of its budget waiting for admission.
    let quota_deadline = deadline
        .checked_sub(Duration::from_secs(1))
        .unwrap_or_else(Instant::now);
    let quota =
        super::antigravity_usage::read(usage, opened.version.as_deref(), quota_deadline).await;
    let version = opened.version.clone();
    Ok((probed(opened, observed_at, quota), version))
}

/// Shared scratch-session exchange. No prompt or quota request goes here.
async fn open_antigravity_in(
    data: PathBuf,
    command: Command,
    scoped_home: Option<&Path>,
    revalidate_launch: impl Fn() -> Result<(), String> + Clone + Send + 'static,
) -> Result<Observed<Opened>, String> {
    let workspace = data.join("workspace");
    // Waited for without blocking a thread, so a probe abandoned by its
    // timeout stops waiting as well, whatever holds the lock.
    let claimed = loop {
        let (data, workspace) = (data.clone(), workspace.clone());
        let scoped_home = scoped_home.map(Path::to_path_buf);
        let revalidate_launch = revalidate_launch.clone();
        let attempt = tokio::task::spawn_blocking(move || {
            let _account = scoped_home
                .as_deref()
                .map(super::super::registry::try_authorize_antigravity_probe)
                .transpose()
                .map_err(super::super::registry::LaunchAccountError::into_io)?;
            revalidate_launch().map_err(std::io::Error::other)?;
            crate::secure_file::prepare_private_directory(&data)?;
            let root = Root::open_local(&data)?;
            let lock = lock_probe_data(&root)?;
            revalidate_launch().map_err(io::Error::other)?;
            forget(&root)?;
            share_sign_in(&root)?;
            crate::secure_file::prepare_private_directory(&workspace)?;
            Ok::<_, io::Error>((root, lock))
        })
        .await
        .map_err(|error| error.to_string())?;
        match attempt {
            Ok(claimed) => break claimed,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                tokio::time::sleep(super::ANTIGRAVITY_LOCK_RETRY).await;
            }
            Err(_) => return Err("Antigravity's probe directory could not be prepared".to_owned()),
        }
    };
    // Declared before the session, so it is dropped after the session's
    // process group is killed.
    let mut claim = Claim(Some(claimed));
    let result = probe_session(command, &workspace).await;
    if let Some(claimed) = claim.0.take() {
        tokio::task::spawn_blocking(move || {
            let unchanged = same_probe_directory(&claimed.0, &data);
            release(claimed);
            unchanged
        })
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())?;
    }
    result
}

fn same_probe_directory(root: &Root, path: &Path) -> io::Result<()> {
    let opened = root.metadata()?;
    let reached = Root::open_local(path)?.metadata()?;
    if (opened.dev(), opened.ino()) == (reached.dev(), reached.ino()) {
        Ok(())
    } else {
        Err(io::Error::other("Antigravity's probe directory changed"))
    }
}

fn lock_probe_data(root: &Root) -> io::Result<crate::instance::OwnedLock> {
    use std::os::unix::fs::PermissionsExt;
    let file = fs_safety::open_or_create_within(root, OsStr::new(PROBE_LOCK), 0o600)
        .map_err(io::Error::other)?;
    let metadata = file.metadata()?;
    // SAFETY: reading this process's effective UID needs no pointer arguments.
    let uid = unsafe { libc::geteuid() };
    if !metadata.is_file() || metadata.uid() != uid || metadata.nlink() != 1 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Antigravity's probe lock is not an owned file",
        ));
    }
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    crate::instance::owned_file_lock(file, libc::LOCK_EX | libc::LOCK_NB)
}

/// The running Antigravity actor's file-backed launch settings. The daemon's
/// own environment and the currently selected UI account are irrelevant.
#[cfg(feature = "host")]
pub struct AntigravitySignInLaunch {
    pub scope: crate::account::scope::LaunchAccountScope,
    pub program: String,
    pub working_directory: PathBuf,
    pub environment: std::collections::BTreeMap<String, String>,
    pub selected_home: Option<PathBuf>,
}

/// A running sign-in check. Dropping this handle abandons the scratch exchange.
#[cfg(feature = "host")]
pub struct AntigravitySignInCheck {
    _cancel: tokio::sync::oneshot::Sender<()>,
}

#[cfg(feature = "host")]
impl AntigravitySignInLaunch {
    pub fn check(
        self: &std::sync::Arc<Self>,
        version: &str,
        finished: impl FnOnce(Result<(), String>) + Send + 'static,
    ) -> Result<AntigravitySignInCheck, String> {
        let launch = std::sync::Arc::clone(self);
        let version = version.to_owned();
        let (cancel, cancelled) = tokio::sync::oneshot::channel();
        std::thread::Builder::new()
            .name("cagents-antigravity-login".into())
            .spawn(move || {
                let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    finished(Err("Antigravity's sign-in check could not start".into()));
                    return;
                };
                let result = launch.executable().and_then(|program| {
                    runtime.block_on(async {
                        tokio::select! {
                            result = verify_antigravity_sign_in(
                                &program, &launch.environment, launch.selected_home.as_deref(), &launch.scope, &version,
                            ) => result,
                            _ = cancelled => Err("Antigravity's sign-in check was cancelled".into()),
                        }
                    })
                });
                // A filesystem operation can still be finishing on a blocking
                // thread. Report the deadline to the chat before joining it.
                finished(result);
            })
            .map_err(|_| "Antigravity's sign-in check could not start")?;
        Ok(AntigravitySignInCheck { _cancel: cancel })
    }

    fn executable(&self) -> Result<PathBuf, String> {
        if self.program.contains('/') {
            return Ok(self.working_directory.join(&self.program));
        }
        let path = self
            .environment
            .get("PATH")
            .map_or(OsStr::new("/usr/bin:/bin"), OsStr::new);
        let path = std::env::join_paths(
            std::env::split_paths(path).map(|dir| self.working_directory.join(dir)),
        )
        .map_err(|_| "Antigravity's launch path could not be verified")?;
        super::find_executable(&self.program, Some(&path))
            .ok_or_else(|| "The running Antigravity executable could not be found".into())
    }
}

/// Confirms the sign-in the running actor will read, using the same account
/// home's private probe store. A successful vendor handshake alone does not
/// confirm sign-in. An actual session must open from that same sign-in file.
#[cfg(feature = "host")]
async fn verify_antigravity_sign_in(
    program: &Path,
    environment: &std::collections::BTreeMap<String, String>,
    selected_home: Option<&Path>,
    scope: &crate::account::scope::LaunchAccountScope,
    running_version: &str,
) -> Result<(), String> {
    use crate::agent::antigravity::{
        FILE_TOKEN_STORAGE, FILE_TOKEN_STORAGE_ON, HOME_OPTION, supports_account_home,
        supports_file_token_storage,
    };
    let home = &scope.canonical_home;
    if scope.provider != crate::agent::Provider::Antigravity
        || environment.get(FILE_TOKEN_STORAGE).map(String::as_str) != Some(FILE_TOKEN_STORAGE_ON)
        || crate::account::credential_overrides(scope.provider)
            .iter()
            .any(|name| environment.contains_key(*name))
        || !supports_file_token_storage(running_version)
        || (selected_home.is_some() && !supports_account_home(running_version))
    {
        return Err("The running Antigravity file sign-in could not be verified".into());
    }
    let mut command = Command::new(program);
    command
        .env_clear()
        // This child runs only a probe. It has no conversation authority.
        .envs(environment.iter().filter(|(name, _)| {
            name.as_str() != crate::agent_execution::AUTHORITY_ENV
                && !crate::agent::is_session_variable(name)
        }))
        .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true");
    if selected_home.is_some() {
        command.arg(HOME_OPTION).arg(home);
    }
    command
        .args([
            "acp",
            "--disable-telemetry",
            "--app-data-dir",
            ANTIGRAVITY_PROBE_DATA,
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .process_group(0);
    let original_home = selected_home
        .map(Path::to_path_buf)
        .or_else(|| {
            environment
                .get("HOME")
                .map(Path::new)
                .filter(|home| home.is_absolute())
                .map(|home| home.join(".gemini"))
        })
        .ok_or("The running Antigravity sign-in directory is unavailable")?;
    let revalidate_home = || {
        scope.revalidate()?;
        if original_home
            .canonicalize()
            .as_ref()
            .is_ok_and(|current| current == home)
        {
            Ok(())
        } else {
            Err("The running Antigravity sign-in directory changed".to_owned())
        }
    };
    revalidate_home()?;
    let sign_in = AntigravitySignIn::read(home)
        .ok_or("Antigravity's account home has no file-backed sign-in")?;
    let data = home.join(ANTIGRAVITY_PROBE_DATA);
    let scoped_home = selected_home.map(|_| home.as_path());
    let launch_scope = scope.clone();
    let opened = tokio::time::timeout(
        super::TIMEOUT,
        open_antigravity_in(data, command, scoped_home, move || {
            launch_scope.revalidate()
        }),
    )
    .await
    .map_err(|_| "Antigravity did not answer the sign-in check")??
    .value;
    revalidate_home()?;
    if AntigravitySignIn::read(home) != Some(sign_in) {
        return Err("Antigravity's sign-in changed while it was being checked".into());
    }
    if !opened.signed_in
        || !opened
            .session
            .as_deref()
            .is_some_and(crate::chat::valid_acp_session_id)
    {
        return Err("Antigravity has not confirmed this sign-in yet".into());
    }
    if opened.version.as_deref() != Some(running_version) {
        return Err("The sign-in check reached a different Antigravity version".into());
    }
    Ok(())
}

/// The lock a probe of a data directory holds there from before it starts
/// the agent until its session is forgotten.
const PROBE_LOCK: &str = ".cagents-probe.lock";

/// The session stores of a probe's data directory, in which Antigravity
/// names every entry after its session: `conversations/<id>.db`,
/// `brain/<id>/`, `annotations/<id>.pbtxt` and `implicit/<id>.pb`.
const SESSION_STORES: [&str; 4] = ["conversations", "brain", "annotations", "implicit"];

/// Removes what the agent saved of any probe's session from the probe's own
/// data directory: nothing anyone will open again. Only entries named after
/// a session are touched, and a link is removed rather than followed.
fn forget(data: &Root) -> io::Result<()> {
    for store in SESSION_STORES {
        let directory = match fs_safety::open_directory_beneath(data, Path::new(store)) {
            Ok(directory) => directory,
            Err(error) if error.is_not_found() => continue,
            Err(error) => return Err(io::Error::other(error)),
        };
        for name in probe_entries(&directory)? {
            let Some(stem) = name
                .to_str()
                .map(|name| name.split('.').next().unwrap_or(name))
            else {
                continue;
            };
            if stem.len() != 36 || uuid::Uuid::parse_str(stem).is_err() {
                continue;
            }
            remove_probe_entry(&directory, &name, 64)?;
        }
    }
    Ok(())
}

fn probe_entries(directory: &Root) -> io::Result<Vec<std::ffi::OsString>> {
    fs_safety::directory_entries_beneath(directory, Path::new(""), 4096).map_err(io::Error::other)
}

fn remove_probe_entry(parent: &Root, name: &OsStr, depth: usize) -> io::Result<()> {
    let Ok(directory) = fs_safety::open_directory_beneath(parent, Path::new(name)) else {
        return fs_safety::unlink_within(parent, name).map_err(io::Error::other);
    };
    if depth == 0 {
        return Err(io::Error::other(
            "Antigravity's probe session is nested too deeply",
        ));
    }
    for entry in probe_entries(&directory)? {
        remove_probe_entry(&directory, &entry, depth - 1)?;
    }
    fs_safety::remove_directory_within(parent, name).map_err(io::Error::other)
}

/// A probe's hold on its data directory: its sessions are forgotten, then
/// the directory is left to the next probe.
type Claimed = (Root, crate::instance::OwnedLock);

fn release((data, lock): Claimed) {
    if let Err(error) = forget(&data) {
        tracing::debug!(%error, "Antigravity probe cleanup did not complete");
    }
    drop(lock);
}

/// Releases a probe's data directory when the probe is dropped before it
/// could: abandoned by its timeout. The removal runs on a blocking thread,
/// since a drop cannot wait for it; without a runtime, the next probe's
/// own sweep removes it.
struct Claim(Option<Claimed>);

impl Drop for Claim {
    fn drop(&mut self) {
        if let Some(claimed) = self.0.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn_blocking(move || release(claimed));
        }
    }
}

fn signed_out(version: Option<&str>, observed_at: u64) -> Probed {
    Probed::state(
        UsageStatus::NeedsLogin,
        &format!(
            "Signed out of Antigravity. {}",
            crate::agent::antigravity::sign_in_advice(version)
        ),
        observed_at,
        None,
    )
}

/// A signed-in account, combining its opened session and quota report.
fn probed(opened: Opened, observed_at: u64, quota: Result<Observed<Quota>, ReadError>) -> Probed {
    // The session independently confirms sign-in and provides the catalog,
    // so a quota that could not be read leaves a working account whose
    // detail says why it has no figures.
    let quota_error = quota.as_ref().err().copied();
    // Older builds may satisfy the ACP session from the keyring while a
    // token file from another login stays on disk.
    let antigravity_quota_complete = quota.as_ref().is_ok_and(|quota| quota.value.complete)
        && opened
            .version
            .as_deref()
            .is_some_and(crate::agent::antigravity::supports_account_home);
    let mut snapshot = match quota {
        Ok(Observed {
            value: quota,
            observed_at,
        }) => {
            // One pool run out leaves the other pools' models; every pool
            // run out leaves none.
            let mut snapshot = UsageSnapshot::state(
                status_for(&quota.windows, quota.exhausted, false),
                "",
                observed_at,
            );
            snapshot.windows = quota.windows;
            snapshot.detail = None;
            // Every allowance is one model pool's, so one with some left is
            // what lets routing choose this login. With every pool run out,
            // the status already says Limited, with each pool's reset.
            snapshot.ordinary_usage_allowed = (!quota.exhausted).then_some(true);
            snapshot
        }
        Err(error) => UsageSnapshot::state(UsageStatus::Ok, error.detail(), observed_at),
    };
    snapshot.plan_display_name = opened.tier.clone();
    Probed {
        // A session opened, so the sign-in works, whoever it belongs to.
        identity: Some(Identity {
            email: None,
            organization: None,
            plan: opened.tier,
            disputed_by: None,
            sign_in_address: None,
        }),
        snapshot,
        plan_metadata: Default::default(),
        antigravity: Some(AntigravityProbe {
            quota_error,
            quota_complete: antigravity_quota_complete,
            catalog: opened.catalog.clone(),
            sign_in: None,
        }),
        catalog: opened.catalog,
        unread_resets: None,
    }
}

/// Spawns `command` in `cwd`, performs the generic ACP `initialize` ->
/// `session/new` (-> optional `session/close`) probe, and cleanly closes the
/// process group.
pub(super) async fn probe_session(
    mut command: Command,
    cwd: &Path,
) -> Result<Observed<Opened>, String> {
    command.current_dir(cwd);
    let mut session = Session::spawn_waiting_for_account(command).await?;
    let result = open_session(&mut session, cwd).await;
    super::after_close(result, session.close()).await
}

/// Sends ACP v1 `initialize` and waits for the reply, refusing any
/// server-initiated requests with `refusal_message`.
pub(super) async fn initialize(
    session: &mut Session,
    refusal_message: &str,
) -> Result<Result<Initialized, Observed<Value>>, String> {
    session
        .send(&json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": 1,
            "clientCapabilities": {"fs": {"readTextFile": false, "writeTextFile": false}, "terminal": false},
            "clientInfo": {"name": "cagents", "title": "cagents", "version": env!("CARGO_PKG_VERSION")},
        }}))
        .await?;
    let initialized = response(session, 1, refusal_message).await?;
    Ok(match initialized.value {
        Ok(result) => Ok(Initialized {
            capabilities: result["agentCapabilities"].clone(),
            version: result["agentInfo"]["version"]
                .as_str()
                .filter(|version| version.len() <= 64)
                .map(str::to_owned),
        }),
        Err(error) => Err(Observed {
            value: error,
            observed_at: initialized.observed_at,
        }),
    })
}

/// `initialize`, then `session/new` in `cwd`, then `session/close` where the
/// agent offers it.
pub(super) async fn open_session(
    session: &mut Session,
    cwd: &Path,
) -> Result<Observed<Opened>, String> {
    let cwd = cwd
        .to_str()
        .ok_or("The probe's directory is not text")?
        .to_owned();
    let Initialized {
        capabilities,
        version,
    } = match initialize(session, PROBE_REFUSAL).await? {
        Ok(initialized) => initialized,
        Err(Observed {
            value: error,
            observed_at,
        }) if error["code"].as_i64() == Some(AUTH_REQUIRED) => {
            return Ok(Observed {
                value: Opened::default(),
                observed_at,
            });
        }
        Err(_) => return Err("The agent refused to start".into()),
    };
    session
        .send(
            &json!({"jsonrpc": "2.0", "id": 2, "method": "session/new", "params": {
                "cwd": cwd, "mcpServers": [],
            }}),
        )
        .await?;
    let created = response(session, 2, PROBE_REFUSAL).await?;
    let opened = match created.value {
        Ok(result) => opened(&result, created.observed_at),
        Err(error) if error["code"].as_i64() == Some(AUTH_REQUIRED) => Opened::default(),
        Err(_) => return Err("The agent could not open a session".into()),
    };
    let opened = Opened { version, ..opened };
    if let Some(id) = &opened.session
        && capabilities["sessionCapabilities"]["close"].is_object()
    {
        session
            .send(
                &json!({"jsonrpc": "2.0", "id": 3, "method": "session/close", "params": {
                    "sessionId": id,
                }}),
            )
            .await?;
        let _ = response(session, 3, PROBE_REFUSAL).await;
    }
    if let Some(id) = &opened.session
        && capabilities["sessionCapabilities"]["delete"].is_object()
    {
        session
            .send(
                &json!({"jsonrpc": "2.0", "id": 4, "method": "session/delete", "params": {
                    "sessionId": id,
                }}),
            )
            .await?;
        let _ = response(session, 4, PROBE_REFUSAL).await;
    }
    Ok(Observed {
        value: opened,
        observed_at: created.observed_at,
    })
}

/// The reply to request `id`, refusing any request of the agent's own,
/// which a probe offers nothing for, and passing over its notifications.
pub(super) async fn response(
    session: &mut Session,
    id: u64,
    refusal_message: &str,
) -> Result<Observed<Result<Value, Value>>, String> {
    loop {
        let frame = session.next().await?;
        if frame.get("method").is_some() {
            if let Some(request) = frame.get("id") {
                session
                    .send(&json!({"jsonrpc": "2.0", "id": request, "error": {
                        "code": METHOD_NOT_FOUND, "message": refusal_message,
                    }}))
                    .await?;
            }
            continue;
        }
        if frame["id"].as_u64() != Some(id) {
            continue;
        }
        let observed_at = super::now_ms();
        let value = match frame.get("error") {
            Some(error) => Err(error.clone()),
            None => Ok(frame["result"].clone()),
        };
        return Ok(Observed { value, observed_at });
    }
}

/// Selects a `select` configOption by standard ACP `category` first, falling
/// back to `id` when no option claims that `category`.
fn select_config_option<'a>(
    options: Option<&'a [Value]>,
    category: &str,
    fallback_ids: &[&str],
) -> Option<&'a Value> {
    let options = options?;
    options
        .iter()
        .find(|option| option["type"] == "select" && option["category"].as_str() == Some(category))
        .or_else(|| {
            options.iter().find(|option| {
                option["type"] == "select"
                    && !matches!(
                        option["category"].as_str(),
                        Some("model" | "thought_level" | "mode")
                    )
                    && option["id"]
                        .as_str()
                        .is_some_and(|id| fallback_ids.contains(&id))
            })
        })
}

/// What a `session/new` reply offers: its config options' models, each with
/// its own reasoning levels, and the defaults it opened with.
pub(super) fn opened(result: &Value, observed_at: u64) -> Opened {
    let options = result["configOptions"].as_array().map(Vec::as_slice);
    let values = |option: &Value| -> Vec<(String, String)> {
        option["options"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|entry| match entry["options"].as_array() {
                Some(grouped) => grouped.iter().collect::<Vec<_>>(),
                None => vec![entry],
            })
            .filter_map(|choice| {
                let value = choice["value"].as_str()?;
                Some((
                    value.to_owned(),
                    choice["name"].as_str().unwrap_or(value).to_owned(),
                ))
            })
            .take(256)
            .collect()
    };
    let reasoning = select_config_option(
        options,
        "thought_level",
        &["thought_level", "effort", "thinking"],
    );
    let levels: Vec<String> = reasoning
        .map(|option| values(option).into_iter().map(|(value, _)| value).collect())
        .unwrap_or_default();
    // agy's combined identifiers, which name every model's own levels.
    let combined: Vec<String> = result["models"]["availableModels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|model| model["modelId"].as_str().map(str::to_owned))
        .take(256)
        .collect();
    let model_source = select_config_option(options, "model", &["model"])
        .map(|option| {
            (
                option["currentValue"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                values(option),
            )
        })
        .or_else(|| {
            let models = result.get("models")?.as_object()?;
            let offered: Vec<(String, String)> = models
                .get("availableModels")?
                .as_array()?
                .iter()
                .filter_map(|model| {
                    let id = model["modelId"].as_str()?;
                    Some((
                        id.to_owned(),
                        model["name"].as_str().unwrap_or(id).to_owned(),
                    ))
                })
                .take(256)
                .collect();
            (!offered.is_empty()).then(|| {
                (
                    models
                        .get("currentModelId")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    offered,
                )
            })
        });
    let catalog = model_source.and_then(|(current, offered)| {
        let named = acp_levels::names_levels(&combined, &levels, |model| {
            offered.iter().any(|(id, _)| id == model)
        });
        // As a conversation reads them: where the combined identifiers do
        // not name a model's levels, only the current model's are known.
        let models = offered
            .into_iter()
            .map(|(id, label)| Model {
                reasoning: if named {
                    acp_levels::joined(&id, &levels, &combined)
                } else if id == current {
                    levels.clone()
                } else {
                    Vec::new()
                },
                id,
                label,
            })
            .collect::<Vec<_>>();
        let mut catalog = super::observed_catalog(models, observed_at)?;
        catalog.catalog.default_model = (!current.is_empty()).then(|| current.clone());
        catalog.reasoning_observed_at = Some(
            catalog
                .models
                .iter()
                .filter(|model| named || model.id == current)
                .map(|model| (model.id.clone(), catalog.observed_at))
                .collect::<std::collections::BTreeMap<_, _>>()
                .into(),
        );
        // A model runs at a level only if it offers one.
        if let (Some(model), Some(level)) = (
            catalog.default_model.clone(),
            reasoning.and_then(|option| option["currentValue"].as_str()),
        ) && catalog.models.iter().any(|offered| {
            offered.id == model && offered.reasoning.iter().any(|known| known == level)
        }) {
            catalog
                .catalog
                .reasoning_defaults
                .insert(model, level.to_owned());
        }
        Some(catalog)
    });
    Opened {
        signed_in: true,
        session: result["sessionId"].as_str().map(str::to_owned),
        catalog,
        tier: result["_meta"]["antigravity"]["tier"]["name"]
            .as_str()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned),
        version: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Routing may choose a login with some pool left. One with every pool
    /// run out is Limited, as Antigravity reports it, not one that may not
    /// use its plan at all.
    #[test]
    fn a_pool_with_some_left_lets_routing_choose_the_login() {
        let opened = || Opened {
            signed_in: true,
            session: None,
            catalog: None,
            tier: None,
            version: None,
        };
        let pool = |used: f32| crate::account::UsageWindow {
            key: "agy:Gemini Models:gemini-5h".into(),
            kind: crate::account::WindowKind::Scoped,
            label: "Gemini Models · 5-hour".into(),
            used,
            resets_at: None,
            span_secs: Some(18_000),
            binding: false,
        };
        let read = |used: f32, exhausted: bool| {
            probed(
                opened(),
                1,
                Ok(Observed {
                    value: Quota {
                        windows: vec![pool(used)],
                        exhausted,
                        complete: true,
                    },
                    observed_at: 1,
                }),
            )
            .snapshot
        };
        let some_left = read(0.4, false);
        assert_eq!(some_left.ordinary_usage_allowed, Some(true));
        assert!(crate::account::routing::available(&some_left, 1));
        let run_out = read(1.0, true);
        assert_eq!(run_out.status, UsageStatus::Limited);
        assert_eq!(run_out.ordinary_usage_allowed, None);
        assert!(!crate::account::routing::available(&run_out, 1));
    }

    #[test]
    fn a_session_lists_its_models_levels_defaults_and_tier() {
        let opened = opened(
            &json!({
                "sessionId": "5eb802bd-a4cd-45e4-95df-8a58b97d9c8c",
                "configOptions": [
                    {"id": "model", "category": "model", "type": "select", "currentValue": "gemini-4-neon",
                     "options": [{"value": "gemini-4-neon", "name": "Gemini 4 Neon"},
                                 {"value": "gemini-3.8-flash", "name": "Gemini 3.8 Flash"}]},
                    {"id": "thought_level", "category": "thought_level", "type": "select", "currentValue": "high",
                     "options": [{"value": "low", "name": "Low"}, {"value": "high", "name": "High"}]},
                    {"id": "mode", "category": "mode", "type": "select", "currentValue": "default",
                     "options": [{"value": "default", "name": "Default"}]}],
                "models": {"currentModelId": "gemini-4-neon-high", "availableModels": [
                    {"modelId": "gemini-4-neon-low"}, {"modelId": "gemini-4-neon-high"},
                    {"modelId": "gemini-3.8-flash-low"}, {"modelId": "gpt-oss-120b-medium"}]},
                "_meta": {"antigravity": {"tier": {"name": "Google AI Pro", "id": "g1-pro-tier"}}},
            }),
            42,
        );
        assert!(opened.signed_in);
        assert_eq!(
            opened.session.as_deref(),
            Some("5eb802bd-a4cd-45e4-95df-8a58b97d9c8c")
        );
        assert_eq!(opened.tier.as_deref(), Some("Google AI Pro"));
        let catalog = opened.catalog.unwrap();
        assert_eq!(
            catalog
                .models
                .iter()
                .map(|model| (model.id.as_str(), model.label.as_str()))
                .collect::<Vec<_>>(),
            [
                ("gemini-4-neon", "Gemini 4 Neon"),
                ("gemini-3.8-flash", "Gemini 3.8 Flash")
            ]
        );
        // Each model has its own levels, not the current model's.
        assert_eq!(catalog.models[0].reasoning, ["low", "high"]);
        assert_eq!(catalog.models[1].reasoning, ["low"]);
        assert_eq!(catalog.default_model.as_deref(), Some("gemini-4-neon"));
        assert_eq!(catalog.default_effort(None), Some("high"));
        assert_eq!(
            *catalog.reasoning_observed_at.unwrap(),
            std::collections::BTreeMap::from([
                ("gemini-3.8-flash".into(), 42),
                ("gemini-4-neon".into(), 42),
            ])
        );
    }

    #[test]
    fn account_probe_commands_keep_the_selected_home_through_the_subcommand() {
        let provider = crate::agent::Provider::Antigravity;
        let account = Account::managed(
            provider,
            uuid::Uuid::new_v4(),
            "/account with spaces".into(),
        );
        for args in [
            &["acp", "--disable-telemetry"][..],
            &["--print", "/usage"][..],
        ] {
            let mut command =
                super::super::antigravity_command(&account, Path::new("/tools/agy"), None).unwrap();
            command.args(args);
            let argv = command.as_std().get_args().collect::<Vec<_>>();
            assert_eq!(&argv[..2], ["--gemini_dir", "/account with spaces"]);
            assert!(argv[2..].iter().copied().eq(args.iter().map(OsStr::new)));
        }
        let mut command = super::super::antigravity_command(
            &Account::system(provider),
            Path::new("/tools/agy"),
            None,
        )
        .unwrap();
        command.arg("acp");
        assert_eq!(command.as_std().get_args().collect::<Vec<_>>(), ["acp"]);
    }

    #[test]
    fn cleanup_skips_a_store_linked_to_conversation_history() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("probe");
        let history = root.path().join("history");
        std::fs::create_dir(&history).unwrap();
        std::fs::create_dir(&data).unwrap();
        let file = history.join(format!("{}.db", uuid::Uuid::new_v4()));
        std::fs::write(&file, "saved conversation").unwrap();
        std::os::unix::fs::symlink(&history, data.join("conversations")).unwrap();
        assert!(forget(&Root::open_local(&data).unwrap()).is_err());
        assert!(file.exists());
    }

    #[test]
    fn cleanup_uses_the_scratch_directory_held_by_its_lock() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("probe");
        let retired = root.path().join("retired-probe");
        let conversation = format!("conversations/{}.db", uuid::Uuid::new_v4());
        std::fs::create_dir_all(data.join("conversations")).unwrap();
        std::fs::write(data.join(&conversation), b"old fixture").unwrap();
        let held = Root::open_local(&data).unwrap();
        let lock = lock_probe_data(&held).unwrap();

        std::fs::rename(&data, &retired).unwrap();
        std::fs::create_dir_all(data.join("conversations")).unwrap();
        std::fs::write(data.join(&conversation), b"new fixture").unwrap();
        assert!(same_probe_directory(&held, &data).is_err());
        release((held, lock));
        assert!(!retired.join(&conversation).exists());
        assert_eq!(
            std::fs::read(data.join(conversation)).unwrap(),
            b"new fixture"
        );
    }

    #[test]
    fn antigravity_s_file_sign_in_is_kept_private_to_its_owner() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        // No sign-in yet: nothing to do, and nothing made.
        keep_sign_in_private(home.path());
        let path = crate::agent::antigravity::oauth_token(home.path());
        assert!(!path.exists());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"{}").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        keep_sign_in_private(home.path());
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(std::fs::read(&path).unwrap(), b"{}");
        // A link in its place is not followed.
        let target = home.path().join("elsewhere");
        std::fs::write(&target, b"").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        keep_sign_in_private(home.path());
        let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644);
    }

    #[test]
    fn the_probe_reads_the_sign_in_its_agents_read() {
        let home = tempfile::tempdir().unwrap();
        let data = home.path().join(ANTIGRAVITY_PROBE_DATA);
        std::fs::create_dir_all(&data).unwrap();
        let sign_in = crate::agent::antigravity::oauth_token(home.path());
        let shared = data.join(super::super::inputs::ANTIGRAVITY_SIGN_IN);
        let data = Root::open_local(&data).unwrap();
        let reads = |expected: &[u8]| {
            assert!(std::fs::symlink_metadata(&shared).unwrap().is_symlink());
            assert_eq!(std::fs::read(&shared).unwrap(), expected);
        };
        // Before any sign-in, it is linked to where one will be.
        share_sign_in(&data).unwrap();
        assert!(!shared.exists());
        std::fs::write(&sign_in, b"first").unwrap();
        reads(b"first");
        // A sign-in renewed later is the one it reads.
        std::fs::write(&sign_in, b"renewed").unwrap();
        share_sign_in(&data).unwrap();
        reads(b"renewed");
        // One the agent saved over the link is replaced by the link again,
        // and the agents' own sign-in is left as it was.
        std::fs::remove_file(&shared).unwrap();
        std::fs::write(&shared, b"saved by the probe").unwrap();
        share_sign_in(&data).unwrap();
        reads(b"renewed");
        // So is a link that leads elsewhere.
        std::fs::remove_file(&shared).unwrap();
        std::os::unix::fs::symlink(home.path().join("elsewhere"), &shared).unwrap();
        share_sign_in(&data).unwrap();
        reads(b"renewed");
        // A directory in its place is not anyone's sign-in to remove.
        std::fs::remove_file(&shared).unwrap();
        std::fs::create_dir(&shared).unwrap();
        assert!(share_sign_in(&data).is_err());
        assert!(shared.is_dir());
    }

    #[test]
    fn a_sign_in_is_named_by_its_file_or_else_by_who_it_last_was() {
        let recorded = || Some("before@example.test".to_owned());
        let given = || SignInAddress::Given("me@example.test".into());
        let named = |mut probed: Probed, version, address| {
            name_sign_in(&mut probed, version, address, recorded);
            let identity = probed.identity?;
            // An address names the login, and never stands for one.
            assert_eq!(identity.email, None);
            identity.sign_in_address
        };
        let signed_in = || {
            let opened = Opened {
                signed_in: true,
                ..Opened::default()
            };
            probed(opened, 7, Err(ReadError::Unreadable))
        };
        let current = Some("1.6.7");
        let (me, before) = (Some("me@example.test".to_owned()), recorded());

        assert_eq!(named(signed_in(), current, given()), me);
        // Mid-write, the last one stands. A whole file that names nobody, as
        // an older `agy` writes, can be someone else's.
        assert_eq!(named(signed_in(), current, SignInAddress::Unread), before);
        assert_eq!(named(signed_in(), current, SignInAddress::NotGiven), None);
        // Signed out, the file says who it was, or else the record does.
        assert_eq!(named(signed_out(current, 7), current, given()), me);
        for address in [SignInAddress::Unread, SignInAddress::NotGiven] {
            assert_eq!(named(signed_out(current, 7), current, address), before);
        }
        // One that signs in from the keyring has no say in the file.
        let keyring = Some("1.5.15");
        assert_eq!(named(signed_in(), keyring, given()), None);
        assert_eq!(named(signed_out(keyring, 7), keyring, given()), before);

        // With no address known, the answer is what it always was.
        let mut unknown = signed_out(current, 7);
        name_sign_in(&mut unknown, current, SignInAddress::Unread, || None);
        assert_eq!(unknown.identity, None);
        let mut unknown = signed_in();
        name_sign_in(&mut unknown, current, SignInAddress::Unread, || None);
        assert_eq!(unknown.identity, Some(Identity::default()));
    }

    #[test]
    fn a_signed_out_agent_asks_for_sign_in() {
        let current = signed_out(None, 7);
        assert_eq!(current.snapshot.status, UsageStatus::NeedsLogin);
        assert!(current.identity.is_none());
        // The sign-in it asks for is the one its agents read, apart from
        // the desktop keyring, unless the agent is too old to keep it so.
        let detail = current.snapshot.detail.unwrap();
        assert!(
            detail.starts_with("Signed out of Antigravity. "),
            "{detail}"
        );
        assert!(detail.contains("not the desktop keyring"), "{detail}");
        let outdated = signed_out(Some("1.5.15"), 7);
        let detail = outdated.snapshot.detail.unwrap();
        assert!(detail.contains("agy update"), "{detail}");
    }

    #[test]
    fn only_the_probe_s_session_files_are_forgotten() {
        let data = tempfile::tempdir().unwrap();
        let id = "5eb802bd-a4cd-45e4-95df-8a58b97d9c8c";
        let at = |path: &str| data.path().join(path);
        for directory in ["conversations", "annotations", "implicit", "workspace"] {
            std::fs::create_dir_all(at(directory)).unwrap();
        }
        std::fs::create_dir_all(at(&format!("brain/{id}/nested"))).unwrap();
        for file in [
            format!("conversations/{id}.db"),
            format!("conversations/{id}.db-wal"),
            format!("annotations/{id}.pbtxt"),
            format!("implicit/{id}.pb"),
            "conversations/other.db".into(),
            "workspace/note".into(),
            "settings.json".into(),
        ] {
            std::fs::write(at(&file), b"").unwrap();
        }
        // A link named like a session is removed, not followed.
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("kept"), b"").unwrap();
        std::os::unix::fs::symlink(
            outside.path(),
            at("brain/0ab4e7b5-91eb-4a02-981a-0190827ccaa1"),
        )
        .unwrap();
        forget(&Root::open_local(data.path()).unwrap()).unwrap();
        let left = |directory: &str| {
            let mut names = std::fs::read_dir(at(directory))
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect::<Vec<_>>();
            names.sort();
            names
        };
        assert_eq!(left("conversations"), ["other.db"]);
        assert!(left("brain").is_empty());
        assert!(left("annotations").is_empty());
        assert!(left("implicit").is_empty());
        assert_eq!(left("workspace"), ["note"]);
        assert!(at("settings.json").exists());
        assert!(outside.path().join("kept").exists());
    }

    /// The fake ACP agent, as `agy`, with its own home and state.
    struct Agent {
        directory: tempfile::TempDir,
        program: PathBuf,
    }

    impl Agent {
        fn new() -> Self {
            use std::os::unix::fs::PermissionsExt;
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path();
            std::fs::write(root.join(".cagents-fixture-root"), "").unwrap();
            std::fs::create_dir(root.join("scripts")).unwrap();
            std::fs::write(
                root.join("scripts/fixture_home.py"),
                include_str!("../../../scripts/fixture_home.py"),
            )
            .unwrap();
            let program = directory.path().join("agy");
            std::fs::write(
                &program,
                include_str!("../../../tests/fixtures/fake-acp-agent.py"),
            )
            .unwrap();
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
            std::fs::create_dir_all(directory.path().join("state")).unwrap();
            Self { directory, program }
        }

        fn data(&self) -> PathBuf {
            self.directory
                .path()
                .join(".gemini")
                .join(ANTIGRAVITY_PROBE_DATA)
        }

        fn mark(&self, name: &str) {
            std::fs::write(self.directory.path().join("state").join(name), b"").unwrap();
        }

        fn command(&self) -> Command {
            let mut command = Command::new(&self.program);
            command
                .env("HOME", self.directory.path())
                .env("XDG_CONFIG_HOME", self.directory.path().join("config"))
                .env("FAKE_ACP_SHAPE", "agy")
                .env("FAKE_ACP_VERSION", "1.5.18")
                .env("FAKE_ACP_STATE", self.directory.path().join("state"))
                .current_dir(self.directory.path())
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true)
                .process_group(0);
            command
        }

        async fn probe(&self) -> Result<Probed, String> {
            self.probe_before(Instant::now() + super::super::TIMEOUT)
                .await
        }

        async fn probe_before(&self, deadline: Instant) -> Result<Probed, String> {
            let mut command = self.command();
            command
                .args(["acp", "--disable-telemetry", "--app-data-dir"])
                .arg(ANTIGRAVITY_PROBE_DATA);
            let (probed, version) =
                probe_antigravity_in(self.data(), command, self.command(), deadline, None).await?;
            assert_eq!(version.as_deref(), Some("1.5.18"));
            Ok(probed)
        }

        /// The session files left in the probe's data directory.
        fn sessions(&self) -> Vec<PathBuf> {
            SESSION_STORES
                .iter()
                .filter_map(|store| std::fs::read_dir(self.data().join(store)).ok())
                .flatten()
                .map(|entry| entry.unwrap().path())
                .collect()
        }
    }

    #[tokio::test]
    async fn a_probe_names_the_sign_in_it_found_and_keeps_its_name_signed_out() {
        use crate::account::{AccountHome, cache::Entry};
        use std::os::unix::fs::PermissionsExt;
        let agent = Agent::new();
        let root = agent.directory.path();
        // `agy` as an account's launch finds it, which passes no fixture
        // settings of its own.
        let program = root.join("launcher");
        std::fs::write(
            &program,
            format!(
                "#!/bin/sh\nexport HOME='{root}' XDG_CONFIG_HOME='{root}/config' FAKE_ACP_SHAPE=agy FAKE_ACP_STATE='{root}/state'\nexec '{program}' \"$@\"\n",
                root = root.display(),
                program = agent.program.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        let account = Account {
            provider: crate::agent::Provider::Antigravity,
            home: AccountHome::SystemAt {
                path: root.join(".gemini"),
            },
        };
        let cache = Cache::at(root.join("cache"));
        let key = account.cache_key().unwrap();
        let probe = async || {
            let deadline = Instant::now() + super::super::TIMEOUT;
            let probed = probe_antigravity(
                &account,
                &program,
                None,
                Some((&cache, key.as_str())),
                deadline,
            )
            .await
            .unwrap();
            cache
                .store_account(
                    &account,
                    Entry {
                        identity: probed.identity.clone(),
                        snapshot: probed.snapshot.clone(),
                        inventory_observed_at: None,
                    },
                )
                .unwrap();
            let address = probed
                .identity
                .and_then(|identity| identity.address().map(str::to_owned));
            (probed.snapshot.status, address)
        };
        let sign_in = crate::agent::antigravity::oauth_token(&root.join(".gemini"));
        std::fs::create_dir_all(sign_in.parent().unwrap()).unwrap();
        let signed_in_as = |address: &str| {
            let contents = format!(r#"{{"id_token_email":"{address}","token":{{}}}}"#);
            std::fs::write(&sign_in, contents).unwrap();
        };
        signed_in_as("me@example.test");
        let (status, address) = probe().await;
        assert_ne!(status, UsageStatus::NeedsLogin);
        assert_eq!(address.as_deref(), Some("me@example.test"));

        agent.mark("signed-out");
        std::fs::remove_file(&sign_in).unwrap();
        let (status, address) = probe().await;
        assert_eq!(status, UsageStatus::NeedsLogin);
        assert_eq!(address.as_deref(), Some("me@example.test"));

        // Somebody else signs in to the same home.
        std::fs::remove_file(root.join("state/signed-out")).unwrap();
        signed_in_as("you@example.test");
        let (status, address) = probe().await;
        assert_ne!(status, UsageStatus::NeedsLogin);
        assert_eq!(address.as_deref(), Some("you@example.test"));
    }

    #[tokio::test]
    async fn a_stalled_quota_read_preserves_sign_in_before_the_refresh_deadline() {
        let agent = Agent::new();
        agent.mark("quota-hangs");
        // A forced refresh can reach the probe with most of its time spent.
        let deadline = Instant::now() + Duration::from_secs(4);
        let signed_in = tokio::time::timeout_at(deadline, agent.probe_before(deadline))
            .await
            .expect("quota gave back the remaining time")
            .unwrap();
        assert_eq!(signed_in.snapshot.status, UsageStatus::Ok);
        assert!(signed_in.snapshot.windows.is_empty());
        assert_eq!(
            signed_in.snapshot.detail.as_deref(),
            Some("Antigravity took too long to report its usage limits.")
        );
        assert_eq!(
            signed_in.snapshot.plan_display_name.as_deref(),
            Some("Google AI Pro")
        );
        assert!(signed_in.catalog.is_some());
        assert!(super::super::confirms_login(
            signed_in.identity.as_ref(),
            signed_in.snapshot.status
        ));
    }

    #[tokio::test]
    async fn a_probe_reads_model_levels_and_quota_and_leaves_no_session_behind() {
        let agent = Agent::new();
        // What an earlier probe, cut short, left.
        let stale = agent
            .data()
            .join("conversations/16a9c3a8-8d41-4d2e-9a1c-8b8e2b0f7c11.db");
        std::fs::create_dir_all(stale.parent().unwrap()).unwrap();
        std::fs::write(&stale, b"").unwrap();
        let outcome = agent.probe().await.unwrap().into_outcome();
        // Remote probes send this JSON value in a binary device-service reply.
        use crate::device_service::Reply;
        let reply = Reply::AccountProbe(serde_json::to_value(&outcome).unwrap());
        let bytes = postcard::to_allocvec(&reply).unwrap();
        let Reply::AccountProbe(json) = postcard::from_bytes(&bytes).unwrap() else {
            panic!("expected an account probe reply");
        };
        let decoded = serde_json::from_value(json).unwrap();
        assert_eq!(outcome, decoded);
        let super::super::Outcome::Answered {
            identity,
            snapshot,
            catalog,
        } = decoded
        else {
            panic!("expected a quota observation");
        };
        assert!(identity.is_some());
        assert_eq!(snapshot.status, UsageStatus::Warning);
        assert_eq!(snapshot.windows.len(), 4);
        assert_eq!(snapshot.detail, None);
        // Model-pool windows alone still let routing choose this login.
        assert!(crate::account::routing::available(
            &snapshot,
            snapshot.observed_at
        ));
        let remaining = crate::account::info::RemainingWindow::of(&snapshot, snapshot.observed_at);
        assert_eq!(remaining[0].window.span_secs, Some(5 * 3600));
        assert!((remaining[0].remaining_fraction - 0.65).abs() < 0.0001);
        assert!(remaining.iter().all(|row| {
            row.window.kind == crate::account::WindowKind::Scoped
                && row.window.resets_at.is_some()
                && !row.reset_elapsed
        }));
        assert_eq!(snapshot.plan_display_name.as_deref(), Some("Google AI Pro"));
        // Each model with its own levels, as the fixture's agy offers them.
        let catalog = catalog.unwrap();
        let levels = catalog
            .models
            .iter()
            .map(|model| (model.id.as_str(), model.reasoning.join(" ")))
            .collect::<Vec<_>>();
        assert_eq!(
            levels,
            [
                ("gemini-3.8-flash", "low medium high".to_owned()),
                ("gemini-4-neon", "low medium high xhigh".to_owned()),
                ("gemini-pro-orchestrator-neon", String::new()),
                ("gpt-oss-120b-medium", String::new()),
            ]
        );
        assert_eq!(agent.sessions(), Vec::<PathBuf>::new());

        agent.mark("quota-unavailable");
        let unavailable = agent.probe().await.unwrap();
        assert_eq!(unavailable.snapshot.status, UsageStatus::Ok);
        assert!(unavailable.identity.is_some());
        assert!(unavailable.catalog.is_some());
        assert!(unavailable.snapshot.windows.is_empty());
        assert_eq!(
            unavailable.antigravity.unwrap().quota_error,
            Some(ReadError::NoQuota)
        );
        // Quota it could not read is no evidence of an allowance.
        assert_eq!(unavailable.snapshot.ordinary_usage_allowed, None);
        assert_eq!(
            unavailable.snapshot.detail.as_deref(),
            Some("Antigravity didn't return any usage limits for this account.")
        );

        agent.mark("signed-out");
        let signed_out = agent.probe().await.unwrap();
        assert_eq!(signed_out.snapshot.status, UsageStatus::NeedsLogin);
        assert!(signed_out.identity.is_none());
    }

    #[tokio::test]
    async fn a_probe_abandoned_by_its_timeout_leaves_no_session_behind() {
        let agent = Agent::new();
        agent.mark("hang-probe");
        let mut probe = Box::pin(agent.probe());
        // Abandon it once the agent has saved all four entries of the
        // session it will not answer for.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while agent.sessions().len() < SESSION_STORES.len() {
            assert!(
                std::time::Instant::now() < deadline,
                "the agent saved no session"
            );
            tokio::select! {
                result = &mut probe => panic!("the hung probe answered: {:?}", result.err()),
                () = tokio::time::sleep(std::time::Duration::from_millis(50)) => {}
            }
        }
        drop(probe);
        // The removal runs on a blocking thread once the probe is dropped.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !agent.sessions().is_empty() && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert_eq!(agent.sessions(), Vec::<PathBuf>::new());
    }

    /// A second probe, such as a sign-in's check beside the account's own,
    /// waits for the first rather than sweeping away its open session.
    #[tokio::test]
    async fn a_probe_waits_for_another_rather_than_removing_its_session() {
        let agent = Agent::new();
        agent.mark("hang-probe");
        let agent = std::sync::Arc::new(agent);
        let mut first = Box::pin(agent.probe());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while agent.sessions().len() < SESSION_STORES.len() {
            assert!(
                std::time::Instant::now() < deadline,
                "the agent saved no session"
            );
            tokio::select! {
                result = &mut first => panic!("the hung probe answered: {:?}", result.err()),
                () = tokio::time::sleep(std::time::Duration::from_millis(50)) => {}
            }
        }
        let second_agent = agent.clone();
        let mut second = tokio::spawn(async move { second_agent.probe().await });
        tokio::select! {
            _ = &mut second => panic!("the second probe did not wait"),
            () = tokio::time::sleep(std::time::Duration::from_millis(500)) => {}
        }
        assert_eq!(agent.sessions().len(), SESSION_STORES.len());
        // The first gives up; the second then runs, and leaves nothing.
        std::fs::remove_file(agent.directory.path().join("state/hang-probe")).unwrap();
        drop(first);
        let probed = tokio::time::timeout(std::time::Duration::from_secs(10), second)
            .await
            .expect("the second probe finished")
            .unwrap()
            .unwrap();
        assert_eq!(probed.snapshot.status, UsageStatus::Warning);
        assert_eq!(agent.sessions(), Vec::<PathBuf>::new());
    }

    #[test]
    fn generic_opened_parses_category_and_id_fallback_config_options() {
        // Provider with `id: "effort"` and `category: "thought_level"` (OpenCode)
        // and `id: "thinking"` without `category` (fallback).
        for (reasoning_option, expected_default) in [
            (
                json!({"id": "effort", "category": "thought_level", "type": "select",
                       "currentValue": "medium",
                       "options": [{"value": "low", "name": "Low"}, {"value": "medium", "name": "Medium"}]}),
                "medium",
            ),
            (
                json!({"id": "thinking", "type": "select",
                       "currentValue": "high",
                       "options": [{"value": "low", "name": "Low"}, {"value": "high", "name": "High"}]}),
                "high",
            ),
        ] {
            let result = opened(
                &json!({
                    "sessionId": "session-1",
                    "configOptions": [
                        {"id": "model", "category": "model", "type": "select", "currentValue": "prov/a",
                         "options": [
                             {"value": "prov/a", "name": "Model A"},
                             {"value": "prov/b", "name": "Model B"}
                         ]},
                        reasoning_option,
                    ]
                }),
                100,
            );
            assert!(result.signed_in);
            let catalog = result.catalog.unwrap();
            assert_eq!(catalog.default_model.as_deref(), Some("prov/a"));
            assert_eq!(catalog.default_effort(None), Some(expected_default));
            assert_eq!(catalog.models[0].reasoning.len(), 2);
            assert!(catalog.models[1].reasoning.is_empty());
        }

        // Legacy `models` fallback when `configOptions` omits a model select.
        let legacy = opened(
            &json!({
                "sessionId": "session-legacy",
                "models": {
                    "currentModelId": "m-default",
                    "availableModels": [
                        {"modelId": "m-default", "name": "Default Model"},
                        {"modelId": "m-other", "name": "Other Model"}
                    ]
                }
            }),
            200,
        );
        let catalog = legacy.catalog.unwrap();
        assert_eq!(catalog.default_model.as_deref(), Some("m-default"));
        assert_eq!(catalog.models.len(), 2);
    }

    #[tokio::test]
    async fn generic_probe_session_opens_and_closes_an_acp_agent() {
        let agent = Agent::new();
        let mut command = agent.command();
        command.args(["acp", "--disable-telemetry"]);
        let opened = probe_session(command, agent.directory.path())
            .await
            .unwrap()
            .value;
        assert!(opened.signed_in);
        assert_eq!(opened.version.as_deref(), Some("1.5.18"));
        assert!(opened.session.is_some());
        let catalog = opened.catalog.unwrap();
        assert!(!catalog.models.is_empty());
    }
}
