//! Antigravity's ACP server, `agy acp`.
//!
//! A conversation's launch is the terminal command that runs it, `agy` with
//! its own options; this turns it into `agy acp` with the options that
//! command also takes, and the session settings `agy` would have started in.
//! Telemetry is disabled for the ACP server.
use super::{
    Profile, Settings, Startup,
    antigravity_records::Records,
    antigravity_rules::{elsewhere, read_plain},
};
use crate::agent::Provider;
use crate::agent::antigravity::{
    ACP_HOME_ALIAS, BYPASS_SWITCH, HOME_OPTION, TERMINAL_STRICT_SETTINGS, read_settings, same_name,
    selected_home, spelled, terminal_settings_options,
};
use crate::agent_execution::permission::Restriction;
use crate::chat::{self, Launch, failure::permission, protocol::RecordedMode};
use crate::instance::{OwnedLock, owned_file_lock};
use serde_json::Value;
use std::{
    fs::OpenOptions,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Component, Path, PathBuf},
    sync::Arc,
};

pub static PROFILE: Profile = Profile {
    provider: Provider::Antigravity,
    label: "Antigravity",
    acp_program: None,
    acp_args: &["acp", "--disable-telemetry"],
    launch,
    max_image_bytes: chat::ACP_MAX_IMAGE_BYTES,
    modes: crate::agent::ANTIGRAVITY_MODES,
    offers_model: |_| true,
    sign_in_required: super::auth_required,
    sign_in_advice: Some(crate::agent::antigravity::chat_sign_in_advice),
    rereads_sign_in: true,
    // As recorded from 1.5.17: a prompt sent mid-turn answers the running
    // one with `end_turn` and goes on with its work, and `session/cancel`
    // fails the background commands the turn started, which run on after
    // the model stops waiting for them.
    steers: true,
    cancel_stops_background: true,
    backgrounds_commands: true,
    subagents: true,
    picks_names: false,
    // Gemini through Antigravity sends no raw reasoning, only short
    // first-person summaries of its progress between tool calls.
    thoughts_narrate: true,
    // What 1.5.30 lists before the skills, and `/usage`, which 1.6.4 lists
    // after them. Its `/swarm`,
    // `/agy-customizations` and `/antigravity-guide` are skills.
    commands: &[
        "goal", "compact", "schedule", "browser", "plan", "grill-me", "teamwork", "learn", "boost",
        "usage",
    ],
    // As recorded from 1.5.30: the agent reads the `SKILL.md` of every
    // `/name` a message names, wherever it is, the first and the rest alike.
    skill_reach: chat::SkillReach::Anywhere,
    tracks_timers: true,
    prefer_loaded_model: false,
    logs: None,
};

/// `agy acp` silently skips relative paths. Expand them in the chat's
/// environment, without resolving symlinks or consulting the daemon's home.
fn added_directory(launch: &Launch, value: &str) -> Result<PathBuf, &'static str> {
    if value.is_empty() || value.contains('\0') {
        return Err("Antigravity needs a folder for --add-dir");
    }
    let path = Path::new(value);
    let directory = if let Ok(rest) = path.strip_prefix("~") {
        let home = launch
            .recipe
            .environment
            .get("HOME")
            .filter(|_| !launch.recipe.unset_environment.contains("HOME"))
            .map(Path::new)
            .filter(|home| home.is_absolute())
            .ok_or("Antigravity needs an absolute HOME to expand ~ in --add-dir")?;
        if rest.as_os_str().is_empty() {
            home.to_owned()
        } else {
            home.join(rest)
        }
    } else {
        launch.recipe.working_directory.join(path)
    };
    if !directory.is_absolute() {
        return Err("Antigravity needs an absolute working directory for a relative --add-dir");
    }
    Ok(directory)
}

fn launch(launch: &Launch) -> Result<Startup, String> {
    let mut settings = Settings::default();
    let mut arguments: Vec<String> = PROFILE
        .acp_args
        .iter()
        .map(|&argument| argument.to_owned())
        .collect();
    let mut bypass = false;
    if let Some(home) = selected_home(&launch.recipe.arguments)? {
        arguments.extend([
            HOME_OPTION.into(),
            home.to_str().expect("home came from argv").into(),
        ]);
    }
    let mut given = launch.recipe.arguments.iter();
    while let Some(argument) = given.next() {
        let (name, inline) = argument
            .split_once('=')
            .map_or((argument.as_str(), None), |(name, value)| {
                (name, Some(value))
            });
        let mut value = || -> Result<String, String> {
            match inline {
                Some(value) => Ok(value.to_owned()),
                None => given
                    .next()
                    .cloned()
                    .ok_or_else(|| format!("Missing value for {name}")),
            }
        };
        match name {
            "--model" => settings.model = Some(value()?),
            "--effort" => settings.reasoning = Some(value()?),
            "--mode" => settings.mode = Some(value()?),
            "--settings" => {
                if !crate::agent::antigravity::is_terminal_permission_override(&value()?) {
                    return Err(
                        "Antigravity's native chat cannot carry the option \"--settings\" from `agy`; run it in a terminal instead."
                            .into(),
                    );
                }
                // ACP expresses the exact terminal handoff's Ask policy as
                // a session mode. An explicit mode still wins.
                settings.mode.get_or_insert_with(|| "default".into());
            }
            // The conversation is loaded by the launch's session ID, which
            // the command must name, under any of its documented names, so
            // none can open a different one.
            _ if Provider::Antigravity.is_identity_option(name) => {
                let named = value()?;
                if launch.session_id.as_deref() != Some(named.as_str()) {
                    return Err(format!(
                        "Antigravity's native chat cannot resume conversation {named}: it is not the conversation this chat holds."
                    ));
                }
            }
            "--continue" | "-c" => {
                return Err(
                    "Antigravity's native chat resumes a conversation by its ID, not as the most recent one."
                        .into(),
                );
            }
            HOME_OPTION | ACP_HOME_ALIAS => {
                value()?;
            }
            "--add-dir" => {
                let directory = added_directory(launch, &value()?)?;
                let directory = directory
                    .into_os_string()
                    .into_string()
                    .map_err(|_| "Antigravity needs a folder name it can read for --add-dir")?;
                arguments.extend([name.to_owned(), directory]);
            }
            "--agent" | "--log-file" => {
                let value = value()?;
                arguments.extend([name.to_owned(), value]);
            }
            BYPASS_SWITCH if inline.is_none() => bypass = true,
            "--sandbox" if inline.is_none() => {
                arguments.push(name.to_owned());
            }
            _ => {
                return Err(format!(
                    "Antigravity's native chat cannot carry the option {name:?} from `agy`; run it in a terminal instead."
                ));
            }
        }
    }
    Ok(Startup {
        program: PROFILE.resolve_program(&launch.recipe),
        arguments,
        settings,
        bypass,
    })
}

/// Resolve a missing permission selection for a real start, outside the host
/// state lock. Validation and environment comparison use `launch` alone.
/// With `follows_choice`, a saved conversation's launch also gives way to a
/// mode the person chose for it after it started, such as asking again after
/// Always proceed, and to one that allows less which it went on in since. A
/// live terminal's observed launch does not.
pub(super) fn startup_following_choice(
    launch: &Launch,
    records: Option<&Records>,
    restore_confirmed: bool,
    follows_choice: bool,
) -> Result<Startup, String> {
    let mut startup = (PROFILE.launch)(launch)?;
    let named_mode = startup.settings.mode.is_some() || startup.bypass;
    let saved = |id: &str| records.and_then(|records| records.permission_choice(id));
    // Account settings are a default for a new conversation only. A saved
    // conversation follows its own last confirmed choice, or asks if none is
    // available, even on a device that approves everything for new chats.
    // A mode the person chose for this conversation after it started, such
    // as switching an open chat to Always proceed, outranks the ceiling of
    // the card's original launch; a mode only observed from the provider
    // stays within it.
    let (mode, chosen) = match launch.session_id.as_deref() {
        Some(id) if named_mode && !restore_confirmed => {
            let Some(followed) = follows_choice.then(|| saved(id)).flatten() else {
                return Ok(startup);
            };
            followed
        }
        Some(id) => saved(id).unwrap_or_else(|| ("default".to_owned(), false)),
        None if !named_mode => {
            if !chat::antigravity_configured_bypass(&launch.recipe) {
                startup.settings.mode = Some(PROFILE.own_mode("default").into());
                return Ok(startup);
            }
            (chat::ANTIGRAVITY_BYPASS.to_owned(), false)
        }
        None => return Ok(startup),
    };
    if !named_mode || chosen || within_original_mode(&mode, &startup) {
        startup.bypass = mode == chat::ANTIGRAVITY_BYPASS;
        startup.settings.mode = (!startup.bypass).then(|| PROFILE.own_mode(&mode).into());
    }
    Ok(startup)
}

fn within_original_mode(mode: &str, startup: &Startup) -> bool {
    use crate::agent_execution::permission::Ceiling;
    let original = if startup.bypass {
        chat::ANTIGRAVITY_BYPASS
    } else {
        PROFILE.mode_meaning(startup.settings.mode.as_deref().unwrap_or("default"))
    };
    let tier = |mode| Ceiling::confirmed(Provider::Antigravity, Some(mode)).tier();
    tier(mode) <= tier(original)
}

/// The permission mode the conversation `id` of `launch` was last in, as the
/// process that had it saved it.
pub(in crate::chat::protocol) fn recorded_mode(launch: &Launch, id: &str) -> Option<RecordedMode> {
    Records::for_launch(&launch.recipe)?.recorded_mode(id)
}

pub(super) type SettingsDocument = serde_json::Map<String, serde_json::Value>;

/// The policy actually prepared for this actor, before the provider answers.
/// A private settings snapshot keeps the original tool rules and sandbox as
/// well as the mode.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct StartupPermissionPolicy {
    pub(super) mode: String,
    /// The settings the conversation asks under, or last asked under before
    /// its permissions were bypassed. They never approve everything.
    pub(super) pinned: Option<Arc<SettingsDocument>>,
    /// The account's settings as a process with permissions bypassed was
    /// started with them. None where it reads the account's own, as every one
    /// did in earlier versions. Kept apart from `pinned`, since these may
    /// approve everything, which no conversation that asks may start with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) bypass: Option<Arc<SettingsDocument>>,
}

impl StartupPermissionPolicy {
    pub fn mode(&self) -> &str {
        &self.mode
    }

    /// Whether a process started with this policy runs under settings of its
    /// own, and so can be started again under the same ones.
    pub fn preserves_tool_rules(&self) -> bool {
        if self.mode == chat::ANTIGRAVITY_BYPASS {
            self.bypass.is_some()
        } else {
            self.pinned.is_some()
        }
    }

    /// Whether a prompt given under this policy may be sent again in its mode,
    /// which [`Self::in_mode`] can have changed. Someone who bypassed the
    /// permissions of a conversation that asked did so for that prompt too.
    pub fn allows_prompt_again(&self) -> bool {
        self.preserves_tool_rules() || self.pinned.is_some()
    }

    /// This policy for a conversation of `launch` that is started again, with
    /// what its account restricts since.
    pub(super) fn started_again(&self, launch: &Launch) -> Self {
        let mut policy = self.clone();
        let settings = if policy.mode == chat::ANTIGRAVITY_BYPASS {
            &mut policy.bypass
        } else {
            &mut policy.pinned
        };
        *settings = settings
            .take()
            .map(|kept| with_account_restrictions(launch, kept));
        policy
    }

    /// This policy with `mode` in place of its own. It keeps the tool rules it
    /// had in that mode, and takes the account's where it was never in it, as
    /// a running conversation does.
    pub fn in_mode(self, mode: String) -> Self {
        Self { mode, ..self }
    }
}

/// What a conversation whose provider ended starts with again, however the
/// account's settings changed since.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct ResumeSettings {
    pub policy: StartupPermissionPolicy,
    pub model: Option<String>,
    pub reasoning: Option<String>,
}

/// The permission policy of a conversation, decided before its process exists
/// and written out for that process alone by [`Self::place`].
pub(super) struct PermissionSettings {
    pub delegation_restrictions: Vec<Restriction>,
    pub(super) document: Arc<SettingsDocument>,
    /// The account's settings directory, as the launch spells it.
    root: PathBuf,
    /// Where `document` is written, for as long as the process may read it.
    directory: Option<PrivateDirectory>,
    /// Whether `document` holds every rule the process starts under, as far as
    /// can be told, so that it can be started again under the same ones.
    pub(super) complete: bool,
}

const PRIVATE_DIRECTORY: &str = "cagents-agy-chat-settings-";
const SETTINGS_FILE: &str = "settings.json";

/// The directory of one conversation's settings. It is removed with this, and
/// locked until then: a killed process leaves it behind unlocked, for
/// [`remove_abandoned`] to find.
struct PrivateDirectory {
    directory: tempfile::TempDir,
    _lock: OwnedLock,
}

impl PrivateDirectory {
    fn create_in(parent: &Path) -> std::io::Result<Self> {
        remove_abandoned(parent);
        let directory = tempfile::Builder::new()
            .prefix(PRIVATE_DIRECTORY)
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in(parent)?;
        let lock = lock_directory(directory.path(), libc::LOCK_EX)?;
        Ok(Self {
            directory,
            _lock: lock,
        })
    }

    fn path(&self) -> &Path {
        self.directory.path()
    }
}

fn lock_directory(path: &Path, operation: i32) -> std::io::Result<OwnedLock> {
    let directory = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    owned_file_lock(directory, operation)
}

/// Removes the settings of conversations whose process was killed. Nothing
/// reads them any more: a provider without the process that answers it can't
/// go on. One without a settings file is still being made.
fn remove_abandoned(parent: &Path) {
    for entry in std::fs::read_dir(parent).into_iter().flatten().flatten() {
        if !entry
            .file_name()
            .as_encoded_bytes()
            .starts_with(PRIVATE_DIRECTORY.as_bytes())
        {
            continue;
        }
        let path = entry.path();
        if let Ok(_lock) = lock_directory(&path, libc::LOCK_EX | libc::LOCK_NB)
            && path.join(SETTINGS_FILE).exists()
            && let Err(error) = std::fs::remove_dir_all(&path)
        {
            tracing::warn!(%error, "cannot remove an ended conversation's private settings");
        }
    }
}

/// What the account's settings as they are now restrict in a conversation
/// started with the bypass switch: their sandbox and permission rules still
/// apply, so neither a child nor its own terminals may escape them. Settings
/// that can't be read count as restricting it.
pub(super) fn bypass_restrictions(launch: &Launch, arguments: &[String]) -> Vec<Restriction> {
    match chat::antigravity_account_settings(&launch.recipe) {
        Ok(settings) => {
            crate::agent::antigravity::restrictions(arguments, &settings.unwrap_or_default(), false)
        }
        Err(_) => vec![Restriction::UnreadableSettings],
    }
}

/// The settings of a conversation started with the bypass switch: the
/// `previous` ones, or the account's as they are now, unchanged. Its process
/// reads a copy, so that it can be started again under the sandbox and
/// permission rules it had. None where the account's can't be read or a copy
/// might not mean the same: the process then goes by the account's own. One
/// that had settings of its own isn't started without them.
pub(super) fn bypass_settings(
    launch: &Launch,
    arguments: &[String],
    previous: Option<Arc<SettingsDocument>>,
) -> Result<Option<PermissionSettings>, String> {
    let Some(root) = settings_root(launch) else {
        return match previous {
            Some(_) => Err(permission::NO_ACCOUNT_DIRECTORY.into()),
            None => Ok(None),
        };
    };
    let mut arguments_left = arguments.iter();
    let mut directories = vec![launch.recipe.working_directory.clone()];
    // launch emits a separate value for every option, even when the
    // original used '='. A value named "--add-dir" isn't another option.
    while let Some(argument) = arguments_left.next() {
        if Provider::Antigravity.is_value_option(argument) {
            let value = arguments_left
                .next()
                .ok_or_else(|| format!("Missing value for {argument}"))?;
            if argument == "--add-dir" {
                directories.push(added_directory(launch, value)?);
            }
        }
    }
    let elsewhere = elsewhere(&root, &directories);
    if let Some(file) = &elsewhere {
        tracing::info!(
            file = %file.display(),
            "an Antigravity conversation that bypasses permissions may have rules outside its settings; it is not paused"
        );
    }
    let document = match previous {
        Some(previous) => previous,
        None if elsewhere.is_some() => return Ok(None),
        None => match read_plain(&root.join(SETTINGS_FILE)).map(Option::unwrap_or_default) {
            Ok(account) => Arc::new(account),
            Err(error) => {
                tracing::warn!(
                    %error,
                    "cannot copy the account's settings for an Antigravity conversation that bypasses permissions; it goes by the account's own file and is not paused"
                );
                return Ok(None);
            }
        },
    };
    Ok(Some(PermissionSettings {
        delegation_restrictions: crate::agent::antigravity::restrictions(
            arguments, &document, false,
        ),
        document,
        root,
        directory: None,
        complete: elsewhere.is_none(),
    }))
}

/// The setting that decides what Antigravity asks about, whatever its mode.
const PERMISSION: &str = "toolPermission";

fn is_strict(permission: &Value) -> bool {
    permission.as_str() == Some("strict")
}

/// Has `settings` give `name` this `value`, in one spelling.
fn set(settings: &mut SettingsDocument, name: &str, value: Value) {
    settings.retain(|key, _| !same_name(key, name));
    settings.insert(name.into(), value);
}

/// The settings a conversation of `launch` `kept`, with whatever its account
/// restricts since. Where the account's can't be read, nothing is added.
pub(super) fn with_account_restrictions(
    launch: &Launch,
    kept: Arc<SettingsDocument>,
) -> Arc<SettingsDocument> {
    let kept = Arc::unwrap_or_clone(kept);
    let account = settings_root(launch)
        .ok_or_else(|| std::io::Error::other(permission::NO_ACCOUNT_DIRECTORY))
        .and_then(|root| read_settings(&root.join(SETTINGS_FILE)))
        .map(Option::unwrap_or_default)
        .unwrap_or_else(|error| {
            tracing::warn!(
                %error,
                "cannot read the account's settings for an Antigravity conversation that is started again; what they restrict since is not added to the ones it had"
            );
            kept.clone()
        });
    Arc::new(tightened(kept, &account))
}

/// `kept` with whatever `account` restricts beyond it. Antigravity 1.6.4 reads
/// its settings once, as it starts, so a rule added since would have counted
/// from the next process on. Nothing the account allows since is taken.
///
/// Antigravity ignores a whole setting when any part of it has the wrong type,
/// so the rules this leaves are all text: one that isn't, on either side,
/// would take the others with it. It also takes a name in any case, and the
/// last of several, so this leaves one spelling of each name it changes and
/// counts whatever any of them restricts.
fn tightened(mut kept: SettingsDocument, account: &SettingsDocument) -> SettingsDocument {
    let is_on = |value: &Value| value.as_bool() == Some(true);
    const SANDBOX: &str = "enableTerminalSandbox";
    if spelled(&kept, SANDBOX).any(is_on) || spelled(account, SANDBOX).any(is_on) {
        set(&mut kept, SANDBOX, true.into());
    }
    for grant in ["allowNonWorkspaceAccess", "useG1Credits"] {
        let granted = |settings: &SettingsDocument| {
            settings.contains_key(grant) && spelled(settings, grant).all(is_on)
        };
        if spelled(&kept, grant).any(is_on) && !(granted(&kept) && granted(account)) {
            set(&mut kept, grant, false.into());
        }
    }
    if spelled(&kept, PERMISSION).any(is_strict) || spelled(account, PERMISSION).any(is_strict) {
        set(&mut kept, PERMISSION, "strict".into());
    }

    let (had, has) = (Rules::of(&kept), Rules::of(account));
    let mut permissions = match kept.remove("permissions") {
        Some(Value::Object(permissions)) => permissions,
        _ => SettingsDocument::new(),
    };
    kept.retain(|key, _| !same_name(key, "permissions"));
    let both = |had: Vec<String>, has: Vec<String>| {
        let mut rules = had;
        for rule in has {
            if !rules.contains(&rule) {
                rules.push(rule);
            }
        }
        rules
    };
    let mut allow = had.allow;
    allow.retain(|rule| has.allow.contains(rule));
    for (kind, rules) in [
        ("allow", allow),
        ("ask", both(had.ask, has.ask)),
        ("deny", both(had.deny, has.deny)),
    ] {
        permissions.retain(|key, _| !same_name(key, kind));
        if !rules.is_empty() {
            permissions.insert(kind.into(), rules.into());
        }
    }
    if !permissions.is_empty() {
        kept.insert("permissions".into(), permissions.into());
    }
    kept
}

/// The permission rules of a settings document, as far as they are text.
#[derive(Default)]
struct Rules {
    /// None where any rule isn't text, since Antigravity then allows none of
    /// them, or where another spelling leaves open which ones it takes.
    allow: Vec<String>,
    ask: Vec<String>,
    deny: Vec<String>,
}

impl Rules {
    fn of(settings: &SettingsDocument) -> Self {
        let blocks: Vec<_> = spelled(settings, "permissions")
            .filter_map(Value::as_object)
            .collect();
        let mut readable = true;
        let mut read = |kind: &str| {
            let mut text = Vec::new();
            for value in blocks.iter().flat_map(|block| spelled(block, kind)) {
                match value {
                    Value::Null => {}
                    Value::Array(rules) => {
                        readable &= rules.iter().all(Value::is_string);
                        text.extend(rules.iter().filter_map(Value::as_str).map(str::to_owned));
                    }
                    _ => readable = false,
                }
            }
            text
        };
        let (allow, ask, deny) = (read("allow"), read("ask"), read("deny"));
        let plain = spelled(settings, "permissions").count() == 1
            && settings
                .get("permissions")
                .and_then(Value::as_object)
                .is_some_and(|block| {
                    block.contains_key("allow") && spelled(block, "allow").count() == 1
                });
        Self {
            allow: if readable && plain { allow } else { Vec::new() },
            ask,
            deny,
        }
    }
}

/// The directory `launch`'s process has its account's settings in.
fn settings_root(launch: &Launch) -> Option<PathBuf> {
    Provider::Antigravity
        .session_root(&launch.recipe)
        .filter(|path| path.is_absolute())
}

/// ACP's Default mode can still follow a looser `toolPermission` from the
/// account, by any spelling of its name. Decides the private settings document
/// that pins the permission policy for the process's whole lifetime: the
/// `previous` one, or the account's settings as they are now.
pub(super) fn permission_settings(
    launch: &Launch,
    arguments: &[String],
    previous: Option<&SettingsDocument>,
) -> Result<PermissionSettings, String> {
    let root = settings_root(launch).ok_or(permission::NO_ACCOUNT_DIRECTORY)?;
    let mut settings = match previous {
        Some(previous) => previous.clone(),
        None => read_settings(&root.join(SETTINGS_FILE))
            .map_err(permission::account_settings_unread)?
            .unwrap_or_default(),
    };
    let carries_strict = terminal_settings_options(&launch.recipe.arguments)
        .last()
        .is_some_and(|(_, value)| value == Some(TERMINAL_STRICT_SETTINGS));
    let permission = if carries_strict || spelled(&settings, PERMISSION).any(is_strict) {
        "strict"
    } else {
        "request-review"
    };
    set(&mut settings, PERMISSION, permission.into());
    set(&mut settings, "agentMode", "".into());
    let delegation_restrictions =
        crate::agent::antigravity::restrictions(arguments, &settings, true);
    Ok(PermissionSettings {
        delegation_restrictions,
        document: Arc::new(settings),
        root,
        directory: None,
        complete: true,
    })
}

impl PermissionSettings {
    /// Writes the settings to a private directory, which lasts as long as
    /// this does, and gives the options that name it. `--cli_dir_name`
    /// changes settings and logs only. The provider still reads credentials,
    /// conversation data and MCP configuration from the selected account.
    pub(super) fn place(&mut self) -> Result<Vec<String>, String> {
        let write = || -> std::io::Result<_> {
            let parent = if cfg!(test) || crate::test_binary::is_test_binary() {
                std::env::temp_dir()
            } else {
                crate::instance::runtime_directory()?
            };
            let directory = PrivateDirectory::create_in(&parent)?;
            let file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(directory.path().join(SETTINGS_FILE))?;
            serde_json::to_writer(file, self.document.as_ref())?;
            let path = settings_directory_argument(&self.root, &directory.path().canonicalize()?);
            let name = path
                .into_os_string()
                .into_string()
                .map_err(|_| std::io::Error::other("the private settings path is not text"))?;
            Ok((directory, name))
        };
        let (directory, name) = write().map_err(permission::mode_not_preserved)?;
        self.directory = Some(directory);
        Ok(vec!["--cli_dir_name".into(), name])
    }
}

fn settings_directory_argument(account_root: &Path, directory: &Path) -> PathBuf {
    // agy joins and cleans the two paths lexically before opening them. Use
    // the spelled account path, including any symlinks in the user's HOME.
    let depth = account_root
        .components()
        .fold(0_usize, |depth, component| match component {
            Component::Normal(_) => depth + 1,
            Component::ParentDir => depth.saturating_sub(1),
            _ => depth,
        });
    std::iter::repeat_n(Component::ParentDir.as_os_str(), depth)
        .chain(
            directory
                .components()
                .filter_map(|component| match component {
                    Component::Normal(name) => Some(name),
                    _ => None,
                }),
        )
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_conversation_started_again_takes_only_what_its_account_restricts_since() {
        let tightened = |kept: Value, account: Value| {
            let (Value::Object(kept), Value::Object(account)) = (kept, account) else {
                unreachable!();
            };
            Value::Object(super::tightened(kept, &account))
        };
        let had = json!({
            "model": "one",
            "enableTerminalSandbox": true,
            "allowNonWorkspaceAccess": true,
            "permissions": {"allow": ["read_file(/a)", "read_file(/b)"], "deny": ["command(a)"]},
        });
        assert_eq!(tightened(had.clone(), had.clone()), had);
        // What the account lost or allows since changes nothing but what it
        // allowed before.
        let looser = json!({
            "model": "two",
            "enableTerminalSandbox": false,
            "allowNonWorkspaceAccess": true,
            "permissions": {"allow": ["read_file(/a)", "read_file(/b)", "command(*)"]},
        });
        assert_eq!(tightened(had.clone(), looser), had);
        assert_eq!(
            tightened(
                had,
                json!({"permissions": {"allow": ["read_file(/b)"], "ask": ["command(c)"],
                    "deny": ["command(b)", "command(a)"]}})
            ),
            json!({
                "model": "one",
                "enableTerminalSandbox": true,
                "allowNonWorkspaceAccess": false,
                "permissions": {"allow": ["read_file(/b)"], "ask": ["command(c)"],
                    "deny": ["command(a)", "command(b)"]},
            })
        );
        // Antigravity ignores every rule beside one that isn't text, so none
        // is taken from the account, nor kept from the launch.
        let old = json!({"permissions": {"deny": ["command(a)"]}});
        let mixed = json!({"permissions": {
            "allow": ["command(*)"],
            "ask": 7,
            "deny": ["command(b)", {"tool": "command"}, 7],
        }});
        let clean = json!({"permissions": {"deny": ["command(a)", "command(b)"]}});
        assert_eq!(tightened(old.clone(), mixed.clone()), clean);
        assert_eq!(
            tightened(mixed.clone(), old),
            json!({"permissions": {"deny": ["command(b)", "command(a)"]}})
        );
        // Its account can't be read, so it is compared with itself.
        assert_eq!(
            tightened(mixed.clone(), mixed),
            json!({"permissions": {"deny": ["command(b)"]}})
        );
        assert_eq!(
            tightened(
                json!({"toolPermission": "always-proceed", "useG1Credits": true}),
                json!({"toolPermission": "strict"})
            ),
            json!({"toolPermission": "strict", "useG1Credits": false})
        );
        // Antigravity takes a name in any case, and the last of several.
        assert_eq!(
            tightened(
                json!({"permissions": {"Deny": ["command(rm)"], "ALLOW": ["command(ls)"]}}),
                json!({"permissions": {"deny": ["command(curl)"], "allow": ["command(ls)"]}})
            ),
            json!({"permissions": {"deny": ["command(rm)", "command(curl)"]}})
        );
        assert_eq!(
            tightened(
                json!({
                    "Permissions": {"deny": ["command(rm)"]},
                    "permissions": {"allow": ["command(ls)"], "A\u{17f}k": ["command(mv)"]},
                    "EnableTerminalSandbox": true,
                    "enableTerminalSandbox": false,
                    "allowNonWorkspaceAccess": true,
                    "AllowNonWorkspaceAccess": false,
                }),
                json!({
                    "PERMISSIONS": {"DENY": ["command(curl)"]},
                    "tool_permission": "strict",
                    "allowNonWorkspaceAccess": true,
                })
            ),
            json!({
                "permissions": {"ask": ["command(mv)"], "deny": ["command(rm)", "command(curl)"]},
                "enableTerminalSandbox": true,
                "allowNonWorkspaceAccess": false,
                "toolPermission": "strict",
            })
        );
        // One that had no restrictions, or none that Antigravity can read.
        let strict =
            json!({"enableTerminalSandbox": true, "permissions": {"deny": ["command(a)"]}});
        for had in [json!({}), json!({"permissions": null})] {
            assert_eq!(tightened(had, strict.clone()), strict);
        }
    }

    fn launch_of(arguments: &[&str], session: Option<&str>) -> Launch {
        Launch {
            provider: crate::agent::Provider::Antigravity,
            recipe: crate::model::LaunchRecipe {
                program: "/usr/bin/agy".into(),
                arguments: arguments
                    .iter()
                    .map(|argument| (*argument).into())
                    .collect(),
                working_directory: "/work".into(),
                // Tests never read the settings of whoever runs them.
                environment: [("HOME".into(), "/nonexistent-home".into())].into(),
                unset_environment: Default::default(),
            },
            session_id: session.map(str::to_owned),
            draft_model: None,
        }
    }

    #[test]
    fn added_directories_use_the_chat_folder_and_its_own_home() {
        let mut chat = launch_of(
            &[
                "--add-dir",
                "../shared work",
                "--add-dir=~/lib",
                "--add-dir",
                "~",
                "--add-dir=~//child",
                "--add-dir",
                "~other",
                "--add-dir=/absolute",
                "--log-file",
                "relative.log",
            ],
            None,
        );
        chat.recipe
            .environment
            .insert("HOME".into(), "/chat home".into());
        assert_eq!(
            launch(&chat).unwrap().arguments,
            [
                "acp",
                "--disable-telemetry",
                "--add-dir",
                "/work/../shared work",
                "--add-dir",
                "/chat home/lib",
                "--add-dir",
                "/chat home",
                "--add-dir",
                "/chat home/child",
                "--add-dir",
                "/work/~other",
                "--add-dir",
                "/absolute",
                "--log-file",
                "relative.log",
            ]
        );
    }

    #[test]
    fn an_unresolved_added_directory_is_reported_before_launch() {
        for directory in ["~", "~/work"] {
            let mut chat = launch_of(&["--add-dir", directory], None);
            chat.recipe.unset_environment.insert("HOME".into());
            assert!(launch(&chat).is_err());
            chat.recipe.unset_environment.clear();
            chat.recipe.environment.remove("HOME");
            assert!(launch(&chat).is_err());
            chat.recipe
                .environment
                .insert("HOME".into(), "relative".into());
            assert!(launch(&chat).is_err());
        }
        assert!(launch(&launch_of(&["--add-dir="], None)).is_err());
        let mut chat = launch_of(&["--add-dir=lib"], None);
        chat.recipe.working_directory = "relative".into();
        assert!(launch(&chat).is_err());
    }

    #[test]
    fn new_and_resumed_chats_pass_the_selected_home_to_acp() {
        let id = "98608bab-5eb6-4cf5-8f9b-46019bf29df7";
        let expected = [
            "acp",
            "--disable-telemetry",
            "--gemini_dir",
            "/homes/work account",
        ];
        assert_eq!(
            launch(&launch_of(&["--gemini_dir", "/homes/work account"], None))
                .unwrap()
                .arguments,
            expected,
        );
        for selector in ["--conversation", "--resume", "-r"] {
            let launch = launch_of(
                &["--gemini-dir=/homes/work account", selector, id],
                Some(id),
            );
            let run = |launch: &Launch| super::launch(launch).unwrap().arguments;
            assert_eq!(run(&launch), expected);
            let from_terminal = Launch {
                recipe: launch.terminal_recipe().unwrap(),
                ..launch
            };
            assert_eq!(run(&from_terminal), expected);
        }
    }

    #[test]
    fn a_terminal_command_becomes_the_acp_server_with_telemetry_off() {
        let startup = launch(&launch_of(
            &[
                "--model",
                "gemini-3.8-flash",
                "--effort=low",
                "--mode",
                "accept-edits",
                "--add-dir",
                "/more",
                "--sandbox",
                "--conversation",
                "98608bab-5eb6-4cf5-8f9b-46019bf29df7",
            ],
            Some("98608bab-5eb6-4cf5-8f9b-46019bf29df7"),
        ))
        .unwrap();
        assert_eq!(startup.program, "/usr/bin/agy");
        assert_eq!(
            startup.arguments,
            [
                "acp",
                "--disable-telemetry",
                "--add-dir",
                "/more",
                "--sandbox"
            ]
        );
        assert_eq!(
            startup.settings,
            Settings {
                model: Some("gemini-3.8-flash".into()),
                reasoning: Some("low".into()),
                mode: Some("accept-edits".into()),
            }
        );
        assert!(
            !startup
                .arguments
                .iter()
                .any(|argument| argument.contains("user_agent")),
            "cagents never disguises itself"
        );
    }

    #[test]
    fn a_protected_terminal_returns_to_native_chat_with_its_explicit_mode() {
        let id = "98608bab-5eb6-4cf5-8f9b-46019bf29df7";
        for mode in ["default", "accept-edits", "auto", "plan"] {
            let native = launch_of(&["--mode", mode], Some(id));
            let from_terminal = Launch {
                recipe: native.terminal_recipe_with_permission_mode(None).unwrap(),
                ..native
            };
            let startup = launch(&from_terminal).unwrap();
            assert_eq!(startup.settings.mode.as_deref(), Some(mode));
            assert_eq!(startup.arguments, ["acp", "--disable-telemetry"]);
        }
    }

    #[test]
    fn a_new_conversation_follows_the_settings_of_the_home_it_runs_in() {
        let home = tempfile::tempdir().unwrap();
        let path = crate::agent::antigravity::settings_path(None, home.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, r#"{"toolPermission":"always-proceed"}"#).unwrap();
        let at = |arguments: &[&str]| {
            let mut launch = launch_of(arguments, None);
            launch
                .recipe
                .environment
                .insert("HOME".into(), home.path().to_string_lossy().into_owned());
            launch
        };
        let switches = |arguments: &[&str]| {
            let startup = startup_following_choice(&at(arguments), None, false, false).unwrap();
            (startup.bypass, startup.settings.mode)
        };
        assert_eq!(switches(&[]), (true, None));
        assert_eq!(switches(&["--model", "m"]), (true, None));
        // The launch's own choice wins, and a switch is carried once.
        assert_eq!(
            switches(&["--mode", "default"]),
            (false, Some("default".into()))
        );
        assert_eq!(switches(&["--mode=plan"]), (false, Some("plan".into())));
        assert_eq!(switches(&[BYPASS_SWITCH]), (true, None));
        // The recipe's own home is the one read, not the daemon's.
        assert!(
            !startup_following_choice(&launch_of(&[], None), None, false, false)
                .unwrap()
                .bypass
        );
        std::fs::write(&path, r#"{"toolPermission":"strict"}"#).unwrap();
        assert_eq!(switches(&[]), (false, Some("default".into())));
    }

    #[test]
    fn a_narrower_chat_pins_its_settings_without_changing_the_account() {
        use std::os::unix::fs::symlink;

        let home = tempfile::tempdir().unwrap();
        let account = home.path().join("other/account");
        let alias = home.path().join("linked-account");
        let root = account.join("antigravity-cli");
        std::fs::create_dir_all(&root).unwrap();
        symlink(&account, &alias).unwrap();
        let launch = launch_of(
            &[HOME_OPTION, alias.to_str().unwrap(), "--mode", "default"],
            None,
        );
        let source = root.join("settings.json");
        for (ambient, expected) in [("always-proceed", "request-review"), ("strict", "strict")] {
            let original = json!({"toolPermission": ambient, "permissions":{"deny":["command(example)"]}, "agentMode":"auto", "modelProvider":"gemini"});
            std::fs::write(&source, original.to_string()).unwrap();
            let mut settings = permission_settings(&launch, &["acp".into()], None).unwrap();
            // Nothing is written until a process is about to read it.
            assert!(settings.directory.is_none());
            let arguments = settings.place().unwrap();
            let keeper = settings.directory.take().unwrap();
            assert_eq!(
                settings.delegation_restrictions,
                vec![if ambient == "strict" {
                    Restriction::StrictReview
                } else {
                    Restriction::PermissionRules
                }]
            );
            let local = keeper.path().join("settings.json");
            let mut pinned = original.clone();
            pinned["toolPermission"] = expected.into();
            pinned["agentMode"] = "".into();
            let read = |path: &Path| {
                serde_json::from_slice::<serde_json::Value>(&std::fs::read(path).unwrap()).unwrap()
            };
            assert_eq!(read(&local), pinned);
            assert_eq!(read(&source), original);
            assert_eq!(
                std::fs::metadata(&local).unwrap().permissions().mode() & 0o777,
                0o600
            );
            let logical_root = alias.join("antigravity-cli");
            assert_eq!(arguments[0], "--cli_dir_name");
            assert_eq!(
                Path::new(&arguments[1]),
                settings_directory_argument(&logical_root, &keeper.path().canonicalize().unwrap())
            );
            assert_ne!(
                arguments[1],
                settings_directory_argument(&root, &keeper.path().canonicalize().unwrap())
                    .to_str()
                    .unwrap()
            );
            drop(keeper);
            assert!(!local.exists());
        }
        std::fs::write(source, b"{").unwrap();
        assert!(
            permission_settings(&launch, &["acp".into()], None)
                .is_err_and(|error| permission::is_reported(&error))
        );
        assert!(super::launch(&launch_of(&["--cli_dir_name", "other"], None)).is_err());
    }

    /// One that asks again is given what its account restricts since, and
    /// nothing that it allows since. What can't be read adds nothing.
    #[test]
    fn a_paused_chat_that_asks_takes_what_its_account_restricts_since() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("antigravity-cli");
        std::fs::create_dir_all(&root).unwrap();
        let launch = launch_of(
            &[
                HOME_OPTION,
                home.path().to_str().unwrap(),
                "--mode",
                "default",
            ],
            None,
        );
        let source = root.join(SETTINGS_FILE);
        let account = |settings: Value| std::fs::write(&source, settings.to_string()).unwrap();
        let started = |previous: Option<&SettingsDocument>| {
            let settings = permission_settings(&launch, &["acp".into()], previous).unwrap();
            (settings.document, settings.delegation_restrictions)
        };
        account(json!({
            "toolPermission": "always-proceed",
            "agentMode": "auto",
            "permissions": {"allow": ["command(a)", "command(b)"], "deny": ["command(c)"]},
        }));
        let policy = StartupPermissionPolicy {
            mode: "default".into(),
            pinned: Some(started(None).0),
            bypass: None,
        };
        let resumed = || {
            let pinned = policy.started_again(&launch).pinned.unwrap();
            let (document, restrictions) = started(Some(&pinned));
            (Value::Object((*document).clone()), restrictions)
        };
        let had = json!({
            "toolPermission": "request-review",
            "agentMode": "",
            "permissions": {"allow": ["command(a)", "command(b)"], "deny": ["command(c)"]},
        });
        assert_eq!(resumed().0, had);
        // Approving everything, or more, is for new chats.
        account(json!({
            "toolPermission": "always-proceed",
            "agentMode": "auto",
            "permissions": {"allow": ["command(a)", "command(b)", "command(*)"]},
        }));
        assert_eq!(resumed().0, had);

        account(json!({
            "toolPermission": "strict",
            "enableTerminalSandbox": true,
            "permissions": {"allow": ["command(b)"], "ask": ["command(e)"], "deny": ["command(d)"]},
        }));
        let (settings, restrictions) = resumed();
        assert_eq!(
            settings,
            json!({
                "toolPermission": "strict",
                "agentMode": "",
                "enableTerminalSandbox": true,
                "permissions": {
                    "allow": ["command(b)"],
                    "ask": ["command(e)"],
                    "deny": ["command(c)", "command(d)"],
                },
            })
        );
        assert!(
            restrictions.contains(&Restriction::Sandbox),
            "{restrictions:?}"
        );

        std::fs::write(&source, "{").unwrap();
        assert_eq!(resumed().0, had);
        // An account without settings allows nothing by itself.
        std::fs::remove_file(&source).unwrap();
        assert_eq!(resumed().0["permissions"], json!({"deny": ["command(c)"]}));
    }

    /// Antigravity takes a name in any case, and the last of several, so none
    /// may stay beside the one that is pinned.
    #[test]
    fn a_chat_that_asks_pins_every_spelling_of_what_it_asks_about() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("antigravity-cli");
        std::fs::create_dir_all(&root).unwrap();
        let launch = launch_of(&[HOME_OPTION, home.path().to_str().unwrap()], None);
        for (ambient, pinned) in [("always-proceed", "request-review"), ("strict", "strict")] {
            let settings = json!({"tool_permission": ambient, "AgentMode": "auto"});
            std::fs::write(root.join(SETTINGS_FILE), settings.to_string()).unwrap();
            let settings = permission_settings(&launch, &[], None).unwrap();
            assert_eq!(
                Value::Object((*settings.document).clone()),
                json!({"toolPermission": pinned, "agentMode": ""})
            );
        }
    }

    /// A conversation that bypasses permissions isn't started without the
    /// rules it had because nothing says where its account is.
    #[test]
    fn a_bypassed_chat_with_rules_of_its_own_needs_its_account_directory() {
        let mut launch = launch_of(&[BYPASS_SWITCH], None);
        launch.recipe.environment.remove("HOME");
        launch.recipe.unset_environment.insert("HOME".into());
        assert!(settings_root(&launch).is_none());
        let kept = json!({"permissions": {"deny": ["command(a)"]}});
        let Value::Object(kept) = kept else {
            unreachable!();
        };
        assert!(
            bypass_settings(&launch, &[], Some(Arc::new(kept)))
                .is_err_and(|error| error == permission::NO_ACCOUNT_DIRECTORY)
        );
        assert!(bypass_settings(&launch, &[], None).unwrap().is_none());
    }

    /// A conversation with permissions bypassed keeps the account's own
    /// settings, whose sandbox and rules still bind it, so a child it
    /// starts must not escape them; strict review no longer applies.
    #[test]
    fn a_bypassed_chat_is_still_restricted_by_its_account_settings() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("antigravity-cli");
        std::fs::create_dir_all(&root).unwrap();
        let launch = launch_of(
            &[HOME_OPTION, home.path().to_str().unwrap(), BYPASS_SWITCH],
            None,
        );
        let arguments: Vec<String> = vec!["acp".into(), BYPASS_SWITCH.into()];
        let source = root.join("settings.json");
        assert_eq!(bypass_restrictions(&launch, &arguments), Vec::new());
        for (settings, expected) in [
            (json!({"toolPermission": "strict"}), vec![]),
            (
                json!({"enableTerminalSandbox": true}),
                vec![Restriction::Sandbox],
            ),
            (
                json!({"permissions": {"deny": ["command(rm)"]}}),
                vec![Restriction::PermissionRules],
            ),
            (
                json!({"enableTerminalSandbox": true, "permissions": {"deny": ["command(rm)"]}}),
                vec![Restriction::Sandbox, Restriction::PermissionRules],
            ),
        ] {
            std::fs::write(&source, settings.to_string()).unwrap();
            assert_eq!(
                bypass_restrictions(&launch, &arguments),
                expected,
                "{settings}"
            );
        }
        std::fs::write(&source, b"{").unwrap();
        assert_eq!(
            bypass_restrictions(&launch, &arguments),
            vec![Restriction::UnreadableSettings]
        );
        std::fs::remove_file(&source).unwrap();
        let sandboxed: Vec<String> = vec!["acp".into(), "--sandbox".into()];
        assert_eq!(
            bypass_restrictions(&launch, &sandboxed),
            vec![Restriction::Sandbox]
        );
    }

    #[test]
    fn settings_a_killed_process_left_behind_are_removed_and_those_in_use_stay() {
        let parent = tempfile::tempdir().unwrap();
        let make = || PrivateDirectory::create_in(parent.path()).unwrap();
        let used = make();
        std::fs::write(used.path().join(SETTINGS_FILE), "{}").unwrap();
        // Its lock went with the process, which had no time to remove it.
        let PrivateDirectory {
            directory,
            _lock: lock,
        } = make();
        let abandoned = directory.keep();
        std::fs::write(abandoned.join(SETTINGS_FILE), "{}").unwrap();
        drop(lock);
        let PrivateDirectory {
            directory,
            _lock: lock,
        } = make();
        let unfinished = directory.keep();
        drop(lock);
        // Earlier versions lock nothing, so theirs may be in use.
        let earlier = parent.path().join("cagents-agy-settings-earlier");
        std::fs::create_dir(&earlier).unwrap();
        std::fs::write(earlier.join(SETTINGS_FILE), "{}").unwrap();

        let next = make();
        assert!(!abandoned.exists());
        assert!(used.path().join(SETTINGS_FILE).exists());
        assert!(unfinished.exists() && earlier.exists() && next.path().exists());
        let path = next.path().to_owned();
        drop(next);
        assert!(!path.exists());
    }

    #[test]
    fn login_recovery_keeps_the_pinned_rules_when_account_settings_change() {
        let home = tempfile::tempdir().unwrap();
        let path = crate::agent::antigravity::settings_path(None, home.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"toolPermission":"strict","permissions":{"deny":["command(example)"]}}"#,
        )
        .unwrap();
        let mut launch = launch_of(&["--mode", "plan"], None);
        launch
            .recipe
            .environment
            .insert("HOME".into(), home.path().to_str().unwrap().into());
        let original = permission_settings(&launch, &[], None).unwrap();
        std::fs::write(&path, r#"{"toolPermission":"always-proceed"}"#).unwrap();
        let mut recovered =
            permission_settings(&launch, &[], Some(original.document.as_ref())).unwrap();
        assert_eq!(recovered.document, original.document);
        assert_eq!(
            recovered.delegation_restrictions,
            vec![Restriction::StrictReview]
        );
        recovered.place().unwrap();
        let written = recovered.directory.as_ref().unwrap().path();
        assert_eq!(
            read_settings(&written.join("settings.json"))
                .unwrap()
                .as_ref(),
            Some(original.document.as_ref())
        );
    }

    #[test]
    fn a_switch_spelling_used_as_a_log_file_is_not_a_permission_choice() {
        let setup = launch(&launch_of(&["--log-file", BYPASS_SWITCH], None)).unwrap();
        assert!(!setup.bypass);
        assert_eq!(
            setup.arguments,
            ["acp", "--disable-telemetry", "--log-file", BYPASS_SWITCH]
        );
    }

    #[test]
    fn every_conversation_keeps_its_sign_in_in_a_file_whatever_its_recipe_says() {
        let pinned = (
            crate::agent::antigravity::FILE_TOKEN_STORAGE.to_owned(),
            crate::agent::antigravity::FILE_TOKEN_STORAGE_ON.to_owned(),
        );
        // A new conversation's recipe names nothing; one saved by a daemon
        // that did not set it, or a reader's own setting, may say otherwise.
        let mut overridden = launch_of(&[], None);
        overridden
            .recipe
            .environment
            .insert(pinned.0.clone(), "0".into());
        let mut removed = launch_of(&[], None);
        removed.recipe.unset_environment.insert(pinned.0.clone());
        for launch in [launch_of(&[], None), overridden, removed] {
            for (spec, _) in [
                crate::chat::protocol::create(&launch).unwrap(),
                crate::chat::protocol::create_for_start(&launch).unwrap(),
            ] {
                assert_eq!(
                    spec.environment.get_key_value(&pinned.0),
                    Some((&pinned.0, &pinned.1))
                );
                assert!(!spec.unset_environment.contains(&pinned.0));
            }
        }
    }

    #[test]
    fn what_a_native_conversation_cannot_honour_is_refused() {
        for arguments in [
            &["--continue"][..],
            &["-c"],
            &["--print", "hi"],
            &["--settings", "{}"],
            &["--override_user_agent_name", "other"],
            &["--model"],
            &["a prompt"],
        ] {
            assert!(
                launch(&launch_of(arguments, None)).is_err(),
                "{arguments:?}"
            );
        }
    }

    #[test]
    fn a_conversation_the_chat_does_not_hold_is_never_opened_in_its_place() {
        const ID: &str = "98608bab-5eb6-4cf5-8f9b-46019bf29df7";
        for selector in ["--conversation", "--resume", "-r"] {
            for named in [
                vec![selector.to_owned(), ID.to_owned()],
                vec![format!("{selector}={ID}")],
            ] {
                let named = named.iter().map(String::as_str).collect::<Vec<_>>();
                for session in [None, Some("4b1f2c56-0d1e-4f4c-9a55-0f1e2d3c4b5a")] {
                    assert!(
                        launch(&launch_of(&named, session)).is_err(),
                        "{named:?} {session:?}"
                    );
                }
                let startup = launch(&launch_of(&named, Some(ID)))
                    .unwrap_or_else(|error| panic!("{named:?}: {error}"));
                assert_eq!(startup.arguments, ["acp", "--disable-telemetry"]);
            }
        }
    }
}
