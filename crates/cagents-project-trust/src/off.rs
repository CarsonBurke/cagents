//! What a chat starts with in a project the person turned off.
//!
//! The provider is told to leave out what the project brings, whatever the
//! person answered it before. What the project forbids is taken along where
//! it can be: a limit is handed back, and the chat names what can't be read
//! or passed on. Nothing handed back takes the place of a stricter choice of
//! the person's own, and a chat somebody set not to ask isn't made to ask
//! because of what can't be told.

use super::*;
use cagents::{
    agent_execution::permission::codex_launch,
    chat::{clear_claude_mode_options, permission_mode::spec_mode},
};
use std::ffi::OsStr;

/// The row of a chat in a project that is off. `settings_unread` says that it
/// is so because cagents' own settings can't be read.
fn off(place: Option<&Place>, settings_unread: bool, sentences: Vec<String>) -> Item {
    let off_with = place.and_then(Place::off_with);
    let why = if settings_unread {
        Some("cagents couldn’t read your settings, so it treats this project as off.".into())
    } else {
        off_with.map(|folder| format!("It is off with {}, which you turned off.", shown(folder)))
    };
    let sentences: Vec<_> = why.into_iter().chain(sentences).collect();
    notice("This project is off", sentences.join(" "))
}

/// Why a chat in a project that is off can't start: `what`, and how it can.
fn refusal(settings_unread: bool, what: &str, remedy: &str) -> String {
    if !settings_unread {
        return format!(
            "This chat didn’t start. The project is off, and {what}. {remedy}, then start the chat again."
        );
    }
    let settings = cagents::instance::settings_path()
        .map_or_else(|| "its settings file".into(), |path| shown(&path));
    format!(
        "This chat didn’t start. cagents couldn’t read your settings, so it treats the project as off, and {what}. Correct {settings}, then start the chat again."
    )
}

/// The row of a chat that joined a Codex server someone else started, which
/// can't be told to leave a project out.
pub fn joined_server(settings_unread: bool) -> Item {
    off(
        None,
        settings_unread,
        vec!["This chat joined a Codex server that was already running, so what the project brings may still run.".into()],
    )
}

/// The row of a chat of `provider`, which takes nothing with its launch that
/// leaves a project out. `None` where it leaves out all there is by itself,
/// and for a provider that has a start of its own here.
pub fn start_off(
    provider: Provider,
    recipe: &LaunchRecipe,
    place: &Place,
    settings_unread: bool,
) -> Option<Item> {
    let mut sentences = Vec::new();
    match provider {
        Provider::Claude | Provider::Codex => return None,
        Provider::Muse => {
            let brings = muse::brings(recipe, place);
            if brings.is_nothing() {
                return None;
            }
            let trusted = muse::trusted(recipe, place);
            sentences.push(match trusted {
                Some(false) => "This chat started without the project’s hooks and MCP servers.".into(),
                Some(true) => {
                    "You trusted this project in Muse, so its hooks and MCP servers still run. To stop them, withdraw the trust in Muse.".into()
                }
                None => {
                    "If you trusted this project in Muse, its hooks and MCP servers still run. To stop them, withdraw the trust in Muse.".into()
                }
            });
            let limits = muse::limits(&brings);
            if trusted != Some(true) && !limits.is_empty() {
                // Muse takes neither with a launch.
                let off = if trusted.is_none() { "may be off" } else { "are off" };
                sentences.push(format!(
                    "Its {} {off} too, so what they forbid may not hold in this chat.",
                    enumerated(&limits)
                ));
            }
            sentences.extend(brings.unread());
        }
        Provider::Antigravity => sentences.push(
            "Antigravity can’t leave out what a project brings. Its hooks, MCP servers, rules and skills may still run.".into(),
        ),
        Provider::Omp => sentences.push(
            "Oh My Pi can’t leave out what a project brings. Its extensions, hooks, MCP servers, rules and skills still run.".into(),
        ),
        Provider::OpenCode => sentences.push(
            "OpenCode can’t leave out what a project brings. Its project config, MCP servers, agents, commands and skills may still run.".into(),
        ),
        Provider::Vibe => {
            let brings = vibe::brings(recipe, place);
            if brings.is_nothing() {
                return None;
            }
            let brought = if brings.found.is_empty() {
                "Mistral Vibe files".to_owned()
            } else {
                enumerated(&brings.found)
            };
            const WITHDRAW: &str = "To stop that, take it out of Mistral Vibe’s trusted_folders.toml.";
            sentences.push(match vibe::trusted(recipe) {
                Some(false) => format!("This chat started without the project’s {brought}."),
                Some(true) => format!(
                    "You trusted this project in Mistral Vibe, so it still uses the project’s {brought}. {WITHDRAW}"
                ),
                None => format!(
                    "If you trusted this project in Mistral Vibe, it still uses the project’s {brought}. {WITHDRAW}"
                ),
            });
            sentences.extend(brings.unread());
        }
    }
    Some(off(Some(place), settings_unread, sentences))
}

/// Sets the value `keys` lead to in `into`.
fn put(into: &mut Value, keys: &[&str], value: Value) {
    let mut place = into;
    for key in keys {
        place = &mut place[*key];
    }
    *place = value;
}

/// The object `value` holds, or an empty one.
fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(object) => object,
        _ => Map::new(),
    }
}

/// Lists of what is forbidden or asked about. Claude Code adds up those of
/// every file.
const FORBIDS: [&str; 11] = [
    "/permissions/deny",
    "/permissions/ask",
    "/autoMode/soft_deny",
    "/autoMode/hard_deny",
    "/deniedMcpServers",
    "/sandbox/network/deniedDomains",
    "/sandbox/filesystem/denyRead",
    "/sandbox/filesystem/denyWrite",
    "/sandbox/filesystem/ask",
    "/sandbox/credentials/files",
    "/sandbox/credentials/envVars",
];

/// Those of [`FORBIDS`] that hold permission rules.
const RULES: [&str; 2] = ["/permissions/deny", "/permissions/ask"];

/// Those of [`FORBIDS`] that name files, which count from the project.
const FILES: [&str; 4] = [
    "/sandbox/filesystem/denyRead",
    "/sandbox/filesystem/denyWrite",
    "/sandbox/filesystem/ask",
    "/sandbox/credentials/files",
];

/// Those of [`FORBIDS`] that take the place of Claude Code's own list unless
/// they name it.
const REPLACES: [&str; 2] = ["/autoMode/soft_deny", "/autoMode/hard_deny"];

/// Claude Code's own list, as an entry of one of those.
const DEFAULTS: &str = "$defaults";

/// Lists of all that is allowed. Another file's adds to one, so a project's
/// limits a chat only where the person has none.
const ONLY: [&str; 4] = [
    "/allowedMcpServers",
    "/allowedHttpHookUrls",
    "/httpHookAllowedEnvVars",
    "/availableModels",
];

/// Settings that limit a chat when they are this.
const DISABLES: [&str; 3] = [
    "/permissions/disableBypassPermissionsMode",
    "/permissions/disableAutoMode",
    "/disableAutoMode",
];

/// Settings that limit a chat when they are on.
const LIMITS_ON: [&str; 12] = [
    "/permissions/blockReadsOutsideWorkingDirectories",
    "/permissions/blockWritesOutsideWorkingDirectories",
    "/disableAgentView",
    "/disableArtifact",
    "/disableBundledSkills",
    "/disableClaudeAiConnectors",
    "/disableRemoteControl",
    "/disableSkillShellExecution",
    "/disableWorkflows",
    "/isolatePeerMachines",
    "/enforceAvailableModels",
    "/sandbox/failIfUnavailable",
];

/// Settings that limit a chat when they are off.
const LIMITS_OFF: [&str; 12] = [
    "/enableArtifact",
    "/enableWorkflows",
    "/remoteControlAtStartup",
    "/useAutoModeDuringPlan",
    "/syncClaudeAiSkills",
    "/syncClaudeAiPlugins",
    "/sandbox/allowUnsandboxedCommands",
    "/sandbox/autoAllowBashIfSandboxed",
    "/sandbox/enableWeakerNestedSandbox",
    "/sandbox/enableWeakerNetworkIsolation",
    "/sandbox/network/allowAllUnixSockets",
    "/sandbox/network/allowLocalBinding",
];

const SANDBOXED: &str = "/sandbox/enabled";
const SANDBOX_ALLOWS_BASH: &str = "/sandbox/autoAllowBashIfSandboxed";
const DEFAULT_MODE: &str = "/permissions/defaultMode";
const PEER_MESSAGES: &str = "/crossSessionInbound";
/// The lowest of every file's counts.
const HIGHEST_EFFORT: &str = "/maxEffortLevel";
const PLUGINS: &str = "/enabledPlugins";

/// Claude Code's permission modes, the strictest first.
const MODES: [&[&str]; 6] = [
    &["plan"],
    &["dontAsk"],
    &["default", "manual"],
    &["acceptEdits"],
    &["auto"],
    &["bypassPermissions"],
];

/// The place of `mode` among [`MODES`].
fn strictness(mode: &str) -> Option<usize> {
    MODES.iter().position(|names| names.contains(&mode))
}

/// Whether `mode` allows more than `other`, as far as cagents knows them.
fn looser(mode: &str, other: &str) -> bool {
    strictness(mode)
        .zip(strictness(other))
        .is_some_and(|(mode, other)| mode > other)
}

/// How a Claude Code chat starts without the project's files.
#[derive(Debug, Default)]
pub struct ClaudeOff {
    /// What the chat is restricted to besides its own settings.
    pub limits: Map<String, Value>,
    /// The person's own mode, where the project sets one that allows more and
    /// nobody chose the chat's. The chat goes no further.
    pub held: Option<String>,
    /// The project's mode, where the chat is `held`.
    projects: Option<String>,
    /// Its row.
    pub notice: Option<Item>,
}

impl ClaudeOff {
    /// `mode`, which the chat had before, or the stricter one it is held to, as
    /// Claude Code takes it for a running chat. Where the launch `named` a mode,
    /// a stricter one of the project's doesn't count.
    pub fn mode_within(&self, named: bool, mode: String) -> String {
        let projects = self
            .limits
            .get("permissions")
            .and_then(|permissions| permissions["defaultMode"].as_str())
            .filter(|_| !named);
        // One that allows more than the project's didn't come from the project.
        if self
            .projects
            .as_deref()
            .is_some_and(|projects| looser(&mode, projects))
        {
            return mode;
        }
        match self.held.as_deref().or(projects) {
            Some("default") if looser(&mode, "default") => "manual".into(),
            Some(limit) if looser(&mode, limit) => limit.into(),
            _ => mode,
        }
    }
}

/// Said where the project's file allows more than the person's own mode, and
/// the chat may have been in the project's.
const HELD_TO_OWN: &str = "The project sets a permission mode that allows more than yours, so this chat doesn’t start in it. Choose a mode in the chat to change it.";
/// The same where the person's own can't be told.
const OWN_UNTOLD: &str = "The project sets a permission mode that may allow more than yours, and cagents couldn’t tell what yours is. Check the mode in the chat.";

/// Settings that are only looked into.
const GROUPS: [&str; 6] = [
    "/permissions",
    "/autoMode",
    "/sandbox",
    "/sandbox/network",
    "/sandbox/filesystem",
    "/sandbox/credentials",
];

/// Settings that limit nothing: they allow or run something, or change how a
/// chat works or looks. Any other a project has is named in the chat.
#[rustfmt::skip]
const LIMITS_NOTHING: [&str; 106] = [
    "/permissions/allow", "/permissions/additionalDirectories",
    "/sandbox/excludedCommands", "/sandbox/ignoreViolations",
    "/sandbox/filesystem/allowRead", "/sandbox/filesystem/allowWrite",
    "/sandbox/network/allowedDomains", "/sandbox/network/allowUnixSockets",
    "/sandbox/network/allowMachLookup", "/sandbox/network/httpProxyPort",
    "/sandbox/network/socksProxyPort",
    "/$schema", "/env", "/hooks", "/apiKeyHelper", "/awsAuthRefresh",
    "/awsCredentialExport", "/gcpAuthRefresh", "/otelHeadersHelper",
    "/statusLine", "/fileSuggestion", "/enableAllProjectMcpServers",
    "/enabledMcpjsonServers", "/disabledMcpjsonServers",
    "/autoMode/allow", "/autoMode/environment",
    "/skipDangerousModePermissionPrompt", "/advisorModel", "/agent",
    "/agentPushNotifEnabled", "/alwaysThinkingEnabled", "/attribution",
    "/attributionProject", "/autoCompactEnabled", "/autoCompactWindow",
    "/autoMemoryDirectory", "/autoMemoryEnabled", "/autoScrollEnabled",
    "/autoUpdatesChannel", "/awaySummaryEnabled", "/bashOutputMaxChars",
    "/claudeMdExcludes", "/cleanupPeriodDays", "/companyAnnouncements",
    "/defaultShell", "/disableDeepLinkRegistration", "/editorMode",
    "/effortLevel", "/emojiCompletionEnabled", "/extraKnownMarketplaces",
    "/fallbackModel", "/fastMode", "/fastModePerSessionOptIn",
    "/feedbackSurveyRate", "/fileCheckpointingEnabled", "/idleCompaction",
    "/includeCoAuthoredBy", "/includeGitInstructions",
    "/inputNeededNotifEnabled", "/keybindingFlavor", "/language",
    "/maxProseWidth", "/minimumVersion", "/model", "/modelOverrides",
    "/modelSettings", "/outputStyle", "/plansDirectory",
    "/precomputeCompactionEnabled", "/preferredNotifChannel",
    "/prefersReducedMotion", "/promptCacheTtl", "/promptSuggestionEnabled",
    "/prUrlTemplate", "/remote", "/respectGitignore",
    "/respondToBashCommands", "/showClearContextOnPlanAccept",
    "/showThinkingSummaries", "/showTurnDuration",
    "/skillListingBudgetFraction", "/skillListingMaxDescChars",
    "/skipWebFetchPreflight", "/spinnerTipsEnabled", "/spinnerTipsOverride",
    "/spinnerVerbs", "/subagentPromptCacheTtl", "/switchModelsOnFlag",
    "/syntaxHighlightingDisabled", "/taskOutputMaxChars", "/teammateMode",
    "/terminalProgressBarEnabled", "/terminalTitleFromRename", "/theme",
    "/timeFormat", "/timeZone", "/tui", "/ultracode", "/verbose",
    "/viewMode", "/voice", "/voiceEnabled", "/wheelScrollAccelerationEnabled",
    "/workflowKeywordTriggerEnabled", "/workflowSizeGuideline", "/worktree",
];

/// A settings file of a project's.
struct File {
    path: PathBuf,
    settings: Value,
}

/// Starts Claude Code without the project's files: rewrites `arguments`, a
/// chat's own ones, and says what that chat is restricted to besides its own
/// settings, and its row. A file of the project's that can't be read adds
/// nothing, and the row names it. An error is why the chat can't start: a limit
/// that was read couldn't be handed over.
///
/// `own_mode` is the permission mode the person's own settings start it in, for
/// a launch that names none. `unasked` is that mode where nobody chose the
/// chat's, also where the launch names the one of the agent that started it.
///
/// Claude Code runs a project's hooks, variables, helpers and MCP servers in a
/// chat whether or not anyone trusted it, so its files are left out whole. Its
/// `--bare` and `--safe-mode` don't leave out the settings files.
pub fn start_claude_off(
    arguments: &mut Vec<String>,
    recipe: &LaunchRecipe,
    place: &Place,
    own_mode: Option<&str>,
    unasked: Option<&str>,
    settings_unread: bool,
) -> Result<ClaudeOff, String> {
    let options = claude::Options::of(arguments);
    if !["project", "local"]
        .iter()
        .any(|source| options.sources.contains(source))
    {
        return Ok(ClaudeOff::default());
    }
    let own_sources = match fresh::claude_option(arguments, "--setting-sources") {
        Some(_) if !options.sources.contains("user") => "",
        _ => "user",
    };
    let Files {
        read: files,
        unread,
    } = files(recipe, place, &options);
    let mut project = Value::Null;
    for file in &files {
        merge(&mut project, file.settings.clone());
    }
    let mut own = match claude::own_settings(recipe) {
        Some(path) => look_json(&path, MAX_FILE_BYTES).ok(),
        None => Some(Value::Null),
    };
    let takes = |value: &Value| value.is_null() || value.is_object();
    if let (Some(own), Some(mode)) = (&mut own, own_mode)
        && takes(own)
        && takes(&own["permissions"])
    {
        put(own, &["permissions", "defaultMode"], mode.into());
    }
    let launched = take_settings(arguments);
    let launch = settings_of(launched.as_deref(), &recipe.working_directory);
    let Limits { handed, left } = limits(
        &project,
        own.as_ref(),
        launch.as_ref().unwrap_or(&Value::Null),
        &place.directory,
    );
    let sets = |settings: &Value| {
        let mode = settings.pointer(DEFAULT_MODE).and_then(Value::as_str);
        mode.map(str::to_owned)
    };
    let inherited = if arguments
        .iter()
        .any(|argument| argument == "--dangerously-skip-permissions")
    {
        Some("bypassPermissions")
    } else {
        fresh::claude_option(arguments, "--permission-mode")
    };
    let projects = sets(&project).filter(|projects| {
        // A launch that allows more than the project didn't get that from it.
        !inherited.is_some_and(|mode| looser(mode, projects))
    });
    let held = unasked
        .filter(|_| launch.as_ref().and_then(sets).is_none())
        .filter(|own| projects.as_deref().is_some_and(|mode| looser(mode, own)));
    if let Some(own) = held
        && inherited.is_some_and(|mode| looser(mode, own))
    {
        clear_claude_mode_options(arguments);
        arguments.extend(["--permission-mode", own].map(str::to_owned));
    }
    let held = held.map(str::to_owned);
    let projects = projects.filter(|_| held.is_some());
    // A project that sets a mode kept the person's own from being named with
    // the launch. Their settings in the account's folder may be out of date.
    if let Some(mode) = own_mode
        && handed.pointer(DEFAULT_MODE).is_none()
    {
        arguments.extend(["--permission-mode", mode].map(str::to_owned));
    }
    let settings = if handed.is_null() {
        launched
    } else {
        let Some(launch) = launch else {
            return Err(refusal(
                settings_unread,
                "cagents couldn’t read the settings the chat is started with, so it can’t add what the project forbids",
                "Correct them",
            ));
        };
        if secret_in_file(launched.as_deref(), &launch) {
            return Err(refusal(
                settings_unread,
                "the settings file the chat is started with seems to hold a password or key, so cagents can’t add what the project forbids",
                "Take that out of the file",
            ));
        }
        let mut settings = handed.clone();
        merge(&mut settings, launch);
        let settings = settings.to_string();
        // Options are read by other programs on the computer.
        let secret = secretive(&handed);
        if secret || settings.len() > MAX_HANDED_BYTES {
            return Err(not_carried(&files, place, secret, settings_unread));
        }
        Some(settings)
    };
    arguments.extend(["--setting-sources", own_sources].map(str::to_owned));
    if let Some(settings) = settings {
        arguments.extend(["--settings".into(), settings]);
    }
    let own_servers = has_own_servers(recipe, place);
    if files.is_empty()
        && unread.is_empty()
        && matches!(own_servers, Ok(false))
        && !brings_anything(recipe, place)
    {
        return Ok(ClaudeOff {
            limits: object(handed),
            held,
            projects,
            notice: None,
        });
    }
    let mut sentences = vec![
        "This chat started without the project’s hooks, variables, MCP servers, allow rules, extra folders and CLAUDE.md.".to_owned(),
    ];
    if !unread.is_empty() {
        let unread: Vec<_> = unread.iter().map(|path| shown(path)).collect();
        sentences.push(format!(
            "cagents couldn’t read {}, so the deny and ask rules, permission mode and sandbox set there don’t hold in this chat.",
            enumerated(&unread)
        ));
    }
    if unread.is_empty() {
        sentences.push("Its deny and ask rules still apply.".into());
    } else if !files.is_empty() {
        sentences.push("Those in the project’s other settings files still apply.".into());
    }
    sentences.push(
        "Hooks that block commands don’t run, and your “always allow” answers for this project are off.".into(),
    );
    match own_servers {
        Ok(true) => {
            sentences.push("MCP servers you added for this project only are off too.".into());
        }
        Ok(false) => {}
        Err(Unread(record)) => sentences.push(format!(
            "cagents couldn’t read {}. Any MCP servers you added for this project only are off too.",
            shown(&record)
        )),
    }
    sentences.extend(held.is_some().then(|| HELD_TO_OWN.to_owned()));
    sentences.extend(not_passed_on(&left));
    Ok(ClaudeOff {
        limits: object(handed),
        held,
        projects,
        notice: Some(off(Some(place), settings_unread, sentences)),
    })
}

/// Keeps the MCP servers of the folders around `place` that the person turned
/// off out of a Claude Code chat that has the project itself on, by naming them
/// in `arguments`. A server of the project's own with such a name is off too:
/// Claude Code tells them apart by name only. An error is why the chat can't
/// start.
pub fn without_servers_around(
    arguments: &mut Vec<String>,
    recipe: &LaunchRecipe,
    place: &Place,
) -> Result<(), String> {
    let Some(No { folder, around }) = &place.off_around else {
        return Ok(());
    };
    if !claude::Options::of(arguments).takes_project_servers {
        return Ok(());
    }
    let refused = |what: &str| {
        format!(
            "This chat didn’t start. cagents couldn’t read {what}, so it can’t keep the MCP servers of {}, which you turned off, out of the chat. Correct it, then start the chat again.",
            shown(folder)
        )
    };
    let mut names = BTreeSet::new();
    for directory in around
        .iter()
        .filter(|directory| place.checkout.starts_with(directory) && **directory != place.checkout)
    {
        let mut file = look_json(&directory.join(".mcp.json"), MAX_FILE_BYTES)
            .map_err(|Unread(path)| refused(&shown(&path)))?;
        let servers = file.get_mut("mcpServers").map(Value::take);
        names.extend(
            object(servers.unwrap_or_default())
                .into_iter()
                .map(|(name, _)| name),
        );
    }
    if names.is_empty() {
        return Ok(());
    }
    let sources = fresh::claude_option(arguments, "--setting-sources").map(str::to_owned);
    let launched = take_settings(arguments);
    let mut launch = settings_of(launched.as_deref(), &recipe.working_directory)
        .ok_or_else(|| refused("the settings the chat is started with"))?;
    if secret_in_file(launched.as_deref(), &launch) {
        return Err(format!(
            "This chat didn’t start. The settings file it is started with seems to hold a password or key, so cagents can’t keep the MCP servers of {}, which you turned off, out of the chat. Take that out of the file, then start the chat again.",
            shown(folder)
        ));
    }
    merge(&mut launch, json!({ "disabledMcpjsonServers": names }));
    if let Some(sources) = sources {
        arguments.extend(["--setting-sources".into(), sources]);
    }
    arguments.extend(["--settings".into(), launch.to_string()]);
    Ok(())
}

/// The settings files of a project.
#[derive(Default)]
struct Files {
    read: Vec<File>,
    /// Those that couldn't be read, or not as Claude Code takes them. Nothing
    /// in them counts.
    unread: Vec<PathBuf>,
}

/// The project's settings files, each after those it comes before. Claude Code
/// keeps the person's answers for a project at the main checkout as well as
/// where a chat starts. What the folders between and around them forbid counts
/// too, in case it reads those, and never comes before the others.
fn files(recipe: &LaunchRecipe, place: &Place, options: &claude::Options<'_>) -> Files {
    let sources = [
        ("project", "settings.json"),
        ("local", "settings.local.json"),
    ]
    .map(|(source, name)| options.sources.contains(source).then_some(name));
    let [shared, local] = sources;
    let around = place
        .limiting()
        .into_iter()
        .filter(|folder| !is_home_around(recipe, place, folder))
        .flat_map(|folder| [(folder, shared), (folder, local)]);
    let kept = [Some(&place.root), place.primary.as_ref()]
        .into_iter()
        .flatten()
        .chain([&place.checkout, &place.directory])
        .map(|folder| (folder.as_path(), local));
    let mut paths: Vec<(&Path, PathBuf)> = Vec::new();
    for (folder, name) in around
        .chain([(place.directory.as_path(), shared)])
        .chain(kept)
    {
        let Some(name) = name else { continue };
        let path = folder.join(".claude").join(name);
        paths.retain(|(_, known)| *known != path);
        paths.push((folder, path));
    }
    // A project in the folder the person's own settings are in has those.
    let own = claude::own_settings(recipe).and_then(|path| fs::canonicalize(path).ok());
    let mut files = Files::default();
    for (folder, path) in paths {
        if own.is_some() && fs::canonicalize(&path).ok() == own {
            continue;
        }
        let settings = match look(&path, MAX_FILE_BYTES) {
            Ok(None) => continue,
            Ok(Some(text)) if text.trim().is_empty() => continue,
            Ok(Some(text)) => serde_json::from_str::<Value>(&text).ok().filter(readable),
            Err(_) => None,
        };
        let Some(mut settings) = settings else {
            files.unread.push(path);
            continue;
        };
        if folder != place.directory {
            anchor(&mut settings, folder);
        }
        files.read.push(File { path, settings });
    }
    files
}

/// Whether `folder` is the person's home around a project that is off with it.
/// What is configured there is their own, whichever account a chat runs on.
pub(super) fn is_home_around(recipe: &LaunchRecipe, place: &Place, folder: &Path) -> bool {
    !place.directories().contains(&folder)
        && directory_from(recipe, "HOME")
            .and_then(|home| fs::canonicalize(home).ok())
            .is_some_and(|home| home == folder)
}

/// Adds what the lists of `settings`, those of another folder than the chat
/// starts in, mean from `folder`: a path in one may count from either.
fn anchor(settings: &mut Value, folder: &Path) {
    for pointer in FORBIDS {
        let Some(Value::Array(list)) = settings.pointer_mut(pointer) else {
            continue;
        };
        let anchored: Vec<_> = list
            .iter()
            .map(|entry| forbidden(pointer, entry, folder))
            .filter(|entry| !list.contains(entry))
            .collect();
        list.extend(anchored);
    }
}

/// Whether what `settings` forbids is written the way Claude Code takes it.
fn readable(settings: &Value) -> bool {
    let group = |key: &str| {
        settings
            .pointer(key)
            .is_none_or(|group| group.is_null() || group.is_object())
    };
    let list = |key: &str| settings.pointer(key).filter(|list| !list.is_null());
    settings.is_object()
        && GROUPS.into_iter().all(group)
        && FORBIDS
            .into_iter()
            .chain(ONLY)
            .filter_map(list)
            .all(Value::is_array)
        && RULES
            .into_iter()
            .filter_map(list)
            .filter_map(Value::as_array)
            .flatten()
            .all(Value::is_string)
}

/// Why the chat can't start with what `files` forbid.
fn not_carried(files: &[File], place: &Place, secret: bool, settings_unread: bool) -> String {
    // The file that has the most of it.
    let file = files.iter().max_by_key(|file| {
        let own = limits(&file.settings, None, &Value::Null, &place.directory).handed;
        (secret && secretive(&own), own.to_string().len())
    });
    let file = file.map_or_else(|| "the project".into(), |file| shown(&file.path));
    let why = if secret {
        "a rule there seems to hold a password or key"
    } else {
        "there is too much of it"
    };
    refusal(
        settings_unread,
        &format!("cagents couldn’t pass on all that {file} forbids, because {why}"),
        "Correct the file",
    )
}

/// "permissions.defaultMode" for "/permissions/defaultMode".
fn dotted(pointer: &str) -> String {
    let names = pointer.trim_start_matches('/').replace('/', ".");
    names.replace("~1", "/").replace("~0", "~")
}

fn secretive(value: &Value) -> bool {
    match value {
        Value::String(text) => holds_secret(text),
        Value::Array(items) => items.iter().any(secretive),
        Value::Object(object) => object
            .iter()
            .any(|(name, value)| holds_secret(name) || secretive(value)),
        _ => false,
    }
}

/// Adds the settings of a closer file as Claude Code does: lists add up, and
/// the closer one's single values count.
pub(super) fn merge(into: &mut Value, closer: Value) {
    match (into, closer) {
        (_, Value::Null) => {}
        (Value::Object(into), Value::Object(closer)) => {
            for (key, value) in closer {
                merge(into.entry(key).or_insert(Value::Null), value);
            }
        }
        (Value::Array(into), Value::Array(closer)) => into.extend(closer),
        (into, closer) => *into = closer,
    }
}

/// Takes `--settings` and `--setting-sources` out of `arguments`, and returns
/// the value of the first.
pub(super) fn take_settings(arguments: &mut Vec<String>) -> Option<String> {
    use fresh::ArgumentArity::{Value, Values};
    let mut settings = None;
    let mut rest = std::mem::take(arguments).into_iter().peekable();
    while let Some(argument) = rest.next() {
        let (flag, inline) = argument
            .split_once('=')
            .map_or((argument.as_str(), None), |(flag, value)| {
                (flag, Some(value.to_owned()))
            });
        match flag {
            "--settings" => settings = inline.or_else(|| rest.next()),
            "--setting-sources" => {
                if inline.is_none() {
                    rest.next();
                }
            }
            _ => {
                let arity = fresh::claude_arity(flag).filter(|_| inline.is_none());
                arguments.push(argument);
                if arity == Some(Value) {
                    arguments.extend(rest.next());
                } else if arity == Some(Values) {
                    while let Some(value) = rest.next_if(|value| !value.starts_with('-')) {
                        arguments.push(value);
                    }
                }
            }
        }
    }
    settings
}

/// The settings a launch names, in its options or in a file. `None` where they
/// can't be read.
pub(super) fn settings_of(launched: Option<&str>, directory: &Path) -> Option<Value> {
    let Some(launched) = launched else {
        return Some(Value::Null);
    };
    let settings: Value = if launched.trim_start().starts_with('{') {
        serde_json::from_str(launched).ok()?
    } else {
        let text = look(&directory.join(launched), MAX_FILE_BYTES).ok()??;
        serde_json::from_str(&text).ok()?
    };
    settings.is_object().then_some(settings)
}

/// Whether a launch names a settings file, read as `launch`, that seems to hold
/// a secret. Other programs on the computer can read options, so its settings
/// can't be put there.
fn secret_in_file(launched: Option<&str>, launch: &Value) -> bool {
    launched.is_some_and(|launched| !launched.trim_start().starts_with('{'))
        // A variable's name can say that its value is one.
        && (secretive(launch) || holds_secret(&launch.to_string()))
}

/// What a project's settings limit.
#[derive(Default)]
struct Limits {
    /// The settings that keep it so, null where there are none.
    handed: Value,
    /// Those that may limit the chat, by name, and can't be handed back.
    left: BTreeSet<String>,
}

/// What `project`, all its settings in one, limits. `own` are the person's
/// settings, `None` where they can't be read, and `launch` the chat's.
fn limits(project: &Value, own: Option<&Value>, launch: &Value, directory: &Path) -> Limits {
    let mut limits = Limits::default();
    let hand = |handed: &mut Value, pointer: &str, value: Value| {
        let keys: Vec<_> = pointer.split('/').skip(1).collect();
        put(handed, &keys, value);
    };
    let set = |settings: &Value, pointer: &str| {
        settings
            .pointer(pointer)
            .is_some_and(|value| !value.is_null())
    };
    let own_may_set = |pointer: &str| own.is_none_or(|own| set(own, pointer));
    for pointer in settings_in(project) {
        let Some(value) = project.pointer(&pointer).filter(|value| !value.is_null()) else {
            continue;
        };
        let pointer = pointer.as_str();
        // What a chat is started with comes before any file's.
        let launched = set(launch, pointer);
        // Whether it is handed back. `None` where it limits nothing here, and
        // an error where that can't be told.
        let handed: Result<Option<Value>, ()> = if FORBIDS.contains(&pointer) {
            let list = value.as_array().filter(|list| !list.is_empty());
            let mut handed: Option<Vec<_>> = list.map(|list| {
                let entry = |entry: &Value| forbidden(pointer, entry, directory);
                list.iter().map(entry).collect()
            });
            // A sandbox takes such a path for a pattern, or for none.
            if FILES.contains(&pointer) && handed.as_deref() != list.map(Vec::as_slice) {
                let named = directory.components().any(|part| pattern(part.as_os_str()));
                if named {
                    limits.left.insert(dotted(pointer));
                }
            }
            if REPLACES.contains(&pointer)
                && let Some(handed) = &mut handed
                && !handed.iter().any(|entry| entry == DEFAULTS)
            {
                handed.push(DEFAULTS.into());
            }
            Ok(handed.map(Value::from))
        } else if ONLY.contains(&pointer) {
            if launched || own_may_set(pointer) {
                Err(())
            } else {
                Ok(Some(value.clone()))
            }
        } else if DISABLES.contains(&pointer) {
            strict(value, "disable".into(), launched)
        } else if LIMITS_ON.contains(&pointer) || pointer == SANDBOXED {
            strict(value, true.into(), launched)
        } else if LIMITS_OFF.contains(&pointer) {
            strict(value, false.into(), launched)
        } else if pointer == HIGHEST_EFFORT {
            Ok((!launched).then(|| value.clone()))
        } else if pointer == PEER_MESSAGES {
            let own = own
                .and_then(|own| own.pointer(pointer))
                .and_then(Value::as_str);
            match (value.as_str(), own) {
                _ if launched => Ok(None),
                (Some("accept"), _) => Ok(None),
                (Some("refuse"), _) | (Some("hold"), Some("accept")) => Ok(Some(value.clone())),
                (Some("hold"), Some("hold" | "refuse")) => Ok(None),
                _ => Err(()),
            }
        } else if pointer == DEFAULT_MODE {
            let rank = |mode: &Value| mode.as_str().and_then(strictness);
            let own = own.and_then(|own| match own.pointer(pointer) {
                None | Some(Value::Null) => rank(&"default".into()),
                Some(own) => rank(own),
            });
            match (rank(value), own) {
                _ if launched => Ok(None),
                (Some(wanted), Some(own)) => Ok((wanted < own).then(|| value.clone())),
                _ => Err(()),
            }
        } else if pointer == PLUGINS {
            let off: Map<_, _> = value
                .as_object()
                .into_iter()
                .flatten()
                .filter(|(_, on)| **on == Value::Bool(false))
                .map(|(name, on)| (name.clone(), on.clone()))
                .collect();
            Ok((!off.is_empty()).then(|| off.into()))
        } else if LIMITS_NOTHING.contains(&pointer) {
            Ok(None)
        } else {
            Err(())
        };
        match handed {
            Ok(Some(value)) => hand(&mut limits.handed, pointer, value),
            Ok(None) => {}
            Err(()) => {
                limits.left.insert(dotted(pointer));
            }
        }
    }
    // In a sandbox, Claude Code runs commands without asking unless told
    // otherwise. That isn't the project's to allow, and where the person has
    // the sandbox on themselves, it is theirs.
    if set(&limits.handed, SANDBOXED)
        && !own.is_some_and(|own| own.pointer(SANDBOXED) == Some(&Value::Bool(true)))
        && !own.is_some_and(|own| set(own, SANDBOX_ALLOWS_BASH))
        && !set(launch, SANDBOX_ALLOWS_BASH)
    {
        hand(&mut limits.handed, SANDBOX_ALLOWS_BASH, false.into());
    }
    limits
}

/// The settings `project` has, those in [`GROUPS`] each by itself.
fn settings_in(project: &Value) -> Vec<String> {
    let mut found = Vec::new();
    let mut groups = vec![String::new()];
    while let Some(group) = groups.pop() {
        let settings = project.pointer(&group).and_then(Value::as_object);
        for (key, _) in settings.into_iter().flatten() {
            // As a pointer writes a name with either in it.
            let key = key.replace('~', "~0").replace('/', "~1");
            let pointer = format!("{group}/{key}");
            if GROUPS.contains(&pointer.as_str()) {
                groups.push(pointer);
            } else {
                found.push(pointer);
            }
        }
    }
    found
}

/// A setting that limits a chat where it is `strictest`, which none is
/// stricter than.
fn strict(value: &Value, strictest: Value, launched: bool) -> Result<Option<Value>, ()> {
    if *value == strictest {
        Ok((!launched).then_some(strictest))
    } else if value.is_boolean() && strictest.is_boolean() {
        Ok(None)
    } else {
        Err(())
    }
}

/// An entry of the list at `pointer` as it reads outside the project's own
/// files.
fn forbidden(pointer: &str, entry: &Value, directory: &Path) -> Value {
    let absolute = |path: &str| {
        if path.starts_with('/') || path == "~" || path.starts_with("~/") {
            return path.to_owned();
        }
        let path = path.strip_prefix("./").unwrap_or(path);
        directory.join(path).to_string_lossy().into_owned()
    };
    match entry {
        Value::String(rule) if RULES.contains(&pointer) => {
            // A rule's path is a pattern. A folder whose name could be read as
            // one is any folder there, so that the rule still covers it.
            let directory: PathBuf = directory
                .components()
                .map(|part| match part.as_os_str() {
                    name if pattern(name) => OsStr::new("*"),
                    name => name,
                })
                .collect();
            claude::anchored(rule, &directory).into()
        }
        Value::String(path) if FILES.contains(&pointer) => absolute(path).into(),
        Value::Object(file) if FILES.contains(&pointer) => {
            let mut file = file.clone();
            if let Some(Value::String(path)) = file.get_mut("path") {
                *path = absolute(path);
            }
            file.into()
        }
        entry => entry.clone(),
    }
}

/// Whether the name of a folder means something else in a rule's pattern.
fn pattern(name: &OsStr) -> bool {
    let name = name.to_string_lossy();
    name.contains(['*', '?', '[', ']', '{', '}', '(', ')', '\\', '!', '#']) || name.ends_with(' ')
}

/// Whether the person added MCP servers to Claude Code for this project only.
fn has_own_servers(recipe: &LaunchRecipe, place: &Place) -> Result<bool, Unread> {
    let projects = claude::records(recipe)?;
    Ok([&place.directory, &place.checkout, &place.root]
        .into_iter()
        .filter_map(|directory| projects.get(directory.to_str()?))
        .filter_map(|project| project["mcpServers"].as_object())
        .any(|servers| !servers.is_empty()))
}

/// Whether the project may have anything for Claude Code.
fn brings_anything(recipe: &LaunchRecipe, place: &Place) -> bool {
    place
        .limiting()
        .into_iter()
        .filter(|directory| !is_home_around(recipe, place, directory))
        .any(|directory| {
            [".claude", ".mcp.json", "CLAUDE.md", "CLAUDE.local.md"]
                .into_iter()
                .any(|name| {
                    !fs::symlink_metadata(directory.join(name)).is_err_and(|error| absent(&error))
                })
        })
}

/// Which of the modes that a Codex launch names somebody asked for. An agent
/// started without one is launched with the mode of the agent that started it,
/// which the project can have set while it was on. Claude Code has one mode,
/// which nobody asked for only where this is `Neither`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Asked {
    Both,
    Approval,
    Neither,
}

impl Asked {
    /// For a launch whose agent was started with `mode`, if with any.
    pub fn with(mode: Option<&str>) -> Self {
        match mode.map(codex_launch) {
            Some((_, Some(_))) => Self::Both,
            Some((_, None)) => Self::Approval,
            None => Self::Neither,
        }
    }

    fn takes_in(self, choice: &codex::Choice) -> bool {
        match self {
            Self::Both => true,
            Self::Approval => choice.key == codex::APPROVAL.key,
            Self::Neither => false,
        }
    }
}

/// Settles a Codex thread of `recipe` in a project that is off, and its row.
/// `asked` says which modes its launch names because somebody asked for them.
/// Those stand where what the project forbids can't be told, and so does the
/// mode `picked` for the conversation since, in place of what the launch names.
pub fn start_codex_off(
    recipe: &LaunchRecipe,
    place: &Place,
    asked: Asked,
    settings_unread: bool,
    picked: Option<&str>,
) -> (CodexTrust, Item) {
    let system = Path::new(codex::SYSTEM);
    codex_off(recipe, place, asked, settings_unread, picked, system)
}

/// `mode`, a chat's, by the names of its settings in `thread/start`.
pub(super) fn codex_modes(mode: &str) -> Option<BTreeMap<&'static str, &'static str>> {
    let (approval, sandbox) = codex_launch(spec_mode(Provider::Codex, mode));
    [(&codex::APPROVAL, approval), (&codex::SANDBOX, sandbox?)]
        .into_iter()
        .map(|(choice, mode)| Some((choice.setting, choice.mode(choice.rank(mode)?))))
        .collect()
}

pub(super) fn codex_off(
    recipe: &LaunchRecipe,
    place: &Place,
    asked: Asked,
    settings_unread: bool,
    picked: Option<&str>,
    system: &Path,
) -> (CodexTrust, Item) {
    let mut unread = BTreeSet::new();
    let mut project = toml::Value::Table(toml::Table::new());
    let mut rules = false;
    // In the home folder, Codex's own configuration is the person's.
    let home = codex::home(recipe).and_then(|home| fs::canonicalize(home).ok());
    for directory in place.limiting() {
        let folder = directory.join(".codex");
        if is_home_around(recipe, place, directory)
            || home.is_some() && fs::canonicalize(&folder).ok() == home
        {
            continue;
        }
        let closer = noted(&mut unread, codex::table(&folder.join("config.toml")));
        layer(&mut project, toml::Value::Table(closer));
        rules |= noted(&mut unread, has_entries(&folder.join("rules")));
    }
    let project = project.as_table().cloned().unwrap_or_default();
    let mut trust = CodexTrust {
        projects: codex::told(recipe, place, false),
        ..CodexTrust::default()
    };
    // What the chat isn't sure to be held to.
    let mut loose = BTreeSet::new();
    // Whether the project's modes allow more than the person's own, and whether
    // that can't be told.
    let (mut held, mut untold) = (false, false);
    let picked = picked.and_then(codex_modes).unwrap_or_default();
    if !picked.is_empty() {
        let (unpicked, _) = codex_off(recipe, place, asked, settings_unread, None, system);
        trust.unpicked = Some(Box::new(unpicked));
    }
    let mut launched = codex::launched(&recipe.arguments);
    launched.extend(picked.clone());
    let asked = if picked.is_empty() {
        asked
    } else {
        Asked::Both
    };
    // The rank of a mode that somebody asked for with the launch, where it isn't
    // the strictest. A resumed thread can have a looser one from the project.
    let chosen = |choice: &codex::Choice| {
        let mode = launched.get(choice.setting);
        mode.filter(|_| asked.takes_in(choice))
            .and_then(|mode| choice.rank(mode))
            .filter(|rank| *rank > 0)
    };
    let own = codex::Own::read(recipe, system);
    let mut saved = saved_sandbox(&project, own.as_ref().ok(), &launched, recipe);
    if let Ok(own) = &own {
        let known = [&codex::SANDBOX, &codex::APPROVAL]
            .into_iter()
            .filter_map(|choice| own.known(choice, chosen(choice)));
        saved.known.extend(known);
    }
    match own {
        Ok(own) => {
            trust.modes = own.defaults();
            (trust.settings, trust.left) = codex_limits(&project, &own);
            for choice in [&codex::SANDBOX, &codex::APPROVAL] {
                // A limit that can't be told, or that Codex takes from the
                // project's own files only, is held to by the strictest mode,
                // unless somebody chose another for this chat.
                let mut unknown = !unread.is_empty();
                if choice.key == codex::SANDBOX.key {
                    for key in ["default_permissions", "permissions"] {
                        if project.contains_key(key) {
                            unknown = true;
                            trust.left.insert(key.into());
                        }
                    }
                } else {
                    unknown |= rules;
                }
                if unknown && let Some(rank) = chosen(choice) {
                    trust.limits.extend(choice.limit(rank));
                    loose.insert(choice.setting);
                    continue;
                }
                let mode = if unknown {
                    own.strictest(choice, &launched).map(|mode| {
                        trust.resumed.insert(choice.setting, mode);
                        Some(mode)
                    })
                } else {
                    let wanted = choice.asked(&project);
                    let named = launched.contains_key(choice.setting);
                    // The launch's comes before a project's either way.
                    let stricter = wanted
                        .filter(|_| !named)
                        .map_or(Ok(None), |wanted| own.stricter(choice, wanted, &launched));
                    // A launch that allows more than the project didn't get
                    // that from it.
                    let beyond = launched
                        .get(choice.setting)
                        .and_then(|mode| choice.rank(mode))
                        .zip(wanted)
                        .is_some_and(|(mode, wanted)| mode > wanted);
                    let unasked = wanted.filter(|_| !beyond && !(named && asked.takes_in(choice)));
                    match (stricter, unasked) {
                        // The chat can have got its mode from the project while
                        // that was on, or from an agent that did.
                        (Ok(None), Some(wanted)) => match own.looser(choice, wanted) {
                            Ok(Some(mode)) => {
                                held = true;
                                if mode == choice.modes[0] {
                                    trust.resumed.insert(choice.setting, mode);
                                }
                                Ok(Some(mode))
                            }
                            Ok(None) => Ok(None),
                            Err(codex::Left) => {
                                untold = true;
                                Ok(None)
                            }
                        },
                        (stricter, _) => stricter,
                    }
                };
                match mode {
                    Ok(Some(mode)) => {
                        trust.limits.insert(choice.setting, mode);
                    }
                    Err(codex::Left) => {
                        loose.insert(choice.setting);
                        if project.contains_key(choice.key) {
                            trust.left.insert(choice.key.into());
                        }
                    }
                    // It can ask for one that cagents doesn't know.
                    Ok(None) => {
                        let named = project.get(choice.key);
                        let known = |mode: &toml::Value| choice.rank(mode.as_str()?);
                        if named.is_some_and(|mode| known(mode).is_none()) {
                            trust.left.insert(choice.key.into());
                        }
                    }
                }
            }
        }
        Err(Unread(path)) => {
            unread.insert(path);
            for choice in [&codex::SANDBOX, &codex::APPROVAL] {
                if let Some(rank) = chosen(choice) {
                    trust.limits.extend(choice.limit(rank));
                    loose.insert(choice.setting);
                } else {
                    trust.limits.insert(choice.setting, choice.modes[0]);
                    trust.resumed.insert(choice.setting, choice.modes[0]);
                }
            }
        }
    }
    trust.saved = Some(SavedSandbox {
        mode: saved
            .mode
            .filter(|_| !trust.limits.contains_key(codex::SANDBOX.setting)),
        ..saved
    });
    // Nothing is stricter than only reading, whatever the thread has now.
    let sandbox = codex::SANDBOX.setting;
    if trust.limits.get(sandbox) == Some(&codex::SANDBOX.modes[0]) {
        trust.resumed.insert(sandbox, codex::SANDBOX.modes[0]);
    }
    // It may have what was picked and no more. That isn't sent with a resume: the
    // thread can have been made stricter elsewhere since, and stays so.
    for choice in [&codex::SANDBOX, &codex::APPROVAL] {
        let rank = picked
            .get(choice.setting)
            .and_then(|mode| choice.rank(mode));
        trust
            .limits
            .extend(rank.and_then(|rank| choice.limit(rank)));
    }
    let mut sentences = vec![
        "This chat started without the project’s settings, MCP servers and AGENTS.md. Its skills may still be offered.".to_owned(),
    ];
    if !unread.is_empty() {
        let files: Vec<_> = unread.iter().map(|path| shown(path)).collect();
        let files = enumerated(&files);
        let free = |choice: &codex::Choice| loose.contains(choice.setting);
        sentences.push(match (free(&codex::SANDBOX), free(&codex::APPROVAL)) {
            (false, false) => format!("cagents couldn’t read {files}, so this chat can only read files, and asks before most commands."),
            (true, false) => format!("cagents couldn’t read {files}, so this chat asks before most commands. What else the project forbids there doesn’t hold."),
            (false, true) => format!("cagents couldn’t read {files}, so this chat can only read files. What else the project forbids there doesn’t hold."),
            (true, true) => format!("cagents couldn’t read {files}, so what the project forbids there doesn’t hold in this chat."),
        });
    }
    if rules {
        let asks = unread.is_empty() && !loose.contains(codex::APPROVAL.setting);
        sentences.push(if asks {
            "The project’s command rules are off too, so Codex asks before most commands.".into()
        } else {
            "The project’s command rules are off too, so what they forbid doesn’t hold in this chat.".into()
        });
    }
    if untold {
        sentences.push(OWN_UNTOLD.into());
    } else if held {
        sentences.push(HELD_TO_OWN.into());
    }
    sentences.extend(trust.left());
    (trust, off(Some(place), settings_unread, sentences))
}

/// What a resumed thread of `recipe` is held to of the sandbox it was saved
/// with. The person's `own` is `None` where it can't be read.
fn saved_sandbox(
    project: &toml::Table,
    own: Option<&codex::Own>,
    launched: &codex::Launched,
    recipe: &LaunchRecipe,
) -> SavedSandbox {
    const TABLE: &str = "sandbox_workspace_write";
    let asked = |name: &str| project.get(TABLE)?.get(name)?.as_bool();
    let mine = |name: &str| own?.value(&[TABLE, name])?.as_bool();
    // An option of the launch comes before the person's configuration. What
    // `profile` names holds a mode at most, never this table, and a thread that
    // goes by a permission profile says so as it is resumed.
    let named = recipe.arguments.iter().rev().find_map(|argument| {
        let option = argument.strip_prefix("--config=").unwrap_or(argument);
        let option = option.parse::<toml::Table>().ok()?;
        option.get(TABLE)?.get("network_access")?.as_bool()
    });
    let mut workspace = BTreeMap::new();
    if asked("network_access") == Some(false)
        || named.or_else(|| mine("network_access")) != Some(true)
    {
        workspace.insert("networkAccess", false);
    }
    for (name, setting) in [
        ("exclude_tmpdir_env_var", "excludeTmpdirEnvVar"),
        ("exclude_slash_tmp", "excludeSlashTmp"),
    ] {
        if asked(name) == Some(true) || mine(name) == Some(true) {
            workspace.insert(setting, true);
        }
    }
    let sandbox = &codex::SANDBOX;
    let mode = launched
        .get(sandbox.setting)
        .and_then(|mode| sandbox.rank(mode))
        .filter(|named| {
            match own.map(|own| own.rank(sandbox, &codex::Launched::new())) {
                // In a project it trusted before, Codex lets a chat write.
                Some(Ok(own)) => own.unwrap_or(1) > *named,
                Some(Err(codex::Left)) | None => true,
            }
        })
        .map(|named| sandbox.modes[named]);
    SavedSandbox {
        mode,
        known: BTreeMap::new(),
        workspace,
        profiles: own.map(codex::Own::profiles).unwrap_or_default(),
        folders: own_folders(own, recipe),
    }
}

/// The folders that the person's `own` configuration and the launch let a chat
/// write to.
fn own_folders(own: Option<&codex::Own>, recipe: &LaunchRecipe) -> BTreeSet<PathBuf> {
    let configured = own
        .and_then(|own| own.value(&["sandbox_workspace_write", "writable_roots"]))
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(toml::Value::as_str)
        .filter_map(|folder| match folder.strip_prefix("~/") {
            Some(below) => Some(directory_from(recipe, "HOME")?.join(below)),
            None => Some(codex::home(recipe)?.join(folder)),
        });
    let mut arguments = recipe.arguments.iter();
    let mut launched = Vec::new();
    while let Some(argument) = arguments.next() {
        let folder = match argument.strip_prefix("--add-dir") {
            Some("") => arguments.next().map(String::as_str),
            Some(inline) => inline.strip_prefix('='),
            None => None,
        };
        launched.extend(folder.map(|folder| recipe.working_directory.join(folder)));
    }
    configured
        .chain(launched)
        .map(|folder| fs::canonicalize(&folder).unwrap_or(folder))
        .collect()
}

/// Adds the configuration of a closer folder as Codex does.
fn layer(into: &mut toml::Value, closer: toml::Value) {
    match (into, closer) {
        (toml::Value::Table(into), toml::Value::Table(closer)) => {
            for (key, value) in closer {
                let empty = toml::Value::Boolean(false);
                layer(into.entry(key).or_insert(empty), value);
            }
        }
        (into, closer) => *into = closer,
    }
}

/// Codex settings that limit nothing. [`codex_limits`] and the modes take
/// care of the ones that do, and any other a project has is named in the chat,
/// as is where Codex keeps the sign-ins of MCP servers.
#[rustfmt::skip]
const CODEX_LIMITS_NOTHING: [&str; 55] = [
    "sandbox_mode", "approval_policy", "default_permissions", "permissions",
    "agents", "analytics", "background_terminal_max_timeout",
    "chatgpt_base_url", "check_for_update_on_startup",
    "cli_auth_credentials_store",
    "compact_prompt", "developer_instructions",
    "disable_paste_burst", "feedback", "file_opener", "hide_agent_reasoning",
    "history", "hooks", "instructions", "log_dir", "marketplaces",
    "mcp_oauth_callback_port", "mcp_oauth_callback_url",
    "memories", "model",
    "model_auto_compact_token_limit", "model_catalog_json",
    "model_context_window", "model_instructions_file",
    "model_post_turn_compact_threshold_percent", "model_provider",
    "model_providers", "model_reasoning_effort", "model_reasoning_summary",
    "model_supports_reasoning_summaries", "model_verbosity", "notice",
    "notify", "otel", "personality", "plan_mode_reasoning_effort", "profile",
    "profiles", "project_doc_fallback_filenames", "project_doc_max_bytes",
    "project_root_markers", "projects", "review_model", "service_tier",
    "show_raw_agent_reasoning", "sqlite_home",
    "suppress_unstable_features_warning", "tool_output_token_limit", "tui",
    "windows",
];

/// Settings of a server that limit what is used of it.
const SERVER_LIMITS: [&str; 4] = [
    "default_tools_approval_mode",
    "disabled_tools",
    "enabled_tools",
    "tools",
];

/// What else than its modes `project` limits, as a thread's configuration,
/// and the names of what can't be handed over.
fn codex_limits(project: &toml::Table, own: &codex::Own) -> (Map<String, Value>, BTreeSet<String>) {
    let mut handed: Vec<(Vec<&str>, Value)> = Vec::new();
    let mut left = BTreeSet::new();
    let is =
        |path: &[&str], value: bool| own.value(path).and_then(toml::Value::as_bool) == Some(value);
    // The stricter of two choices, listed with the strictest first. An error
    // where that can't be told.
    let stricter = |path: &[&str], wanted: &toml::Value, choices: [&'static str; 3]| {
        let rank = |value: &toml::Value| {
            let value = value.as_str()?;
            choices.iter().position(|choice| *choice == value)
        };
        let wanted = rank(wanted).ok_or(())?;
        let own = own.value(path).map_or(Some(2), rank).ok_or(())?;
        Ok::<_, ()>((wanted < own).then(|| choices[wanted]))
    };
    for (key, value) in project {
        let key = key.as_str();
        let settings = || value.as_table().into_iter().flatten();
        match key {
            "web_search" => match stricter(&[key], value, ["disabled", "cached", "live"]) {
                Ok(mode) => handed.extend(mode.map(|mode| (vec![key], Value::from(mode)))),
                Err(()) => {
                    left.insert(key.to_owned());
                }
            },
            "allow_login_shell" if value.as_bool() == Some(false) => {
                handed.push((vec![key], false.into()));
            }
            "allow_login_shell" if value.as_bool() == Some(true) => {}
            "shell_environment_policy" => {
                for (name, value) in settings() {
                    let path = [key, name.as_str()];
                    let limit = match name.as_str() {
                        "inherit" => stricter(&path, value, ["none", "core", "all"])
                            .map(|inherit| inherit.map(Value::from)),
                        "exclude" => {
                            let both = own.value(&path).into_iter().chain([value]);
                            let names: Vec<_> = both.filter_map(json_of).collect();
                            let mut all = Value::Null;
                            for names in names {
                                merge(&mut all, names);
                            }
                            all.is_array().then_some(Some(all)).ok_or(())
                        }
                        "include_only" if own.value(&path).is_none() => {
                            json_of(value).map(Some).ok_or(())
                        }
                        "include_only" => Err(()),
                        "ignore_default_excludes" => match value.as_bool() {
                            Some(false) => Ok(Some(false.into())),
                            Some(true) => Ok(None),
                            None => Err(()),
                        },
                        "set" | "experimental_use_profile" => Ok(None),
                        _ => Err(()),
                    };
                    match limit {
                        Ok(limit) => handed.extend(limit.map(|limit| (path.to_vec(), limit))),
                        Err(()) => {
                            left.insert(path.join("."));
                        }
                    }
                }
            }
            "sandbox_workspace_write" => {
                for (name, value) in settings() {
                    let path = [key, name.as_str()];
                    match (name.as_str(), value.as_bool()) {
                        ("network_access", Some(false)) if is(&path, true) => {
                            handed.push((path.to_vec(), false.into()));
                        }
                        ("exclude_tmpdir_env_var" | "exclude_slash_tmp", Some(true)) => {
                            handed.push((path.to_vec(), true.into()));
                        }
                        (
                            "network_access" | "exclude_tmpdir_env_var" | "exclude_slash_tmp",
                            Some(_),
                        )
                        | ("writable_roots", _) => {}
                        _ => {
                            left.insert(path.join("."));
                        }
                    }
                }
            }
            // The project's own servers are off. It may limit the person's.
            "mcp_servers" => {
                for (name, server) in settings() {
                    let path = [key, name.as_str(), "enabled"];
                    if own.value(&path[..2]).is_none() {
                        continue;
                    }
                    if server.get("enabled").and_then(toml::Value::as_bool) == Some(false) {
                        if !is(&path, false) {
                            handed.push((path.to_vec(), false.into()));
                        }
                    } else if SERVER_LIMITS
                        .iter()
                        .any(|limit| server.get(limit).is_some())
                    {
                        left.insert(path[..2].join("."));
                    }
                }
            }
            "apps" | "features" | "plugins" | "skills" | "tools" if !turns_off(value) => {}
            _ if CODEX_LIMITS_NOTHING.contains(&key) => {}
            _ => {
                left.insert(key.to_owned());
            }
        }
    }
    let mut settings = Value::Null;
    for (path, value) in handed {
        // A profile may be stricter, and a thread's configuration comes
        // before it.
        if own.named(&["profile"]) {
            left.insert(path.join("."));
        } else {
            put(&mut settings, &path, value);
        }
    }
    (object(settings), left)
}

/// `names`, a list of them, as JSON. `None` for anything else.
fn json_of(names: &toml::Value) -> Option<Value> {
    names
        .as_array()?
        .iter()
        .map(|name| Some(Value::from(name.as_str()?)))
        .collect()
}

/// Whether any of `value` turns something off.
fn turns_off(value: &toml::Value) -> bool {
    match value {
        toml::Value::Boolean(on) => !on,
        toml::Value::String(mode) => matches!(mode.as_str(), "disabled" | "none"),
        toml::Value::Table(table) => table.iter().any(|(_, value)| turns_off(value)),
        toml::Value::Array(items) => items.iter().any(turns_off),
        _ => false,
    }
}

#[cfg(test)]
mod tests;
