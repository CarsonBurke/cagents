use super::*;

/// Shared native launch policy for UI drafts and durable daemon executions.
#[cfg(any(feature = "host", feature = "ui"))]
pub fn fresh_session(
    provider: Provider,
    id: crate::model::TerminalId,
    working_directory: std::path::PathBuf,
    account: &crate::account::Account,
) -> Result<Session, String> {
    fresh_session_inner(provider, id, working_directory, account, true)
}

/// Like [`fresh_session`], without synchronously reading Claude's on-disk
/// settings files on the caller's thread. UI drafts resolve the effective
/// default off-thread for display and the daemon resolves it at launch when
/// the recipe leaves permission mode unset.
#[cfg(any(feature = "host", feature = "ui"))]
pub fn fresh_draft_session(
    provider: Provider,
    id: crate::model::TerminalId,
    working_directory: std::path::PathBuf,
    account: &crate::account::Account,
) -> Result<Session, String> {
    fresh_session_inner(provider, id, working_directory, account, false)
}

#[cfg(any(feature = "host", feature = "ui"))]
pub(super) fn fresh_session_inner(
    provider: Provider,
    id: crate::model::TerminalId,
    working_directory: std::path::PathBuf,
    account: &crate::account::Account,
    resolve_claude_default: bool,
) -> Result<Session, String> {
    let mut recipe = LaunchRecipe {
        unset_environment: account
            .credential_overrides()
            .iter()
            .map(|name| (*name).into())
            .collect(),
        program: provider.executable().into(),
        arguments: Vec::new(),
        working_directory,
        environment: crate::model::agent_recovery::fresh_native_environment(provider, true),
    };
    // A device reports its daemon's startup environment. Its provider PATH
    // is resolved on the device when this draft starts.
    if crate::device::is_remote() {
        recipe.environment.remove("PATH");
    }
    if account.provider == provider
        && !(crate::device::is_remote()
            && matches!(account.home, crate::account::AccountHome::System))
    {
        account.bind_home(&mut recipe)?;
    }
    recipe
        .environment
        .retain(|name, _| !recipe.unset_environment.contains(name));
    match provider {
        // A shared listener lets CLI and native views use the same thread.
        Provider::Codex => recipe
            .arguments
            .extend(["--remote".into(), "unix://".into()]),
        Provider::Omp => {
            let root = provider
                .session_root(&recipe)
                .ok_or("Cannot locate the configured account for a new conversation")?;
            recipe.arguments.extend([
                "--session-dir".into(),
                root.join("sessions/native").to_string_lossy().into_owned(),
            ]);
        }
        Provider::Claude => {
            // Claude's stream-json/print transport reports `default` even when
            // the interactive CLI's configured default is Auto. Pin the
            // configured user choice before the first native prompt. Managed
            // logins follow the current global default; independent homes
            // retain their own. Explicit environment choices and project
            // settings remain under Claude's own handling.
            if resolve_claude_default && let Some(mode) = claude_configured_default_mode(&recipe) {
                recipe.arguments.extend(["--permission-mode".into(), mode]);
            }
        }
        // An ACP agent opens a new session with no option of its own.
        // Antigravity's conversation follows the person's own settings when
        // its daemon starts it, on the machine that runs the agent.
        Provider::Antigravity | Provider::Muse => {
            if !provider.has_native_chat() {
                return Err(provider.native_chat_refusal());
            }
        }
    }
    Ok(Session {
        native_continuity: Default::default(),
        owned_codex_listener: None,
        id,
        launch: Launch {
            provider,
            recipe,
            session_id: None,
            draft_model: None,
        },
        proof: None,
        terminal: None,
    })
}

/// Whether an Antigravity launch's command line names the mode it runs in, or
/// the switch that has it ask nothing: its own choice, which its settings do
/// not override. Antigravity's terminal has no spelling for its default, so a
/// native launch names that one as `--mode default` (see
/// [`apply_native_permission_mode`]).
#[cfg(any(feature = "host", feature = "ui"))]
pub fn antigravity_names_permissions(recipe: &LaunchRecipe) -> bool {
    antigravity_bypasses(recipe)
        || antigravity_mode(recipe).is_some()
        || crate::agent::antigravity::terminal_permission_override(&recipe.arguments).is_some()
}

/// Whether an Antigravity launch's command line has it approve everything.
pub fn antigravity_bypasses(recipe: &LaunchRecipe) -> bool {
    crate::agent::antigravity::bypass_options(&recipe.arguments)
        .next()
        .is_some()
}

/// Whether the person's own Antigravity settings, which a launch that names no
/// permission choice follows as `agy` does, say to ask nothing
/// (`toolPermission: always-proceed`). The settings are those of the machine
/// that runs the agent, which is where this runs for a conversation's daemon;
/// a window that shows a conversation of another device cannot read them.
/// A project's or an administrator's own choice is not read: Antigravity
/// documents no file for either that sets `toolPermission`.
#[cfg(any(feature = "host", feature = "ui"))]
pub fn antigravity_configured_bypass(recipe: &LaunchRecipe) -> bool {
    if antigravity_names_permissions(recipe) {
        return false;
    }
    // An account's home, when the launch selects one, replaces the user's;
    // one that cannot be read asks.
    let Ok(selected) = crate::agent::antigravity::selected_home(&recipe.arguments) else {
        return false;
    };
    let home = launch_variable(recipe, "HOME")
        .map(std::path::PathBuf::from)
        .filter(|home| home.is_absolute());
    let Some(home) = home.as_deref().or(selected) else {
        return false;
    };
    crate::agent::antigravity::settings_proceed_without_asking(
        &crate::agent::antigravity::settings_path(selected, home),
    )
}

/// The person's own Antigravity settings a launch follows, as `agy` reads
/// them: the selected account home's, or else those under the launch's home.
/// `Ok(None)` when there are none, and an error when they can't be read or
/// where they are can't be told.
#[cfg(feature = "host")]
pub fn antigravity_account_settings(
    recipe: &LaunchRecipe,
) -> std::io::Result<Option<serde_json::Map<String, serde_json::Value>>> {
    let selected = crate::agent::antigravity::selected_home(&recipe.arguments)
        .map_err(std::io::Error::other)?;
    let home = launch_variable(recipe, "HOME")
        .map(std::path::PathBuf::from)
        .filter(|home| home.is_absolute());
    let home = home
        .as_deref()
        .or(selected)
        .ok_or_else(|| std::io::Error::other("the launch names no home"))?;
    crate::agent::antigravity::read_settings(&crate::agent::antigravity::settings_path(
        selected, home,
    ))
}

#[cfg(any(feature = "host", feature = "ui"))]
pub fn claude_configured_default_mode(recipe: &LaunchRecipe) -> Option<String> {
    if crate::device::is_remote()
        || launch_variable(recipe, "CLAUDE_CODE_PERMISSION_MODE").is_some()
    {
        return None;
    }
    managed_permission::claude_configured_mode(recipe, || {
        let homes = crate::account::home::Homes::installation();
        let system_home = crate::account::Account::system(Provider::Claude).resolved_home();
        claude_configured_default_mode_in(recipe, homes.as_ref(), system_home.as_deref())
    })
}

/// The `permissions.defaultMode` a Claude CLI reads itself under `recipe`:
/// its own configuration home's, without the system choice cagents pins
/// for a managed account's native conversation, which a terminal does not
/// receive. A project's own choice, or a remote device's, is unknown.
#[cfg(feature = "host")]
pub(crate) fn claude_settings_default_mode(recipe: &LaunchRecipe) -> Option<String> {
    if crate::device::is_remote()
        || launch_variable(recipe, "CLAUDE_CODE_PERMISSION_MODE").is_some()
    {
        return None;
    }
    super::managed_permission::claude_configured_mode(recipe, || {
        claude_default_mode_in(recipe, None, None, true)
    })
}

#[cfg(any(feature = "host", feature = "ui"))]
pub(super) fn claude_configured_default_mode_in(
    recipe: &LaunchRecipe,
    homes: Option<&crate::account::home::Homes>,
    system_home: Option<&std::path::Path>,
) -> Option<String> {
    claude_default_mode_in(recipe, homes, system_home, false)
}

#[cfg(any(feature = "host", feature = "ui"))]
fn claude_default_mode_in(
    recipe: &LaunchRecipe,
    homes: Option<&crate::account::home::Homes>,
    system_home: Option<&std::path::Path>,
    fail_closed_on_project_error: bool,
) -> Option<String> {
    fn setting(path: &std::path::Path) -> Result<Option<String>, ()> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(None);
            }
            Err(_) => return Err(()),
        };
        let settings: serde_json::Value = serde_json::from_slice(&bytes).map_err(|_| ())?;
        let settings = settings.as_object().ok_or(())?;
        let Some(permissions) = settings.get("permissions") else {
            return Ok(None);
        };
        let Some(value) = permissions.as_object().ok_or(())?.get("defaultMode") else {
            return Ok(None);
        };
        let mode = value.as_str().ok_or(())?;
        matches!(
            mode,
            "default"
                | "manual"
                | "auto"
                | "acceptEdits"
                | "plan"
                | "dontAsk"
                | "bypassPermissions"
        )
        .then(|| Some(mode.to_owned()))
        .ok_or(())
    }

    if launch_variable(recipe, "CLAUDE_CODE_PERMISSION_MODE").is_some() {
        // An explicit environment choice outranks settings.
        return None;
    }
    let (user_home, root) = claude_launch_homes(recipe)?;
    if claude_project_setting(
        recipe,
        user_home.as_deref(),
        &root,
        &["settings.local.json", "settings.json"],
        |path| match setting(path) {
            Ok(Some(_)) => true,
            Ok(None) => false,
            Err(()) => fail_closed_on_project_error,
        },
    ) {
        return None;
    }

    // A managed home isolates a login, not the user's permission preference.
    // Its settings were copied when the account was created and may now be
    // stale. Read the current system choice; explicit launch and project
    // choices still take precedence. Linked homes keep independent settings.
    if homes.is_some_and(|homes| {
        homes
            .managed_identity(&root)
            .is_some_and(|(provider, _)| provider == Provider::Claude)
    }) {
        let mode = system_home
            .and_then(|home| setting(&home.join("settings.json")).ok())
            .flatten();
        // Pin Manual too when the global choice is absent/default, otherwise
        // Claude would fall back to a stale managed-home permission default.
        // Invalid/unreadable global settings must not resurrect stale YOLO.
        return Some(match mode {
            Some(mode) if mode != "default" => mode,
            _ => "manual".to_owned(),
        });
    }

    // Local settings belong to a project; a settings.local.json beside the
    // account's user settings is not a user configuration layer.
    setting(&root.join("settings.json"))
        .ok()?
        .filter(|mode| mode != "default")
}

pub(super) fn launch_variable(recipe: &LaunchRecipe, name: &str) -> Option<String> {
    (!recipe.unset_environment.contains(name))
        .then(|| {
            recipe
                .environment
                .get(name)
                .cloned()
                .or_else(|| std::env::var(name).ok())
        })
        .flatten()
        .filter(|value| !value.is_empty())
}

pub(super) fn claude_launch_homes(
    recipe: &LaunchRecipe,
) -> Option<(Option<std::path::PathBuf>, std::path::PathBuf)> {
    let resolve = |path: std::path::PathBuf| {
        if path.is_absolute() {
            path
        } else {
            recipe.working_directory.join(path)
        }
    };
    let user_home = launch_variable(recipe, "HOME")
        .map(std::path::PathBuf::from)
        .map(resolve);
    let root = launch_variable(recipe, "CLAUDE_CONFIG_DIR")
        .map(std::path::PathBuf::from)
        .map(resolve)
        .or_else(|| user_home.as_ref().map(|home| home.join(".claude")))?;
    Some((user_home, root))
}

pub(super) fn claude_project_setting(
    recipe: &LaunchRecipe,
    user_home: Option<&std::path::Path>,
    root: &std::path::Path,
    files: &[&str],
    has_setting: impl Fn(&std::path::Path) -> bool,
) -> bool {
    let account_settings = std::fs::canonicalize(root.join("settings.json")).ok();
    for directory in recipe.working_directory.ancestors() {
        if user_home == Some(directory) {
            if recipe.working_directory == directory
                && files.contains(&"settings.local.json")
                && has_setting(&directory.join(".claude/settings.local.json"))
            {
                // HOME itself can be a project cwd. Its local setting then
                // belongs to that session, but never to descendant projects.
                return true;
            }
            break;
        }
        if files.iter().any(|name| {
            let path = directory.join(".claude").join(name);
            if account_settings.is_some() && std::fs::canonicalize(&path).ok() == account_settings {
                return false;
            }
            has_setting(&path)
        }) {
            return true;
        }
    }

    false
}

#[cfg(feature = "host")]
pub fn managed_claude_attribution(
    recipe: &LaunchRecipe,
    homes: &crate::account::home::Homes,
    system_home: &std::path::Path,
    sources: &str,
) -> Option<serde_json::Value> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    fn attribution(path: &std::path::Path) -> Option<serde_json::Value> {
        const MAX_SETTINGS: u64 = 1024 * 1024;
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
            .ok()?;
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        let bytes = crate::fs_safety::read_bounded(&mut file, MAX_SETTINGS).ok()?;
        if bytes.len() as u64 > MAX_SETTINGS {
            return None;
        }
        let settings: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
        settings
            .get("attribution")
            .filter(|value| {
                value.as_bool() == Some(false)
                    || value.as_object().is_some_and(|fields| {
                        fields
                            .get("commit")
                            .is_none_or(serde_json::Value::is_string)
                            && fields.get("pr").is_none_or(serde_json::Value::is_string)
                            && fields
                                .get("sessionUrl")
                                .is_none_or(serde_json::Value::is_boolean)
                    })
            })
            .cloned()
    }

    let enabled = |name| sources.split(',').any(|source| source.trim() == name);
    if !enabled("user") {
        return None;
    }
    let (user_home, root) = claude_launch_homes(recipe)?;
    if !homes
        .managed_identity(&root)
        .is_some_and(|(provider, _)| provider == Provider::Claude)
    {
        return None;
    }
    let cwd = &recipe.working_directory;
    let shared = cwd.join(".claude/settings.json");
    if enabled("project")
        && attribution(&shared).is_some()
        && shared.canonicalize().ok() != root.join("settings.json").canonicalize().ok()
    {
        return None;
    }
    if enabled("local") {
        // Current Claude reads personal settings from the primary checkout
        // and continues to read a legacy local file from the starting cwd.
        let from_cwd = attribution(&cwd.join(".claude/settings.local.json")).is_some();
        let from_checkout = || {
            let primary = claude_local_checkout(cwd)?;
            if &primary == cwd || user_home.as_ref() == Some(&primary) {
                return None;
            }
            let uid = unsafe { libc::geteuid() };
            for path in [
                primary.clone(),
                primary.join(".git"),
                primary.join(".claude"),
            ] {
                match std::fs::metadata(path) {
                    Ok(metadata) if metadata.uid() == uid => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    _ => return None,
                }
            }
            attribution(&primary.join(".claude/settings.local.json"))
        };
        if from_cwd || from_checkout().is_some() {
            return None;
        }
    }
    attribution(&system_home.join("settings.json"))
}

/// Find the checkout whose personal settings apply to this Claude session.
#[cfg(feature = "host")]
pub(super) fn claude_local_checkout(directory: &std::path::Path) -> Option<std::path::PathBuf> {
    let (checkout, git) = directory.ancestors().find_map(|checkout| {
        crate::project_location::git_directories(checkout).map(|git| (checkout, git))
    })?;
    if git.private == git.common {
        return Some(checkout.to_path_buf());
    }
    if git.common.file_name().is_some_and(|name| name == ".git") {
        return git.common.parent().map(std::path::Path::to_path_buf);
    }
    crate::repository::RepositoryService::system("git")
        .managed_primary_checkout(directory, &crate::repository::CancellationToken::new())
        .ok()
        .flatten()
}
