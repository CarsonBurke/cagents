//! The `PATH` a daemon adopts from its user's login shell, and a window opened
//! from the application menu, or on macOS from the Dock or Finder.
//!
//! Whatever starts the daemon hands it its own `PATH`, which is often not the
//! one a terminal sees. sshd runs a command, such as a device
//! window's `cagents daemon bridge`, without the login startup files an
//! interactive SSH session reads. A window started by a desktop launcher, or
//! by a session whose login shell is not POSIX, such as fish, carries what the
//! display manager set, which commonly lacks `~/.local/bin` and the other
//! directories installers add in login files. macOS starts applications and
//! login items with the system directories alone, so nothing Homebrew installs
//! is found there, `gh` included. The daemon reads the login
//! shell once for its inherited environment, including for terminals. Native
//! provider discovery also reads interactive startup and can be refreshed
//! while the daemon is running.

use std::{
    collections::HashSet,
    ffi::{OsStr, OsString},
    io::{self, Read, Write},
    os::{
        fd::AsRawFd,
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, PermissionsExt},
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{
    MAX_SHELL_OUTPUT, SCRUBBED_ENVIRONMENT, SHELL_PATH_COMMAND, SHELL_SCRUBBED_ENVIRONMENT,
    SHELL_TIMEOUT, path_from_output,
};

/// What a login shell is not told, so that startup files guarded on them stay
/// out of the way: an automatic `tmux attach` for SSH logins, or the common
/// `[ "$XDG_VTNR" = 1 ] && exec sway` that starts a compositor from a login on
/// the first virtual terminal, which a daemon started inside that session
/// would otherwise satisfy, its display variables being scrubbed.
pub(crate) const LOGIN_SESSION_ENVIRONMENT: &[&str] = &[
    "SSH_CONNECTION",
    "SSH_CLIENT",
    "SSH_TTY",
    "XDG_VTNR",
    "XDG_SEAT",
    "XDG_SESSION_ID",
    "XDG_SESSION_TYPE",
    "XDG_SESSION_CLASS",
];

/// Terminal-emulator integration variables that startup files inspect to inject
/// shell hooks or terminal-specific setup. Scrubbed from the non-interactive
/// `PATH` probe while leaving `TERM`, `TMUX`, `STY` and `ZELLIJ` intact.
pub(super) const TERMINAL_INTEGRATION_ENVIRONMENT: &[&str] = &[
    "VTE_VERSION",
    "KITTY_WINDOW_ID",
    "KITTY_PID",
    "KITTY_LISTEN_ON",
    "KITTY_INSTALLATION_DIR",
    "KITTY_SHELL_INTEGRATION",
    "WEZTERM_EXECUTABLE",
    "WEZTERM_EXECUTABLE_DIR",
    "WEZTERM_PANE",
    "WEZTERM_UNIX_SOCKET",
    "WEZTERM_CONFIG_FILE",
    "WEZTERM_CONFIG_DIR",
    "KONSOLE_VERSION",
    "KONSOLE_DBUS_SERVICE",
    "KONSOLE_DBUS_SESSION",
    "KONSOLE_DBUS_WINDOW",
    "KONSOLE_PROFILE_NAME",
    "GHOSTTY_RESOURCES_DIR",
    "GHOSTTY_BIN_DIR",
    "GHOSTTY_SHELL_FEATURES",
    "ALACRITTY_SOCKET",
    "ALACRITTY_LOG",
    "ALACRITTY_WINDOW_ID",
    "ITERM_SESSION_ID",
    "ITERM_PROFILE",
    "LC_TERMINAL",
    "LC_TERMINAL_VERSION",
    "TERM_PROGRAM",
    "TERM_PROGRAM_VERSION",
    "TERM_SESSION_ID",
    "TERMINAL_EMULATOR",
    "VSCODE_INJECTION",
    "VSCODE_SHELL_INTEGRATION",
];

const CACHE_FILE_NAME: &str = "login-path-v1.json";
const CACHE_VERSION: u32 = 1;
const CACHE_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_CLOCK_SKEW_SECS: u64 = 60;
const MAX_CACHE_FILE_BYTES: u64 = (MAX_SHELL_OUTPUT as u64) + 64 * 1024;
const MAX_DIR_SCAN: usize = 4096;
const MAX_DIR_ENTRIES: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct CachedLoginPath {
    version: u32,
    fingerprint: String,
    path_dir_presence: String,
    created_at_unix_secs: u64,
    login_path: String,
}

struct PendingCacheWrite {
    path: PathBuf,
    entry: CachedLoginPath,
}

static PENDING_CACHE_WRITE: std::sync::Mutex<Option<PendingCacheWrite>> =
    std::sync::Mutex::new(None);

/// Set once a daemon has read the login shell, so that what it starts, such as
/// a daemon started in its terminals, does not read it again: the `PATH` they
/// inherit already holds the answer. A launcher whose `PATH` is deliberately
/// complete, such as a test's private daemon, sets it to skip startup adoption.
pub const ADOPTED_ENV: &str = "CAGENTS_LOGIN_PATH_ADOPTED";

#[cfg(target_os = "linux")]
static DAEMON_LAUNCHER_PATH: std::sync::OnceLock<Option<OsString>> = std::sync::OnceLock::new();

/// The `PATH` a window opened by a launcher gave itself, for a daemon started
/// from it, by whichever process. See [`launched_with`].
const WINDOW_PATH_ENV: &str = "CAGENTS_WINDOW_PATH";

/// The `PATH` that window had been given, empty if none.
const WINDOW_LAUNCHER_PATH_ENV: &str = "CAGENTS_WINDOW_LAUNCHER_PATH";

/// Set by the application menu's entries, in `packaging`, `install.sh` and
/// `scripts/package-linux.sh`. A variable rather than an argument, so that an
/// entry can start a version that doesn't know it, as during an update.
const FROM_MENU_ENV: &str = "CAGENTS_FROM_MENU";

/// The directories launchd gives what it starts.
const LAUNCHD_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";

/// How long a first window waits for the shell. Nothing says that a Linux
/// window is on its way, as the Dock does.
const WINDOW_TIMEOUT: Duration = if cfg!(target_os = "macos") {
    SHELL_TIMEOUT
} else {
    Duration::from_secs(2)
};

/// How long the shell gets when no window waits for it.
const BACKGROUND_TIMEOUT: Duration = Duration::from_secs(60);

/// Gives this process the login shell's `PATH`, whichever launcher started
/// it. Directories only the inherited `PATH` names, such as a script's or a
/// test's own, keep their order ahead of it; the rest follow the login's
/// order, so a version manager's shims still precede the system directories a
/// desktop session or sshd hands every process. When the shell does not say,
/// the `PATH` is left as it is.
///
/// # Safety
///
/// Must be called before the process starts a second thread: it changes the
/// process environment, which another thread may be reading.
pub unsafe fn adopt() {
    let launcher = own_launcher_path();
    #[cfg(target_os = "linux")]
    DAEMON_LAUNCHER_PATH.get_or_init(|| launcher.clone());
    for name in [WINDOW_PATH_ENV, WINDOW_LAUNCHER_PATH_ENV, FROM_MENU_ENV] {
        // SAFETY: the caller guarantees the process is still single-threaded.
        unsafe { std::env::remove_var(name) };
    }
    if !wanted(|name| std::env::var_os(name).is_some()) {
        return;
    }
    // Asked once, answered or not: a shell that failed to answer is not given
    // another five seconds by every daemon this one starts.
    // SAFETY: the caller guarantees the process is still single-threaded.
    unsafe { std::env::set_var(ADOPTED_ENV, "1") };
    let (Ok(shell), Some(home)) = (crate::model::login_shell(), std::env::var_os("HOME")) else {
        return;
    };
    let launcher = launcher.as_deref();
    let Some(login) = read_or_cached(Path::new(&shell), Path::new(&home), launcher, SHELL_TIMEOUT)
    else {
        return;
    };
    if let Some(path) = merged(launcher, &login) {
        // SAFETY: the caller guarantees the process is still single-threaded.
        unsafe { std::env::set_var("PATH", path) };
    }
}

/// Persists a freshly probed login `PATH` cached during [`adopt`] once the
/// daemon holds its saved-state claim and is serving. Safe to call after a
/// cache hit or skipped adoption; write errors are logged at debug level.
pub fn persist_cached_if_needed() {
    let pending = PENDING_CACHE_WRITE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take();
    if let Some(pending) = pending
        && let Err(error) = write_cache_entry(&pending.path, &pending.entry)
    {
        tracing::debug!(
            path = %pending.path.display(),
            %error,
            "could not persist login PATH cache"
        );
    }
}

fn cache_file_path(home: &Path) -> Option<PathBuf> {
    if !home.is_absolute() {
        return None;
    }
    crate::instance::project_dirs().map(|dirs| dirs.cache_dir().join(CACHE_FILE_NAME))
}

fn unix_now_secs() -> Option<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|duration| duration.as_secs())
}

fn effective_uid() -> u32 {
    // SAFETY: `geteuid` has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

fn read_or_cached(
    shell: &Path,
    home: &Path,
    launcher: Option<&OsStr>,
    timeout: Duration,
) -> Option<OsString> {
    let cache_path = cache_file_path(home);
    let (login, pending) = read_or_cached_at(
        shell,
        home,
        launcher,
        timeout,
        cache_path.as_deref(),
        unix_now_secs(),
        &|name| std::env::var_os(name),
    )?;
    *PENDING_CACHE_WRITE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = pending;
    Some(login)
}

fn read_or_cached_at(
    shell: &Path,
    home: &Path,
    launcher: Option<&OsStr>,
    timeout: Duration,
    cache_path: Option<&Path>,
    now_unix_secs: Option<u64>,
    env: &dyn Fn(&str) -> Option<OsString>,
) -> Option<(OsString, Option<PendingCacheWrite>)> {
    let cache_path = cache_path.filter(|_| home.is_absolute());
    let fingerprint = cache_path.map(|_| cache_fingerprint(shell, home, launcher, env));
    if let (Some(path), Some(expected)) = (cache_path, fingerprint.as_deref())
        && let Some(cached) = read_valid_cache(path, expected, now_unix_secs)
    {
        return Some((cached, None));
    }
    let config_home = env("XDG_CONFIG_HOME");
    let login = read_with_config_home(shell, home, launcher, config_home.as_deref(), timeout)?;
    let pending = match (cache_path, fingerprint, now_unix_secs, login.to_str()) {
        (Some(path), Some(fingerprint), Some(created_at_unix_secs), Some(value)) => {
            Some(PendingCacheWrite {
                path: path.to_path_buf(),
                entry: CachedLoginPath {
                    version: CACHE_VERSION,
                    fingerprint,
                    path_dir_presence: path_dir_presence_hash(&login),
                    created_at_unix_secs,
                    login_path: value.to_owned(),
                },
            })
        }
        _ => None,
    };
    Some((login, pending))
}

fn read_valid_cache(
    path: &Path,
    expected_fingerprint: &str,
    now_unix_secs: Option<u64>,
) -> Option<OsString> {
    let now = now_unix_secs?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())?;
    crate::secure_file::reject_symlink_components(path).ok()?;
    crate::secure_file::validate_owned_directory(parent).ok()?;
    let parent_meta = std::fs::symlink_metadata(parent).ok()?;
    if parent_meta.mode() & 0o077 != 0 {
        return None;
    }
    let file = crate::secure_file::open_existing_private_file_readonly(path).ok()?;
    let mut bytes = Vec::new();
    file.take(MAX_CACHE_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_CACHE_FILE_BYTES {
        return None;
    }
    let entry: CachedLoginPath = serde_json::from_slice(&bytes).ok()?;
    if entry.version != CACHE_VERSION
        || entry.fingerprint != expected_fingerprint
        || entry.created_at_unix_secs > now.saturating_add(MAX_CLOCK_SKEW_SECS)
        || now.saturating_sub(entry.created_at_unix_secs) >= CACHE_TTL.as_secs()
        || entry.login_path.is_empty()
        || entry.login_path.len() > MAX_SHELL_OUTPUT
        || entry.login_path.as_bytes().contains(&0)
    {
        return None;
    }
    if path_dir_presence_hash(OsStr::new(&entry.login_path)) != entry.path_dir_presence {
        return None;
    }
    Some(OsString::from(entry.login_path))
}

fn write_cache_entry(path: &Path, entry: &CachedLoginPath) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| io::Error::other("login PATH cache has no parent directory"))?;
    crate::secure_file::prepare_private_directory(parent)?;
    let bytes = serde_json::to_vec(entry).map_err(io::Error::other)?;
    if bytes.len() as u64 > MAX_CACHE_FILE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "login PATH cache entry exceeds size limit",
        ));
    }
    let mut temporary = tempfile::Builder::new()
        .prefix(".login-path-v1-")
        .permissions(std::fs::Permissions::from_mode(0o600))
        .tempfile_in(parent)?;
    temporary.write_all(&bytes)?;
    temporary.persist(path).map_err(|error| error.error)?;
    Ok(())
}

fn hash_bytes(digest: &mut Sha256, bytes: &[u8]) {
    digest.update((bytes.len() as u64).to_le_bytes());
    digest.update(bytes);
}

fn hash_opt_os_str(digest: &mut Sha256, value: Option<&OsStr>) {
    match value {
        Some(value) => {
            digest.update([1u8]);
            hash_bytes(digest, value.as_bytes());
        }
        None => digest.update([0u8]),
    }
}

fn hash_path_metadata(digest: &mut Sha256, path: &Path) {
    hash_bytes(digest, path.as_os_str().as_bytes());
    if let Ok(symlink_meta) = std::fs::symlink_metadata(path)
        && symlink_meta.file_type().is_symlink()
    {
        digest.update(b"L");
        if let Ok(target) = std::fs::read_link(path) {
            digest.update([1u8]);
            hash_bytes(digest, target.as_os_str().as_bytes());
        } else {
            digest.update([0u8]);
        }
    } else {
        digest.update(b"N");
    }
    match std::fs::metadata(path) {
        Ok(metadata) => {
            digest.update(b"P");
            digest.update(metadata.dev().to_le_bytes());
            digest.update(metadata.ino().to_le_bytes());
            digest.update(metadata.mode().to_le_bytes());
            digest.update(metadata.len().to_le_bytes());
            digest.update(metadata.mtime().to_le_bytes());
            digest.update(metadata.mtime_nsec().to_le_bytes());
            digest.update(metadata.ctime().to_le_bytes());
            digest.update(metadata.ctime_nsec().to_le_bytes());
        }
        Err(_) => digest.update(b"A"),
    }
}

fn hash_dir_and_entries(digest: &mut Sha256, dir: &Path) {
    hash_path_metadata(digest, dir);
    match std::fs::read_dir(dir) {
        Ok(read) => {
            digest.update([1u8]);
            let mut entries = read
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .take(MAX_DIR_SCAN)
                .collect::<Vec<PathBuf>>();
            entries.sort();
            entries.truncate(MAX_DIR_ENTRIES);
            digest.update((entries.len() as u64).to_le_bytes());
            for entry in entries {
                hash_path_metadata(digest, &entry);
            }
        }
        Err(_) => digest.update([0u8]),
    }
}

fn absolute_env_path(env: &dyn Fn(&str) -> Option<OsString>, name: &str) -> Option<PathBuf> {
    let value = env(name)?;
    if value.is_empty() {
        return None;
    }
    let path = PathBuf::from(value);
    path.is_absolute().then_some(path)
}

fn cache_fingerprint(
    shell: &Path,
    home: &Path,
    launcher: Option<&OsStr>,
    env: &dyn Fn(&str) -> Option<OsString>,
) -> String {
    let mut digest = Sha256::new();
    digest.update(b"cagents-login-path-v1");
    digest.update(CACHE_VERSION.to_le_bytes());
    digest.update(effective_uid().to_le_bytes());
    hash_bytes(&mut digest, shell.as_os_str().as_bytes());
    hash_bytes(&mut digest, home.as_os_str().as_bytes());
    hash_opt_os_str(&mut digest, launcher);
    for name in [
        "USER",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "ZDOTDIR",
        "ENV",
        "BASH_ENV",
    ] {
        let value = env(name);
        hash_opt_os_str(&mut digest, value.as_deref());
    }

    hash_path_metadata(&mut digest, shell);
    hash_path_metadata(&mut digest, Path::new("/etc/profile"));
    hash_dir_and_entries(&mut digest, Path::new("/etc/profile.d"));
    hash_path_metadata(&mut digest, Path::new("/etc/environment"));
    #[cfg(target_os = "macos")]
    {
        hash_path_metadata(&mut digest, Path::new("/etc/paths"));
        hash_dir_and_entries(&mut digest, Path::new("/etc/paths.d"));
        for path in ["/etc/zshenv", "/etc/zprofile", "/etc/zshrc", "/etc/zlogin"] {
            hash_path_metadata(&mut digest, Path::new(path));
        }
    }

    for name in [".profile", ".bash_profile", ".bash_login", ".bashrc"] {
        hash_path_metadata(&mut digest, &home.join(name));
    }
    let zdotdir = absolute_env_path(env, "ZDOTDIR").unwrap_or_else(|| home.to_path_buf());
    for name in [".zshenv", ".zprofile", ".zshrc", ".zlogin"] {
        hash_path_metadata(&mut digest, &zdotdir.join(name));
    }
    let config_home =
        absolute_env_path(env, "XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config"));
    hash_path_metadata(&mut digest, &config_home.join("fish/config.fish"));
    hash_path_metadata(&mut digest, &config_home.join("fish/fish_variables"));
    hash_dir_and_entries(&mut digest, &config_home.join("fish/conf.d"));
    for name in ["ENV", "BASH_ENV"] {
        if let Some(path) = absolute_env_path(env, name) {
            digest.update([1u8]);
            hash_path_metadata(&mut digest, &path);
        } else {
            digest.update([0u8]);
        }
    }

    let shell_names = [
        shell.file_name().map(OsStr::to_os_string),
        std::fs::canonicalize(shell)
            .ok()
            .and_then(|path| path.file_name().map(OsStr::to_os_string)),
    ];
    let is_shell = |candidates: &[&str]| {
        shell_names
            .iter()
            .flatten()
            .any(|name| name.to_str().is_some_and(|s| candidates.contains(&s)))
    };

    let fish = is_shell(&["fish"]);
    digest.update([u8::from(fish)]);
    if fish {
        for path in [
            "/etc/fish/config.fish",
            "/usr/local/etc/fish/config.fish",
            "/opt/homebrew/etc/fish/config.fish",
        ] {
            hash_path_metadata(&mut digest, Path::new(path));
        }
        for dir in [
            "/etc/fish/conf.d",
            "/usr/local/etc/fish/conf.d",
            "/usr/share/fish/vendor_conf.d",
            "/usr/local/share/fish/vendor_conf.d",
            "/opt/homebrew/etc/fish/conf.d",
            "/opt/homebrew/share/fish/vendor_conf.d",
        ] {
            hash_dir_and_entries(&mut digest, Path::new(dir));
        }
    }
    let bash_or_sh = is_shell(&["bash", "sh"]);
    digest.update([u8::from(bash_or_sh)]);
    if bash_or_sh {
        hash_path_metadata(&mut digest, Path::new("/etc/bash.bashrc"));
        hash_path_metadata(&mut digest, Path::new("/etc/bashrc"));
    }
    let zsh = is_shell(&["zsh"]);
    digest.update([u8::from(zsh)]);
    if zsh {
        for path in [
            "/etc/zsh/zshenv",
            "/etc/zsh/zprofile",
            "/etc/zsh/zshrc",
            "/etc/zsh/zlogin",
            "/etc/zshenv",
            "/etc/zprofile",
            "/etc/zshrc",
            "/etc/zlogin",
        ] {
            hash_path_metadata(&mut digest, Path::new(path));
        }
    }
    let csh = is_shell(&["csh", "tcsh"]);
    digest.update([u8::from(csh)]);
    if csh {
        for name in [".tcshrc", ".cshrc", ".login"] {
            hash_path_metadata(&mut digest, &home.join(name));
        }
        for path in ["/etc/csh.cshrc", "/etc/csh.login"] {
            hash_path_metadata(&mut digest, Path::new(path));
        }
    }
    let ksh = is_shell(&["ksh", "mksh"]);
    digest.update([u8::from(ksh)]);
    if ksh {
        for name in [".kshrc", ".mkshrc"] {
            hash_path_metadata(&mut digest, &home.join(name));
        }
        hash_path_metadata(&mut digest, Path::new("/etc/ksh.kshrc"));
    }

    hash_path_metadata(&mut digest, &config_home.join("mise/config.toml"));
    hash_path_metadata(&mut digest, &home.join(".tool-versions"));
    hash_path_metadata(&mut digest, &home.join(".nvm/alias/default"));

    let data_home =
        absolute_env_path(env, "XDG_DATA_HOME").unwrap_or_else(|| home.join(".local/share"));
    for dir in [
        home.join("bin"),
        home.join(".local/bin"),
        home.join(".cargo/bin"),
        home.join(".deno/bin"),
        home.join(".bun/bin"),
        home.join(".volta/bin"),
        home.join(".fly/bin"),
        home.join(".npm-global/bin"),
        home.join("go/bin"),
        home.join(".opencode/bin"),
        data_home.join("mise/shims"),
        home.join(".asdf/shims"),
        home.join(".pyenv/shims"),
        home.join(".rbenv/shims"),
        home.join(".nix-profile/bin"),
        PathBuf::from("/usr/local/bin"),
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/home/linuxbrew/.linuxbrew/bin"),
        PathBuf::from("/nix/var/nix/profiles/default/bin"),
        PathBuf::from("/snap/bin"),
    ] {
        hash_bytes(&mut digest, dir.as_os_str().as_bytes());
        digest.update([u8::from(dir.is_dir())]);
    }

    crate::digest::hex(&digest.finalize())
}

fn path_dir_presence_hash(path_value: &OsStr) -> String {
    let mut digest = Sha256::new();
    digest.update(b"cagents-login-path-dirs-v1");
    for entry in std::env::split_paths(path_value) {
        hash_bytes(&mut digest, entry.as_os_str().as_bytes());
        digest.update([u8::from(entry.is_dir())]);
    }
    crate::digest::hex(&digest.finalize())
}

/// The `PATH` to ask the shell with: `inherited`, or `given`, what the window
/// had been given, where `inherited` still is what `window` made of it. That
/// holds the shell's earlier answer, and the shell may since have dropped a
/// directory from it. The daemon still keeps that answer when its shell gives
/// none.
fn launched_with<'a>(
    inherited: Option<&'a OsStr>,
    window: Option<&OsStr>,
    given: Option<&'a OsStr>,
) -> Option<&'a OsStr> {
    if window.is_none() || window != inherited {
        return inherited;
    }
    match given {
        Some(given) => Some(given).filter(|path| !path.is_empty()),
        // A window from before it said, which only macOS had.
        None if cfg!(target_os = "macos") => Some(OsStr::new(LAUNCHD_PATH)),
        None => inherited,
    }
}

/// [`launched_with`] for this process, before [`adopt`] or in a window.
fn own_launcher_path() -> Option<OsString> {
    launched_with(
        std::env::var_os("PATH").as_deref(),
        std::env::var_os(WINDOW_PATH_ENV).as_deref(),
        std::env::var_os(WINDOW_LAUNCHER_PATH_ENV).as_deref(),
    )
    .map(OsStr::to_owned)
}

/// Whether a process whose environment holds the variables `set` names should
/// read the login shell: any daemon whose `PATH` no earlier daemon in its line
/// has already answered for.
fn wanted(set: impl Fn(&str) -> bool) -> bool {
    !set(ADOPTED_ENV)
}

/// Gives a window opened from the application menu, or on macOS from the Dock
/// or Finder, the login shell's `PATH`, so it finds the same `gh`, language
/// servers and editors as one started from a terminal, whose own `PATH` is
/// left alone.
///
/// The window can't open until this returns, so it takes the answer the last
/// such window got. Only the first asks the shell. Later ones, and a first
/// whose shell stayed silent, get back what asks again in the background, for
/// the window after them.
///
/// Call it in every window, wherever it was opened from: it also takes the
/// menu's mark away, which what the window starts must not inherit.
///
/// # Safety
///
/// Must be called before the process starts a second thread: it changes the
/// process environment, which another thread may be reading.
pub unsafe fn adopt_in_window() -> Option<impl FnOnce() + Send + 'static> {
    let from_menu = std::env::var_os(FROM_MENU_ENV).is_some();
    // SAFETY: the caller guarantees the process is still single-threaded.
    unsafe { std::env::remove_var(FROM_MENU_ENV) };
    let opened_by_launcher = if cfg!(target_os = "macos") {
        started_by_launchd(std::env::var_os("PATH").as_deref())
    } else {
        from_menu && wanted(|name| std::env::var_os(name).is_some())
    };
    if !opened_by_launcher {
        return None;
    }
    let launcher = own_launcher_path();
    let shell = PathBuf::from(crate::model::login_shell().ok()?);
    let home = PathBuf::from(std::env::var_os("HOME")?);
    let file = crate::instance::window_database_path(crate::instance::PRIMARY_WINDOW)
        .ok()?
        .with_file_name("login-path");
    let remembered = remembered(&file);
    let ask = {
        let launcher = launcher.clone();
        move |timeout| ask_and_remember(&shell, &home, launcher.as_deref(), &file, timeout)
    };
    let (login, later) = match remembered {
        Some(login) => (login, Some(ask)),
        None => {
            let login = ask(WINDOW_TIMEOUT);
            let silent = Some(&login) == launcher.as_ref();
            (login, silent.then_some(ask))
        }
    };
    if let Some(path) = merged(launcher.as_deref(), &login) {
        // SAFETY: the caller guarantees the process is still single-threaded.
        unsafe {
            std::env::set_var(WINDOW_LAUNCHER_PATH_ENV, launcher.unwrap_or_default());
            std::env::set_var(WINDOW_PATH_ENV, &path);
            std::env::set_var("PATH", path);
        }
    }
    later.map(|ask| move || drop(ask(BACKGROUND_TIMEOUT)))
}

/// Whether `path` is the one launchd gives what it starts: no directory but
/// the system's own.
fn started_by_launchd(path: Option<&OsStr>) -> bool {
    path.is_none_or(|path| {
        std::env::split_paths(path)
            .all(|directory| std::env::split_paths(LAUNCHD_PATH).any(|system| directory == system))
    })
}

/// Asks `shell` for its `PATH` and keeps the answer in `file`. A shell that
/// doesn't answer leaves an earlier answer alone; with none, `inherited` is
/// kept, so the next window doesn't wait for that shell too.
fn ask_and_remember(
    shell: &Path,
    home: &Path,
    inherited: Option<&OsStr>,
    file: &Path,
    timeout: Duration,
) -> OsString {
    let answer = read(shell, home, inherited, timeout);
    if answer.is_none() {
        tracing::warn!(shell = %shell.display(), "the login shell did not say its PATH");
    }
    let known = remembered(file);
    let login = answer
        .or_else(|| known.clone())
        .or_else(|| inherited.map(OsStr::to_owned))
        .unwrap_or_default();
    if known.as_ref() != Some(&login) {
        // The first window comes before anything has made the directory.
        // Unwritten, the next one asks for itself.
        if let Some(directory) = file.parent().filter(|directory| !directory.exists()) {
            let _ = crate::secure_file::prepare_private_directory(directory);
        }
        let _ = crate::mobile::push::write_private(file, login.as_bytes());
    }
    login
}

fn remembered(file: &Path) -> Option<OsString> {
    use std::os::unix::ffi::OsStringExt;
    std::fs::read(file)
        .ok()
        .filter(|path| !path.is_empty() && path.len() <= MAX_SHELL_OUTPUT && !path.contains(&0))
        .map(OsString::from_vec)
}

/// The directories only `current` names, in its order, then `login`'s, each
/// once. Relative and empty entries, which name a different directory wherever
/// a program runs, are dropped from both.
fn merged(current: Option<&OsStr>, login: &OsStr) -> Option<OsString> {
    merge_paths(
        current
            .into_iter()
            .flat_map(std::env::split_paths)
            .filter(|directory| directory.is_absolute()),
        std::env::split_paths(login).filter(|directory| directory.is_absolute()),
    )
}

/// `shell`, after the directories only `own` names, so that every program found
/// on `own` still is, though where both have one the shell's order decides, as
/// in a terminal. Relative and empty entries name the repository itself, whose
/// files must not stand in for the person's programs: the shell's are left out,
/// and `own`'s go last.
pub(super) fn added_to_own(own: Option<&OsStr>, shell: &OsStr) -> Option<OsString> {
    let (absolute, relative): (Vec<_>, Vec<_>) = own
        .into_iter()
        .flat_map(std::env::split_paths)
        .partition(|directory| directory.is_absolute());
    merge_paths(
        absolute.into_iter(),
        std::env::split_paths(shell)
            .filter(|directory| directory.is_absolute())
            .chain(relative),
    )
    .filter(|path| !path.is_empty())
}

/// A recorded selection keeps its order and gains any missing absolute
/// shell directories. An ambient launch follows the freshly discovered
/// shell order without giving relative entries higher precedence.
#[cfg(all(feature = "host", target_os = "linux"))]
pub fn merge_provider_path(
    recorded: Option<&str>,
    launcher: Option<&str>,
    shell: &OsStr,
) -> Option<String> {
    let shell: Vec<_> = std::env::split_paths(shell)
        .filter(|directory| directory.is_absolute() && directory.to_str().is_some())
        .collect();
    let directories = if let Some(recorded) = recorded.filter(|&path| Some(path) != launcher) {
        std::env::split_paths(recorded).chain(shell).collect()
    } else {
        restore_relative_entries(launcher, shell)
    };
    let mut seen = HashSet::new();
    let directories = directories
        .into_iter()
        .filter(|directory| seen.insert(directory.clone()));
    let path = std::env::join_paths(directories).ok()?.into_string().ok()?;
    (!path.is_empty()).then_some(path)
}

/// Keep each relative entry behind the surviving directories that originally
/// took precedence over it. A shell can reorder those directories, so use
/// the furthest position reached in its refreshed order.
#[cfg(all(feature = "host", target_os = "linux"))]
fn restore_relative_entries(launcher: Option<&str>, shell: Vec<PathBuf>) -> Vec<PathBuf> {
    let Some(launcher) = launcher else {
        return shell;
    };
    if !std::env::split_paths(launcher).any(|path| path.is_relative()) {
        return shell;
    }
    let mut after = std::collections::HashMap::new();
    for (index, path) in shell.iter().enumerate() {
        after.entry(path.as_path()).or_insert(index + 1);
    }
    let mut relative = vec![Vec::new(); shell.len() + 1];
    let mut position = 0;
    for path in std::env::split_paths(launcher) {
        if path.is_relative() {
            relative[position].push(path);
        } else if let Some(&next) = after.get(path.as_path()) {
            position = position.max(next);
        }
    }
    relative
        .into_iter()
        .zip(shell.into_iter().map(Some).chain([None]))
        .flat_map(|(relative, absolute)| relative.into_iter().chain(absolute))
        .collect()
}

fn merge_paths(
    current: impl Iterator<Item = PathBuf>,
    login: impl Iterator<Item = PathBuf>,
) -> Option<OsString> {
    let login: Vec<_> = login.collect();
    let in_login: HashSet<_> = login.iter().cloned().collect();
    let mut seen = HashSet::new();
    let directories = current
        .filter(|directory| !in_login.contains(directory))
        .chain(login)
        .filter(|directory| seen.insert(directory.clone()));
    std::env::join_paths(directories).ok()
}

/// The `PATH` `shell` sets up as an interactive login, as sshd starts it,
/// or `None` if it does not say within `timeout`. Shells that refuse a
/// combined login and command invocation, such as tcsh, are asked
/// interactively instead, within the same budget.
///
/// This runs before the daemon has threads, so it waits on the shell's output
/// directly rather than through a runtime or a reader thread.
fn read(
    shell: &Path,
    home: &Path,
    inherited: Option<&OsStr>,
    timeout: Duration,
) -> Option<OsString> {
    let config_home = std::env::var_os("XDG_CONFIG_HOME");
    read_with_config_home(shell, home, inherited, config_home.as_deref(), timeout)
}

fn read_with_config_home(
    shell: &Path,
    home: &Path,
    inherited: Option<&OsStr>,
    config_home: Option<&OsStr>,
    timeout: Duration,
) -> Option<OsString> {
    let deadline = Instant::now() + timeout;
    ["-il", "-i"]
        .into_iter()
        .find_map(|mode| read_in_mode(shell, mode, home, inherited, config_home, deadline))
}

/// Accounts and native starts begin with the original launcher PATH, so
/// removing a directory from shell startup also removes it from discovery.
#[cfg(target_os = "linux")]
pub(super) fn launcher_path() -> Option<OsString> {
    DAEMON_LAUNCHER_PATH
        .get()
        .cloned()
        .unwrap_or_else(own_launcher_path)
}

/// The `PATH` this window was given, once it has taken the shell's. A chat it
/// starts is described with this one: the daemon adds what the shell says
/// then, without a directory it has dropped since the window opened.
#[cfg(all(target_os = "linux", any(feature = "host", feature = "ui")))]
pub(crate) fn path_before_window() -> Option<OsString> {
    let launcher = own_launcher_path()?;
    (Some(&launcher) != std::env::var_os("PATH").as_ref()).then_some(launcher)
}

#[cfg(target_os = "linux")]
pub(super) fn discovery_path(
    inherited: Option<&OsStr>,
    config_home: Option<&OsStr>,
) -> Option<OsString> {
    let shell = crate::model::login_shell().ok()?;
    let home = std::env::var_os("HOME")?;
    discover(
        Path::new(&shell),
        Path::new(&home),
        inherited,
        config_home,
        SHELL_TIMEOUT,
    )
}

#[cfg(target_os = "linux")]
fn discover(
    shell: &Path,
    home: &Path,
    inherited: Option<&OsStr>,
    config_home: Option<&OsStr>,
    timeout: Duration,
) -> Option<OsString> {
    // Start where a login leaves off, then let interactive startup make
    // its own changes. Each mode keeps its original time budget so a slow
    // but successful profile or interactive setup still supplies its PATH.
    let login = read_in_mode(
        shell,
        "-il",
        home,
        inherited,
        config_home,
        Instant::now() + timeout,
    )
    .and_then(|path| merged(inherited, &path));
    let interactive = read_in_mode(
        shell,
        "-i",
        home,
        login.as_deref().or(inherited),
        config_home,
        Instant::now() + timeout,
    );
    interactive.or(login)
}

fn read_in_mode(
    shell: &Path,
    mode: &str,
    home: &Path,
    inherited: Option<&OsStr>,
    config_home: Option<&OsStr>,
    deadline: Instant,
) -> Option<OsString> {
    if Instant::now() >= deadline {
        return None;
    }
    let mut command = Command::new(shell);
    command
        .args([mode, "-c", SHELL_PATH_COMMAND])
        .env("HOME", home)
        .current_dir(home);
    for (key, value) in [("PATH", inherited), ("XDG_CONFIG_HOME", config_home)] {
        match value {
            Some(value) => command.env(key, value),
            None => command.env_remove(key),
        };
    }
    for name in SCRUBBED_ENVIRONMENT
        .iter()
        .chain(SHELL_SCRUBBED_ENVIRONMENT)
        .chain(LOGIN_SESSION_ENVIRONMENT)
        .chain(TERMINAL_INTEGRATION_ENVIRONMENT)
    {
        command.env_remove(name);
    }
    for (name, _) in std::env::vars_os() {
        if name.to_str().is_some_and(crate::agent::is_session_variable) {
            command.env_remove(name);
        }
    }
    // A startup file may leave something running outside the group, beyond
    // the reach of the kill below. It must hold none of the update guards,
    // fences and leases a launcher hands the daemon.
    crate::install_guard::sanitize_child_environment(&mut command);
    // Its own session, and so its own process group for the kill below, with
    // no controlling terminal: a daemon started from a terminal still has
    // one, and a startup file reading it would stop the shell until the
    // deadline.
    // SAFETY: the hook performs only the close_range and setsid syscalls
    // before exec.
    unsafe {
        command.pre_exec(|| {
            crate::daemon::seal_inherited_descriptors()?;
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = command.spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    let path = read_value(&mut stdout, deadline);
    drop(stdout);
    // The shell and anything a startup file left running in its group go,
    // answered or not.
    // SAFETY: `killpg` only sends a signal. The group is the one this spawn
    // created, and its leader is not reaped until the wait below, so its id
    // cannot belong to anyone else yet.
    unsafe {
        libc::killpg(child.id() as libc::pid_t, libc::SIGKILL);
    }
    let _ = child.wait();
    path
}

/// Reads until the value arrives: a job a startup file left running may hold
/// the pipe open long after it.
fn read_value(stdout: &mut std::process::ChildStdout, deadline: Instant) -> Option<OsString> {
    let mut output = Vec::new();
    let mut chunk = [0; 4096];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return None;
        }
        let mut poll = libc::pollfd {
            fd: stdout.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let milliseconds = remaining.as_millis().clamp(1, i32::MAX as u128) as i32;
        // SAFETY: `poll` reads one valid pollfd for the descriptor `stdout` owns.
        match unsafe { libc::poll(&mut poll, 1, milliseconds) } {
            0 => return None,
            ready if ready < 0 => {
                if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return None;
            }
            _ => {}
        }
        match stdout.read(&mut chunk) {
            Ok(0) | Err(_) => return None,
            Ok(read) => output.extend_from_slice(&chunk[..read]),
        }
        if let Some(path) = path_from_output(&output) {
            return Some(path);
        }
        if output.len() > MAX_SHELL_OUTPUT || Instant::now() >= deadline {
            return None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn install_shell(home: &Path, script: &str) -> PathBuf {
        let shell = home.join("shell");
        // A concurrent test can fork while this file is open for writing.
        // Keep the writer in a separate process so no such child can inherit
        // it and make exec fail with ETXTBSY.
        let output = Command::new("/bin/sh")
            .args([
                "-c",
                r#"umask 077; printf '%s' "$2" > "$1" && /bin/chmod 700 "$1""#,
                "install-fixture-shell",
            ])
            .arg(&shell)
            .arg(script)
            .output()
            .expect("start the fixture shell installer");
        assert!(
            output.status.success(),
            "could not install the fixture shell: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        shell
    }

    #[test]
    fn the_login_order_wins_behind_what_only_the_launcher_chose() {
        // A desktop session's `/usr/bin` does not shadow a version manager's
        // shims the login puts ahead of it, while a test's own directory,
        // which the login lacks, stays first.
        assert_eq!(
            merged(
                Some(OsStr::new("/fixture/bin:/usr/bin:relative:/usr/local/bin")),
                OsStr::new("/home/a/.local/share/mise/shims:/usr/local/bin:/usr/bin:/home/a/.local/bin")
            ),
            Some(
                "/fixture/bin:/home/a/.local/share/mise/shims:/usr/local/bin:/usr/bin:/home/a/.local/bin"
                    .into()
            )
        );
        assert_eq!(
            merged(None, OsStr::new("/opt/x/bin:relative:/opt/x/bin")),
            Some("/opt/x/bin".into())
        );
    }

    #[test]
    fn every_launcher_reads_the_login_shell_once() {
        let with = |names: &'static [&'static str]| wanted(move |name| names.contains(&name));
        // A window from a desktop launcher names no SSH session, and its
        // `PATH` can lack the login directories all the same. macOS starts
        // the login item with the system directories alone.
        assert!(with(&[]));
        assert!(with(&["SSH_CONNECTION"]));
        assert!(!with(&[ADOPTED_ENV]));
        assert!(!with(&["SSH_CONNECTION", ADOPTED_ENV]));
    }

    #[test]
    fn a_daemon_asks_its_shell_without_what_its_window_remembered() {
        let remembered = Some(OsStr::new("/opt/dropped/bin:/usr/bin"));
        let given = Some(OsStr::new("/run/current-system/sw/bin:/usr/bin"));
        assert_eq!(launched_with(remembered, remembered, given), given);
        assert_eq!(
            launched_with(remembered, remembered, Some(OsStr::new(""))),
            None
        );
        // An earlier window, on macOS, didn't say what it had been given.
        let unsaid = if cfg!(target_os = "macos") {
            Some(OsStr::new(LAUNCHD_PATH))
        } else {
            remembered
        };
        assert_eq!(launched_with(remembered, remembered, None), unsaid);
        // A script between the two put its own directory in front.
        let script = Some(OsStr::new("/fixture/bin:/opt/dropped/bin:/usr/bin"));
        assert_eq!(launched_with(script, remembered, given), script);
        assert_eq!(launched_with(remembered, None, None), remembered);
        assert_eq!(launched_with(None, None, None), None);
    }

    /// Runs itself once per launch, whose environment is the whole subject.
    #[cfg(target_os = "linux")]
    #[test]
    fn only_a_window_the_menu_opened_takes_the_remembered_path() {
        const CASE: &str = "CAGENTS_TEST_WINDOW_LAUNCH";
        const GIVEN: &str = "/given/bin:relative:/usr/bin";
        let var = |name: &str| std::env::var_os(name);
        if let Some(case) = var(CASE) {
            let database =
                crate::instance::window_database_path(crate::instance::PRIMARY_WINDOW).unwrap();
            std::fs::create_dir_all(database.parent().unwrap()).unwrap();
            std::fs::write(
                database.with_file_name("login-path"),
                "node_modules/.bin:/opt/login/bin:/usr/bin",
            )
            .unwrap();
            // SAFETY: the harness runs this test alone, and its own thread
            // only waits for it.
            let ask_again = unsafe { adopt_in_window() }.is_some();
            assert_eq!(var(FROM_MENU_ENV), None);
            let given = Some(OsString::from(GIVEN));
            if case != "menu" {
                assert!(!ask_again);
                assert_eq!(var("PATH"), given);
                assert_eq!(var(WINDOW_PATH_ENV), None);
                return;
            }
            assert!(ask_again);
            // The shell's relative entry, which would name the repository's
            // own programs, is gone.
            let taken = Some(OsString::from("/given/bin:/opt/login/bin:/usr/bin"));
            assert_eq!(var("PATH"), taken);
            // What it looks up, and the chats it starts, begin with what it
            // was given.
            assert_eq!(launcher_path(), given);
            #[cfg(any(feature = "host", feature = "ui"))]
            assert_eq!(
                crate::model::agent_recovery::fresh_native_environment(
                    crate::agent::Provider::Claude,
                    false
                )["PATH"],
                GIVEN
            );
            // A window opened from this one is not from the menu.
            // SAFETY: as above.
            assert!(unsafe { adopt_in_window() }.is_none());
            assert_eq!(var("PATH"), taken);
            // So does the daemon it starts, which is spared the shell here.
            // SAFETY: as above.
            unsafe {
                std::env::set_var(ADOPTED_ENV, "1");
                adopt();
            }
            assert_eq!(var("PATH"), taken);
            assert_eq!(launcher_path(), given);
            assert_eq!(var(WINDOW_PATH_ENV), None);
            assert_eq!(var(WINDOW_LAUNCHER_PATH_ENV), None);
            return;
        }
        let launches: [(&str, &[&str]); 3] = [
            ("menu", &[FROM_MENU_ENV]),
            ("terminal", &[]),
            ("menu in an answered session", &[FROM_MENU_ENV, ADOPTED_ENV]),
        ];
        for (case, variables) in launches {
            let home = tempfile::tempdir().unwrap();
            let status = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "account::probe::login_path::tests::only_a_window_the_menu_opened_takes_the_remembered_path",
                    "--nocapture",
                ])
                .env_clear()
                .env(CASE, case)
                .env("HOME", home.path())
                .env("PATH", GIVEN)
                .envs(variables.iter().map(|name| (name, "1")))
                .status()
                .unwrap();
            assert!(status.success(), "{case}");
        }
    }

    #[test]
    fn the_shells_tools_are_added_without_losing_one_of_this_process() {
        let added = |own: Option<&str>, shell: &str| {
            added_to_own(own.map(OsStr::new), OsStr::new(shell)).unwrap()
        };
        assert_eq!(
            added(
                Some("/fixture/bin:node_modules/.bin:/usr/bin:/bin"),
                "/home/dev/node/bin:/usr/bin:/bin"
            ),
            "/fixture/bin:/home/dev/node/bin:/usr/bin:/bin:node_modules/.bin"
        );
        assert_eq!(added(None, "/opt/bin:/bin"), "/opt/bin:/bin");
        assert_eq!(added_to_own(None, OsStr::new("node_modules/.bin:")), None);
        // The shell's own relative and empty entries.
        assert_eq!(
            added(Some("/usr/bin"), "./node_modules/.bin::/opt/bin:/usr/bin:"),
            "/opt/bin:/usr/bin"
        );
        assert_eq!(
            added(
                Some("node_modules/.bin:/usr/bin"),
                "node_modules/.bin:/usr/bin"
            ),
            "/usr/bin:node_modules/.bin"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn discovery_layers_interactive_tools_over_current_login_startup() {
        let home = tempfile::tempdir().unwrap();
        // Model bash with disjoint login and interactive files. The latter
        // needs the version-manager directory put on PATH by the former.
        let shell = install_shell(
            home.path(),
            r#"#!/bin/sh
case "$1" in
    -il)
        [ ! -d "$HOME/.local/bin" ] || PATH="$HOME/.local/bin:$PATH"
        PATH="$HOME/login/bin:$PATH"
        ;;
    -i)
        case "$PATH" in *"$HOME/login/bin"*) ;; *) exit 2 ;; esac
        printf 'startup message\0'
        PATH="$HOME/interactive/bin:$PATH"
        [ -z "$XDG_CONFIG_HOME" ] || PATH="$XDG_CONFIG_HOME/tools:$PATH"
        ;;
    *) exit 3 ;;
esac
eval "$3"
"#,
        );
        let root = home.path();
        let launcher = OsStr::new("/usr/bin:/bin");
        let default_discovery =
            || discover(&shell, root, Some(launcher), None, Duration::from_secs(5)).unwrap();
        let before: Vec<_> = std::env::split_paths(&default_discovery()).collect();
        assert_eq!(
            before,
            [
                root.join("interactive/bin"),
                root.join("login/bin"),
                "/usr/bin".into(),
                "/bin".into(),
            ]
        );
        let installed = root.join(".local/bin");
        std::fs::create_dir_all(&installed).unwrap();
        let cli = installed.join("claude");
        std::fs::write(&cli, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&cli, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .unwrap();
        let after = default_discovery();
        assert_eq!(
            super::super::find_executable("claude", Some(&after)),
            Some(cli)
        );
        assert_eq!(
            std::env::split_paths(&after).collect::<Vec<_>>(),
            [
                root.join("interactive/bin"),
                root.join("login/bin"),
                installed,
                "/usr/bin".into(),
                "/bin".into(),
            ]
        );
        let profile = root.join("window-config");
        let configured = discover(
            &shell,
            root,
            Some(launcher),
            Some(profile.as_os_str()),
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(
            std::env::split_paths(&configured).next(),
            Some(profile.join("tools")),
        );
    }

    #[test]
    fn a_login_shell_reads_its_login_startup() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(
            home.path().join(".profile"),
            "echo welcome\nPATH=\"$HOME/from-profile:$PATH\"\n",
        )
        .unwrap();
        let path = read(
            Path::new("/bin/sh"),
            home.path(),
            std::env::var_os("PATH").as_deref(),
            Duration::from_secs(10),
        )
        .unwrap();
        let first = std::env::split_paths(&path).next().unwrap();
        assert_eq!(first, home.path().join("from-profile"), "{path:?}");
    }

    #[test]
    fn a_shell_that_never_answers_is_abandoned_on_time() {
        let directory = tempfile::tempdir().unwrap();
        // Holds its output open in the background as a startup file's job
        // might, and never prints a value.
        let shell = install_shell(directory.path(), "#!/bin/sh\nsleep 30 &\nexec sleep 30\n");
        let started = Instant::now();
        assert_eq!(
            read(
                &shell,
                directory.path(),
                std::env::var_os("PATH").as_deref(),
                Duration::from_millis(300)
            ),
            None
        );
        let elapsed = started.elapsed();
        assert!(
            (Duration::from_millis(250)..Duration::from_secs(5)).contains(&elapsed),
            "expected the probe to wait for its deadline, elapsed: {elapsed:?}"
        );
    }

    #[test]
    fn a_shell_that_refuses_a_login_command_is_asked_interactively() {
        let directory = tempfile::tempdir().unwrap();
        // Like tcsh, which rejects `-il` with `-c`.
        let shell = install_shell(
            directory.path(),
            "#!/bin/sh\n[ \"$1\" = -il ] && exit 1\nprintf '__cagents_path__%d:%s\\0' 10 /opt/i/bin\n",
        );
        assert_eq!(
            read(
                &shell,
                directory.path(),
                std::env::var_os("PATH").as_deref(),
                Duration::from_secs(10)
            ),
            Some("/opt/i/bin".into())
        );
    }

    #[test]
    fn a_value_arrives_before_a_background_job_lets_go() {
        let directory = tempfile::tempdir().unwrap();
        // Ignores its arguments, prints a value as the probe command would,
        // and leaves a job holding the pipe.
        let shell = install_shell(
            directory.path(),
            "#!/bin/sh\nsleep 30 &\nprintf 'noise__cagents_path__%d:%s\\0' 13 /opt/demo/bin\nexec sleep 30\n",
        );
        let started = Instant::now();
        assert_eq!(
            read(
                &shell,
                directory.path(),
                std::env::var_os("PATH").as_deref(),
                Duration::from_secs(10)
            ),
            Some("/opt/demo/bin".into())
        );
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn only_a_window_the_dock_opened_lacks_the_terminals_path() {
        let bare = |path: &str| started_by_launchd(Some(OsStr::new(path)));
        assert!(bare("/usr/bin:/bin:/usr/sbin:/sbin"));
        assert!(started_by_launchd(None));
        assert!(!bare("/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin"));
    }

    /// Only the first window waits for the shell, even one that never answers;
    /// each later answer replaces the one before, and silence replaces none.
    #[test]
    fn a_window_leaves_the_next_one_its_answer() {
        let root = tempfile::tempdir().unwrap();
        // Before anything has made the directory.
        let file = root.path().canonicalize().unwrap().join("data/login-path");
        let launchd = OsStr::new("/usr/bin:/bin");
        let ask = |script: &str, timeout| {
            let shell = install_shell(root.path(), script);
            ask_and_remember(&shell, root.path(), Some(launchd), &file, timeout)
        };
        let silent = "#!/bin/sh\nexec sleep 30\n";
        let brief = Duration::from_millis(300);
        let answers =
            "#!/bin/sh\nprintf '__cagents_path__%d:%s\\0' 31 \"/opt/homebrew/bin:$PATH\"\n";

        assert_eq!(remembered(&file), None);
        assert_eq!(ask(silent, brief), launchd);
        assert_eq!(remembered(&file).as_deref(), Some(launchd));

        let homebrew = Some(OsString::from("/opt/homebrew/bin:/usr/bin:/bin"));
        assert_eq!(Some(ask(answers, Duration::from_secs(10))), homebrew);
        assert_eq!(remembered(&file), homebrew);

        assert_eq!(Some(ask(silent, brief)), homebrew);
        assert_eq!(remembered(&file), homebrew);

        // A directory the shell has dropped goes with its next answer.
        let dropped = "#!/bin/sh\nprintf '__cagents_path__%d:%s\\0' 13 \"$PATH\"\n";
        assert_eq!(ask(dropped, Duration::from_secs(10)), launchd);
        assert_eq!(remembered(&file).as_deref(), Some(launchd));
    }

    fn counting_shell(root: &Path) -> PathBuf {
        install_shell(
            root,
            r#"#!/bin/sh
printf 'x\n' >> "$HOME/state/invocations"
PATH="$HOME/custom-bin:/usr/bin"
eval "$3"
"#,
        )
    }

    fn invocation_count(home: &Path) -> usize {
        std::fs::read_to_string(home.join("state/invocations"))
            .map(|text| text.lines().count())
            .unwrap_or(0)
    }

    #[test]
    fn adopt_cache_hit_skips_shell_and_is_strictly_read_only() {
        let root = tempfile::tempdir().unwrap();
        let root_dir = root.path().canonicalize().unwrap();
        let home = root_dir.join("home");
        let custom_bin = home.join("custom-bin");
        std::fs::create_dir_all(home.join("state")).unwrap();
        std::fs::create_dir_all(&custom_bin).unwrap();
        let shell = counting_shell(&root_dir);
        let cache_path = root_dir.join("cache").join(CACHE_FILE_NAME);
        let config_home = root_dir.join("config");
        let data_home = root_dir.join("data");
        let env = |name: &str| match name {
            "XDG_CONFIG_HOME" => Some(config_home.clone().into_os_string()),
            "XDG_DATA_HOME" => Some(data_home.clone().into_os_string()),
            _ => None,
        };
        let launcher = Some(OsStr::new("/usr/bin:/bin"));
        let now = 1_700_000_000u64;

        let (login, pending) = read_or_cached_at(
            &shell,
            &home,
            launcher,
            Duration::from_secs(10),
            Some(&cache_path),
            Some(now),
            &env,
        )
        .unwrap();
        let expected = OsString::from(format!("{}:/usr/bin", custom_bin.display()));
        assert_eq!(login, expected);
        assert_eq!(invocation_count(&home), 1);
        assert!(!cache_path.exists());
        assert!(!cache_path.parent().unwrap().exists());

        let pending = pending.expect("cache miss should prepare a deferred write");
        assert_eq!(pending.path, cache_path);
        write_cache_entry(&pending.path, &pending.entry).unwrap();
        assert_eq!(
            std::fs::symlink_metadata(&cache_path).unwrap().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::symlink_metadata(cache_path.parent().unwrap())
                .unwrap()
                .mode()
                & 0o777,
            0o700
        );

        let (cached_login, cached_pending) = read_or_cached_at(
            &shell,
            &home,
            launcher,
            Duration::from_secs(10),
            Some(&cache_path),
            Some(now + 30),
            &env,
        )
        .unwrap();
        assert_eq!(cached_login, expected);
        assert!(cached_pending.is_none());
        assert_eq!(
            invocation_count(&home),
            1,
            "cache hit must not invoke the login shell"
        );
    }

    #[test]
    fn adopt_cache_invalidates_on_rc_edit_conf_d_edit_fish_vars_new_tool_dir_and_removed_path_dir()
    {
        let root = tempfile::tempdir().unwrap();
        let root_dir = root.path().canonicalize().unwrap();
        let home = root_dir.join("home");
        let custom_bin = home.join("custom-bin");
        let config_home = root_dir.join("config");
        let data_home = root_dir.join("data");
        std::fs::create_dir_all(home.join("state")).unwrap();
        std::fs::create_dir_all(&custom_bin).unwrap();
        let shell = counting_shell(&root_dir);
        let cache_path = root_dir.join("cache").join(CACHE_FILE_NAME);
        let env = |name: &str| match name {
            "XDG_CONFIG_HOME" => Some(config_home.clone().into_os_string()),
            "XDG_DATA_HOME" => Some(data_home.clone().into_os_string()),
            _ => None,
        };
        let launcher = Some(OsStr::new("/usr/bin"));
        let now = 1_700_000_000u64;

        let mut expected_invocations = 0usize;
        let mut probe_and_expect_miss = |reason: &str| -> usize {
            let (_, pending) = read_or_cached_at(
                &shell,
                &home,
                launcher,
                Duration::from_secs(10),
                Some(&cache_path),
                Some(now),
                &env,
            )
            .unwrap();
            expected_invocations += 1;
            assert_eq!(
                invocation_count(&home),
                expected_invocations,
                "expected cache miss after {reason}"
            );
            let pending = pending.expect("cache miss should produce pending write");
            write_cache_entry(&pending.path, &pending.entry).unwrap();

            let (_, hit_pending) = read_or_cached_at(
                &shell,
                &home,
                launcher,
                Duration::from_secs(10),
                Some(&cache_path),
                Some(now + 1),
                &env,
            )
            .unwrap();
            assert!(hit_pending.is_none(), "expected cache hit after {reason}");
            assert_eq!(invocation_count(&home), expected_invocations);
            expected_invocations
        };

        probe_and_expect_miss("initial cold start");

        // 1. User rc file creation and content-length edit.
        let profile = home.join(".profile");
        std::fs::write(&profile, "# v1\n").unwrap();
        probe_and_expect_miss("creating ~/.profile");
        std::fs::write(&profile, "# v2 with updated content length\n").unwrap();
        probe_and_expect_miss("editing ~/.profile");

        // 2. Fish conf.d entry creation and edit.
        let conf_d = config_home.join("fish/conf.d");
        std::fs::create_dir_all(&conf_d).unwrap();
        let conf_entry = conf_d.join("tools.fish");
        std::fs::write(&conf_entry, "set -gx A 1\n").unwrap();
        probe_and_expect_miss("creating fish conf.d entry");
        std::fs::write(&conf_entry, "set -gx A 123456789\n").unwrap();
        probe_and_expect_miss("editing fish conf.d entry");

        // 3. Fish universal variables file creation and edit.
        let fish_vars = config_home.join("fish/fish_variables");
        std::fs::write(&fish_vars, "SETUVAR fish_user_paths:/opt/a\n").unwrap();
        probe_and_expect_miss("creating fish_variables");
        std::fs::write(&fish_vars, "SETUVAR fish_user_paths:/opt/a:/opt/b\n").unwrap();
        probe_and_expect_miss("editing fish_variables");

        // 4. New tool directory creation (and stability when only its contents change).
        let local_bin = home.join(".local/bin");
        std::fs::create_dir_all(&local_bin).unwrap();
        let invocations = probe_and_expect_miss("creating ~/.local/bin");
        std::fs::write(local_bin.join("tool"), "#!/bin/sh\n").unwrap();
        let (_, hit_pending) = read_or_cached_at(
            &shell,
            &home,
            launcher,
            Duration::from_secs(10),
            Some(&cache_path),
            Some(now + 2),
            &env,
        )
        .unwrap();
        assert!(
            hit_pending.is_none(),
            "adding a binary inside an existing tool dir must not invalidate the cache"
        );
        assert_eq!(invocation_count(&home), invocations);

        std::fs::create_dir_all(data_home.join("mise/shims")).unwrap();
        probe_and_expect_miss("creating $XDG_DATA_HOME/mise/shims");

        // 5. Removal of a directory named by the cached PATH.
        std::fs::remove_dir(&custom_bin).unwrap();
        probe_and_expect_miss("removing a directory present in cached PATH");
    }

    #[test]
    fn adopt_cache_rejects_expired_future_skew_corrupt_symlink_and_world_readable_files() {
        let root = tempfile::tempdir().unwrap();
        let root_dir = root.path().canonicalize().unwrap();
        let home = root_dir.join("home");
        let existing_bin = home.join("custom-bin");
        std::fs::create_dir_all(&existing_bin).unwrap();
        let cache_dir = root_dir.join("cache");
        let cache_path = cache_dir.join(CACHE_FILE_NAME);
        let login_path = format!("{}:/usr/bin", existing_bin.display());
        let fingerprint = "0123456789abcdef".to_owned();
        let created = 1_700_000_000u64;
        let entry = CachedLoginPath {
            version: CACHE_VERSION,
            fingerprint: fingerprint.clone(),
            path_dir_presence: path_dir_presence_hash(OsStr::new(&login_path)),
            created_at_unix_secs: created,
            login_path: login_path.clone(),
        };
        write_cache_entry(&cache_path, &entry).unwrap();

        // Baseline valid read, plus boundary checks for TTL and clock skew.
        assert_eq!(
            read_valid_cache(&cache_path, &fingerprint, Some(created)),
            Some(OsString::from(&login_path))
        );
        assert_eq!(
            read_valid_cache(
                &cache_path,
                &fingerprint,
                Some(created + CACHE_TTL.as_secs() - 1)
            ),
            Some(OsString::from(&login_path))
        );
        assert_eq!(
            read_valid_cache(
                &cache_path,
                &fingerprint,
                Some(created - MAX_CLOCK_SKEW_SECS)
            ),
            Some(OsString::from(&login_path))
        );

        // Expired entry and missing clock.
        assert_eq!(
            read_valid_cache(
                &cache_path,
                &fingerprint,
                Some(created + CACHE_TTL.as_secs())
            ),
            None
        );
        assert_eq!(read_valid_cache(&cache_path, &fingerprint, None), None);

        // Created further in the future than MAX_CLOCK_SKEW_SECS.
        assert_eq!(
            read_valid_cache(
                &cache_path,
                &fingerprint,
                Some(created - MAX_CLOCK_SKEW_SECS - 1)
            ),
            None
        );

        // Symlink to a valid private cache file must be rejected.
        let symlink_path = cache_dir.join("symlink-login-path.json");
        std::os::unix::fs::symlink(&cache_path, &symlink_path).unwrap();
        assert_eq!(
            read_valid_cache(&symlink_path, &fingerprint, Some(created)),
            None
        );

        // Symlink parent directory must be refused by both reads and writes.
        let symlink_dir = root_dir.join("cache-link");
        std::os::unix::fs::symlink(&cache_dir, &symlink_dir).unwrap();
        let symlink_dir_cache = symlink_dir.join(CACHE_FILE_NAME);
        assert_eq!(
            read_valid_cache(&symlink_dir_cache, &fingerprint, Some(created)),
            None
        );
        assert!(write_cache_entry(&symlink_dir_cache, &entry).is_err());

        // Group/world-readable parent directory must be rejected read-only.
        std::fs::set_permissions(&cache_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            read_valid_cache(&cache_path, &fingerprint, Some(created)),
            None
        );
        assert_eq!(
            std::fs::symlink_metadata(&cache_dir).unwrap().mode() & 0o777,
            0o755
        );
        std::fs::set_permissions(&cache_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

        // World-readable and group-readable cache files must be rejected without mutating mode.
        std::fs::set_permissions(&cache_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            read_valid_cache(&cache_path, &fingerprint, Some(created)),
            None
        );
        assert_eq!(
            std::fs::symlink_metadata(&cache_path).unwrap().mode() & 0o777,
            0o644
        );
        std::fs::set_permissions(&cache_path, std::fs::Permissions::from_mode(0o640)).unwrap();
        assert_eq!(
            read_valid_cache(&cache_path, &fingerprint, Some(created)),
            None
        );

        // Corrupt JSON, wrong version, and NUL byte in login_path.
        std::fs::set_permissions(&cache_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::write(&cache_path, b"{not valid json").unwrap();
        assert_eq!(
            read_valid_cache(&cache_path, &fingerprint, Some(created)),
            None
        );

        let wrong_version = CachedLoginPath {
            version: CACHE_VERSION + 1,
            ..entry.clone()
        };
        write_cache_entry(&cache_path, &wrong_version).unwrap();
        assert_eq!(
            read_valid_cache(&cache_path, &fingerprint, Some(created)),
            None
        );

        let with_nul = CachedLoginPath {
            path_dir_presence: path_dir_presence_hash(OsStr::new("/usr/bin\0/bin")),
            login_path: "/usr/bin\0/bin".to_owned(),
            ..entry
        };
        write_cache_entry(&cache_path, &with_nul).unwrap();
        assert_eq!(
            read_valid_cache(&cache_path, &fingerprint, Some(created)),
            None
        );
    }

    #[test]
    fn adopt_cache_does_not_cache_shell_timeout() {
        let root = tempfile::tempdir().unwrap();
        let root_dir = root.path().canonicalize().unwrap();
        let home = root_dir.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let shell = install_shell(&root_dir, "#!/bin/sh\nsleep 30 &\nexec sleep 30\n");
        let cache_path = root_dir.join("cache").join(CACHE_FILE_NAME);
        let result = read_or_cached_at(
            &shell,
            &home,
            Some(OsStr::new("/usr/bin")),
            Duration::from_millis(250),
            Some(&cache_path),
            Some(1_700_000_000),
            &|_| None,
        );
        assert!(result.is_none());
        assert!(!cache_path.exists());
    }

    #[test]
    fn read_in_mode_scrubs_terminal_integration_env_but_preserves_term_and_tmux() {
        const CHILD: &str = "CAGENTS_TEST_TERMINAL_ENV_SCRUB";
        if std::env::var_os(CHILD).is_some() {
            let home = tempfile::tempdir().unwrap();
            let checked = TERMINAL_INTEGRATION_ENVIRONMENT.join(" ");
            let script = format!(
                r#"#!/bin/sh
for var in {checked}; do
    eval "val=\${{$var+set}}"
    if [ "$val" = set ]; then
        exit 11
    fi
done
[ "$TERM" = "xterm-256color" ] || exit 12
[ "$TMUX" = "/tmp/tmux-1000/default,123,0" ] || exit 13
[ "$STY" = "1234.pts-0.host" ] || exit 14
[ "$ZELLIJ" = "0" ] || exit 15
PATH="/opt/scrubbed-ok/bin:/usr/bin"
eval "$3"
"#
            );
            let shell = install_shell(home.path(), &script);
            let path = read_in_mode(
                &shell,
                "-il",
                home.path(),
                Some(OsStr::new("/usr/bin")),
                None,
                Instant::now() + Duration::from_secs(10),
            );
            assert_eq!(path, Some(OsString::from("/opt/scrubbed-ok/bin:/usr/bin")));
            return;
        }
        for preserved in ["TERM", "TMUX", "STY", "ZELLIJ"] {
            assert!(!TERMINAL_INTEGRATION_ENVIRONMENT.contains(&preserved));
        }
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "account::probe::login_path::tests::read_in_mode_scrubs_terminal_integration_env_but_preserves_term_and_tmux",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("TERM", "xterm-256color")
            .env("TMUX", "/tmp/tmux-1000/default,123,0")
            .env("STY", "1234.pts-0.host")
            .env("ZELLIJ", "0");
        for name in TERMINAL_INTEGRATION_ENVIRONMENT {
            command.env(name, "1");
        }
        let status = command.status().unwrap();
        assert!(status.success(), "child test exited with {status}");
    }
}
