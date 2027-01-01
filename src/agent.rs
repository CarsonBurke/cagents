//! Provider identity and conventions shared by terminal recovery and native chat.
//! Recognition and view activity never authorize conversation recovery.
use crate::model::LaunchRecipe;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub mod background;
pub mod claude;
pub mod coauthor;
pub mod standing;
// The window reads a conversation's opening to name its channel; the daemon
// reads whole transcripts to resume and observe them.
#[cfg(any(feature = "ui", feature = "host"))]
pub use claude::transcript as claude_transcript;
#[cfg(feature = "host")]
pub use claude::{
    TranscriptError as ClaudeTranscriptError, transcript_for_start as claude_transcript_for_start,
};
#[cfg(feature = "host")]
pub use claude::{
    transcript_exists as claude_transcript_exists, transcript_is_gone as claude_transcript_is_gone,
};
pub mod codex;
#[cfg(any(feature = "ui", feature = "host"))]
pub use codex::rollout as codex_rollout;
#[cfg(feature = "host")]
pub use codex::{
    HistoryBase as CodexHistoryBase, MISSING as CODEX_ROLLOUT_MISSING,
    RolloutHead as CodexRolloutHead, archived_rollout as codex_archived_rollout,
    base_rollout as codex_base_rollout, rollout_files as codex_rollout_files,
};
pub mod antigravity;
#[cfg(feature = "host")]
pub use antigravity::MODES as ANTIGRAVITY_MODES;
pub mod muse;
#[cfg(any(feature = "ui", feature = "host"))]
pub use muse::offers_model as muse_offers_model;
pub mod opencode;
#[cfg(feature = "host")]
pub use opencode::MODES as OPENCODE_MODES;
pub mod vibe;
#[cfg(feature = "host")]
pub use vibe::MODES as VIBE_MODES;
mod omp;
#[cfg(all(feature = "host", any(target_os = "linux", test)))]
pub(crate) use omp::explicit_session_directory as omp_explicit_session_directory;
#[doc(hidden)]
#[cfg(feature = "host")]
pub use omp::prompt_namespace as omp_prompt_namespace;
#[cfg(not(feature = "host"))]
pub(crate) use omp::prompt_namespace as omp_prompt_namespace;
#[doc(hidden)]
#[cfg(feature = "host")]
pub use omp::{
    SettingsScope as OmpSettingsScope, configured_approval_mode as omp_configured_approval_mode,
    read_approval_mode as omp_read_approval_mode,
};

#[cfg(feature = "host")]
pub mod observe;

/// The provider-owned transcript of the exact conversation this launch names.
#[cfg(any(feature = "ui", feature = "host"))]
pub fn native_history_path(launch: &crate::chat::Launch) -> Option<PathBuf> {
    let id = launch.session_id.as_deref()?;
    let home = launch.provider.session_root(&launch.recipe)?;
    match launch.provider {
        Provider::Claude => {
            let directory = &launch.recipe.working_directory;
            let cwd = directory
                .canonicalize()
                .unwrap_or_else(|_| directory.clone());
            claude_transcript(&home, &cwd, id).ok()
        }
        Provider::Codex => codex_rollout(&home, id).ok(),
        _ => None,
    }
}

/// The file that holds what was written last of the exact conversation this
/// launch names, where its provider leaves it to the kernel when the disk gets
/// that. Muse flushes its own, after every record.
#[cfg(feature = "host")]
pub fn unflushed_history_path(launch: &crate::chat::Launch) -> Option<PathBuf> {
    let id = launch.session_id.as_deref()?;
    match launch.provider {
        Provider::Claude | Provider::Codex => native_history_path(launch),
        Provider::Omp => omp::session_file(&launch.recipe, id),
        Provider::Antigravity => {
            let root = launch.provider.session_root(&launch.recipe)?;
            antigravity::write_ahead_log(&root, id)
        }
        Provider::Muse | Provider::OpenCode | Provider::Vibe => None,
    }
}

/// Where Omp keeps its data - its sessions and its agent database - for
/// `launch`, resolved as Omp resolves it: its profile, its configuration
/// directory, `PI_CODING_AGENT_DIR` and `XDG_DATA_HOME`.
pub fn omp_data_root(launch: &LaunchRecipe, home: &Path) -> Option<PathBuf> {
    omp::data_root(launch, home)
}

// Declaration order is persisted by the binary IPC codec and indexes ADAPTERS.
// Append new providers, and give each the protocol that added it in
// `Provider::since`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
pub enum Provider {
    Omp,
    Claude,
    Codex,
    Antigravity,
    Muse,
    OpenCode,
    Vibe,
}

/// Encoded as the derived implementation would, except to a client from
/// before the provider existed, which has no encoding for it: there the value
/// refuses to encode, and the daemon refuses or withholds the message holding
/// it rather than send that client something it cannot decode. An optional
/// value marked with [`absent_where_unknown`] reaches that client as absent
/// instead.
impl Serialize for Provider {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if !self.is_encodable() {
            return Err(serde::ser::Error::custom(format!(
                "a client before protocol {} cannot name {}",
                self.since().unwrap_or_default(),
                self.label()
            )));
        }
        let name = match self {
            Self::Omp => "Omp",
            Self::Claude => "Claude",
            Self::Codex => "Codex",
            Self::Antigravity => "Antigravity",
            Self::Muse => "Muse",
            Self::OpenCode => "OpenCode",
            Self::Vibe => "Vibe",
        };
        serializer.serialize_unit_variant("Provider", *self as u32, name)
    }
}

/// A value that names a provider.
pub(crate) trait NamesProvider {
    fn provider(&self) -> Provider;
}

impl NamesProvider for Provider {
    fn provider(&self) -> Provider {
        *self
    }
}

impl NamesProvider for Activity {
    fn provider(&self) -> Provider {
        self.provider
    }
}

/// Serializes an optional value naming a provider as absent for a client from
/// before that provider, which could not decode it, so the rest of the message
/// still reaches that client. Use with `#[serde(serialize_with)]` where absence
/// is something the client already understands.
pub(crate) fn absent_where_unknown<T, S>(
    value: &Option<T>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    T: NamesProvider + Serialize,
    S: serde::Serializer,
{
    value
        .as_ref()
        .filter(|value| value.provider().is_encodable())
        .serialize(serializer)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
pub enum ActivityState {
    #[default]
    Unknown,
    Idle,
    Working,
    /// Waiting on the user for something its provider does not name, such as
    /// a terminal agent whose status says only that it waits.
    Waiting,
    /// Waiting for the user to allow or refuse an action.
    Approval,
    /// Waiting for the user to answer a question.
    Question,
    /// Waiting for the user to review the plan it made, and approve it or
    /// keep it planning.
    Plan,
    /// Not finished, though no model is at work for it: its turn is held
    /// open by a command or other task it started, or a subagent waits for
    /// one of its own. What that is, is in its
    /// [`Background`](background::Background).
    Background,
    /// Finished, though a command or other task it started still runs, such
    /// as a server it was asked to bring up. What that is, is in its
    /// [`Background`](background::Background).
    LeftRunning,
    /// Finished, with a turn scheduled to start by itself. When is in its
    /// [`Background`](background::Background).
    Scheduled,
}

impl ActivityState {
    /// Whether the agent is held up until the user does something, whatever
    /// the provider says it waits for.
    pub const fn waits_on_user(self) -> bool {
        matches!(
            self,
            Self::Waiting | Self::Approval | Self::Question | Self::Plan
        )
    }

    /// Whether no model is at work for the agent and nothing is asked of the
    /// user. Something it left running may still go on, and its turn may
    /// still be open for that; see [`Self::is_unfinished`].
    pub const fn at_rest(self) -> bool {
        matches!(
            self,
            Self::Idle | Self::Background | Self::LeftRunning | Self::Scheduled
        )
    }

    /// Whether what the agent was asked goes on without the user, by its
    /// model or in its background.
    pub const fn goes_on(self) -> bool {
        matches!(self, Self::Working | Self::Background)
    }

    /// Whether what the agent was asked still goes on, or waits on the user.
    /// One that finished may still have left something running or scheduled.
    pub const fn is_unfinished(self) -> bool {
        self.goes_on() || self.waits_on_user()
    }

    /// Whether something the agent started runs in its background, whether
    /// or not it waits for that.
    pub const fn runs_in_background(self) -> bool {
        matches!(self, Self::Background | Self::LeftRunning)
    }

    /// What the state is, to someone who sees nothing else of the agent, in
    /// the words every view says it in. One that is idle, or of which
    /// nothing is known, has nothing to say.
    pub const fn words(self) -> Option<&'static str> {
        match self {
            Self::Unknown | Self::Idle => None,
            Self::Working => Some("Working"),
            Self::Waiting => Some("Waiting for your input"),
            Self::Approval => Some("Waiting for your permission"),
            Self::Question => Some("Waiting for your answer"),
            Self::Plan => Some("Waiting for you to review a plan"),
            Self::Background | Self::LeftRunning => Some("Running something in the background"),
            Self::Scheduled => Some("Runs again by itself"),
        }
    }

    /// The state of a terminal or chat as far as anyone can tell, which is
    /// none for a terminal where no agent has been observed (`provider` is
    /// `None`): an agent may run there unobserved, but nothing it is doing
    /// is known, so there is no state to report rather than an unknown one.
    /// `Unknown` is left for an observed agent that has not said what it is
    /// doing.
    pub const fn observed(self, provider: Option<Provider>) -> Option<Self> {
        match provider {
            Some(_) => Some(self),
            None => None,
        }
    }

    /// The state in a sentence's words, as the CLI lists it.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Idle => "idle",
            Self::Working => "working",
            // One word for every wait, as listings have always read it; what
            // a wait is for is the request's to say (`cagents agent requests`).
            Self::Waiting | Self::Approval | Self::Question | Self::Plan => "waiting",
            Self::Background => "background",
            Self::LeftRunning => "left running",
            Self::Scheduled => "scheduled",
        }
    }
}

/// As derived, except that a client from before the kinds of wait were named
/// is sent `Waiting`, which is what it was told before, and one from before
/// plan waits is sent one as `Approval`, the permission it was told of. One
/// from before background work is sent what that agent read as then: working
/// while its turn is open, and otherwise idle.
impl Serialize for ActivityState {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use crate::terminal_ipc::{BACKGROUND_WORK, PLAN_WAITS, WAIT_KINDS, encoding_before};
        let state = match self {
            Self::Approval | Self::Question | Self::Plan if encoding_before(WAIT_KINDS) => {
                Self::Waiting
            }
            Self::Plan if encoding_before(PLAN_WAITS) => Self::Approval,
            Self::Background if encoding_before(BACKGROUND_WORK) => Self::Working,
            Self::LeftRunning | Self::Scheduled if encoding_before(BACKGROUND_WORK) => Self::Idle,
            state => *state,
        };
        let name = match state {
            Self::Unknown => "Unknown",
            Self::Idle => "Idle",
            Self::Working => "Working",
            Self::Waiting => "Waiting",
            Self::Approval => "Approval",
            Self::Question => "Question",
            Self::Plan => "Plan",
            Self::Background => "Background",
            Self::LeftRunning => "LeftRunning",
            Self::Scheduled => "Scheduled",
        };
        serializer.serialize_unit_variant("ActivityState", state as u32, name)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub struct Activity {
    pub provider: Provider,
    pub state: ActivityState,
    /// The latest scheduled turn observed in this terminal conversation.
    #[serde(
        default,
        skip_serializing_if = "crate::terminal_ipc::before_terminal_scheduled_runs"
    )]
    pub last_scheduled_at: Option<u64>,
}

impl Activity {
    pub const fn new(provider: Provider, state: ActivityState) -> Self {
        Self {
            provider,
            state,
            last_scheduled_at: None,
        }
    }
}

impl Serialize for Activity {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        Self::serialize(self, serializer)
    }
}

impl<'de> Deserialize<'de> for Activity {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use crate::terminal_ipc::{TERMINAL_SCHEDULED_RUNS, WithoutTrailing, decoding_before};

        if decoding_before(TERMINAL_SCHEDULED_RUNS) {
            Self::deserialize(WithoutTrailing::new(deserializer, 1))
        } else {
            Self::deserialize(deserializer)
        }
    }
}

struct ProviderAdapter {
    provider: Provider,
    executable: &'static str,
    /// Other executable names that run this provider, such as the launcher a
    /// wrapper script named `executable` execs.
    aliases: &'static [&'static str],
    /// Whether this path is where a package keeps the provider's executable
    /// under a name too general to go by alone.
    packaged_program: fn(&Path) -> bool,
    label: &'static str,
    recognizes_script: fn(&Path) -> bool,
    /// Whether a launch whose first argument is this runs something other
    /// than an interactive conversation: a server, a tool command or account
    /// management. A terminal signing in is not an agent.
    background_command: fn(&str) -> bool,
    session_file_id: fn(&str) -> Option<&str>,
    session_root: fn(&LaunchRecipe, &Path) -> Option<PathBuf>,
    #[cfg(feature = "host")]
    session_directory: &'static str,
    activity_from_title: fn(&str) -> Option<ActivityState>,
    identity_options: &'static [&'static str],
    /// The variables the provider sets for the processes one of its sessions
    /// starts: that session's identity, its control sockets and its process.
    /// They describe the parent, so a process cagents starts never takes
    /// them, wherever it was started from.
    session_environment: fn(&str) -> bool,
    cwd_options: &'static [&'static str],
    value_options: &'static [&'static str],
    /// Those of `value_options` that only a new conversation takes: the
    /// provider refuses to start when one comes with a resume selector, and
    /// the conversation keeps what they chose.
    new_conversation_options: &'static [&'static str],
    switches: &'static [&'static str],
    resume_flag: &'static str,
    resume_precedes_options: bool,
    /// Whether `resume_flag` alone opens the provider's conversation picker.
    resume_picker: bool,
    /// Selectors that continue the most recent conversation rather than
    /// naming one, which neither a bound identity nor a picker keeps.
    latest_selectors: &'static [&'static str],
    /// Whether cagents can run this provider's conversations as native chat.
    /// Without it the provider runs only in a terminal.
    native_chat: bool,
    /// Whether cagents reads a stopped conversation back from the provider's
    /// own store; see [`Provider::keeps_history_by_session_id`].
    keeps_history_by_session_id: bool,
    /// The permission modes an agent cagents starts may be given, by the
    /// names `agent spawn --permission-mode` and automations take: the
    /// provider's own for Claude, Codex and OMP, and for an ACP agent the
    /// cagents name of each of its session modes.
    permission_modes: &'static [&'static str],
    /// Other names the provider's own terminal gives the same modes, which a
    /// launch or a saved automation may use instead.
    permission_mode_aliases: &'static [&'static str],
    /// Sandboxes a mode may name after its approval policy and a `/`, as in
    /// Codex's `on-request/read-only`.
    permission_sandboxes: &'static [&'static str],
    /// Whether its native chat asks for tool approvals as ordinary questions,
    /// so answering one of its questions may approve a tool.
    approves_through_questions: bool,
    /// What cagents knows of a provider whose native chat is the Agent
    /// Client Protocol, for one that serves it.
    acp: Option<Acp>,
    /// The tab title a native chat starts with before the conversation names itself.
    chat_title: &'static str,
    /// What this provider is called where its models are listed.
    family_label: &'static str,
    /// Lowercased names and maker aliases a picker or settings search matches.
    search_aliases: &'static [&'static str],
    /// CLI arguments for interactive sign-in, if the provider supports one.
    login_args: Option<&'static [&'static str]>,
    /// CLI arguments for device-code sign-in when different from [`Self::login_args`].
    device_login_args: Option<&'static [&'static str]>,
    /// Environment variable that selects a managed account home, if any.
    home_variable: Option<&'static str>,
    /// Case-insensitive environment variable prefixes preserved as provider settings.
    preserved_env_prefixes: &'static [&'static str],
    /// Ambient environment variables consulted when resolving a terminal's session root.
    ambient_root_env_vars: &'static [&'static str],
    #[cfg(feature = "host")]
    forwards_to_native_child: bool,
}

/// How a provider that serves the Agent Client Protocol spells its session
/// settings on its terminal command line, and what its permission modes mean.
///
/// A terminal recipe and a native ACP conversation share one launch: the
/// recipe is what a terminal would run, and the provider's ACP profile reads
/// these options from it to configure the session it opens.
#[derive(Debug, Clone, Copy)]
pub struct Acp {
    /// Separate executable that serves ACP when it is not the provider's
    /// terminal executable (for example, `vibe-acp` beside `vibe`). `None`
    /// means the provider's own executable serves ACP with [`Self::acp_args`].
    pub acp_program: Option<&'static str>,
    /// Default arguments that start the ACP server (for example,
    /// `&["acp", "--disable-telemetry"]` or `&[]` for a dedicated binary).
    pub acp_args: &'static [&'static str],
    /// The option naming the permission mode, such as agy's `--mode`.
    pub mode_option: &'static str,
    /// The option naming the reasoning effort, such as agy's `--effort`.
    pub effort_option: &'static str,
    /// Each of the agent's own mode identifiers, beside the cagents mode
    /// that means the same, which the interface and the CLI name it by. A
    /// mode not listed keeps its own identifier.
    pub modes: &'static [(&'static str, &'static str)],
    /// The cagents modes of [`Self::modes`] that only some of the agent's
    /// sessions offer, such as one its maker is still rolling out. One is
    /// chosen by name, or in a conversation that lists it.
    pub unassured_modes: &'static [&'static str],
    /// Switches that choose a mode whatever [`Self::mode_option`] says, each
    /// beside the agent's own name for that mode. The first listed wins.
    pub mode_switches: &'static [(&'static str, &'static str)],
    /// An option for something else that still takes a mode's name, which
    /// counts when nothing above names one, such as Mistral Vibe's `--agent`.
    pub mode_fallback_option: Option<&'static str>,
    /// The agent's mode its terminal starts in when its command line names
    /// none. `None` where the person's own settings, or the conversation it
    /// resumes, choose it.
    pub default_mode: Option<&'static str>,
    /// Whether [`Self::mode_option`] takes the default mode by name, which
    /// then holds whatever the person's settings say.
    pub names_default_mode: bool,
}

impl Acp {
    /// The executable basename that serves ACP for `provider`.
    pub fn server_program(self, provider: Provider) -> &'static str {
        self.acp_program.unwrap_or_else(|| provider.executable())
    }

    /// Resolves the executable that runs `provider`'s ACP server for a launch
    /// recipe whose terminal program is `program`.
    pub fn resolve_program(
        self,
        provider: Provider,
        program: &str,
        directory: &Path,
        path: &str,
    ) -> String {
        resolve_acp_program(provider, self.acp_program, program, directory, path)
    }

    /// The cagents name for the agent's mode `mode`.
    pub fn mode_meaning(self, mode: &str) -> &str {
        self.modes
            .iter()
            .find(|(own, _)| *own == mode)
            .map_or(mode, |(_, meaning)| *meaning)
    }

    /// The agent's own mode for the cagents mode `meaning`.
    pub fn own_mode(self, meaning: &str) -> &str {
        self.modes
            .iter()
            .find(|(_, candidate)| *candidate == meaning)
            .map_or(meaning, |(own, _)| *own)
    }

    /// The cagents mode `mode` names, in the agent's own words or in cagents',
    /// for one of the agent's known modes. `manual` is another name for
    /// `default` where the agent has only that.
    pub fn known_meaning(self, mode: &str) -> Option<&'static str> {
        let named = |mode: &str| {
            self.modes
                .iter()
                .find_map(|&(own, meaning)| (own == mode || meaning == mode).then_some(meaning))
        };
        named(mode).or_else(|| (mode == "manual").then(|| named("default")).flatten())
    }

    /// The agent's own mode that command line `options`, each a flag and its
    /// value, start it in, as far as they name one.
    pub fn named_mode<'a>(self, options: &[(&'a str, Option<&'a str>)]) -> Option<&'a str> {
        let last = |flag: &str| {
            options
                .iter()
                .rev()
                .find(|(named, _)| *named == flag)
                .and_then(|(_, value)| *value)
        };
        self.mode_switches
            .iter()
            .find(|(switch, _)| options.iter().any(|(flag, _)| flag == switch))
            .map(|&(_, mode)| mode)
            .or_else(|| last(self.mode_option))
            .or_else(|| {
                last(self.mode_fallback_option?)
                    .filter(|name| self.modes.iter().any(|(own, _)| own == name))
            })
    }

    /// The cagents names of the modes every session of the agent offers, in
    /// its order.
    pub fn mode_meanings(self) -> impl Iterator<Item = &'static str> {
        self.modes
            .iter()
            .map(|(_, meaning)| *meaning)
            .filter(move |meaning| !self.unassured_modes.contains(meaning))
    }
}

/// Resolves the ACP server executable for `provider` from a terminal launch's
/// `program`. When `acp_program` names a separate binary (for example,
/// `vibe-acp` for `vibe`), an invocation of `provider`'s own executable resolves
/// to a sibling `acp_program` when present beside an explicit path, or to bare
/// `acp_program` otherwise. Non-provider paths (such as test fixtures) and
/// invocations already naming `acp_program` are kept unchanged.
pub fn resolve_acp_program(
    provider: Provider,
    acp_program: Option<&str>,
    program: &str,
    directory: &Path,
    path: &str,
) -> String {
    let Some(server_bin) = acp_program else {
        return provider.subcommand_program(program, directory, path);
    };
    let named = Path::new(program);
    let Some(file_name) = named.file_name().and_then(|name| name.to_str()) else {
        return program.to_owned();
    };
    if file_name == server_bin || !provider.programs().any(|known| known == file_name) {
        return program.to_owned();
    }
    if program.contains('/') {
        let beside = named.with_file_name(server_bin);
        let runnable = {
            use std::os::unix::fs::PermissionsExt;
            std::fs::metadata(directory.join(&beside)).is_ok_and(|metadata| {
                metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
            })
        };
        if runnable {
            return beside.to_string_lossy().into_owned();
        }
    }
    server_bin.to_owned()
}

const ADAPTERS: [ProviderAdapter; 7] = [
    omp::ADAPTER,
    claude::ADAPTER,
    codex::ADAPTER,
    antigravity::ADAPTER,
    muse::ADAPTER,
    opencode::ADAPTER,
    vibe::ADAPTER,
];

/// The commands that do not own a foreground conversation for the providers
/// that were recognised before each provider listed its own. They stay shared
/// so recognition of those providers does not change.
fn shared_background_command(argument: &str) -> bool {
    matches!(
        argument,
        "app-server"
            | "exec"
            | "review"
            | "mcp-server"
            | "proxy"
            | "agents"
            | "auth"
            | "login"
            | "logout"
    )
}

/// Whether `name` is a variable some provider set for a process one of its
/// sessions started (see `ProviderAdapter::session_environment`).
///
/// A daemon, window or CLI started from inside an agent's shell carries the
/// parent session's identity and control channels: Claude Code's messaging
/// socket and token, Codex's escalation socket, and so on. Every provider is
/// asked, not only the one being launched, because a Codex conversation started
/// from a Claude session must not find that session's socket either.
pub fn is_session_variable(name: &str) -> bool {
    matches!(
        name,
        "CAGENTS_CONVERSATION_REPORTER"
            | "CAGENTS_CONVERSATION_SOCKET"
            | "CAGENTS_CONVERSATION_TOKEN"
            | claude::REPORT_PLUGIN_ENV
    ) || ADAPTERS
        .iter()
        .any(|adapter| (adapter.session_environment)(name))
}

/// Forgets the provider session this process was started from, so that no
/// daemon, window, terminal or conversation it starts inherits that session's
/// identity or control channels (see [`is_session_variable`]), its credit as
/// co-author of commits (see [`coauthor`]), or the subagent cache lifetime
/// cagents chose for it as the person's own choice.
///
/// # Safety
///
/// Must be called before the process starts a second thread: it changes the
/// process environment, which another thread may be reading.
pub unsafe fn detach_session_environment() {
    if let Some(plugins) = std::env::var_os(claude::PLUGIN_DIRS_ENV)
        && let Some(marker) = std::env::var_os(claude::REPORT_PLUGIN_ENV)
    {
        match claude::without_report_plugin(&plugins, &marker) {
            // SAFETY: the caller guarantees the process is still single-threaded.
            Some(std::borrow::Cow::Owned(original)) => unsafe {
                std::env::set_var(claude::PLUGIN_DIRS_ENV, original)
            },
            None => unsafe { std::env::remove_var(claude::PLUGIN_DIRS_ENV) },
            Some(_) => {}
        }
    }
    let inherited = std::env::vars_os()
        .map(|(name, _)| name)
        .filter(|name| name.to_str().is_some_and(is_session_variable))
        .collect::<Vec<_>>();
    for name in inherited {
        // SAFETY: the caller guarantees the process is still single-threaded.
        unsafe { std::env::remove_var(name) };
    }
    // The commit credit is the agent's. cagents' own Git commands, such as a
    // Source Control commit, and the shells it starts are the person's.
    let credit = std::env::var_os(coauthor::ENVIRONMENT);
    match coauthor::change(false, credit.as_deref()) {
        // SAFETY: as above.
        Some(coauthor::Change::Set(value)) => unsafe {
            std::env::set_var(coauthor::ENVIRONMENT, value)
        },
        Some(coauthor::Change::Remove) => unsafe { std::env::remove_var(coauthor::ENVIRONMENT) },
        None => {}
    }
    for name in claude::defaulted_subagent_cache(|name| std::env::var_os(name)) {
        // SAFETY: as above.
        unsafe { std::env::remove_var(name) };
    }
}

impl Provider {
    fn adapter(self) -> &'static ProviderAdapter {
        &ADAPTERS[self as usize]
    }

    /// The protocol that added this provider, for one appended after the
    /// first clients this daemon serves.
    fn since(self) -> Option<u16> {
        match self {
            Self::Omp | Self::Claude | Self::Codex => None,
            Self::Antigravity | Self::Muse => Some(crate::terminal_ipc::ANTIGRAVITY_AND_MUSE),
            Self::OpenCode => Some(crate::terminal_ipc::OPENCODE),
            Self::Vibe => Some(crate::terminal_ipc::MISTRAL_VIBE),
        }
    }

    /// Whether the client being encoded for, if any, knows this provider.
    fn is_encodable(self) -> bool {
        !self.since().is_some_and(crate::terminal_ipc::peer_before)
    }

    /// Every provider in declaration order, for menus and for recognizing the
    /// placeholder titles a card carries before its conversation names itself.
    pub const ALL: [Self; 7] = [
        Self::Omp,
        Self::Claude,
        Self::Codex,
        Self::Antigravity,
        Self::Muse,
        Self::OpenCode,
        Self::Vibe,
    ];

    /// Every provider in canonical display order (primary providers first,
    /// Oh My Pi last), shared by accounts reporting and saved-launch pickers.
    pub const DISPLAY_ORDER: [Self; Self::ALL.len()] = [
        Self::Claude,
        Self::Codex,
        Self::Antigravity,
        Self::Muse,
        Self::OpenCode,
        Self::Vibe,
        Self::Omp,
    ];

    /// Canonical order for the chat draft model picker, which lists Codex
    /// before Claude while keeping every other provider in [`Self::DISPLAY_ORDER`].
    pub const MODEL_FAMILY_ORDER: [Self; Self::ALL.len()] = {
        let mut order = Self::DISPLAY_ORDER;
        let mut i = 0;
        while i + 1 < order.len() {
            if matches!(order[i], Self::Claude) && matches!(order[i + 1], Self::Codex) {
                order[i] = Self::Codex;
                order[i + 1] = Self::Claude;
                break;
            }
            i += 1;
        }
        order
    };

    pub fn executable(self) -> &'static str {
        self.adapter().executable
    }

    pub fn label(self) -> &'static str {
        self.adapter().label
    }

    /// The tab title a native chat starts with. It names the provider, as
    /// a bare "Native chat" left the reader unable to tell which agent a tab
    /// was talking to.
    pub fn chat_title(self) -> &'static str {
        self.adapter().chat_title
    }

    /// What this provider is called where its models are listed.
    pub fn family_label(self) -> &'static str {
        self.adapter().family_label
    }

    /// Lowercased names and maker aliases that match this provider in search.
    pub fn search_aliases(self) -> &'static [&'static str] {
        self.adapter().search_aliases
    }

    /// CLI arguments that run this provider's interactive sign-in, or device-code
    /// sign-in when `device` is true and the provider offers a separate flow.
    pub fn login_args(self, device: bool) -> Option<&'static [&'static str]> {
        let adapter = self.adapter();
        if device {
            adapter.device_login_args.or(adapter.login_args)
        } else {
            adapter.login_args
        }
    }

    /// The environment variable this provider's CLI reads its account home from.
    pub fn home_variable(self) -> Option<&'static str> {
        self.adapter().home_variable
    }

    /// Case-insensitive environment variable prefixes preserved for this provider.
    pub fn preserved_env_prefixes(self) -> &'static [&'static str] {
        self.adapter().preserved_env_prefixes
    }

    /// Ambient environment variables consulted when resolving a terminal's session root.
    pub fn ambient_root_env_vars(self) -> &'static [&'static str] {
        self.adapter().ambient_root_env_vars
    }

    /// A variable that every command a session of this provider runs has, and
    /// that the provider itself never has, whichever version of cagents
    /// started it. That needs one that every version drops where it starts a
    /// provider (see [`is_session_variable`]).
    pub fn marks_its_commands_with(self) -> Option<&'static str> {
        match self {
            Self::Antigravity => Some("ANTIGRAVITY_CONVERSATION_ID"),
            Self::Omp | Self::Claude | Self::Codex | Self::Muse | Self::OpenCode | Self::Vibe => {
                None
            }
        }
    }

    /// Every executable name this provider is recognised by, its own first.
    pub fn programs(self) -> impl Iterator<Item = &'static str> {
        let adapter = self.adapter();
        std::iter::once(adapter.executable).chain(adapter.aliases.iter().copied())
    }

    /// Recognize an exact executable basename or a package's own executable,
    /// not a shell command or JS wrapper.
    pub fn from_program(program: &str) -> Option<Self> {
        Self::from_executable(Path::new(program))
    }

    /// [`Self::from_program`] for a path the kernel names, which need not be
    /// UTF-8 beyond its last part.
    pub(crate) fn from_executable(path: &Path) -> Option<Self> {
        let name = path.file_name()?.to_str()?;
        ADAPTERS
            .iter()
            .find(|adapter| {
                adapter.provider.programs().any(|program| program == name)
                    || (adapter.packaged_program)(path)
            })
            .map(|adapter| adapter.provider)
    }

    /// The provider whose ACP server is the separate executable `name`, such
    /// as Mistral Vibe's `vibe-acp`.
    pub(crate) fn from_acp_program(name: &str) -> Option<Self> {
        ADAPTERS
            .iter()
            .find(|adapter| adapter.acp.and_then(|acp| acp.acp_program) == Some(name))
            .map(|adapter| adapter.provider)
    }

    /// The executable that runs one of this provider's subcommands, such as
    /// its ACP server or its login, for `program`, the one its terminal runs.
    /// They differ only where `program` is a wrapper that puts options before
    /// any subcommand: Muse's `muse`. A relative `program` or `path` entry is
    /// taken from `directory`.
    pub fn subcommand_program(self, program: &str, directory: &Path, path: &str) -> String {
        match self {
            Self::Muse => muse::subcommand_program(program, directory, path),
            _ => program.to_owned(),
        }
    }

    /// Whether cagents can run this provider's conversations as native chat.
    /// A provider without it is recognised in a terminal but never offered,
    /// converted or started as a native conversation.
    pub fn has_native_chat(self) -> bool {
        self.adapter().native_chat
    }

    /// Whether cagents reads a stopped native conversation back from the
    /// provider's own store, by the session ID it bound, without starting the
    /// provider, so an automation run that never bound one has no saved
    /// conversation. For any other provider cagents saves the automation
    /// run's transcript itself. A provider that has it needs a history reader
    /// in `chat::protocol::create_history_for_start`.
    pub fn keeps_history_by_session_id(self) -> bool {
        self.adapter().keeps_history_by_session_id
    }

    /// Whether what this provider saves of a conversation can be read, by its
    /// session ID, without starting its agent. More than those that
    /// [keep an automation run](Self::keeps_history_by_session_id) for
    /// cagents do.
    pub fn saves_readable_history(self) -> bool {
        self.keeps_history_by_session_id() || self == Self::Antigravity
    }

    /// The permission modes an agent of this provider may be started with.
    pub fn permission_modes(self) -> &'static [&'static str] {
        self.adapter().permission_modes
    }

    /// Other names its terminal gives the same modes, also accepted.
    pub fn permission_mode_aliases(self) -> &'static [&'static str] {
        self.adapter().permission_mode_aliases
    }

    /// Whether answering one of its native chat's questions may approve a
    /// tool, as an Oh My Pi confirmation does.
    pub fn approves_through_questions(self) -> bool {
        self.adapter().approves_through_questions
    }

    /// Sandboxes a mode may name after `/`.
    pub fn permission_sandboxes(self) -> &'static [&'static str] {
        self.adapter().permission_sandboxes
    }

    /// The permission modes this provider takes, as its help and errors name
    /// them: "a, b or c", then any sandbox suffix or terminal aliases.
    pub fn permission_mode_choices(self) -> String {
        fn list<S: AsRef<str>>(names: &[S]) -> String {
            match names {
                [] => String::new(),
                [only] => only.as_ref().to_owned(),
                [rest @ .., last] => {
                    let rest: Vec<_> = rest.iter().map(AsRef::as_ref).collect();
                    format!("{} or {}", rest.join(", "), last.as_ref())
                }
            }
        }
        let mut modes = self.permission_modes().to_vec();
        if self == Self::Antigravity {
            modes.push(crate::chat::ANTIGRAVITY_BYPASS);
        }
        // Newer versions of Codex refuse it, so nobody is to pick it. One that
        // was saved is still taken, and its chat goes on with another there.
        modes.retain(|mode| (self, *mode) != (Self::Codex, "on-failure"));
        let mut choices = list(&modes);
        if let sandboxes @ [_, ..] = self.permission_sandboxes() {
            let sandboxes: Vec<_> = sandboxes
                .iter()
                .map(|sandbox| format!("/{sandbox}"))
                .collect();
            choices = format!(
                "{choices}, each optionally followed by {}",
                list(&sandboxes)
            );
        }
        if let aliases @ [_, ..] = self.permission_mode_aliases() {
            choices = format!("{choices}, or its terminal's {}", list(aliases));
        }
        choices
    }

    /// Refuses a permission mode this provider has no such mode for, such as
    /// another provider's, naming the ones it has.
    pub fn check_permission_mode(self, mode: &str) -> Result<(), String> {
        let (named, sandbox) = mode
            .split_once('/')
            .map_or((mode, None), |(named, sandbox)| (named, Some(sandbox)));
        let sandbox_known =
            sandbox.is_none_or(|sandbox| self.permission_sandboxes().contains(&sandbox));
        if sandbox_known && self.permission_modes().contains(&named)
            || self.permission_mode_aliases().contains(&mode)
            // Antigravity's bypass is a switch of its launch, which a spec
            // names by its meaning.
            || self == Self::Antigravity && mode == crate::chat::ANTIGRAVITY_BYPASS
            // Claude Code's and Muse's read-only modes are options of their launch too.
            || self == Self::Claude && mode == claude::READ_ONLY
            || self == Self::Muse && mode == muse::READ_ONLY
        {
            return Ok(());
        }
        if self.permission_modes().is_empty() {
            return Err(format!("{} takes no permission mode", self.label()));
        }
        Err(format!(
            "{} has no permission mode {mode:?}; choose {}",
            self.label(),
            self.permission_mode_choices()
        ))
    }

    /// How this provider serves the Agent Client Protocol, for one whose
    /// native chat speaks it.
    pub fn acp(self) -> Option<Acp> {
        self.adapter().acp
    }

    /// Whether this provider's native chat speaks the Agent Client Protocol.
    pub fn is_acp(self) -> bool {
        self.acp().is_some()
    }

    /// Whether this provider's native chat is the Agent Client Protocol.
    pub fn speaks_acp(self) -> bool {
        self.is_acp()
    }

    /// Why a native conversation with this provider cannot start, for a
    /// provider without native chat.
    pub fn native_chat_refusal(self) -> String {
        format!(
            "Native chat with {} isn't available yet. Run `{}` in a terminal instead.",
            self.label(),
            self.executable()
        )
    }

    /// Recognize only known foreground executable/JavaScript entrypoints.
    /// Options and identity still require recovery's separate exact validation.
    pub fn recognize_launch(launch: &LaunchRecipe) -> Option<Self> {
        let (provider, mut arguments) = Self::launched(launch)?;
        // cagents puts what a Codex server is told of a project first.
        while provider == Self::Codex
            && let [flag, _, rest @ ..] = arguments
            && flag == "-c"
        {
            arguments = rest;
        }
        if arguments
            .first()
            .is_some_and(|arg| (provider.adapter().background_command)(arg))
        {
            return None;
        }
        Some(provider)
    }

    /// The provider a launch runs, whatever it runs it for, and the arguments
    /// it passes that provider: a known executable, or an interpreter running
    /// one of the provider's known entrypoints.
    pub fn launched(launch: &LaunchRecipe) -> Option<(Self, &[String])> {
        if Self::is_interpreter(&launch.program) {
            let script = Path::new(launch.arguments.first()?);
            Some((Self::from_script(script)?, &launch.arguments[1..]))
        } else {
            Some((
                Self::from_program(&launch.program)?,
                launch.arguments.as_slice(),
            ))
        }
    }

    pub(crate) fn from_script(script: &Path) -> Option<Self> {
        ADAPTERS
            .iter()
            .find(|adapter| (adapter.recognizes_script)(script))
            .map(|adapter| adapter.provider)
    }

    /// Preserve the existing process-recovery normalization without granting an ID.
    pub fn normalize_launch(mut launch: LaunchRecipe) -> Option<LaunchRecipe> {
        let provider = Self::recognize_launch(&launch)?;
        if Self::is_interpreter(&launch.program) {
            launch.program = provider.executable().into();
            launch.arguments.remove(0);
        }
        Some(launch)
    }

    pub fn is_interpreter(program: &str) -> bool {
        matches!(
            Path::new(program)
                .file_name()
                .and_then(|name| name.to_str()),
            Some("node" | "nodejs" | "bun")
        )
    }

    #[cfg(feature = "host")]
    pub fn forwards_to_native_child(self) -> bool {
        self.adapter().forwards_to_native_child
    }

    pub fn resume_flag(self) -> &'static str {
        self.adapter().resume_flag
    }

    pub fn is_identity_option(self, flag: &str) -> bool {
        self.adapter().identity_options.contains(&flag)
    }

    pub fn is_cwd_option(self, flag: &str) -> bool {
        self.adapter().cwd_options.contains(&flag)
    }

    pub fn is_value_option(self, flag: &str) -> bool {
        self.adapter().value_options.contains(&flag)
    }

    /// Whether the provider takes the value option `flag` only for a new
    /// conversation, and refuses it when one is resumed.
    pub(crate) fn is_new_conversation_option(self, flag: &str) -> bool {
        self.adapter().new_conversation_options.contains(&flag)
    }

    /// Read only the canonical selector position in an already normalized recipe.
    /// Shared checkpoint validation uses this parser before any daemon starts.
    pub fn resume_id(self, arguments: &[String]) -> Option<&str> {
        let (selector, id) = if self.resume_precedes_options() {
            match arguments {
                [selector, id, ..] => (selector, id),
                _ => return None,
            }
        } else {
            match arguments {
                [.., selector, id] => (selector, id),
                _ => return None,
            }
        };
        (selector == self.resume_flag()).then_some(id.as_str())
    }

    pub(crate) fn is_switch(self, flag: &str) -> bool {
        self.adapter().switches.contains(&flag)
    }

    /// Whether `flag` continues the most recent conversation rather than
    /// naming one.
    pub fn is_latest_selector(self, flag: &str) -> bool {
        self.adapter().latest_selectors.contains(&flag)
    }

    /// Whether the provider has a conversation picker cagents can open.
    pub(crate) fn has_resume_picker(self) -> bool {
        self.adapter().resume_picker
    }

    pub(crate) fn resume_precedes_options(self) -> bool {
        self.adapter().resume_precedes_options
    }

    pub fn append_resume(self, arguments: &mut Vec<String>, id: String) {
        let resume = [self.resume_flag().into(), id];
        if self.resume_precedes_options() {
            arguments.splice(0..0, resume);
        } else {
            arguments.extend(resume);
        }
    }

    /// Open the provider's own conversation picker rather than naming one.
    pub(crate) fn append_resume_picker(self, arguments: &mut Vec<String>) {
        if self.resume_precedes_options() {
            arguments.insert(0, self.resume_flag().into());
        } else {
            arguments.push(self.resume_flag().into());
        }
    }

    /// A filename alone is a convention, never proof that a process owns a session.
    pub fn session_file_id(self, path: &Path) -> Option<String> {
        (path.extension()?.to_str()? == "jsonl").then_some(())?;
        let id = (self.adapter().session_file_id)(path.file_stem()?.to_str()?)?;
        (id.len() == 36 && uuid::Uuid::parse_str(id).is_ok()).then(|| id.to_owned())
    }

    /// Authored skills and commands belong to configuration, which OMP and
    /// OpenCode keep separately from their session data under XDG.
    pub fn authored_content_root(self, launch: &LaunchRecipe) -> Option<PathBuf> {
        match self {
            Self::Omp => omp::config_root(
                launch,
                &launch
                    .working_directory
                    .join(launch.environment.get("HOME")?),
            ),
            Self::OpenCode => Some(opencode::config_root(
                launch,
                &launch
                    .working_directory
                    .join(launch.environment.get("HOME")?),
            )),
            _ => self.session_root(launch),
        }
    }

    /// Resolve account/profile roots exclusively from the preserved launch.
    /// Relative environment paths are interpreted by the child in its own cwd,
    /// never in the cwd of the UI or daemon reading its history.
    pub fn session_root(self, launch: &LaunchRecipe) -> Option<PathBuf> {
        if self == Self::Antigravity
            && let Some(home) = antigravity::selected_home(&launch.arguments).ok()?
        {
            return Some(home.join("antigravity-cli"));
        }
        let home = launch
            .working_directory
            .join(launch.environment.get("HOME")?);
        (self.adapter().session_root)(launch, &home).map(|root| launch.working_directory.join(root))
    }

    #[cfg(all(feature = "host", any(target_os = "linux", test)))]
    pub(crate) fn session_state_root(self, launch: &LaunchRecipe) -> Option<PathBuf> {
        if self == Self::Omp {
            omp::state_root(
                launch,
                &launch
                    .working_directory
                    .join(launch.environment.get("HOME")?),
            )
        } else {
            self.session_root(launch)
        }
    }

    #[cfg(feature = "host")]
    pub fn session_directory(self) -> &'static str {
        self.adapter().session_directory
    }

    /// Decode only an authoritative provider lifecycle title grammar.
    /// This describes the provider's viewed agent, not aggregate session activity.
    pub fn activity_from_title(self, title: &str) -> Option<ActivityState> {
        (self.adapter().activity_from_title)(title)
    }

    /// Presentation metadata from this provider's own PTY, never a session ID
    /// or permission to attach to a conversation.
    pub fn conversation_title<'a>(self, title: &'a str, cwd: &std::path::Path) -> Option<&'a str> {
        let label = match self {
            Self::Omp => {
                self.activity_from_title(title)?;
                let rest = title.strip_prefix("π ")?;
                rest[rest.chars().next()?.len_utf8()..].trim()
            }
            Self::Codex => codex_title_without_status(title).trim(),
            // Claude exposes names through its PID-scoped inventory, and ACP
            // providers have no title grammar separating a conversation name.
            _ => return None,
        };
        let directory = cwd.file_name().and_then(|name| name.to_str());
        // Codex's default title ends in the project name, separated from the
        // thread name by " | ". Only remove a suffix matching this PTY's cwd.
        let label = if self == Self::Codex {
            label
                .rsplit_once(" | ")
                .filter(|(_, project)| {
                    Some(*project) == directory || Some(*project) == cwd.to_str()
                })
                .map_or(label, |(name, _)| name)
        } else {
            label
        };
        (!placeholder_title(label, cwd)).then_some(label)
    }

    /// What to call a terminal agent the provider has not named: the title
    /// it last gave its terminal, which the terminal's pane shows, without
    /// the leading glyph that only animates its activity. Providers with a
    /// title grammar already name the conversation from it, so what that
    /// grammar refuses stays unnamed here too. A command line, such as the
    /// title a shell gave the agent's command before the agent set one, or
    /// the "command · directory" a terminal shows for a program that sets
    /// none, names no conversation either.
    pub fn terminal_title<'a>(self, title: &'a str, cwd: &std::path::Path) -> Option<&'a str> {
        if matches!(self, Self::Omp | Self::Codex) {
            return self.conversation_title(title, cwd);
        }
        let label = self.without_activity_glyph(title);
        let command = label
            .split_whitespace()
            .next()
            .is_some_and(|word| self.programs().any(|program| program == word));
        (!placeholder_title(label, cwd)
            && !label.eq_ignore_ascii_case(self.label())
            && !command
            && crate::names::process_title_command(label, cwd).is_none())
        .then_some(label)
    }

    /// Strip the activity glyph at the start of a title and trim its spacing.
    /// Claude Code also uses half-filled circles in place of Braille frames.
    pub fn without_activity_glyph(self, title: &str) -> &str {
        let title = title.trim_start();
        match title.chars().next() {
            Some(glyph)
                if matches!(glyph, '\u{2800}'..='\u{28ff}' | '✳')
                    || (self == Self::Claude && matches!(glyph, '◐' | '◑')) =>
            {
                &title[glyph.len_utf8()..]
            }
            _ => title,
        }
        .trim()
    }
}

/// A title that names no conversation: empty, the working directory, or a
/// provider's name or idle state.
fn placeholder_title(label: &str, cwd: &std::path::Path) -> bool {
    let directory = cwd.file_name().and_then(|name| name.to_str());
    label.is_empty()
        || Some(label) == cwd.to_str()
        || Some(label) == directory
        || [
            "codex",
            "omp",
            "Ready",
            "Working",
            "Idle",
            "Action Required",
        ]
        .iter()
        .any(|default| label.eq_ignore_ascii_case(default))
}

/// Strip Codex's activity decoration from the conversation name. The app
/// renders status with icons using observed activity, never inferred title text.
pub fn codex_title_without_status(title: &str) -> &str {
    for marker in ["[ ! ] ", "[ . ] ", "[!] ", "[.] "] {
        if let Some(status) = title.strip_prefix(marker)
            && let Some(rest) = status.strip_prefix("Action Required")
        {
            if rest.is_empty() {
                return rest;
            }
            if let Some(name) = rest.strip_prefix(" | ") {
                return name;
            }
        }
    }
    let Some(first) = title.chars().next() else {
        return title;
    };
    if "⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏".contains(first) {
        let rest = &title[first.len_utf8()..];
        if rest.is_empty() {
            rest
        } else {
            rest.strip_prefix(' ').unwrap_or(title)
        }
    } else {
        title
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An agent that waits for its own background work has not finished, so
    /// its account is as loaded and its worktree as busy as one at work. One
    /// that left something running, or is scheduled to go on, has.
    #[test]
    fn only_an_agent_that_waits_for_its_background_work_goes_on() {
        use ActivityState::{Background, Idle, LeftRunning, Question, Scheduled, Working};
        for (state, goes_on, unfinished, at_rest) in [
            (Working, true, true, false),
            (Question, false, true, false),
            (Background, true, true, true),
            (LeftRunning, false, false, true),
            (Scheduled, false, false, true),
            (Idle, false, false, true),
        ] {
            assert_eq!(state.goes_on(), goes_on, "{state:?}");
            assert_eq!(state.is_unfinished(), unfinished, "{state:?}");
            assert_eq!(state.at_rest(), at_rest, "{state:?}");
        }
    }

    /// What a Claude Code, Codex or Omp session exports to the processes it
    /// starts, including the socket another session messages it through.
    const PARENT_SESSION: &[(&str, &str)] = &[
        ("CLAUDECODE", "1"),
        ("CLAUDE_CODE_SESSION_ID", "parent-session"),
        ("CLAUDE_CODE_CHILD_SESSION", "1"),
        ("CLAUDE_CODE_SESSION_ATTENDED", "0"),
        ("CLAUDE_CODE_ENTRYPOINT", "sdk-cli"),
        (
            "CLAUDE_CODE_MESSAGING_SOCKET",
            "/run/user/1000/cc-socks/parent.sock",
        ),
        ("CLAUDE_CODE_MESSAGING_TOKEN", "parent-token"),
        ("CLAUDE_PID", "4242"),
        ("CLAUDE_EFFORT", "medium"),
        ("CLAUDE_JOB_DIR", "/home/a/.claude/jobs/parent"),
        ("CLAUDE_CODE_BRIDGE_SESSION_ID", "parent-bridge"),
        ("CLAUDE_CODE_REMOTE", "true"),
        ("CLAUDE_CODE_REMOTE_SESSION_ID", "parent-remote"),
        ("AI_AGENT", "claude-code_agent"),
        ("CODEX_THREAD_ID", "parent-thread"),
        ("CODEX_ESCALATE_SOCKET", "/tmp/parent-escalate.sock"),
        ("CODEX_SANDBOX", "seccomp"),
        ("PI_TOOL_BRIDGE_TOKEN", "parent-bridge"),
        ("OMP_SESSION_ID", "parent-session"),
        ("ANTIGRAVITY_CONVERSATION_ID", "parent-conversation"),
        ("ANTIGRAVITY_CSRF_TOKEN", "parent-token"),
        ("ANTIGRAVITY_LS_ADDRESS", "127.0.0.1:41234"),
        ("ANTIGRAVITY_TRAJECTORY_ID", "parent-trajectory"),
    ];

    /// The user's own provider configuration, which may sit beside them.
    const USER_CONFIGURATION: &[(&str, &str)] = &[
        ("CLAUDE_CONFIG_DIR", "/home/a/.claude"),
        ("CLAUDE_CODE_MAX_SUBAGENTS_PER_SESSION", "10"),
        ("CLAUDE_CODE_USE_BEDROCK", "1"),
        (claude::PLUGIN_DIRS_ENV, "/before:/after"),
        ("CLAUDE_CODE_TMPDIR", "/home/a/tmp"),
        ("ANTHROPIC_MODEL", "claude-sonnet-4-5"),
        ("CODEX_HOME", "/home/a/.codex"),
        ("OMP_PROFILE", "work"),
        ("PI_CODING_AGENT_DIR", "/home/a/.pi"),
        (
            "ANTIGRAVITY_APP_DATA_DIR",
            "/home/a/.gemini/antigravity-cli",
        ),
        ("XDG_DATA_HOME", "/home/a/.local/share"),
    ];

    #[test]
    fn a_parent_session_is_told_apart_from_the_users_configuration() {
        for (name, _) in PARENT_SESSION {
            assert!(is_session_variable(name), "{name} passes to children");
        }
        for (name, _) in USER_CONFIGURATION {
            assert!(!is_session_variable(name), "{name} is withheld");
        }
    }

    /// The binaries detach before anything starts, so every daemon, window,
    /// terminal and conversation they start inherits no parent session.
    #[test]
    fn a_child_of_a_detached_process_inherits_no_parent_session() {
        const CHILD: &str = "CAGENTS_TEST_DETACH_SESSION";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "agent::tests::a_child_of_a_detached_process_inherits_no_parent_session",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env(CHILD, "1")
                .envs(PARENT_SESSION.iter().chain(USER_CONFIGURATION).copied())
                .env(
                    claude::REPORT_PLUGIN_ENV,
                    "/private/terminal-conversation-reports",
                )
                .env(
                    claude::PLUGIN_DIRS_ENV,
                    "/before:/private/terminal-conversation-reports:/after",
                )
                .env(claude::SUBAGENT_CACHE_ENV, "1h")
                .env(claude::SUBAGENT_CACHE_DEFAULT_ENV, "1h")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        // SAFETY: the harness runs this child with a single test thread, and
        // nothing else in it reads the environment concurrently.
        unsafe { detach_session_environment() };
        let output = std::process::Command::new("/usr/bin/env").output().unwrap();
        assert!(output.status.success());
        let inherited = String::from_utf8(output.stdout).unwrap();
        let inherited = inherited
            .lines()
            .filter_map(|line| line.split_once('='))
            .collect::<std::collections::BTreeMap<_, _>>();
        for (name, _) in PARENT_SESSION {
            assert_eq!(inherited.get(name), None, "{name} reached the child");
        }
        for name in [
            claude::REPORT_PLUGIN_ENV,
            claude::SUBAGENT_CACHE_ENV,
            claude::SUBAGENT_CACHE_DEFAULT_ENV,
        ] {
            assert_eq!(inherited.get(name), None, "{name} reached the child");
        }
        for (name, value) in USER_CONFIGURATION {
            assert_eq!(inherited.get(name), Some(value), "{name} was lost");
        }
    }

    #[test]
    fn conversation_titles_omit_activity_and_ignore_launch_placeholders() {
        let cwd = std::path::Path::new("/repo/project");
        assert_eq!(
            Provider::Omp.conversation_title("π ◕ Fix parser", cwd),
            Some("Fix parser")
        );
        assert_eq!(Provider::Omp.conversation_title("π > project", cwd), None);
        assert_eq!(
            Provider::Omp.conversation_title("π > /repo/project", cwd),
            None
        );
        assert_eq!(
            Provider::Omp.conversation_title("arbitrary shell title", cwd),
            None
        );
        assert_eq!(
            Provider::Codex.conversation_title("⠋ Fix parser", cwd),
            Some("Fix parser")
        );
        assert_eq!(
            Provider::Codex.conversation_title("⠋ Fix parser | project", cwd),
            Some("Fix parser")
        );
        assert_eq!(Provider::Codex.conversation_title("⠋ project", cwd), None);
        assert_eq!(Provider::Codex.conversation_title("codex", cwd), None);
        assert_eq!(Provider::Claude.conversation_title("Fix parser", cwd), None);
        for marker in ["[ ! ]", "[ . ]", "[!]", "[.]"] {
            let title = format!("{marker} Action Required | Fix parser | project");
            assert_eq!(
                Provider::Codex.conversation_title(&title, cwd),
                Some("Fix parser")
            );
            assert_eq!(
                Provider::Codex.conversation_title(&format!("{marker} Action Required"), cwd),
                None
            );
        }
        assert_eq!(
            Provider::Codex.conversation_title("[ ! ] Action Required documentation", cwd),
            Some("[ ! ] Action Required documentation")
        );
    }

    #[test]
    fn terminal_titles_name_an_agent_without_its_activity_glyph() {
        let cwd = std::path::Path::new("/repo/project");
        for title in [
            "✳ Offline-mode cleanup",
            "⠂ Offline-mode cleanup",
            "⠐ Offline-mode cleanup",
            // Claude Code 2.1.325's working frames, alternating.
            "◐ Offline-mode cleanup",
            "◑ Offline-mode cleanup",
        ] {
            assert_eq!(
                Provider::Claude.terminal_title(title, cwd),
                Some("Offline-mode cleanup")
            );
        }
        assert_eq!(
            Provider::Claude.terminal_title("Offline-mode cleanup", cwd),
            Some("Offline-mode cleanup")
        );
        for placeholder in [
            "✳ Claude Code",
            "◐ Claude Code",
            "⠂ project",
            "/repo/project",
            "✳",
            "  ",
            // Command lines, not names: a shell's title for the command and
            // the terminal's own for a program that sets none.
            "claude ~/repo/project",
            "claude --resume",
            "claude · project",
            "node · project",
        ] {
            assert_eq!(Provider::Claude.terminal_title(placeholder, cwd), None);
        }
        // A glyph is stripped only as the title's first character.
        assert_eq!(
            Provider::Claude.terminal_title("Fix ✳ rendering", cwd),
            Some("Fix ✳ rendering")
        );
        assert_eq!(
            Provider::Antigravity.terminal_title("◐ Color palette", cwd),
            Some("◐ Color palette")
        );
        // Codex's and OMP's grammar decides, so a title it refuses stays
        // unnamed rather than showing its status markers.
        assert_eq!(
            Provider::Codex.terminal_title("⠋ Fix parser | project", cwd),
            Some("Fix parser")
        );
        assert_eq!(
            Provider::Codex.terminal_title("[ ! ] Action Required", cwd),
            None
        );
        assert_eq!(Provider::Omp.terminal_title("π > project", cwd), None);
    }

    fn launch(program: &str, arguments: &[&str]) -> LaunchRecipe {
        LaunchRecipe {
            unset_environment: Default::default(),
            program: program.into(),
            arguments: arguments.iter().map(|arg| (*arg).into()).collect(),
            working_directory: "/tmp".into(),
            environment: Default::default(),
        }
    }

    #[test]
    fn session_roots_resolve_relative_paths_in_the_provider_launch_directory() {
        let mut recipe = launch("claude", &[]);
        recipe.working_directory = "/project/worktree".into();
        recipe.environment.insert("HOME".into(), "home".into());
        for (provider, default) in [
            (Provider::Claude, "home/.claude"),
            (Provider::Codex, "home/.codex"),
            (Provider::Omp, "home/.omp/agent"),
        ] {
            assert_eq!(
                provider.session_root(&recipe),
                Some(recipe.working_directory.join(default))
            );
        }
        assert_eq!(
            Provider::Antigravity.session_root(&recipe),
            Some(
                recipe
                    .working_directory
                    .join("home/.gemini/antigravity-cli")
            )
        );
        assert_eq!(
            Provider::Muse.session_root(&recipe),
            Some(recipe.working_directory.join("home/.local/share/muse"))
        );
        recipe
            .environment
            .insert("XDG_DATA_HOME".into(), "relative/data".into());
        assert_eq!(
            Provider::Muse.session_root(&recipe),
            Some(recipe.working_directory.join("home/.local/share/muse")),
            "the base directory spec ignores a relative XDG_DATA_HOME"
        );
        recipe
            .environment
            .insert("XDG_DATA_HOME".into(), "/data".into());
        assert_eq!(
            Provider::Muse.session_root(&recipe),
            Some("/data/muse".into())
        );
        for (provider, variable) in [
            (Provider::Claude, "CLAUDE_CONFIG_DIR"),
            (Provider::Codex, "CODEX_HOME"),
            (Provider::Omp, "PI_CODING_AGENT_DIR"),
        ] {
            recipe
                .environment
                .insert(variable.into(), "selected-account".into());
            assert_eq!(
                provider.session_root(&recipe),
                Some(recipe.working_directory.join("selected-account"))
            );
            recipe
                .environment
                .insert(variable.into(), "/absolute/account".into());
            assert_eq!(
                provider.session_root(&recipe),
                Some("/absolute/account".into())
            );
        }
    }

    #[cfg(any(feature = "ui", feature = "host"))]
    #[test]
    fn omp_authored_content_resolves_relative_home_in_the_launch_directory() {
        let mut recipe = launch("omp", &[]);
        recipe.working_directory = "/project/worktree".into();
        recipe.environment.insert("HOME".into(), "home".into());
        assert_eq!(
            Provider::Omp.authored_content_root(&recipe),
            Some(recipe.working_directory.join("home/.omp/agent"))
        );
        #[cfg(feature = "host")]
        assert_eq!(
            Provider::Omp.session_state_root(&recipe),
            Some(recipe.working_directory.join("home/.omp/agent"))
        );
    }

    #[test]
    fn recognition_distinguishes_foreground_wrappers_from_scripts_and_servers() {
        for (program, script, provider) in [
            ("node", "/opt/@openai/codex/bin/codex.js", Provider::Codex),
            (
                "nodejs",
                "/opt/@anthropic-ai/claude-code/cli.js",
                Provider::Claude,
            ),
            ("bun", "/opt/omp/omp.js", Provider::Omp),
        ] {
            assert_eq!(
                Provider::recognize_launch(&launch(program, &[script])),
                Some(provider)
            );
            assert_eq!(
                Provider::recognize_launch(&launch(program, &[script, "app-server"])),
                None
            );
        }
        // A Codex server is told of a project before its command.
        let told = ["-c", "projects={}", "app-server"];
        assert_eq!(Provider::recognize_launch(&launch("codex", &told)), None);
        assert_eq!(
            Provider::recognize_launch(&launch("codex", &told[..2])),
            Some(Provider::Codex)
        );
        for recipe in [
            launch("sh", &["-c", "omp"]),
            launch("node", &["/tmp/cli.js", "claude"]),
            launch("node", &["/tmp/tool.js", "codex"]),
            launch("omp", &["__omp_worker"]),
            launch("codex", &["exec"]),
            launch("claude", &["auth", "login"]),
            launch("claude.exe", &[]),
            launch("/opt/claude-code/bin/claude.exe", &[]),
            launch(
                "/opt/node_modules/@anthropic-ai/claude-code/bin/claude.exe",
                &["auth", "login"],
            ),
            launch("codex", &["login"]),
            launch("/usr/bin/codex", &["logout"]),
        ] {
            assert_eq!(Provider::recognize_launch(&recipe), None);
        }
        for (recipe, provider) in [
            (
                launch(
                    "/opt/node_modules/@anthropic-ai/claude-code/bin/claude.exe",
                    &["--resume", "id"],
                ),
                Provider::Claude,
            ),
            (launch("agy", &[]), Provider::Antigravity),
            (
                launch("/usr/local/bin/agy", &["--model", "x"]),
                Provider::Antigravity,
            ),
            (
                launch("agy", &["--conversation", "id"]),
                Provider::Antigravity,
            ),
            (launch("muse", &[]), Provider::Muse),
            (
                launch("/home/a/.local/bin/muse-upstream", &[]),
                Provider::Muse,
            ),
            (launch("muse", &["resume"]), Provider::Muse),
        ] {
            assert_eq!(
                Provider::recognize_launch(&recipe),
                Some(provider),
                "{recipe:?}"
            );
        }
        // Each provider's own servers and one-shot commands, and only its own.
        for recipe in [
            launch("agy", &["acp", "--disable-telemetry"]),
            launch("agy", &["update"]),
            launch("agy", &["models"]),
            launch("muse", &["acp"]),
            launch("muse-upstream", &["acp", "--contributor-mode", "off"]),
            launch("muse", &["serve"]),
            launch("muse", &["sessions"]),
            launch("muse", &["login"]),
        ] {
            assert_eq!(Provider::recognize_launch(&recipe), None, "{recipe:?}");
        }
        assert_eq!(
            Provider::recognize_launch(&launch("claude", &["acp"])),
            Some(Provider::Claude)
        );
        assert_eq!(
            Provider::recognize_launch(&launch("agy", &["exec"])),
            Some(Provider::Antigravity)
        );
        // Foreground recognition must not turn a fresh launch into resume authority.
        let fresh = Provider::normalize_launch(launch("bun", &["/opt/omp/omp.js"])).unwrap();
        assert!(crate::model::agent_recovery::resume_recipe(&fresh).is_none());
    }

    #[test]
    fn providers_keep_their_persisted_names_and_refuse_clients_before_them() {
        for provider in Provider::ALL {
            let name = serde_json::to_string(&provider).unwrap();
            assert_eq!(name, format!("\"{provider:?}\""));
            assert_eq!(serde_json::from_str::<Provider>(&name).unwrap(), provider);
            assert_eq!(
                postcard::from_bytes::<Provider>(&postcard::to_allocvec(&provider).unwrap())
                    .unwrap(),
                provider
            );
        }
        let older = crate::terminal_ipc::ANTIGRAVITY_AND_MUSE - 1;
        for provider in [Provider::Antigravity, Provider::Muse] {
            assert!(
                crate::terminal_ipc::encoding_for(older, || postcard::to_allocvec(&provider))
                    .is_err(),
                "{provider:?} reached a client from before it"
            );
        }
        let before_opencode = crate::terminal_ipc::OPENCODE - 1;
        assert!(
            crate::terminal_ipc::encoding_for(before_opencode, || postcard::to_allocvec(
                &Provider::OpenCode
            ))
            .is_err(),
            "Provider::OpenCode reached a client from before it"
        );
        let before_vibe = crate::terminal_ipc::MISTRAL_VIBE - 1;
        assert!(
            crate::terminal_ipc::encoding_for(before_vibe, || postcard::to_allocvec(
                &Provider::Vibe
            ))
            .is_err(),
            "Provider::Vibe reached a client from before it"
        );
        for provider in [Provider::Omp, Provider::Claude, Provider::Codex] {
            assert_eq!(
                crate::terminal_ipc::encoding_for(older, || postcard::to_allocvec(&provider))
                    .unwrap(),
                postcard::to_allocvec(&provider).unwrap()
            );
        }
    }

    #[test]
    fn provider_order_and_capabilities_are_canonical() {
        assert_eq!(
            Provider::DISPLAY_ORDER,
            [
                Provider::Claude,
                Provider::Codex,
                Provider::Antigravity,
                Provider::Muse,
                Provider::OpenCode,
                Provider::Vibe,
                Provider::Omp,
            ]
        );
        assert_eq!(
            Provider::MODEL_FAMILY_ORDER,
            [
                Provider::Codex,
                Provider::Claude,
                Provider::Antigravity,
                Provider::Muse,
                Provider::OpenCode,
                Provider::Vibe,
                Provider::Omp,
            ]
        );
        for order in [Provider::DISPLAY_ORDER, Provider::MODEL_FAMILY_ORDER] {
            let mut sorted = order;
            sorted.sort();
            let mut all = Provider::ALL;
            all.sort();
            assert_eq!(sorted, all);
        }
        for provider in Provider::ALL {
            assert_eq!(provider.is_acp(), provider.acp().is_some());
            assert_eq!(provider.is_acp(), provider.speaks_acp());
            assert!(!provider.family_label().is_empty());
            assert!(!provider.search_aliases().is_empty());
        }
        assert!(Provider::Antigravity.is_acp());
        assert!(Provider::Muse.is_acp());
        assert!(Provider::OpenCode.is_acp());
        assert!(Provider::Vibe.is_acp());
        assert!(!Provider::Claude.is_acp());
        assert!(!Provider::Codex.is_acp());
        assert!(!Provider::Omp.is_acp());
    }

    #[test]
    fn resolve_acp_program_handles_separate_acp_binaries_and_fixtures() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let tui = dir.path().join("agy");
        let server = dir.path().join("agy-acp");
        std::fs::write(&tui, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&tui, std::fs::Permissions::from_mode(0o755)).unwrap();

        // Bare provider executable resolves to the separate ACP server binary.
        assert_eq!(
            resolve_acp_program(
                Provider::Antigravity,
                Some("agy-acp"),
                "agy",
                dir.path(),
                ""
            ),
            "agy-acp"
        );
        // Without a sibling executable beside an explicit TUI path, falls back to bare server name.
        assert_eq!(
            resolve_acp_program(
                Provider::Antigravity,
                Some("agy-acp"),
                tui.to_str().unwrap(),
                dir.path(),
                ""
            ),
            "agy-acp"
        );
        // With a runnable sibling executable beside the explicit TUI path, uses the sibling path.
        std::fs::write(&server, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&server, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            resolve_acp_program(
                Provider::Antigravity,
                Some("agy-acp"),
                tui.to_str().unwrap(),
                dir.path(),
                ""
            ),
            server.to_str().unwrap()
        );
        // Already pointing at the ACP binary or a custom test fixture is preserved unchanged.
        assert_eq!(
            resolve_acp_program(
                Provider::Antigravity,
                Some("agy-acp"),
                server.to_str().unwrap(),
                dir.path(),
                ""
            ),
            server.to_str().unwrap()
        );
        assert_eq!(
            resolve_acp_program(
                Provider::Antigravity,
                Some("agy-acp"),
                "/opt/fake-acp-agent",
                dir.path(),
                ""
            ),
            "/opt/fake-acp-agent"
        );
        // With `acp_program: None`, delegates to `subcommand_program`.
        assert_eq!(
            resolve_acp_program(
                Provider::Antigravity,
                None,
                tui.to_str().unwrap(),
                dir.path(),
                ""
            ),
            tui.to_str().unwrap()
        );
    }
}
