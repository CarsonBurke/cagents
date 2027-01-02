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
        provider => {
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

/// Whether a Mistral Vibe terminal of `recipe` may ask nothing whatever
/// approval policy it names, as its environment or the person's own settings
/// say. Where its home is can't be told, it may.
#[cfg(feature = "host")]
pub fn vibe_configured_bypass(recipe: &LaunchRecipe) -> bool {
    use crate::agent::vibe;
    match launch_variable(recipe, vibe::BYPASS_ENV).map(|value| value.to_lowercase()) {
        Some(value) if matches!(value.as_str(), "0" | "false" | "f" | "no" | "n" | "off") => {
            return false;
        }
        Some(_) => return true,
        None => {}
    }
    launch_variable(recipe, vibe::HOME_VARIABLE)
        .map(std::path::PathBuf::from)
        .or_else(|| Some(std::path::PathBuf::from(launch_variable(recipe, "HOME")?).join(".vibe")))
        .is_none_or(|home| vibe::settings_bypass(&recipe.working_directory.join(home)))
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

/// Whether something other than the account's settings may choose the mode a
/// Claude conversation of `recipe` starts in, which is then Claude Code's to
/// read: the environment, or a file of the project's.
pub fn claude_mode_is_chosen_elsewhere(recipe: &LaunchRecipe) -> bool {
    if launch_variable(recipe, "CLAUDE_CODE_PERMISSION_MODE").is_some() {
        return true;
    }
    claude_launch_homes(recipe).is_none_or(|(user_home, root)| {
        claude_project_setting(
            recipe,
            user_home.as_deref(),
            &root,
            &["settings.local.json", "settings.json"],
            |path| !matches!(claude_mode_setting(path), Ok(None)),
        )
    })
}

/// The mode a Claude conversation of `recipe` starts in without the files of a
/// project the person turned off, whose own choice
/// [`claude_configured_default_mode`] leaves to Claude Code.
#[cfg(feature = "host")]
pub fn claude_own_default_mode(recipe: &LaunchRecipe) -> Option<String> {
    if crate::device::is_remote() || claude_environment_names_mode(recipe) {
        return None;
    }
    managed_permission::claude_configured_mode(recipe, || {
        let homes = crate::account::home::Homes::installation();
        let system_home = crate::account::Account::system(Provider::Claude).resolved_home();
        let (_, root) = claude_launch_homes(recipe)?;
        claude_account_default_mode(&root, homes.as_ref(), system_home.as_deref())
    })
}

/// Whether the environment of `recipe` names Claude Code's permission mode,
/// which comes before the one of any settings file.
#[cfg(feature = "host")]
pub fn claude_environment_names_mode(recipe: &LaunchRecipe) -> bool {
    launch_variable(recipe, "CLAUDE_CODE_PERMISSION_MODE").is_some()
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

/// Whether Claude Code's settings layers enable its Bash sandbox (`sandbox.enabled`)
/// for a session launched with `recipe` and `arguments` (#7865).
#[cfg(feature = "host")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClaudeSandbox {
    /// Every applicable layer was read and the effective `sandbox.enabled` is
    /// absent or `false`.
    Disabled,
    /// The highest-precedence setting enables `sandbox.enabled: true`.
    Enabled,
    /// A settings layer, CLI flag, or path could not be read or parsed, so
    /// cagents cannot rule out Claude Code's sandbox.
    Unreadable,
}

/// Reads `sandbox.enabled` across Claude Code's settings layers (user, project,
/// local, CLI `--settings`, and managed), failing closed when a layer or flag
/// cannot be read or parsed (#7865).
///
/// When `observed` is `true` (an agent CLI observed inside a shell without a
/// launch-time snapshot), writable project and local layers can only tighten
/// `sandbox.enabled` to `true`, never clear a user-level `sandbox.enabled: true`
/// back to `false`.
#[cfg(feature = "host")]
pub(crate) fn claude_settings_sandbox(
    recipe: &LaunchRecipe,
    arguments: &[String],
    observed: bool,
) -> ClaudeSandbox {
    if crate::device::is_remote() {
        return ClaudeSandbox::Unreadable;
    }
    claude_settings_sandbox_in(
        recipe,
        arguments,
        super::managed_permission::claude_managed_directory(),
        observed,
    )
}

#[cfg(feature = "host")]
pub(super) fn claude_settings_sandbox_in(
    recipe: &LaunchRecipe,
    arguments: &[String],
    managed_directory: &std::path::Path,
    observed: bool,
) -> ClaudeSandbox {
    use std::io::ErrorKind;
    use std::os::unix::fs::OpenOptionsExt;

    const MAX_SETTINGS_BYTES: u64 = 8 * 1024 * 1024;

    fn parse_sandbox_bytes(bytes: &[u8]) -> Result<Option<bool>, ()> {
        let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
        let settings: serde_json::Value = serde_json::from_slice(bytes).map_err(|_| ())?;
        let settings = settings.as_object().ok_or(())?;
        let Some(sandbox) = settings.get("sandbox") else {
            return Ok(None);
        };
        if sandbox.is_null() {
            return Ok(None);
        }
        let sandbox = sandbox.as_object().ok_or(())?;
        match sandbox.get("enabled") {
            None => Ok(None),
            Some(serde_json::Value::Bool(enabled)) => Ok(Some(*enabled)),
            Some(_) => Err(()),
        }
    }

    fn read_sandbox_file(path: &std::path::Path, required: bool) -> Result<Option<bool>, ()> {
        let mut file = match std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
            .open(path)
        {
            Ok(file) => file,
            Err(error)
                if !required
                    && matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) =>
            {
                return Ok(None);
            }
            Err(_) => return Err(()),
        };
        if !file.metadata().map_err(|_| ())?.is_file() {
            return Err(());
        }
        let bytes =
            crate::fs_safety::read_bounded(&mut file, MAX_SETTINGS_BYTES).map_err(|_| ())?;
        if bytes.len() as u64 > MAX_SETTINGS_BYTES {
            return Err(());
        }
        parse_sandbox_bytes(&bytes)
    }

    fn apply(
        enabled: &mut bool,
        unreadable: &mut bool,
        outcome: Result<Option<bool>, ()>,
        tighten_only: bool,
    ) {
        match outcome {
            Ok(Some(value)) => {
                if tighten_only {
                    *enabled |= value;
                } else {
                    *enabled = value;
                }
            }
            Ok(None) => {}
            Err(()) => *unreadable = true,
        }
    }

    let Some(options) =
        crate::agent_execution::permission::launched_options(Provider::Claude, arguments)
    else {
        return ClaudeSandbox::Unreadable;
    };

    // Fail closed if `--bare` carries an inline value such as `--bare=false`.
    // The switch itself changes nothing here: Claude Code still reads every
    // settings layer under it, as under `--safe-mode`.
    if options
        .iter()
        .any(|(flag, value)| *flag == "--bare" && value.is_some())
    {
        return ClaudeSandbox::Unreadable;
    }
    let (mut use_user, mut use_project, mut use_local) = (true, true, true);

    if let Some((_, raw_sources)) = options
        .iter()
        .rev()
        .find(|(flag, _)| *flag == "--setting-sources")
    {
        let Some(raw_sources) = raw_sources else {
            return ClaudeSandbox::Unreadable;
        };
        use_user = false;
        use_project = false;
        use_local = false;
        if !raw_sources.trim().is_empty() {
            for token in raw_sources.split(',') {
                match token.trim() {
                    "user" => use_user = true,
                    "project" => use_project = true,
                    "local" => use_local = true,
                    _ => return ClaudeSandbox::Unreadable,
                }
            }
        }
    }

    let mut enabled = false;
    let mut unreadable = false;

    let resolve = |path: std::path::PathBuf| {
        if path.is_absolute() {
            path
        } else {
            recipe.working_directory.join(path)
        }
    };
    let canonical_or_raw = |path: std::path::PathBuf| std::fs::canonicalize(&path).unwrap_or(path);
    let user_home = launch_variable(recipe, "HOME")
        .map(std::path::PathBuf::from)
        .map(resolve);
    if user_home.as_ref().is_some_and(|home| !home.is_absolute()) {
        unreadable = true;
    }
    let user_home = user_home.map(canonical_or_raw);
    let root = launch_variable(recipe, "CLAUDE_CONFIG_DIR")
        .map(std::path::PathBuf::from)
        .map(resolve)
        .or_else(|| user_home.as_ref().map(|home| home.join(".claude")));
    let account_settings = use_user
        .then(|| {
            root.as_ref()
                .filter(|root| root.is_absolute())
                .and_then(|root| std::fs::canonicalize(root.join("settings.json")).ok())
        })
        .flatten();

    // Layer 1: user settings (`<root>/settings.json`).
    if use_user {
        match &root {
            Some(root) if root.is_absolute() => apply(
                &mut enabled,
                &mut unreadable,
                read_sandbox_file(&root.join("settings.json"), false),
                false,
            ),
            _ => unreadable = true,
        }
    }

    // Collect project/local ancestors from farthest ancestor down to cwd,
    // stopping before `user_home`, whose own files belong only to a session
    // running in it. Canonicalize `working_directory` so
    // symlinked `$HOME` (e.g. macOS `/var` -> `/private/var`, Silverblue
    // `/home` -> `/var/home`) matches `user_home` consistently.
    let canonical_cwd = if recipe.working_directory.is_absolute() {
        Some(canonical_or_raw(recipe.working_directory.clone()))
    } else {
        None
    };
    let ancestors: Vec<&std::path::Path> = if use_project || use_local {
        if let Some(cwd) = canonical_cwd.as_deref() {
            let mut dirs = Vec::new();
            for directory in cwd.ancestors() {
                let at_home = user_home.as_deref() == Some(directory);
                if !at_home || directory == cwd {
                    dirs.push(directory);
                }
                if at_home {
                    break;
                }
            }
            dirs.reverse();
            dirs
        } else {
            unreadable = true;
            Vec::new()
        }
    } else {
        Vec::new()
    };

    // Layer 2: project settings (`<dir>/.claude/settings.json`).
    if use_project {
        for directory in &ancestors {
            let path = directory.join(".claude/settings.json");
            if account_settings.is_some() && std::fs::canonicalize(&path).ok() == account_settings {
                continue;
            }
            apply(
                &mut enabled,
                &mut unreadable,
                read_sandbox_file(&path, false),
                observed,
            );
        }
    }

    // Layer 3: local settings (`<primary>/.claude/settings.local.json` and
    // `<dir>/.claude/settings.local.json`).
    if use_local && let Some(cwd) = canonical_cwd.as_deref() {
        if let Some(primary) = claude_local_checkout(cwd).map(canonical_or_raw)
            && Some(primary.as_path()) != user_home.as_deref()
            && !ancestors.contains(&primary.as_path())
        {
            apply(
                &mut enabled,
                &mut unreadable,
                read_sandbox_file(&primary.join(".claude/settings.local.json"), false),
                observed,
            );
        }
        for directory in &ancestors {
            let path = directory.join(".claude/settings.local.json");
            apply(
                &mut enabled,
                &mut unreadable,
                read_sandbox_file(&path, false),
                observed,
            );
        }
    }

    // Layer 4: explicit CLI `--settings` values (inline JSON or file paths),
    // applied in command-line order whatever `--setting-sources` names.
    for (flag, value) in &options {
        if *flag != "--settings" {
            continue;
        }
        let Some(value) = value else {
            unreadable = true;
            continue;
        };
        if value.trim_start().starts_with('{') {
            apply(
                &mut enabled,
                &mut unreadable,
                parse_sandbox_bytes(value.as_bytes()),
                false,
            );
        } else {
            let candidate = std::path::PathBuf::from(value);
            if candidate.is_absolute() {
                apply(
                    &mut enabled,
                    &mut unreadable,
                    read_sandbox_file(&candidate, true),
                    observed,
                );
            } else if recipe.working_directory.is_absolute() {
                apply(
                    &mut enabled,
                    &mut unreadable,
                    read_sandbox_file(&recipe.working_directory.join(candidate), true),
                    observed,
                );
            } else {
                unreadable = true;
            }
        }
    }

    // Layer 5: managed policy (`managed-settings.json`,
    // `managed-settings.d/*.json`, and any `CLAUDE_CODE_MANAGED_SETTINGS_PATH`
    // override), always read even under `--setting-sources ""`.
    apply(
        &mut enabled,
        &mut unreadable,
        read_sandbox_file(&managed_directory.join("managed-settings.json"), false),
        false,
    );
    let drop_in_dir = managed_directory.join("managed-settings.d");
    match std::fs::read_dir(&drop_in_dir) {
        Ok(entries) => {
            let mut drop_ins = Vec::new();
            for entry in entries {
                match entry {
                    Ok(entry) => {
                        if entry.file_name().as_encoded_bytes().starts_with(b".") {
                            continue;
                        }
                        let path = entry.path();
                        if path.extension().is_some_and(|ext| ext == "json") {
                            drop_ins.push(path);
                        }
                    }
                    Err(_) => unreadable = true,
                }
            }
            drop_ins.sort_unstable();
            for path in drop_ins {
                apply(
                    &mut enabled,
                    &mut unreadable,
                    read_sandbox_file(&path, false),
                    false,
                );
            }
        }
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {}
        Err(_) => unreadable = true,
    }
    if let Some(override_path) = launch_variable(recipe, "CLAUDE_CODE_MANAGED_SETTINGS_PATH") {
        let candidate = std::path::PathBuf::from(override_path);
        if candidate.is_absolute() {
            apply(
                &mut enabled,
                &mut unreadable,
                read_sandbox_file(&candidate, true),
                true,
            );
        } else {
            unreadable = true;
        }
    }

    // Prefer `Unreadable` (`Tier::Ask`) over `Enabled` (`Tier::AutoEdit`) so an
    // unreadable layer stays strictly monotonic and cannot be raised from `Ask`
    // to `AutoEdit` by writing `sandbox.enabled: true` into a writable layer
    // (#8594).
    if unreadable {
        ClaudeSandbox::Unreadable
    } else if enabled {
        ClaudeSandbox::Enabled
    } else {
        ClaudeSandbox::Disabled
    }
}

pub(super) fn claude_configured_default_mode_in(
    recipe: &LaunchRecipe,
    homes: Option<&crate::account::home::Homes>,
    system_home: Option<&std::path::Path>,
) -> Option<String> {
    claude_default_mode_in(recipe, homes, system_home, false)
}

fn claude_default_mode_in(
    recipe: &LaunchRecipe,
    homes: Option<&crate::account::home::Homes>,
    system_home: Option<&std::path::Path>,
    fail_closed_on_project_error: bool,
) -> Option<String> {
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
        |path| match claude_mode_setting(path) {
            Ok(Some(_)) => true,
            Ok(None) => false,
            Err(()) => fail_closed_on_project_error,
        },
    ) {
        return None;
    }
    claude_account_default_mode(&root, homes, system_home)
}

/// The `permissions.defaultMode` the settings file at `path` sets.
fn claude_mode_setting(path: &std::path::Path) -> Result<Option<String>, ()> {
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
        "default" | "manual" | "auto" | "acceptEdits" | "plan" | "dontAsk" | "bypassPermissions"
    )
    .then(|| Some(mode.to_owned()))
    .ok_or(())
}

/// The mode the settings of the account at `root` start a conversation in.
fn claude_account_default_mode(
    root: &std::path::Path,
    homes: Option<&crate::account::home::Homes>,
    system_home: Option<&std::path::Path>,
) -> Option<String> {
    // A managed home isolates a login, not the user's permission preference.
    // Its settings were copied when the account was created and may now be
    // stale. Read the current system choice; explicit launch and project
    // choices still take precedence. Linked homes keep independent settings.
    if homes.is_some_and(|homes| {
        homes
            .managed_identity(root)
            .is_some_and(|(provider, _)| provider == Provider::Claude)
    }) {
        let mode = system_home
            .and_then(|home| claude_mode_setting(&home.join("settings.json")).ok())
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
    claude_mode_setting(&root.join("settings.json"))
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

#[doc(hidden)]
pub fn claude_launch_homes(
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

/// Every Claude settings file that applies to `recipe` (user, project, local,
/// primary worktree checkout, and managed policy including `managed-settings.d`
/// and `CLAUDE_CODE_MANAGED_SETTINGS_PATH`). Returns `Err(())` if an expected
/// directory (such as `managed-settings.d`) cannot be enumerated.
#[cfg(feature = "host")]
#[doc(hidden)]
#[allow(clippy::result_unit_err)]
pub fn claude_permission_settings_files(
    recipe: &LaunchRecipe,
    session_root: &std::path::Path,
) -> Result<Vec<std::path::PathBuf>, ()> {
    use std::io::ErrorKind;

    let mut files = vec![
        session_root.join("settings.json"),
        session_root.join("settings.local.json"),
    ];
    let canonical_cwd = std::fs::canonicalize(&recipe.working_directory).map_err(|_| ())?;
    if let Some(primary) = claude_local_checkout(&canonical_cwd) {
        files.push(primary.join(".claude/settings.local.json"));
    }
    for directory in canonical_cwd.ancestors() {
        files.push(directory.join(".claude/settings.json"));
        files.push(directory.join(".claude/settings.local.json"));
    }
    let managed = super::managed_permission::claude_managed_directory();
    files.push(managed.join("managed-settings.json"));
    let drop_in_dir = managed.join("managed-settings.d");
    match std::fs::read_dir(&drop_in_dir) {
        Ok(entries) => {
            let mut drop_ins = Vec::new();
            for entry in entries {
                let entry = entry.map_err(|_| ())?;
                if entry.file_name().as_encoded_bytes().starts_with(b".") {
                    continue;
                }
                let path = entry.path();
                if path.extension().is_some_and(|ext| ext == "json") {
                    drop_ins.push(path);
                }
            }
            drop_ins.sort_unstable();
            files.extend(drop_ins);
        }
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {}
        Err(_) => return Err(()),
    }
    if let Some(override_path) = launch_variable(recipe, "CLAUDE_CODE_MANAGED_SETTINGS_PATH") {
        let candidate = std::path::PathBuf::from(override_path);
        if candidate.is_absolute() {
            files.push(candidate);
        } else {
            return Err(());
        }
    }
    Ok(files)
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
