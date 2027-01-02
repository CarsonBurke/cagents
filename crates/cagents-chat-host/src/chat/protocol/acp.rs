//! The Agent Client Protocol, version 1: one chat adapter for every agent
//! that serves it over stdio, configured per agent by a [`Profile`].
//!
//! Wire reference: <https://agentclientprotocol.com>, schema v1 at
//! agentclientprotocol/agent-client-protocol `schema/v1/schema.json`,
//! checked against the `initialize` and `session/new` replies of
//! Antigravity 1.5.12 and Muse 1.4.23.
//!
//! cagents connects as a client that offers neither files nor terminals, so
//! the agent reads, writes and runs commands with its own tools, under its
//! own permission mode, and asks cagents only for approval. A conversation
//! goes `initialize`, then `session/new` or, to resume, `session/load`, then
//! reconciles the session's model, reasoning and mode with the launch
//! settings before taking prompts. Each prompt is one
//! `session/prompt` request whose reply ends the turn.
//!
//! A message queued while a turn runs waits in this adapter. After applying
//! that turn's settlement, the actor stages the queued inputs as the next
//! prompt without admitting other work in between. A turn the reader stopped,
//! or one the agent refused to work on at all, leaves the queue for the reader
//! to start: their next message goes after it. One written while the stop is
//! under way is such a message, and the queue goes once the turn has stopped.
//! An agent whose profile [steers](Profile::steers) also takes a message
//! mid-turn, and is given the queue once its turn waits only on commands it
//! left running in the background, which can take hours: Antigravity 1.6.7,
//! given a prompt then, begins a response to it at once, the command still
//! running.
//! Antigravity 1.5.17 answers the running `session/prompt` at once, as
//! `end_turn`, and carries on with its work, background commands included,
//! under the new one, whose reply then ends the turn. The model reads such a
//! message only when its next response begins, so until then it stays in the
//! queue, and it joins the transcript there; see [`Steered`].
//!
//! Antigravity's subagents are listed apart from the parent, with the steps
//! of theirs that reach its session; see [`subagents`].
use super::{Adapter, HeldPrompt, MetadataWake, ProcessSpec, QueuedInput, Step};
use crate::agent::background::Tasks;
use crate::chat::activity::{ParentActivity, TurnBoundary};
use crate::chat::failure::{permission, setting};
use crate::chat::json_size::encoded_len;
use crate::chat::{
    self, Capabilities, Choice, Command, Event, Item, ItemContent, Launch, PlanState, PlanStep,
    PromptMode, Request, RequestKind, Role, SkillReach, SlashCommand, ToolStatus,
};
use crate::notifications::Kind;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

mod adapter;
pub mod antigravity;
mod config;
mod events;
mod fork;
use super::elicitation;
mod antigravity_records;
mod antigravity_rules;
pub use antigravity_records::AntigravityTranscriptHome;
mod history;
pub mod muse;
pub mod opencode;
mod prompt;
mod rpc;
pub(super) mod saved_history;
mod saved_steps;
mod session_launch;
mod subagent_records;
mod subagents;
#[cfg(test)]
mod tests;
mod timers;
mod tools;
pub mod vibe;

/// What an agent calls a conversation it has not named yet, as Muse's own
/// session list does.
const PLACEHOLDER_TITLES: &[&str] = &["New session"];
const MAX_TITLE_BYTES: usize = 4096;
/// Allow a deeper lookup when loading a saved conversation that may be old.
const MAX_SAVED_TITLE_LIST_PAGES: u8 = 64;
/// Keep repeated lookups for a conversation that just handled a prompt cheap.
const MAX_TURN_TITLE_LIST_PAGES: u8 = 4;
/// The ACP version this client speaks.
const PROTOCOL_VERSION: u64 = 1;
const MAX_COMMANDS: usize = 256;
const MAX_PLAN_STEPS: usize = 256;
/// The message identifiers remembered for naming items, about a long
/// conversation's worth.
const MAX_SEGMENT_IDS: usize = 4096;
/// The approvals that may be open at once; an agent asking for more is
/// refused rather than piling them up in front of the reader.
const MAX_PERMISSIONS: usize = 64;
use super::session_core::{
    BufferedQueue, CompactionGate, CourierSteerSlot, QueueHold, QueuedPrompt, RunSlot,
    execution as run_execution,
};
#[cfg(test)]
use super::session_core::{MAX_QUEUED, MAX_QUEUED_BYTES};
/// Let the actor retire an unconfirmed start before its command wait expires.
const FIRST_MODEL_SETTINGS_TIMEOUT: Duration = Duration::from_secs(8);
/// How long the agent may say it waits for an answer, with nothing here to
/// answer, before the reader is told. It still says so for a moment after a
/// request was answered, by the reader or for them.
const UNSHOWN_ANSWER_GRACE: Duration = Duration::from_secs(5);
/// How long the turn waits only on background commands before the queue goes
/// in. Antigravity reports a response's calls right after its usage, so until
/// then the agent may be about to go on by itself.
const QUEUE_BACKGROUND_GRACE: Duration = Duration::from_secs(1);

fn title_text(value: &Value) -> Option<&str> {
    let title = value.as_str()?;
    let title = title[..title.floor_char_boundary(title.len().min(MAX_TITLE_BYTES))].trim();
    (!title.is_empty() && !PLACEHOLDER_TITLES.contains(&title)).then_some(title)
}

/// What one agent needs beyond the protocol itself.
pub struct Profile {
    /// Which cagents provider speaks this ACP profile.
    pub provider: crate::agent::Provider,
    /// The agent's name in what cagents tells the reader.
    pub label: &'static str,
    /// Optional separate executable that serves ACP (for example, `vibe-acp`
    /// beside `vibe`). `None` uses the provider's own executable or
    /// `subcommand_program`.
    pub acp_program: Option<&'static str>,
    /// Default arguments that start this provider's ACP server.
    pub acp_args: &'static [&'static str],
    /// Turns the conversation's launch, the terminal command it was started
    /// as or would resume with, into the command that serves ACP and the
    /// session settings that command line chose.
    pub launch: fn(&Launch) -> Result<Startup, String>,
    /// The largest image a prompt may carry inline.
    pub max_image_bytes: u64,
    /// Each of the agent's own permission modes beside the cagents mode that
    /// means the same, which the reader and the CLI choose it by. A mode not
    /// listed keeps its own identifier.
    pub modes: &'static [(&'static str, &'static str)],
    /// Whether a model the agent lists is one cagents offers the reader,
    /// such as one that does not share their work beyond the conversation.
    pub offers_model: fn(&str) -> bool,
    /// Whether an error reply means the user has to sign in again. ACP
    /// reserves `-32000` for this; [`auth_required`] checks only that.
    pub sign_in_required: fn(&Value) -> bool,
    /// What to do about a sign-in failure, given the version the agent's
    /// `initialize` reply named, in place of signing in again and retrying:
    /// for an agent whose sign-in cagents keeps somewhere of its own.
    pub sign_in_advice: Option<fn(Option<&str>) -> String>,
    /// Whether the agent reads its sign-in again for every request, so a
    /// sign-in made since in another process is the one its next turn uses.
    /// Antigravity 1.5.18 was seen to re-read its file sign-in each time.
    pub rereads_sign_in: bool,
    /// Whether a `session/prompt` sent while a turn runs reaches that turn
    /// without stopping it. ACP v1 does not say what an agent does with one;
    /// Antigravity 1.5.17 answers the running prompt at once and goes on
    /// with the new one, its tools and background commands still running.
    /// Antigravity 1.5.25 gives its model the message when the next model
    /// response begins, after the running step's tools return, and drops it
    /// if the turn is stopped first. 1.6.7 has no way to take such a prompt
    /// back, and holding it here until the running tool ends comes too late: one
    /// sent at once when it ended was read at that step 6 of 6 times, one
    /// sent 20 ms or more after it a step later 10 of 10 times.
    pub steers: bool,
    /// Whether `session/cancel` also ends the commands the agent left
    /// running in the background, as Antigravity 1.5.17's does.
    pub cancel_stops_background: bool,
    /// Whether a command the agent stops waiting for goes on in the
    /// background, the turn open until it ends, as Antigravity 1.5.17's
    /// `run_command` does past its `WaitMsBeforeAsync`. Only then is a
    /// command left running when the agent goes on taken for one.
    pub backgrounds_commands: bool,
    /// Whether the agent starts subagents with `invoke_subagent` and reports
    /// their steps under `<child session ID>:<call ID>`, as Antigravity
    /// 1.5.17 does.
    pub subagents: bool,
    /// Whether the agent gives every conversation a name of its own choosing,
    /// which it reports as the title with nothing to tell it from a title.
    /// Only a title its log says the person chose is then taken for one.
    pub picks_names: bool,
    /// Whether what the agent sends as its thoughts, `agent_thought_chunk`,
    /// is progress written for the reader ("Discovered X. Need to verify
    /// Y."), which the transcript shows as narration between the steps, as
    /// it does Claude's narration and Codex's commentary. Otherwise thoughts
    /// are reasoning, folded away.
    ///
    /// Only an agent known to send summaries alone qualifies: reasoning
    /// shown as narration would put the model's private working in the
    /// transcript's prose, while a summary folded as reasoning is only a
    /// click away.
    pub thoughts_narrate: bool,
    /// The agent's own commands among what it lists as available. ACP lists
    /// an agent's commands and the skills it can be asked for alike, by name
    /// and description, so these names, and an entry that asks for input,
    /// are taken for commands, which run only as the whole of a message;
    /// every other entry is a skill, named as `/name` wherever the reader
    /// writes it. A name the agent lists twice, as Antigravity lists its
    /// `/browser` and a skill of that name, is its command the first time.
    pub commands: &'static [&'static str],
    /// Which of the skills a message names the agent loads with it.
    pub skill_reach: SkillReach,
    /// Whether this agent schedules in-process timers via `schedule` tool calls
    /// that keep its process alive until they finish.
    pub tracks_timers: bool,
    /// Whether a resumed saved conversation keeps its loaded model rather than
    /// re-applying stale model flags from the original launch recipe.
    pub prefer_loaded_model: bool,
    /// Where an agent that [`Self::picks_names`] keeps its conversation logs.
    pub logs: Option<fn(&crate::model::LaunchRecipe) -> Option<PathBuf>>,
}

/// The ACP profile for `provider`, for one whose native chat speaks ACP.
pub fn profile(provider: crate::agent::Provider) -> Option<&'static Profile> {
    match provider {
        crate::agent::Provider::Antigravity => Some(&antigravity::PROFILE),
        crate::agent::Provider::Muse => Some(&muse::PROFILE),
        crate::agent::Provider::OpenCode => Some(&opencode::PROFILE),
        crate::agent::Provider::Vibe => Some(&vibe::PROFILE),
        _ => None,
    }
}

/// The ACP server's command line, and the settings to apply once its
/// session is open.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Startup {
    pub program: String,
    pub arguments: Vec<String>,
    pub settings: Settings,
    pub bypass: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settings {
    pub model: Option<String>,
    pub reasoning: Option<String>,
    pub mode: Option<String>,
}

/// What preparing a conversation decided beyond its launch, from which
/// [`create_prepared`] makes the same adapter again.
#[derive(Clone, Serialize, Deserialize)]
pub struct Prepared {
    startup: Startup,
    policy: Option<antigravity::StartupPermissionPolicy>,
    prefer_loaded_model: bool,
}

/// What a conversation that approves every tool request is in, by its
/// meaning: Antigravity's `--dangerously-skip-permissions`, which is a switch
/// beside its modes rather than one of them.
const BYPASS: &str = chat::ANTIGRAVITY_BYPASS;

/// ACP's own sign-in signal, the `auth_required` error code.
pub fn auth_required(error: &Value) -> bool {
    error["code"].as_i64() == Some(rpc::AUTH_REQUIRED)
}

/// How a sign-in failure begins, which [`chat::requires_sign_in`]
/// recognises for an ACP provider.
pub const SIGN_IN_PREFIX: &str = chat::ACP_SIGN_IN_PREFIX;

/// Whether an error reply refuses the request because the login has no
/// usage allowance. ACP has no code for it, so this reads the agent's own
/// words for it - its message, its data's message, details, reason and code,
/// and an HTTP status - and nothing else the data carries, such as an echoed
/// request whose text could say anything. An allowance Muse merely has no
/// figures for is not this.
pub fn no_allowance(error: &Value) -> bool {
    let data = &error["data"];
    if [&data["reason"], &data["code"]]
        .iter()
        .filter_map(|value| value.as_str())
        .any(|value| value.trim().eq_ignore_ascii_case("no_allowance"))
        || [&data["status"], &data["statusCode"]]
            .iter()
            .any(|status| status.as_i64() == Some(402))
    {
        return true;
    }
    [&error["message"], &data["message"], &data["details"], data]
        .iter()
        .filter_map(|value| value.as_str())
        .any(|words| {
            // Bounded: a detail can carry a whole response.
            let words = words
                .chars()
                .take(2048)
                .collect::<String>()
                .to_ascii_lowercase();
            words.contains("402 payment required")
                || words.contains("no subscription allowance")
                || words.contains("(no_allowance)")
        })
}

pub fn create(
    profile: &'static Profile,
    launch: &Launch,
) -> Result<(ProcessSpec, Box<dyn Adapter>), String> {
    let (spec, adapter) = prepare(profile, launch)?;
    Ok((spec, Box::new(adapter)))
}

pub(crate) fn create_with_loaded_model_preference(
    profile: &'static Profile,
    launch: &Launch,
    prefer_loaded_model: bool,
) -> Result<(ProcessSpec, Box<dyn Adapter>), String> {
    let (spec, mut adapter) = prepare(profile, launch)?;
    adapter.prefer_loaded_model = prefer_loaded_model;
    Ok((spec, Box::new(adapter)))
}

fn prepare(profile: &'static Profile, launch: &Launch) -> Result<(ProcessSpec, Acp), String> {
    let startup = (profile.launch)(launch)?;
    let records = (launch.provider == crate::agent::Provider::Antigravity)
        .then(|| antigravity_records::Records::for_launch(&launch.recipe))
        .flatten();
    prepare_startup(profile, launch, startup, records)
}

/// Makes the adapter another process prepared for `launch`. It decides
/// nothing again: the mode saved for the conversation and the account's
/// settings may have changed since.
pub(crate) fn create_prepared(
    launch: &Launch,
    prepared: Prepared,
) -> Result<(ProcessSpec, Box<dyn Adapter>), String> {
    use crate::agent::Provider;
    let Prepared {
        startup,
        policy,
        prefer_loaded_model,
    } = prepared;
    if launch.provider == Provider::Antigravity {
        let policy = policy
            // The account's settings bind one that bypasses permissions
            // where it has no copy of them.
            .filter(|policy| startup.bypass || policy.preserves_tool_rules())
            .ok_or(permission::RULES_MISSING)?;
        let records = antigravity_records::Records::for_launch(&launch.recipe);
        return create_antigravity(launch, startup, records, Some(&policy));
    }
    let Some(profile) = profile(launch.provider) else {
        return Err(format!(
            "{} has no ACP server to start",
            launch.provider.label()
        ));
    };
    let (spec, mut adapter) = prepare_startup(profile, launch, startup, None)?;
    adapter.prefer_loaded_model = prefer_loaded_model;
    Ok((spec, Box::new(adapter)))
}

pub(super) fn create_antigravity_for_start(
    launch: &Launch,
    restore_confirmed: bool,
    follows_choice: bool,
) -> Result<(ProcessSpec, Box<dyn Adapter>), String> {
    create_antigravity_with_policy(launch, restore_confirmed, follows_choice, None)
}

pub(super) fn create_antigravity_with_policy(
    launch: &Launch,
    restore_confirmed: bool,
    follows_choice: bool,
    previous: Option<&antigravity::StartupPermissionPolicy>,
) -> Result<(ProcessSpec, Box<dyn Adapter>), String> {
    let records = antigravity_records::Records::for_launch(&launch.recipe);
    let startup = antigravity::startup_following_choice(
        launch,
        records.as_ref(),
        restore_confirmed,
        follows_choice,
    )?;
    let previous = previous.map(|policy| policy.started_again(launch));
    create_antigravity(launch, startup, records, previous.as_ref())
}

fn create_antigravity(
    launch: &Launch,
    startup: Startup,
    records: Option<antigravity_records::Records>,
    previous: Option<&antigravity::StartupPermissionPolicy>,
) -> Result<(ProcessSpec, Box<dyn Adapter>), String> {
    let mode = if startup.bypass {
        BYPASS
    } else {
        let own =
            startup.settings.mode.as_deref().ok_or(
                "Antigravity did not prepare a permission mode for this native conversation",
            )?;
        antigravity::PROFILE.mode_meaning(own)
    }
    .to_owned();
    if previous.is_some_and(|previous| previous.mode() != mode) {
        return Err(
            "Antigravity's prepared mode differs from the stopped conversation's policy".into(),
        );
    }
    let (spec, mut adapter) = prepare_startup(&antigravity::PROFILE, launch, startup, records)?;
    if adapter.bypass {
        adapter.asking_settings = previous.and_then(|policy| policy.pinned.clone());
        adapter.pin_bypass_settings(
            launch,
            &spec.arguments,
            previous.and_then(|policy| policy.bypass.clone()),
        );
    } else {
        adapter.permission_settings = Some(antigravity::permission_settings(
            launch,
            &spec.arguments,
            previous.and_then(|policy| policy.pinned.as_deref()),
        )?);
        adapter.asking_settings = adapter
            .permission_settings
            .as_ref()
            .map(|settings| settings.document.clone());
    }
    adapter.antigravity_startup_policy = Some(adapter.permission_policy(mode));
    Ok((spec, Box::new(adapter)))
}

fn prepare_startup(
    profile: &'static Profile,
    launch: &Launch,
    startup: Startup,
    antigravity_records: Option<antigravity_records::Records>,
) -> Result<(ProcessSpec, Acp), String> {
    let directory = &launch.recipe.working_directory;
    if !directory.is_absolute() {
        return Err(format!(
            "{} needs an absolute working directory for its conversation.",
            profile.label
        ));
    }
    let cwd = directory
        .to_str()
        .ok_or_else(|| {
            format!(
                "{} cannot work in {}: its path is not text.",
                profile.label,
                directory.display()
            )
        })?
        .to_owned();
    if let Some(id) = &launch.session_id
        && !chat::valid_acp_session_id(id)
    {
        return Err(format!(
            "{} cannot resume a conversation without its exact session ID.",
            profile.label
        ));
    }
    let prepared = startup.clone();
    let mut spec = ProcessSpec::from(&launch.recipe);
    if profile.provider == crate::agent::Provider::OpenCode {
        spec.environment
            .entry(crate::agent::opencode::DISABLE_AUTOUPDATE_ENV.into())
            .or_insert_with(|| "1".into());
    }
    spec.program = startup.program;
    spec.arguments = startup.arguments;
    if launch.provider == crate::agent::Provider::Muse {
        spec.environment
            .insert("MUSE_NO_AUTO_UPDATE".into(), "1".into());
        spec.unset_environment.remove("MUSE_NO_AUTO_UPDATE");
    }
    if launch.provider == crate::agent::Provider::Vibe {
        // Settings that skip every approval would do so in the modes that ask
        // too, while the chat shows one of those. Auto-approve still asks
        // nothing.
        use crate::agent::vibe::BYPASS_ENV;
        spec.environment.insert(BYPASS_ENV.into(), "false".into());
        spec.unset_environment.remove(BYPASS_ENV);
    }
    let bypass = startup.bypass;
    let permission_arguments = if bypass {
        vec![crate::agent::antigravity::BYPASS_SWITCH.to_owned()]
    } else {
        Vec::new()
    };
    spec.arguments.extend(permission_arguments.iter().cloned());
    // An agent's launcher or shell startup may print to stdout; such a line
    // is skipped unless it hides a protocol frame.
    spec.stdout_noise = Some(rpc::embedded_frame);
    spec.followed = true;
    let Settings {
        model,
        reasoning,
        mode,
    } = startup.settings;
    let shown = if bypass {
        Some(BYPASS)
    } else {
        mode.as_deref().map(|own| profile.mode_meaning(own))
    };
    // A reopened conversation still in the mode the reader chose for it keeps
    // that receipt, so that opening it once more follows the choice too.
    let chosen_mode = launch
        .session_id
        .as_deref()
        .and_then(|id| antigravity_records.as_ref()?.permission_choice(id))
        .filter(|(saved, chosen)| *chosen && Some(saved.as_str()) == shown)
        .map(|(saved, _)| saved);
    let mode = if bypass {
        // Only a launch from outside cagents names Plan beside the switch.
        mode.filter(|own| own == "plan")
            .or_else(|| Some(crate::agent::antigravity::BYPASS_SESSION_MODE.to_owned()))
    } else {
        mode
    };
    let selection = match model {
        Some(model) => Some(Setting::Model { model, reasoning }),
        None => reasoning.map(Setting::Reasoning),
    };
    let subagent_records = (launch.provider == crate::agent::Provider::Antigravity)
        .then(|| subagent_records::Records::for_launch(&launch.recipe))
        .flatten();
    Ok((
        spec,
        Acp {
            profile,
            cwd,
            resume: launch.session_id.clone(),
            prefer_loaded_model: profile.prefer_loaded_model,
            logs: profile.logs.and_then(|logs| logs(&launch.recipe)),
            antigravity_records,
            subagents: subagents::Subagents::new(subagent_records),
            separate_antigravity_home: launch.provider == crate::agent::Provider::Antigravity
                && crate::agent::antigravity::selected_home(&launch.recipe.arguments)?.is_some(),
            bypass,
            chosen_mode,
            antigravity_launch: (launch.provider == crate::agent::Provider::Antigravity)
                .then(|| launch.clone()),
            permission_arguments,
            startup: Some(prepared),
            settings: [selection, mode.map(Setting::Mode)]
                .into_iter()
                .flatten()
                .collect(),
            ..Acp::new(profile)
        },
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    Initializing,
    /// `session/new` or `session/load` is outstanding.
    Opening,
    /// The launch's settings are being applied.
    Configuring,
    Ready,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Setting {
    Model {
        model: String,
        reasoning: Option<String>,
    },
    Reasoning(String),
    Mode(String),
}

impl Setting {
    fn choice(&self) -> (&str, &str) {
        match self {
            Self::Model { model, .. } => ("model", model),
            Self::Reasoning(level) => ("reasoning level", level),
            Self::Mode(mode) => (setting::MODE, mode),
        }
    }
}

struct ConfirmedChoice {
    value: String,
    setter: config::Setter,
}

enum FirstReasoning {
    Confirmed(ConfirmedChoice),
    Unavailable(String),
}

/// What a request cagents sent is waiting to hear.
#[derive(Debug)]
enum Pending {
    Initialize,
    Open,
    ListTitle {
        pages_left: u8,
    },
    Setting {
        setting: Setting,
        setter: config::Setter,
        prior_mode: Option<String>,
    },
    Prompt,
    Fork,
    /// The agent lets go of the copy it made.
    ForkClosed(chat::ForkMade),
}

/// The prompt in flight, from its request until its reply.
struct Turn {
    /// The turn's `session/prompt` requests still unanswered, oldest first:
    /// the one that started it, and each message steered into it since. The
    /// agent answers an earlier one when a later one takes over the turn,
    /// which ends with the reply to the last.
    requests: Vec<u64>,
    first_request: u64,
    /// The steer that was the sole outstanding prompt when new work arrived.
    observed_steer: Option<u64>,
    /// A later steer may be refused. Hold the newest result from a prompt
    /// that did run until we know what happened to the later requests.
    latest_result: Option<PromptResult>,
    /// The newest request that could not run without sign-in, usage quota or
    /// allowance, or that was a steer the agent refused, back in the queue,
    /// together with why the queue is held.
    queue_blocked_at: Option<(u64, QueueHold)>,
    key: String,
    phase: TurnPhase,
    /// When [`TurnPhase::WaitingOnBackground`] began, while it lasts.
    background_since: Option<Instant>,
    /// Only messages steered into the turn ended that wait, and the agent has
    /// shown no work since: if it refuses them, the turn still waits.
    steered_from_wait: bool,
    /// The reader wrote another message since they stopped the turn, so the
    /// queue goes once it has stopped rather than wait for them.
    goes_after_stop: bool,
    run: RunSlot<()>,
    /// The turn runs a slash command, such as `/compact`, rather than a
    /// conversation the agent can be told more in.
    command: bool,
    /// The agent refused a steer because it waits for an answer, with nothing
    /// here to answer, and has shown no work since.
    unshown_answer: Option<UnshownAnswer>,
    /// The reader's steers taken for read and not yet answered. Words the
    /// agent wrote before it refused one look like its answer to it.
    read_steers: Vec<Steered>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum UnshownAnswer {
    /// The reader hears of it then, unless the agent works before.
    TellAt(Instant),
    Told,
}

impl Turn {
    /// Whether the queue goes by itself once this turn, being stopped, has.
    /// It doesn't when the agent has refused to work since the reader wrote.
    fn queue_goes_after_stop(&self) -> bool {
        self.goes_after_stop && self.queue_blocked_at.is_none()
    }

    /// Whether `outcome` answers a message steered into the turn with an error.
    fn failed_steer(&self, request: u64, outcome: &Result<&Value, &Value>) -> bool {
        request != self.first_request && self.requests.contains(&request) && outcome.is_err()
    }

    /// Whether `outcome` refuses a message steered into the turn, which leaves
    /// the work with the prompt before it. Work seen while a steer was the only
    /// prompt open makes its result the turn's. It can be the end of the reply
    /// before it, so only what the agent then says of the steer tells whether
    /// it was read.
    fn refused_steer(&self, request: u64, outcome: &Result<&Value, &Value>) -> bool {
        self.failed_steer(request, outcome) && self.observed_steer != Some(request)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TurnPhase {
    Working,
    WaitingOnBackground,
    /// `session/cancel` has been sent; the reply decides how the turn ended.
    Cancelling,
}

struct PromptResult {
    request: u64,
    outcome: Kind,
    /// The provider reported a stop reason, so no earlier prompt still
    /// owns foreground work once all later requests have answered.
    has_stop_reason: bool,
}

/// A message written during a turn, held for the next one.
struct Queued {
    input: QueuedInput,
    blocks: Vec<Value>,
    /// The message as the transcript shows it once it is sent.
    items: Vec<Item>,
    /// Its blocks' serialized size, which the queue's bound counts.
    bytes: usize,
    /// The steer that last carried it, if the agent gave it back unread.
    returned: Option<u64>,
}

impl QueuedPrompt for Queued {
    const PREFIX: &'static str = "acp-queued";

    fn input(&self) -> &QueuedInput {
        &self.input
    }

    fn into_input(self) -> QueuedInput {
        self.input
    }

    fn bytes(&self) -> usize {
        self.bytes
    }
}

/// Adds a message's `blocks` to `prompt`. An agent may keep the text of a
/// prompt as one, so a message after another begins below a blank line, or
/// nothing would tell where it does once the conversation is read back.
fn add_message(prompt: &mut Vec<Value>, blocks: impl IntoIterator<Item = Value>) {
    let begins = prompt.len();
    prompt.extend(blocks);
    if begins == 0 {
        return;
    }
    let text = prompt[begins..]
        .iter_mut()
        .filter(|block| block["type"] == "text")
        .find_map(|block| block.get_mut("text"));
    if let Some(Value::String(text)) = text {
        text.insert_str(0, "\n\n");
    }
}

/// A message sent into the running turn that the agent has yet to read.
///
/// Antigravity answers the turn's earlier prompt as soon as a steer arrives,
/// echoes nothing of it, and gives it to the model only when the next model
/// response begins: its own record of the conversation puts the message after
/// the results of the tools that were running when it was sent. So the
/// message stays in the queue, as going in at the agent's next step, until a
/// response that began after it shows: the first words of one, or, for one
/// that only calls tools, the usage it reports as it ends. A turn that ends
/// otherwise than by finishing, a refusal of the steer, or the agent's exit
/// before then returns it to the queue, held for the reader: Antigravity
/// 1.5.25 forgets a steer it had not read when stopped. Returned messages go
/// ahead of what was queued for the next turn, since they were sent to go
/// ahead of it, in the order they were sent.
struct Steered {
    /// The `session/prompt` that carried it.
    request: u64,
    message: Queued,
    /// The agent's input took the whole prompt. Until then no response can
    /// have read it.
    written: bool,
    /// It was sent while a model response was being generated. That
    /// response had begun without it, so the one after it reads it.
    after_response: bool,
    /// The courier's message from another session, not the reader's: it
    /// never joins the reader's queue, and the courier hears whether it ran.
    courier: bool,
    /// The reader took it back while the turn was being stopped. Unread, it is
    /// forgotten; should the agent read it after all, it is still shown.
    withdrawn: bool,
}

/// A text stream being written into one item.
struct Segment {
    role: Role,
    voice: Voice,
    message: Option<String>,
    id: String,
}

/// How the transcript shows a stream of text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Voice {
    /// The agent's or the reader's message.
    Message,
    /// The agent's reasoning, folded away.
    Reasoning,
    /// The agent's progress between steps, as prose.
    Narration,
}

/// An open request the agent waits on the reader for: an approval or a
/// form.
struct Permission {
    /// The JSON-RPC identifier to answer, exactly as the agent sent it.
    rpc: Value,
    asks: Asks,
    /// The tool call it asks about.
    call: String,
    /// The subagent that asks, where it is not the parent.
    subagent: Option<String>,
    /// The child is asking outside the turn that started it.
    background: bool,
}

/// What an open request asks the reader for.
enum Asks {
    /// `session/request_permission`: each option's identifier and its kind,
    /// which alone says whether choosing it refuses the action.
    Approval(Vec<(String, String)>),
    /// `elicitation/create`: a form to fill in, such as Antigravity's
    /// questions, and the fields the reader was shown for it. A form cagents
    /// cannot show faithfully has none, and can only be skipped.
    Form {
        form: Option<elicitation::Form>,
        fields: Vec<chat::Field>,
    },
}

/// What became of a request's questions.
enum Outcome<'a> {
    /// The reader answered with this form content.
    Answered(&'a Value),
    /// Nobody answered, for this reason.
    Unanswered(&'a str),
}

impl Asks {
    /// What the transcript keeps of a form once its card is gone: each
    /// question it asked, with its answer or why it has none. An approval's
    /// call says for itself how it ended, so it has none.
    fn record(&self, outcome: Outcome) -> Option<String> {
        let Asks::Form { form, fields } = self else {
            return None;
        };
        Some(match (outcome, form) {
            (Outcome::Answered(_), _) if fields.iter().any(|field| field.secret) => return None,
            (Outcome::Answered(content), Some(form)) if !fields.is_empty() => {
                form.summary(content, fields)
            }
            (Outcome::Answered(_), _) => elicitation::unanswered(fields, "Answered"),
            (Outcome::Unanswered(why), _) => elicitation::unanswered(fields, why),
        })
    }
}

impl Permission {
    /// The answer to a request the reader can no longer answer, as each
    /// kind of request is answered when its turn stops or ends.
    fn cancelled(&self) -> Value {
        match self.asks {
            Asks::Approval(_) => json!({"outcome": {"outcome": "cancelled"}}),
            Asks::Form { .. } => json!({"action": "cancel"}),
        }
    }
}

struct Acp {
    separate_antigravity_home: bool,
    profile: &'static Profile,
    cwd: String,
    resume: Option<String>,
    /// A saved Muse chat carries old launch flags. A live terminal handoff
    /// carries its current launch flags and applies them instead.
    prefer_loaded_model: bool,
    stage: Stage,
    next_request: u64,
    /// Tells this process's turns from those of one before it in the same
    /// conversation, whose requests were numbered from the start too. A
    /// finish named as an earlier one was is taken for it and not announced.
    process_tag: String,
    pending: HashMap<u64, Pending>,
    session: Option<String>,
    list_titles: bool,
    /// Whether the agent copies a conversation (`session/fork`), and whether
    /// it lets go of one on request (`session/close`).
    forks: bool,
    closes: bool,
    /// Until when the agent's answer to a request for a copy is waited for.
    fork_until: Option<Instant>,
    load_session: bool,
    title: Option<String>,
    /// Where the agent keeps its conversations' logs, for one that
    /// [`Profile::picks_names`], and the last name it picked for this one.
    logs: Option<PathBuf>,
    picked_name: Option<String>,
    images: Option<bool>,
    /// The version the agent's `initialize` reply named it by.
    agent_version: Option<String>,
    config: config::Config,
    /// Settings waiting to be sent; only one is in flight at a time, since
    /// choosing a model can change the reasoning levels it offers.
    settings: VecDeque<Setting>,
    setting_in_flight: bool,
    first_model_deadline: Option<Instant>,
    first_prompt_started: bool,
    first_model: Option<ConfirmedChoice>,
    first_reasoning: Option<FirstReasoning>,
    /// A mode update can arrive after readiness and before dispatch reaches
    /// this actor. Check the launch's mode again at the first correlated turn.
    first_run_mode: Option<ConfirmedChoice>,
    commands: Vec<SlashCommand>,
    replay: Option<history::Replay>,
    antigravity_records: Option<antigravity_records::Records>,
    last_saved_antigravity_mode: Option<String>,
    /// Whether that receipt says the reader chose the mode.
    last_saved_chosen: bool,
    permission_settings: Option<antigravity::PermissionSettings>,
    /// What still restricts a conversation started with the bypass switch
    /// that has no `permission_settings`, since its account's can't be read.
    bypass_restrictions: Vec<crate::agent_execution::permission::Restriction>,
    antigravity_startup_policy: Option<antigravity::StartupPermissionPolicy>,
    /// Set once ready, then advanced only by an acknowledged mode request.
    antigravity_authorized_mode: Option<String>,
    /// Whether the agent approves every tool request itself, which it shows
    /// no sign of: its mode stays the one it started in.
    bypass: bool,
    /// Whether requests about files may be approved where the conversation
    /// approves everything: nobody turned its project off, and no change of its mode failed.
    may_approve_files: bool,
    /// The conversation's launch, kept to start Antigravity again with or
    /// without its bypass switch, which lasts as long as the process.
    antigravity_launch: Option<Launch>,
    /// What this process was prepared to start with, for [`Prepared`].
    startup: Option<Startup>,
    /// What this process's command line carries for its permission policy:
    /// the bypass switch if it has it, then the private settings directory,
    /// once that is placed.
    permission_arguments: Vec<String>,
    /// The mode, by its meaning, the reader chose last, so a saved receipt
    /// of it says it was their choice rather than the agent's own change.
    chosen_mode: Option<String>,
    /// A chosen mode across the bypass boundary, which takes a new process:
    /// it is started once the running one is idle.
    restart_to: Option<String>,
    /// Whether this process was ever ready, and so took up the mode it was
    /// started for.
    was_ready: bool,
    /// This adapter took over a conversation from a process it replaced in
    /// place: the transcript already shows what `session/load` replays.
    resumed_in_place: bool,
    /// The private settings the conversation last asked under, which a
    /// return from Always proceed keeps rather than reading the account's
    /// settings again.
    asking_settings: Option<std::sync::Arc<antigravity::SettingsDocument>>,
    calls: tools::Calls,
    timers: timers::Timers,
    subagents: subagents::Subagents,
    /// The commands last reported as what the turn waits on.
    published_background: Tasks,
    segment: Option<Segment>,
    /// How many items each message identifier has opened, so a message the
    /// agent resumes after a tool call continues below it in a new item.
    segment_ids: HashMap<String, u32>,
    next_item: u64,
    activity: ParentActivity,
    turn: Option<Turn>,
    compaction: CompactionGate<u64>,
    permissions: BTreeMap<String, Permission>,
    next_permission: u64,
    usage: chat::Usage,
    queue: BufferedQueue<Queued>,
    /// Messages sent into the running turn that the agent has yet to read,
    /// in the order they were sent.
    steered: Vec<Steered>,
    /// A model response of the running turn is streaming: the agent has
    /// written of it since the last response reported its usage.
    responding: bool,
    /// The message ID of the model response the agent last wrote in the
    /// running turn. Antigravity names each response's chunks by its step,
    /// thinking and words alike, so more under this ID goes on with that
    /// response, even after usage that seemed to end it, such as a working
    /// subagent's. A call the agent makes ends it for good.
    response_message: Option<String>,
    /// A model response of the running turn is being generated, streaming
    /// or not yet: one begins with the turn and as the foreground tools it
    /// called finish, and ends as it reports its usage.
    generating: bool,
    /// Single-flight courier steer tracking keyed by the turn's first prompt
    /// request; see [`Adapter::take_courier_steer`].
    courier: CourierSteerSlot<u64, true>,
    /// [`Self::awaits_answer`] as the capabilities last gave it.
    showed_awaiting: bool,
}

impl Acp {
    fn new(profile: &'static Profile) -> Self {
        Self {
            separate_antigravity_home: false,
            profile,
            cwd: String::new(),
            resume: None,
            prefer_loaded_model: false,
            stage: Stage::Initializing,
            next_request: 0,
            process_tag: uuid::Uuid::new_v4().simple().to_string(),
            pending: HashMap::new(),
            session: None,
            list_titles: false,
            forks: false,
            closes: false,
            fork_until: None,
            load_session: false,
            title: None,
            logs: None,
            picked_name: None,
            images: None,
            agent_version: None,
            config: config::Config::default(),
            settings: VecDeque::new(),
            setting_in_flight: false,
            first_model_deadline: None,
            first_prompt_started: false,
            first_model: None,
            first_reasoning: None,
            first_run_mode: None,
            commands: Vec::new(),
            replay: None,
            antigravity_records: None,
            last_saved_antigravity_mode: None,
            last_saved_chosen: false,
            permission_settings: None,
            bypass_restrictions: Vec::new(),
            antigravity_startup_policy: None,
            antigravity_authorized_mode: None,
            bypass: false,
            may_approve_files: false,
            antigravity_launch: None,
            startup: None,
            permission_arguments: Vec::new(),
            chosen_mode: None,
            restart_to: None,
            was_ready: false,
            resumed_in_place: false,
            asking_settings: None,
            calls: tools::Calls::default(),
            timers: timers::Timers::default(),
            subagents: subagents::Subagents::default(),
            published_background: Tasks::default(),
            segment: None,
            segment_ids: HashMap::new(),
            next_item: 0,
            activity: ParentActivity::default(),
            turn: None,
            compaction: CompactionGate::default(),
            permissions: BTreeMap::new(),
            next_permission: 0,
            usage: chat::Usage::default(),
            queue: BufferedQueue::default(),
            steered: Vec::new(),
            responding: false,
            response_message: None,
            generating: false,
            courier: CourierSteerSlot::default(),
            showed_awaiting: false,
        }
    }

    fn request(&mut self, method: &str, params: Value, pending: Pending) -> (u64, Value) {
        self.next_request += 1;
        let id = self.next_request;
        self.pending.insert(id, pending);
        (id, rpc::request(id, method, params))
    }

    fn item_id(&mut self) -> String {
        self.next_item += 1;
        format!("acp:{}", self.next_item)
    }

    fn session_id(&self) -> &str {
        self.session.as_deref().unwrap_or_default()
    }

    fn set_title(&mut self, title: &str, events: &mut Vec<Event>) {
        if self.profile.picks_names && self.title.as_deref() != Some(title) {
            if self.picked_name.as_deref() == Some(title) {
                return;
            }
            let opening = self
                .logs
                .as_deref()
                .and_then(|logs| crate::agent::muse::Opening::read(logs, self.session_id()).ok())
                .unwrap_or_default();
            if !opening.is_chosen(title) {
                if opening.is_own_name(title) {
                    self.picked_name = Some(title.to_owned());
                    self.title = None;
                    // A build before this may have saved it as a title.
                    events.push(Event::ProviderTitleCleared {
                        id: self.session_id().to_owned(),
                    });
                }
                return;
            }
        }
        if self.title.as_deref() != Some(title) {
            self.title = Some(title.to_owned());
            events.push(Event::Session {
                id: self.session_id().to_owned(),
                title: self.title.clone(),
            });
        }
    }

    fn discard_title_request(&mut self) {
        self.pending
            .retain(|_, request| !matches!(request, Pending::ListTitle { .. }));
    }

    fn refresh_title(&mut self, pages: u8, step: &mut Step) {
        if self.list_titles {
            self.discard_title_request();
            self.list_title_page(None, pages, step);
        }
    }

    fn list_title_page(&mut self, cursor: Option<&str>, pages_left: u8, step: &mut Step) {
        let mut params = json!({"cwd": self.cwd});
        if let Some(cursor) = cursor {
            params["cursor"] = json!(cursor);
        }
        let (_, frame) = self.request("session/list", params, Pending::ListTitle { pages_left });
        step.writes.push(frame);
    }

    fn listed_title(&mut self, outcome: Result<&Value, &Value>, pages_left: u8, step: &mut Step) {
        let result = match outcome {
            Ok(result) => result,
            Err(error) => {
                if error["code"].as_i64() == Some(rpc::METHOD_NOT_FOUND) {
                    self.list_titles = false;
                }
                return;
            }
        };
        let own_session = result["sessions"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|entry| entry["sessionId"].as_str() == self.session.as_deref());
        if let Some(entry) = own_session {
            if let Some(title) = title_text(&entry["title"]) {
                self.set_title(title, &mut step.events);
            }
        } else if pages_left > 1
            && let Some(cursor) = result["nextCursor"]
                .as_str()
                .filter(|cursor| !cursor.is_empty())
        {
            self.list_title_page(Some(cursor), pages_left - 1, step);
        }
    }

    /// The message a reader is shown for an error reply: its own words, or
    /// for a sign-in failure, what to do about it, or for a login with no
    /// allowance, the agent's reason, marked as one.
    fn failure(&self, error: &Value) -> String {
        if (self.profile.sign_in_required)(error) {
            let advice = match self.profile.sign_in_advice {
                Some(advice) => advice(self.agent_version.as_deref()),
                None => format!("sign in to {}, then try again.", self.profile.label),
            };
            format!("{SIGN_IN_PREFIX}: {advice} ({})", rpc::error_message(error))
        } else if no_allowance(error) {
            format!(
                "{}{}",
                chat::ACP_NO_ALLOWANCE_PREFIX,
                rpc::error_reason(error)
            )
        } else {
            rpc::error_message(error)
        }
    }

    fn provider_error_item(&self, request: u64, message: String) -> Item {
        let mut item = Item {
            started_at: None,
            id: format!(
                "acp-error:{}:{}:{request}",
                self.session_id(),
                self.process_tag
            ),
            role: Role::System,
            content: ItemContent::Text {
                text: message,
                thinking: false,
                phase: chat::Phase::Commentary,
            },
            at: None,
        };
        let marked = chat::failure::mark_provider_error(self.profile.provider, &mut item);
        debug_assert!(marked);
        item
    }

    fn fail(&mut self, message: String, step: &mut Step) {
        self.stage = Stage::Failed;
        step.events.push(Event::Error {
            message,
            fatal: true,
        });
    }

    fn capabilities(&self) -> Event {
        // The agent refuses every message while it waits for an answer: what
        // is written meanwhile is queued for the next turn. A turn answering a
        // correlated run takes messages like any other, and stays the run's.
        let steers = self.profile.steers && !self.awaits_answer();
        Event::Capabilities(Capabilities {
            steer: steers,
            // A message queued during a turn waits here for the next one.
            queue: true,
            queue_remove: true,
            // One queued message can go ahead of the rest, or, held between
            // turns by a stop or a refusal, start the next turn.
            queue_start: true,
            queue_holds: !self.turn.as_ref().is_some_and(Turn::queue_goes_after_stop),
            // Sending what is queued now steers it into the running turn.
            send_queued_now: steers,
            interrupt_stops_background: self.profile.cancel_stops_background,
            // Files go as resource links, which every agent takes; an image
            // goes inline when the agent advertises images, and otherwise
            // as a resource link like any other file, so none is refused.
            attachments: true,
            refuses_images: false,
            compact: self.compacts(),
            branch: self.offers_fork(),
            model_selection: self.config.model_selection(),
            reasoning_selection: self.config.reasoning_selection(),
            permission_modes: self.permission_modes(),
            skill_reach: self.profile.skill_reach,
            ..Capabilities::default()
        })
    }

    /// Whether the running turn waits for an answer, to a request shown here
    /// or to one only the agent knows of. A request of a subagent that
    /// outlived its turn holds up nothing.
    fn awaits_answer(&self) -> bool {
        self.permissions.values().any(|request| !request.background)
            || self
                .turn
                .as_ref()
                .is_some_and(|turn| turn.unshown_answer.is_some())
    }

    /// Says anew whether the turn takes messages, once that changed with what
    /// it waits for.
    fn publish_awaiting(&mut self, step: &mut Step) {
        let awaits = self.awaits_answer();
        if self.profile.steers && std::mem::replace(&mut self.showed_awaiting, awaits) != awaits {
            step.events.push(self.capabilities());
        }
    }

    /// The modes the session offers, by what each means, in the profile's
    /// order; a mode the profile does not know follows in the agent's own.
    fn permission_modes(&self) -> Vec<String> {
        // The bypass switch lasts as long as the process. Only a conversation
        // that can be started again with or without it offers both sides.
        let restarts = self.restarts();
        if self.bypass && !restarts {
            return vec![BYPASS.to_owned()];
        }
        let mut modes = self.config.mode_ids();
        if modes.is_empty() && self.bypass {
            modes = self
                .profile
                .modes
                .iter()
                .map(|(own, _)| (*own).to_owned())
                .collect();
        }
        modes.sort_by_key(|mode| {
            self.profile
                .modes
                .iter()
                .position(|(own, _)| own == mode)
                .unwrap_or(usize::MAX)
        });
        let mut meanings: Vec<String> = Vec::with_capacity(modes.len() + 1);
        for meaning in modes
            .iter()
            .map(|mode| self.profile.mode_meaning(mode))
            .chain(restarts.then_some(BYPASS))
        {
            // Two of an agent's modes can mean the same.
            if !meanings.iter().any(|listed| listed == meaning) {
                meanings.push(meaning.to_owned());
            }
        }
        meanings
    }

    /// Whether the conversation can move to a new process with or without
    /// Antigravity's bypass switch: it is Antigravity's, named, and was
    /// started from a launch this adapter kept.
    fn restarts(&self) -> bool {
        std::ptr::eq(self.profile, &antigravity::PROFILE)
            && self.antigravity_launch.is_some()
            && self.session.is_some()
    }

    /// Whether the running process has work that a restart must wait for.
    fn restart_waits(&self) -> bool {
        self.stage != Stage::Ready
            || self.turn.is_some()
            || self.activity.is_busy()
            || !self.permissions.is_empty()
            || self.subagents.working()
            || self.setting_in_flight
            || !self.settings.is_empty()
            || self.queue.is_reserved()
            || self.queue.has_staged()
            || self.compaction.pending()
            || self.first_model_deadline.is_some()
            || self.reply_pending()
    }

    /// Whether the agent has yet to answer a request that counts. The reply
    /// to a prompt whose turn has ended may never come: the agent can answer
    /// only one of a stopped turn's prompts.
    fn reply_pending(&self) -> bool {
        self.pending.values().any(|pending| match pending {
            Pending::ListTitle { .. } => false,
            Pending::Prompt => self.turn.is_some(),
            _ => true,
        })
    }

    /// The status as it stands once a mode change begins or stops waiting on
    /// the turn. As in [`Self::annotate_restart`], only plain work says so.
    fn standing_status(&self) -> Event {
        let detail = match self.turn.as_ref().map(|turn| turn.phase) {
            Some(TurnPhase::Cancelling) => chat::TURN_STOPPING.to_owned(),
            Some(TurnPhase::WaitingOnBackground) => chat::WAITING_ON_BACKGROUND_WORK.to_owned(),
            Some(TurnPhase::Working) | None => self.restart_notice().unwrap_or_else(|| {
                if self.activity.is_busy() {
                    "Working".to_owned()
                } else {
                    "Ready".to_owned()
                }
            }),
        };
        self.activity.status(detail)
    }

    /// While a mode change waits on the turn, the turn's plain working
    /// status says so; a more specific one, such as waiting on background
    /// work, is kept.
    fn annotate_restart(&self, step: &mut Step) {
        let Some(notice) = self.restart_notice() else {
            return;
        };
        for event in &mut step.events {
            if let Event::Status { busy: true, detail } = event
                && detail == "Working"
            {
                detail.clone_from(&notice);
            }
        }
    }

    /// What the reader is told while a mode change waits on the turn.
    fn restart_notice(&self) -> Option<String> {
        let mode = self.restart_to.as_deref()?;
        Some(format!(
            "{} switches to {} when this turn ends",
            self.profile.label,
            restart_mode_label(mode)
        ))
    }

    /// Prepares the adapter for a new process in `restart_to`'s mode, handing
    /// it what this one holds that outlives its process: the queue, the
    /// conversation's name, usage and item numbering.
    fn restarted(&mut self, target: &str) -> Result<super::ProviderRestart, String> {
        let label = self.profile.label;
        let mut launch = self
            .antigravity_launch
            .clone()
            .ok_or_else(|| format!("{label} cannot be restarted from this conversation."))?;
        let session = self
            .session
            .clone()
            .ok_or_else(|| format!("{label} has not named this conversation yet."))?;
        launch.session_id = Some(session);
        let bypass = target == BYPASS;
        let mut startup = (self.profile.launch)(&launch)?;
        startup.bypass = bypass;
        startup.settings = Settings {
            model: self.config.current_model().map(str::to_owned),
            reasoning: self.config.current_reasoning().map(str::to_owned),
            mode: (!bypass).then(|| self.profile.own_mode(target).to_owned()),
        };
        let (fresh_spec, mut fresh) = prepare_startup(
            self.profile,
            &launch,
            startup,
            self.antigravity_records.clone(),
        )?;
        fresh.asking_settings = self.asking_settings.clone();
        if bypass {
            fresh.pin_bypass_settings(&launch, &fresh_spec.arguments, None);
        } else {
            let settings = antigravity::permission_settings(
                &launch,
                &fresh_spec.arguments,
                self.asking_settings.as_deref(),
            )?;
            fresh.asking_settings = Some(settings.document.clone());
            fresh.permission_settings = Some(settings);
        }
        // Placed before the running process ends, which goes on should this
        // fail.
        fresh.place_permission_settings()?;
        fresh.antigravity_startup_policy = Some(fresh.permission_policy(target.to_owned()));
        fresh.resumed_in_place = true;
        fresh.may_approve_files = self.may_approve_files;
        fresh.chosen_mode = Some(target.to_owned());
        fresh.title = self.title.clone();
        fresh.usage = self.usage.clone();
        fresh.next_item = self.next_item;
        fresh.first_prompt_started = self.first_prompt_started;
        fresh.last_saved_antigravity_mode = self.last_saved_antigravity_mode.clone();
        fresh.last_saved_chosen = self.last_saved_chosen;
        fresh.commands = self.commands.clone();
        self.queue.copy_identity_and_hold_to(&mut fresh.queue);
        let mut initial = fresh.initialize()?;
        // Nothing fallible follows: what moves cannot be lost to a failure.
        fresh.segment_ids = std::mem::take(&mut self.segment_ids);
        self.queue.move_queued_to(&mut fresh.queue);
        // The process starts over; the queue it takes on does not.
        initial
            .events
            .retain(|event| !matches!(event, Event::QueueChanged(_) | Event::Status { .. }));
        initial.events.splice(
            0..0,
            [
                Event::Ready(false),
                fresh.activity.status(format!(
                    "Restarting {label} in {}",
                    restart_mode_label(target)
                )),
            ],
        );
        // The subagents the process left at work end with it.
        initial.events.extend(self.subagents.settle(
            Kind::Cancelled,
            self.session.as_deref(),
            true,
        ));
        fresh.queue_changed(&mut initial);
        Ok(super::ProviderRestart {
            remove: self.permission_arguments.clone(),
            add: fresh.permission_arguments.clone(),
            adapter: Box::new(fresh),
            initial,
        })
    }

    /// Gives a conversation started with the bypass switch a copy of its
    /// account's settings, or the `previous` one it had. Without either, the
    /// account's own bind it.
    fn pin_bypass_settings(
        &mut self,
        launch: &Launch,
        arguments: &[String],
        previous: Option<std::sync::Arc<antigravity::SettingsDocument>>,
    ) {
        self.permission_settings = antigravity::bypass_settings(launch, arguments, previous);
        self.bypass_restrictions = if self.permission_settings.is_some() {
            Vec::new()
        } else {
            antigravity::bypass_restrictions(launch, arguments)
        };
    }

    /// Writes the settings this conversation's process is to read, and gives
    /// the options that name them.
    fn place_permission_settings(&mut self) -> Result<Vec<String>, String> {
        let Some(settings) = &mut self.permission_settings else {
            return Ok(Vec::new());
        };
        let placed = settings.place()?;
        self.permission_arguments.extend(placed.iter().cloned());
        Ok(placed)
    }

    /// What a process in `mode` can be started with again.
    fn permission_policy(&self, mode: String) -> antigravity::StartupPermissionPolicy {
        antigravity::StartupPermissionPolicy {
            mode,
            pinned: self.asking_settings.clone(),
            bypass: self
                .permission_settings
                .as_ref()
                .filter(|_| self.bypass)
                .map(|settings| settings.document.clone()),
        }
    }

    /// What restricts this conversation beyond its mode.
    fn restrictions(&self) -> &[crate::agent_execution::permission::Restriction] {
        self.permission_settings
            .as_ref()
            .map_or(&self.bypass_restrictions, |settings| {
                &settings.delegation_restrictions
            })
    }

    /// Whether the conversation approves work on files by itself: it was
    /// started with the bypass switch, is still in the mode that goes with it,
    /// and nothing else restricts it. Antigravity 1.6.4 may still ask, about a
    /// subagent's edits and about files it guards (see [`tools::guarded`]).
    /// Whatever else it asks for goes to the reader: it asks despite the
    /// switch for what an organisation forbids.
    fn approves_edits_unasked(&self) -> bool {
        self.bypass
            && self.may_approve_files
            && !self.mode_pending()
            && self.config.current_mode() == Some(crate::agent::antigravity::BYPASS_SESSION_MODE)
            && self.restrictions().is_empty()
            // Rules the account was given since count here too, though the
            // process goes by those it was started with.
            && self.antigravity_launch.as_ref().is_some_and(|launch| {
                antigravity::bypass_restrictions(launch, &launch.recipe.arguments).is_empty()
            })
    }

    /// What the reader is told the agent's mode `own` means: that nothing
    /// asks, where the agent was started to approve everything.
    fn shown_mode(&self, own: &str) -> String {
        if self.bypass {
            BYPASS.to_owned()
        } else {
            self.profile.mode_meaning(own).to_owned()
        }
    }

    /// Whether a saved receipt of `mode` counts as the reader's choice, which
    /// outranks the mode the conversation's launch named. Once they chose to
    /// be asked, so do the modes that ask about everything: one the agent
    /// moved to, or fell back to, must not reopen in a launch's broader mode.
    fn outranks_launch(&self, mode: &str) -> bool {
        self.chosen_mode.as_deref().is_some_and(|chosen| {
            chosen == mode || chosen != BYPASS && matches!(mode, "default" | "plan")
        })
    }

    /// Before the agent is asked for `requested`, has the conversation reopen
    /// asking until that is confirmed, so that a crash or a failed write after
    /// the setter cannot revive a broader mode. One that opens in the mode it is
    /// saved in keeps that, however its process ends.
    fn guard_antigravity_mode_change(&mut self, requested: &str) -> std::io::Result<()> {
        if self.stage != Stage::Ready
            && let Some((records, session)) =
                self.antigravity_records.as_ref().zip(self.session.as_ref())
            && records.permission_mode(session).as_deref()
                == Some(self.profile.mode_meaning(requested))
        {
            return Ok(());
        }
        self.save_asking_mode(requested)
    }

    /// Has the conversation reopen in a mode that asks, as the agent doesn't
    /// have `requested`.
    fn save_asking_mode(&mut self, requested: &str) -> std::io::Result<()> {
        let Some((records, session)) = self.antigravity_records.as_ref().zip(self.session.as_ref())
        else {
            return Ok(());
        };
        // Keep Plan if the request or either known prior choice needs it.
        let fallback = if requested == "plan"
            || self.config.current_mode() == Some("plan")
            || self.last_saved_antigravity_mode.as_deref() == Some("plan")
        {
            "plan"
        } else {
            "default"
        };
        let chosen = self.outranks_launch(fallback);
        self.last_saved_antigravity_mode = records
            .save_permission_mode(session, fallback, chosen)?
            .then(|| fallback.into());
        self.last_saved_chosen = chosen && self.last_saved_antigravity_mode.is_some();
        Ok(())
    }

    /// Saves the asking mode the reader chose while the process still approves
    /// everything: should it end before the new one starts, or the new one
    /// never confirm the mode, a reopened conversation asks all the same.
    fn save_awaited_mode(&mut self, mode: &str) -> Result<(), String> {
        let Some((records, session)) = self.antigravity_records.as_ref().zip(self.session.as_ref())
        else {
            return Ok(());
        };
        let saved = records
            .save_permission_mode(session, mode, true)
            .map_err(permission::mode_unprotected)?;
        self.last_saved_antigravity_mode = saved.then(|| mode.to_owned());
        self.last_saved_chosen = saved;
        Ok(())
    }

    fn save_antigravity_mode(&mut self, mode: &str, step: &mut Step) {
        let Some((records, session)) = self.antigravity_records.as_ref().zip(self.session.as_ref())
        else {
            return;
        };
        let chosen = self.outranks_launch(mode);
        if self.stage != Stage::Ready
            // The asking mode saved for the next process stands until then.
            || self.restart_to.as_deref().is_some_and(|next| next != BYPASS)
            || self.last_saved_antigravity_mode.as_deref() == Some(mode)
                && self.last_saved_chosen == chosen
            || self.setting_in_flight
                && self.pending.values().any(|pending| {
                    matches!(
                        pending,
                        Pending::Setting {
                            setting: Setting::Mode(_),
                            ..
                        }
                    )
                })
        {
            return;
        }

        let error = match records.save_permission_mode(session, mode, chosen) {
            Ok(saved) => {
                self.last_saved_antigravity_mode = saved.then(|| mode.to_owned());
                self.last_saved_chosen = saved && chosen;
                return;
            }
            Err(error) => error,
        };
        let fallback = if mode == "plan" { "plan" } else { "default" };
        let previous = self.last_saved_antigravity_mode.take();
        let previously_chosen = std::mem::take(&mut self.last_saved_chosen);
        let protected = match previous.as_deref() {
            Some("plan") => true,
            Some("default") => fallback == "default",
            _ => false,
        } && records.permission_mode(session) == previous;
        let fallback_chosen = self.outranks_launch(fallback);
        if protected {
            self.last_saved_antigravity_mode = previous;
            self.last_saved_chosen = previously_chosen;
        } else {
            // An unsolicited change had no guard. Try to replace or clear the
            // older receipt before reporting a failure to save the new mode.
            if records
                .save_permission_mode(session, fallback, fallback_chosen)
                .is_ok_and(|saved| saved)
            {
                self.last_saved_antigravity_mode = Some(fallback.into());
                self.last_saved_chosen = fallback_chosen;
            } else if records.invalidate_permission_mode(session).is_ok() && fallback == "default" {
                self.last_saved_antigravity_mode = None;
            } else {
                self.fail_settings(permission::mode_unsafe(error), step);
                return;
            }
        }
        step.events.push(Event::Error {
            message: permission::mode_not_saved(error),
            fatal: false,
        });
    }

    fn save_current_antigravity_mode(&mut self, step: &mut Step) {
        if let Some(mode) = self.config.current_mode().map(|own| self.shown_mode(own)) {
            self.save_antigravity_mode(&mode, step);
        }
    }

    fn compacts(&self) -> bool {
        self.commands
            .iter()
            .any(|command| command.name == "compact")
    }

    fn configuration_changed(&self, step: &mut Step, observed_options: bool) {
        step.events
            .extend(
                self.config
                    .events(observed_options)
                    .into_iter()
                    .map(|event| match event {
                        Event::PermissionMode(_) if self.bypass => {
                            Event::PermissionMode(Some(BYPASS.into()))
                        }
                        Event::PermissionMode(Some(mode)) => {
                            Event::PermissionMode(Some(self.shown_mode(&mode)))
                        }
                        event => event,
                    }),
            );
        if self.stage == Stage::Ready {
            step.events.push(self.capabilities());
        }
    }

    /// Sends the next setting, or finishes startup once they are all applied.
    fn advance_settings(&mut self, step: &mut Step) {
        while !self.setting_in_flight && self.stage != Stage::Failed {
            let Some(mut setting) = self.settings.pop_front() else {
                self.first_model_deadline = None;
                if let Some(message) = self.unconfirmed_first_selection() {
                    self.fail_settings(message, step);
                } else if self.stage == Stage::Configuring {
                    self.become_ready(step);
                }
                return;
            };
            // A terminal's model can name a reasoning level too, as agy's
            // `gemini-3.8-flash-low` does, where the session offers the model
            // and its level as two options.
            if let Setting::Model { model, reasoning } = &mut setting
                && !self.config.offers_model(model)
                && let Some((base, level)) = self.config.split_model(model)
            {
                *model = base;
                reasoning.get_or_insert(level);
            }
            // The switch already names this conversation's mode, so a version
            // without session modes has nothing more to be told.
            if self.bypass
                && matches!(setting, Setting::Mode(_))
                && self.config.mode_setter().is_none()
            {
                continue;
            }
            let (what, value) = setting.choice();
            let (setter, offered) = match &setting {
                Setting::Model { model, .. } => {
                    (self.config.model_setter(), self.config.offers_model(model))
                }
                Setting::Reasoning(level) => (
                    self.config.reasoning_setter(),
                    self.config.offers_reasoning(level),
                ),
                Setting::Mode(mode) => (self.config.mode_setter(), self.config.offers_mode(mode)),
            };
            let Some(setter) = setter.filter(|_| offered) else {
                let message = setting::not_offered(self.profile.label, what, value);
                if let Setting::Reasoning(level) = &setting {
                    // The initial catalog can omit a requested level. It
                    // becomes required if the provider offers it before send.
                    if self.choosing_first_model() {
                        self.first_reasoning = Some(FirstReasoning::Unavailable(level.clone()));
                    }
                    step.events.push(Event::Error {
                        message,
                        fatal: false,
                    });
                } else {
                    self.setting_failed(&setting, message, step);
                }
                continue;
            };
            if let Setting::Mode(requested) = &setting
                && !self.bypass
                && (self.stage == Stage::Ready || self.resume.is_some())
                && let Err(error) = self.guard_antigravity_mode_change(requested)
            {
                self.setting_failed(&setting, permission::mode_unprotected(error), step);
                continue;
            }
            let session = self.session_id().to_owned();
            let (method, params) = match &setter {
                config::Setter::Option(id) => (
                    "session/set_config_option",
                    json!({"sessionId": session, "configId": id, "value": value}),
                ),
                config::Setter::Model => (
                    "session/set_model",
                    json!({"sessionId": session, "modelId": value}),
                ),
                config::Setter::Mode => (
                    "session/set_mode",
                    json!({"sessionId": session, "modeId": value}),
                ),
            };
            let prior_mode = if self.stage == Stage::Ready && matches!(setting, Setting::Mode(_)) {
                self.config.current_mode().map(str::to_owned)
            } else {
                None
            };
            let (_, frame) = self.request(
                method,
                params,
                Pending::Setting {
                    setting,
                    setter,
                    prior_mode,
                },
            );
            step.writes.push(frame);
            self.setting_in_flight = true;
        }
    }

    fn choosing_first_model(&self) -> bool {
        self.resume.is_none() && !self.first_prompt_started
    }

    /// A current catalog can confirm a choice without sending a setter.
    /// Keep the choice so dispatch can check for later catalog updates.
    fn confirm_current_first_selection(&mut self, model: &str, reasoning: Option<&str>) -> bool {
        let Some(setter) = self.config.model_setter() else {
            return false;
        };
        if !self.config.confirms_model(&setter, model) {
            return false;
        }
        let effort = match reasoning {
            Some(level) if self.config.offers_reasoning(level) => {
                let Some(setter) = self.config.reasoning_setter() else {
                    return false;
                };
                if !self.config.confirms_reasoning(&setter, level) {
                    return false;
                }
                Some(FirstReasoning::Confirmed(ConfirmedChoice {
                    value: level.to_owned(),
                    setter,
                }))
            }
            Some(level) => Some(FirstReasoning::Unavailable(level.to_owned())),
            None => None,
        };
        self.first_model = Some(ConfirmedChoice {
            value: model.to_owned(),
            setter,
        });
        self.first_reasoning = effort;
        true
    }

    fn setting_failed(&mut self, setting: &Setting, mut message: String, step: &mut Step) {
        let by_account = message.starts_with(chat::ACP_SIGN_IN_PREFIX)
            || message.starts_with(chat::ACP_NO_ALLOWANCE_PREFIX);
        let required = match setting {
            // The switch still approves what it can on its own.
            Setting::Mode(_) if self.bypass => {
                if !by_account {
                    let end = message.trim_end().trim_end_matches('.').len();
                    message.truncate(end);
                    message.push_str(". It may still ask before it edits files.");
                }
                false
            }
            Setting::Mode(_) => self.stage == Stage::Configuring,
            _ => self.choosing_first_model(),
        };
        if required {
            // A saved mode the agent no longer takes would fail every process
            // the conversation is opened in.
            if let Setting::Mode(mode) = setting
                && self.resume.is_some()
                && !by_account
                && let Err(error) = self.save_asking_mode(mode)
            {
                tracing::warn!(%error, "Cannot save that a conversation asks when it reopens");
            }
            self.fail_settings(message, step);
        } else {
            step.events.push(Event::Error {
                message,
                fatal: false,
            });
        }
    }

    fn fail_settings(&mut self, message: String, step: &mut Step) {
        self.first_model_deadline = None;
        if self.stage == Stage::Ready {
            step.events.push(Event::Ready(false));
        }
        self.fail(message, step);
    }

    fn unconfirmed_first_selection(&self) -> Option<String> {
        if let Some(ConfirmedChoice { value, setter }) = &self.first_model
            && !self.config.confirms_model(setter, value)
        {
            return Some(self.unconfirmed_setting("model", value));
        }
        match &self.first_reasoning {
            Some(FirstReasoning::Confirmed(ConfirmedChoice { value, setter }))
                if !self.config.confirms_reasoning(setter, value) =>
            {
                Some(self.unconfirmed_setting("reasoning level", value))
            }
            // A catalog update can make the requested level available after
            // the model was confirmed and before the first prompt is sent.
            Some(FirstReasoning::Unavailable(level))
                if self.config.offers_reasoning(level)
                    && self
                        .config
                        .reasoning_setter()
                        .is_none_or(|setter| !self.config.confirms_reasoning(&setter, level)) =>
            {
                Some(self.unconfirmed_setting("reasoning level", level))
            }
            _ => None,
        }
    }

    fn unconfirmed_setting(&self, what: &str, value: &str) -> String {
        setting::not_confirmed(self.profile.label, what, value)
    }

    fn setting_applied(
        &mut self,
        setting: &Setting,
        setter: config::Setter,
        result: &Value,
        step: &mut Step,
    ) {
        let options = result["configOptions"].as_array();
        // The legacy setter acknowledges with an empty result. Some agents
        // also return the current model or a refreshed options catalog.
        let legacy_model_ack = if setter == config::Setter::Model
            && let Setting::Model { model, .. } = setting
        {
            let accepted = config::legacy_model_acknowledged(result, model);
            if accepted {
                // Attribute any returned effort options to the new model.
                self.config.model_changed(model);
            }
            accepted
        } else {
            false
        };
        if let Some(options) = options {
            self.config.learn_options(options);
            self.config.retain_models(self.profile.offers_model);
        }
        let choice = |value: &String| ConfirmedChoice {
            value: value.clone(),
            setter: setter.clone(),
        };
        let confirmed = match setting {
            Setting::Model { model, reasoning } => {
                let replied = match setter {
                    config::Setter::Option(_) => options.is_some(),
                    _ => legacy_model_ack,
                };
                let confirmed = replied && self.config.confirms_model(&setter, model);
                if confirmed {
                    if self.choosing_first_model() {
                        self.first_model = Some(choice(model));
                        self.first_reasoning = reasoning.clone().map(FirstReasoning::Unavailable);
                    }
                    // The destination catalog may replace the effort option
                    // and its values, as it does in Muse.
                    if let Some(level) = reasoning
                        && self.config.offers_reasoning(level)
                    {
                        self.settings.push_front(Setting::Reasoning(level.clone()));
                    }
                }
                confirmed
            }
            Setting::Reasoning(level) => {
                let confirmed = options.is_some() && self.config.confirms_reasoning(&setter, level);
                if confirmed && self.choosing_first_model() {
                    self.first_reasoning = Some(FirstReasoning::Confirmed(choice(level)));
                }
                confirmed
            }
            Setting::Mode(mode) => {
                let replied = match setter {
                    config::Setter::Option(_) => options.is_some(),
                    config::Setter::Mode => {
                        let accepted = result.is_null()
                            || result.as_object().is_some_and(|object| object.is_empty());
                        if accepted {
                            self.config.mode_changed(mode);
                        }
                        accepted
                    }
                    config::Setter::Model => false,
                };
                let confirmed = replied && self.config.confirms_mode(&setter, mode);
                if confirmed
                    && self.stage == Stage::Ready
                    && self.antigravity_authorized_mode.is_some()
                {
                    self.antigravity_authorized_mode = Some(self.shown_mode(mode));
                }
                if confirmed
                    && !self.bypass
                    // One set since the launch's takes its place.
                    && (self.stage == Stage::Configuring
                        || self.first_run_mode.is_some()
                        || (std::ptr::eq(self.profile, &antigravity::PROFILE)
                            && !self.first_prompt_started))
                {
                    self.first_run_mode = Some(choice(mode));
                }
                confirmed
            }
        };
        self.configuration_changed(step, options.is_some());
        if confirmed || !matches!(setting, Setting::Mode(_)) {
            self.save_current_antigravity_mode(step);
        }
        if !confirmed {
            let (what, value) = setting.choice();
            let what = if matches!(setting, Setting::Mode(_)) {
                setting::PERMISSION_MODE
            } else {
                what
            };
            self.setting_failed(setting, self.unconfirmed_setting(what, value), step);
        }
    }

    fn become_ready(&mut self, step: &mut Step) {
        self.stage = Stage::Ready;
        if self.bypass {
            self.save_antigravity_mode(BYPASS, step);
        } else {
            self.save_current_antigravity_mode(step);
        }
        if self.stage == Stage::Failed {
            return;
        }
        self.was_ready = true;
        self.antigravity_authorized_mode = self
            .antigravity_startup_policy
            .as_ref()
            .map(|policy| policy.mode().to_owned());
        step.events.push(self.capabilities());
        step.events.push(Event::Ready(true));
        // What was queued behind the turn the restart waited on goes now,
        // unless that turn left it to the reader.
        if self.resumed_in_place && !self.queue.is_empty() && !self.queue.is_held() {
            self.activity.set_reserved(true);
            self.queue.reserve_next();
        }
        step.events.push(self.activity.status("Ready"));
    }

    /// Refuses a new turn before the conversation is ready or while one is
    /// still running, before anything is prepared for it.
    fn accepts_turn(&self) -> Result<(), String> {
        self.check_turn_admission(self.activity.is_busy())
    }

    fn check_turn_admission(&self, busy: bool) -> Result<(), String> {
        if self.stage != Stage::Ready {
            return Err(format!(
                "{} is still starting its conversation.",
                self.profile.label
            ));
        }
        if busy {
            return Err(format!(
                "{} is still working on the last message; wait for it or stop it.",
                self.profile.label
            ));
        }
        if self.restart_to.is_some() {
            return Err(format!(
                "{} is restarting to change its permission mode.",
                self.profile.label
            ));
        }
        if self.first_model_pending() {
            return Err(format!(
                "{} is still applying the first message's model settings.",
                self.profile.label
            ));
        }
        if let Some(message) = self.unconfirmed_first_selection() {
            return Err(message);
        }
        if std::ptr::eq(self.profile, &antigravity::PROFILE) {
            self.require_first_run_mode()?;
        }
        Ok(())
    }

    fn require_first_run_mode(&self) -> Result<(), String> {
        if let Some(ConfirmedChoice {
            value: mode,
            setter,
        }) = &self.first_run_mode
            && (self.setting_in_flight || !self.config.confirms_mode(setter, mode))
        {
            return Err(format!(
                "{} has not confirmed permission mode {mode:?} for the first prompt.",
                self.profile.label
            ));
        }
        Ok(())
    }

    fn start_turn(&mut self, blocks: Vec<Value>, items: Vec<Item>) -> Result<Step, String> {
        self.accepts_turn()?;
        let mut step = Step::default();
        self.begin_turn(blocks, items, &mut step);
        Ok(step)
    }

    fn begin_turn(&mut self, blocks: Vec<Value>, items: Vec<Item>, step: &mut Step) -> u64 {
        let params = json!({"sessionId": self.session_id(), "prompt": blocks});
        let (id, frame) = self.request("session/prompt", params, Pending::Prompt);
        step.writes.push(frame);
        self.subagents.turn_started(self.session.as_deref());
        self.first_prompt_started = true;
        self.first_model = None;
        self.first_reasoning = None;
        self.first_run_mode = None;
        self.segment = None;
        self.responding = false;
        self.response_message = None;
        self.generating = true;
        let reserved = self.activity.reserve_turn();
        debug_assert!(reserved);
        self.activity.set_reserved(false);
        self.queue.clear_hold();
        self.turn = Some(Turn {
            requests: vec![id],
            first_request: id,
            observed_steer: None,
            latest_result: None,
            queue_blocked_at: None,
            key: format!("acp-prompt:{}:{}:{id}", self.session_id(), self.process_tag),
            phase: TurnPhase::Working,
            background_since: None,
            steered_from_wait: false,
            goes_after_stop: false,
            run: RunSlot::default(),
            command: false,
            unshown_answer: None,
            read_steers: Vec::new(),
        });
        step.events.extend(items.into_iter().map(Event::Item));
        TurnBoundary::Started.publish(&mut step.events);
        step.events.push(self.activity.status("Working"));
        id
    }

    fn confirm_turn_start(activity: &mut ParentActivity, events: &mut Vec<Event>) {
        if activity.confirm_turn() {
            TurnBoundary::StartConfirmed.publish(events);
        }
    }

    fn observe_prompt_work(&mut self, events: &mut Vec<Event>) {
        Self::confirm_turn_start(&mut self.activity, events);
        // Updates carry a session ID, but no prompt ID. Once older prompts
        // have replied, fresh parent work can establish the remaining steer.
        if let Some(turn) = &mut self.turn
            && let [request] = turn.requests.as_slice()
            && *request != turn.first_request
        {
            turn.observed_steer = Some(*request);
        }
    }

    /// Sends `messages` into the running turn as one prompt, which the agent
    /// goes on with; see [`Profile::steers`]. They wait in the queue until
    /// the agent reads them; see [`Steered`].
    fn steer(&mut self, messages: Vec<Queued>, courier: bool, step: &mut Step) {
        let mut blocks = Vec::new();
        for message in &messages {
            add_message(&mut blocks, message.blocks.iter().cloned());
        }
        let params = json!({"sessionId": self.session_id(), "prompt": blocks});
        let (id, frame) = self.request("session/prompt", params, Pending::Prompt);
        step.writes.push(frame);
        step.held_prompt = Some(HeldPrompt::Steer(id));
        if let Some(turn) = &mut self.turn {
            turn.requests.push(id);
        }
        let after_response = self.generating;
        self.steered.extend(messages.into_iter().map(|mut message| {
            message.input.preview.delivery = chat::QueueDelivery::WithAgent;
            Steered {
                request: id,
                message,
                written: false,
                after_response,
                courier,
                withdrawn: false,
            }
        }));
        if courier {
            self.courier.begin();
        } else {
            self.queue_changed(step);
        }
        let from_wait = self.turn.as_ref().is_some_and(|turn| {
            turn.steered_from_wait || turn.phase == TurnPhase::WaitingOnBackground
        });
        self.at_work(&mut step.events);
        if let Some(turn) = &mut self.turn {
            turn.steered_from_wait = from_wait;
        }
    }

    /// A model response began after the messages steered into the turn
    /// before it: the agent has read them, and they join the transcript here.
    fn read_steered(&mut self, events: &mut Vec<Event>) {
        // This response began without what was not yet written to the agent.
        for steered in &mut self.steered {
            steered.after_response |= !steered.written;
        }
        if self.steered.iter().all(|steered| steered.after_response) {
            return;
        }
        let (read, waiting) = std::mem::take(&mut self.steered)
            .into_iter()
            .partition::<Vec<_>, _>(|steered| !steered.after_response);
        self.steered = waiting;
        self.segment = None;
        let listed = read.iter().any(|steered| !steered.courier);
        if read.iter().any(|steered| steered.courier) {
            self.courier.accept();
        }
        events.extend(
            read.iter()
                .flat_map(|steered| steered.message.items.iter().cloned())
                .map(Event::Item),
        );
        if let Some(turn) = &mut self.turn {
            turn.read_steers
                .extend(read.into_iter().filter(|steered| !steered.courier));
        }
        if listed {
            events.push(self.queue_listing());
        }
    }

    /// The agent never took `request`, though the words it wrote meanwhile
    /// passed for an answer to it: its messages leave the transcript and are
    /// unread again.
    fn unread_after_all(&mut self, request: u64, events: &mut Vec<Event>) {
        let Some(turn) = &mut self.turn else {
            return;
        };
        let (unread, read) = std::mem::take(&mut turn.read_steers)
            .into_iter()
            .partition::<Vec<_>, _>(|steered| steered.request == request);
        turn.read_steers = read;
        if unread.is_empty() {
            return;
        }
        events.push(Event::ItemsRemoved {
            ids: unread
                .iter()
                .flat_map(|steered| &steered.message.items)
                .map(|item| item.id.clone())
                .collect(),
        });
        self.steered.extend(unread);
    }

    /// Takes from the queue what the running turn gave back only because it
    /// waited for an answer, to go in ahead of a message it takes now.
    fn take_returned(&mut self) -> Vec<Queued> {
        let Some(turn) = self
            .turn
            .as_ref()
            .filter(|turn| turn.queue_blocked_at.is_none())
        else {
            return Vec::new();
        };
        let began = turn.first_request;
        self.queue
            .take_where(|message| message.returned.is_some_and(|request| request > began))
    }

    /// The model response under way ended. What was sent while it was
    /// being generated is read by the next.
    fn response_ended(&mut self) {
        self.responding = false;
        self.generating = false;
        for steered in &mut self.steered {
            steered.after_response = false;
        }
    }

    /// Returns the reader's steered messages `which` selects to the queue,
    /// unread, to go as the next turn behind those returned before them and
    /// ahead of the rest, and says whether there were any. One they took back meanwhile is forgotten. The courier's goes back
    /// to the courier, answered with `courier`.
    fn unread_steered(
        &mut self,
        which: impl Fn(&Steered) -> bool,
        courier: impl FnOnce() -> crate::chat::runtime::Rejection,
        step: &mut Step,
    ) -> bool {
        let (unread, kept) = std::mem::take(&mut self.steered)
            .into_iter()
            .partition::<Vec<_>, _>(|steered| which(steered));
        self.steered = kept;
        let (couriers, unread) = unread
            .into_iter()
            .partition::<Vec<_>, _>(|steered| steered.courier);
        if !couriers.is_empty() {
            let refused_turn = self.turn.as_ref().map(|turn| turn.first_request);
            self.courier.reject(courier(), refused_turn);
        }
        let unread: Vec<_> = unread
            .into_iter()
            .filter(|steered| !steered.withdrawn)
            .collect();
        if unread.is_empty() {
            return false;
        }
        for steered in unread {
            let request = steered.request;
            let mut message = steered.message;
            message.input.preview.delivery = chat::QueueDelivery::NextTurn;
            message.returned = Some(request);
            self.queue.insert_behind(message, |queued| {
                queued.returned.is_some_and(|earlier| earlier <= request)
            });
        }
        self.queue_changed(step);
        true
    }

    /// The agent no longer waits for an answer that isn't shown here: it went
    /// on, the turn is being stopped or ended, or it asks something now.
    fn clear_unshown_answer(&mut self, events: &mut Vec<Event>) {
        if let Some(turn) = &mut self.turn
            && turn.unshown_answer.take() == Some(UnshownAnswer::Told)
        {
            events.push(Event::Waiting(false));
        }
    }

    /// The agent is at work again after waiting on its background commands, or
    /// for an answer.
    fn at_work(&mut self, events: &mut Vec<Event>) {
        self.clear_unshown_answer(events);
        let Some(turn) = &mut self.turn else {
            return;
        };
        turn.steered_from_wait = false;
        if turn.phase == TurnPhase::WaitingOnBackground {
            turn.phase = TurnPhase::Working;
            turn.background_since = None;
            events.push(self.activity.status("Working"));
        }
    }

    /// The agent went on while its commands ran: they run in the background.
    fn went_on(&mut self) {
        if self.profile.backgrounds_commands {
            self.calls.background_running();
        }
    }

    /// Whether the turn now waits only on commands the agent left running
    /// in the background, having said all it will until they finish: an
    /// agent reports its usage as each model response ends. Published once,
    /// until the agent is at work again.
    fn awaits_background(&mut self, events: &mut Vec<Event>) {
        if !self.profile.backgrounds_commands {
            return;
        }
        let waits = self.permissions.values().all(|request| request.background)
            && !self.subagents.working()
            && self.calls.only_background_live();
        if let Some(turn) = self.turn.as_mut()
            && waits
            && turn.phase == TurnPhase::Working
        {
            turn.phase = TurnPhase::WaitingOnBackground;
            turn.background_since = Some(Instant::now());
            events.push(self.activity.status(chat::WAITING_ON_BACKGROUND_WORK));
        }
    }

    /// When the queue goes into the running turn by itself: once the agent,
    /// having said all it will, waits only on commands it left running. What a
    /// refusal holds waits for the reader, and a mode or model chosen
    /// meanwhile goes first, as it does for the next turn.
    fn queue_goes_at(&self) -> Option<Instant> {
        let turn = self
            .turn
            .as_ref()
            .filter(|turn| turn.phase == TurnPhase::WaitingOnBackground)?;
        let goes = self.profile.steers
            && !self.queue.is_empty()
            && !self.queue.is_held()
            && !turn.command
            && turn.queue_blocked_at.is_none()
            && !self.awaits_answer()
            && !self.setting_in_flight
            && self.settings.is_empty()
            && self.restart_to.is_none();
        goes.then_some(turn.background_since? + QUEUE_BACKGROUND_GRACE)
    }

    /// Reports which commands the turn waits on, once they change.
    fn publish_background(&mut self, events: &mut Vec<Event>) {
        let waits = self
            .turn
            .as_ref()
            .is_some_and(|turn| turn.phase == TurnPhase::WaitingOnBackground);
        if !waits && self.published_background.is_empty() {
            return;
        }
        let running = if waits {
            self.calls.in_background()
        } else {
            Tasks::default()
        };
        if running != self.published_background {
            events.push(Event::LeftRunning(running.clone()));
            self.published_background = running;
        }
    }

    /// Whether the queue goes by itself once the turn being stopped has:
    /// it does once the reader writes another message, until they stop the
    /// turn again. Their message follows any refusal to work there was, as one
    /// sent between turns does. Nothing changes while no turn is being stopped.
    fn send_after_stop(&mut self, goes: bool, step: &mut Step) {
        let Some(turn) = self
            .turn
            .as_mut()
            .filter(|turn| turn.phase == TurnPhase::Cancelling)
        else {
            return;
        };
        let went = turn.queue_goes_after_stop();
        turn.goes_after_stop = goes;
        if goes {
            turn.queue_blocked_at = None;
        }
        if went != goes {
            step.events.push(self.capabilities());
        }
    }

    /// Joins `blocks` to the queue for the next turn.
    fn queue(
        &mut self,
        text: String,
        attachments: Vec<chat::Attachment>,
        blocks: Vec<Value>,
        items: Vec<Item>,
    ) -> Result<Step, String> {
        let message = self.waiting_message(text, attachments, blocks, items)?;
        self.queue.enqueue(message);
        let mut step = Step::default();
        self.send_after_stop(true, &mut step);
        self.queue_changed(&mut step);
        Ok(step)
    }

    /// A message to wait in the queue, for the next turn or, steered, until
    /// the agent reads it, if the queue has room for it.
    fn waiting_message(
        &mut self,
        text: String,
        attachments: Vec<chat::Attachment>,
        blocks: Vec<Value>,
        items: Vec<Item>,
    ) -> Result<Queued, String> {
        let bytes = blocks
            .iter()
            .map(|block| encoded_len(block, usize::MAX).unwrap_or_default())
            .sum::<usize>();
        let (steered_count, steered_bytes) = self.listed_steers_counts();
        self.queue
            .check_capacity(bytes, steered_count, steered_bytes, self.profile.label)?;
        Ok(self.message_with_bytes(text, attachments, blocks, items, bytes))
    }

    fn listed_steers_counts(&self) -> (usize, usize) {
        self.listed_steers()
            .fold((0, 0), |(count, bytes), steered| {
                (count + 1, bytes + steered.message.bytes)
            })
    }

    /// How many messages wait for the agent, and their blocks' size.
    fn held_for_agent(&self) -> (usize, usize) {
        let (steered_count, steered_bytes) = self.listed_steers_counts();
        self.queue.held_counts(steered_count, steered_bytes)
    }

    /// The reader's messages steered into the turn that the agent has yet
    /// to read, which wait in their queue.
    fn listed_steers(&self) -> impl Iterator<Item = &Steered> + Clone {
        self.steered
            .iter()
            .filter(|steered| !steered.courier && !steered.withdrawn)
    }

    /// A message to send, or to hold until it can be.
    fn message(
        &mut self,
        text: String,
        attachments: Vec<chat::Attachment>,
        blocks: Vec<Value>,
        items: Vec<Item>,
    ) -> Queued {
        let bytes = blocks
            .iter()
            .map(|block| encoded_len(block, usize::MAX).unwrap_or_default())
            .sum::<usize>();
        self.message_with_bytes(text, attachments, blocks, items, bytes)
    }

    fn message_with_bytes(
        &mut self,
        text: String,
        attachments: Vec<chat::Attachment>,
        blocks: Vec<Value>,
        items: Vec<Item>,
        bytes: usize,
    ) -> Queued {
        let input = QueuedInput::new(
            self.queue.allocate_id(),
            text,
            attachments,
            chat::QueueDelivery::NextTurn,
        );
        Queued {
            input,
            blocks,
            items,
            bytes,
            returned: None,
        }
    }

    fn queue_changed(&self, step: &mut Step) {
        step.events.push(self.queue_listing());
    }

    /// What waits for the agent: first what it has yet to read of the
    /// running turn, then the queue for the next.
    fn queue_listing(&self) -> Event {
        self.queue.listing(
            self.listed_steers()
                .map(|steered| steered.message.input.preview.clone()),
        )
    }

    /// Begins a turn with `messages`, taken from the queue, as one prompt:
    /// each message's blocks in the order they were written, and each message
    /// shown as it was written. Their exact input stays recoverable until the
    /// actor has written the prompt's full frame.
    fn begin_held_turn(&mut self, messages: Vec<Queued>, step: &mut Step) {
        let (mut blocks, mut items) = (Vec::new(), Vec::new());
        let mut inputs = Vec::with_capacity(messages.len());
        let mut bytes = 0;
        for message in messages {
            add_message(&mut blocks, message.blocks);
            items.extend(message.items);
            inputs.push(message.input);
            bytes += message.bytes;
        }
        self.queue_changed(step);
        let request = self.begin_turn(blocks, items, step);
        self.queue.stage_batch(request, inputs, bytes);
        step.held_prompt = Some(HeldPrompt::Turn(request));
    }

    /// The latest prompt the provider took up supplies the turn's outcome.
    /// An RPC refusal to steer leaves the work with the preceding prompt.
    fn answered(&mut self, request: u64, outcome: Result<&Value, &Value>, step: &mut Step) {
        if let Ok(result) = outcome {
            // The unstable `PromptResponse.usage` is this prompt's own
            // tokens, so prompts add up: Antigravity 1.5.12's second turn of
            // a conversation reports only its own input, apart from what it
            // read from cache, as Claude's do. Within a steered turn each
            // reply counts only the model's responses made under its own
            // prompt: in 1.5.17, the first reply's 12386 tokens were the one
            // response before the steer, and the second's 52696 the four
            // after it, to the token.
            if let Some(usage) = result.get("usage").filter(|usage| usage.is_object()) {
                let count = |key: &str| usage[key].as_u64().unwrap_or(0);
                self.usage.input_tokens += count("inputTokens");
                self.usage.output_tokens += count("outputTokens");
                step.events.push(Event::Usage(self.usage.clone()));
            }
        }
        // A late reply to a prompt of a turn already ended says nothing of
        // the one running now.
        let Some(turn) = self
            .turn
            .as_ref()
            .filter(|turn| turn.requests.contains(&request))
        else {
            return;
        };
        if outcome.is_ok_and(|result| {
            matches!(
                result["stopReason"].as_str(),
                Some("end_turn" | "max_tokens" | "max_turn_requests")
            )
        }) {
            Self::confirm_turn_start(&mut self.activity, &mut step.events);
        }
        let cancelling = turn.phase == TurnPhase::Cancelling;
        let failed_steer = turn.failed_steer(request, &outcome);
        let refused_steer = turn.refused_steer(request, &outcome);
        let has_stop_reason = outcome.is_ok_and(|result| result["stopReason"].is_string());
        let (outcome_kind, notice) = self.turn_outcome(outcome, cancelling);
        let failure_kind = notice
            .as_deref()
            .and_then(|message| chat::failure::Failure::parse(self.profile.provider, message))
            .map(|failure| failure.kind);
        let sign_in_block = outcome.is_err_and(self.profile.sign_in_required)
            || failure_kind == Some(chat::failure::FailureKind::Authentication);
        let blocks_queue = sign_in_block
            || outcome.is_err_and(no_allowance)
            || matches!(
                failure_kind,
                Some(
                    chat::failure::FailureKind::AccountLimit
                        | chat::failure::FailureKind::NoAllowance
                )
            );
        let waiting_answer =
            refused_steer && !blocks_queue && outcome.is_err_and(waiting_for_answer_refusal);
        if waiting_answer {
            self.unread_after_all(request, &mut step.events);
        } else if let Some(turn) = &mut self.turn {
            turn.read_steers
                .retain(|steered| steered.request != request);
        }
        // With no message to give back, the refusal is all that says it
        // never arrived.
        let waiting_answer = waiting_answer
            && self
                .steered
                .iter()
                .any(|steered| steered.request == request);
        // The courier hears of a refusal of its own message, unless it says
        // what the reader must do.
        let courier = refused_steer
            && !blocks_queue
            && self
                .steered
                .iter()
                .filter(|steered| steered.request == request)
                .map(|steered| steered.courier)
                .reduce(|all, courier| all && courier)
                == Some(true);
        if let Some(message) = notice.filter(|_| !courier && !waiting_answer) {
            if !refused_steer {
                self.segment = None;
                step.events.push(Event::Item(
                    self.provider_error_item(request, message.clone()),
                ));
            }
            step.events.push(Event::Error {
                message,
                fatal: false,
            });
        }
        // A refused steer never reached the agent, nor did one it hadn't read
        // when its account stopped it. It waits in the queue, held for the
        // reader unless later work shows the agent takes more; a temporary
        // refusal while the turn waits on an answer leaves the queue unheld.
        let label = self.profile.label;
        let returned = (refused_steer || (failed_steer && blocks_queue))
            && self.unread_steered(
                |steered| steered.request == request,
                || crate::chat::runtime::Rejection::Refused(format!("{label} refused the message")),
                step,
            );
        let turn = self.turn.as_mut().expect("active prompt");
        turn.requests.retain(|pending| *pending != request);
        // A steer refused while the turn is being stopped says nothing of what
        // the agent would take next.
        if blocks_queue || (returned && !cancelling && !waiting_answer) {
            let reason = if sign_in_block {
                QueueHold::SignIn
            } else {
                QueueHold::Other
            };
            let went = turn.queue_goes_after_stop();
            turn.queue_blocked_at = Some(match turn.queue_blocked_at {
                Some((blocked, existing)) => (blocked.max(request), existing.combine(reason)),
                None => (request, reason),
            });
            if went {
                step.events.push(self.capabilities());
            }
        }
        let turn = self.turn.as_mut().expect("active prompt");
        if waiting_answer && returned && !cancelling && self.permissions.is_empty() {
            turn.unshown_answer.get_or_insert_with(|| {
                UnshownAnswer::TellAt(Instant::now() + UNSHOWN_ANSWER_GRACE)
            });
        }
        let still_waits = turn.steered_from_wait && refused_steer && !waiting_answer;
        // Antigravity may answer only one of several prompts after
        // session/cancel. The first exact cancellation confirms the Stop.
        if cancelling && outcome_kind == Kind::Cancelled {
            return self.end_turn(request, outcome_kind, step);
        }
        if !refused_steer
            && turn
                .latest_result
                .as_ref()
                .is_none_or(|latest| latest.request < request)
        {
            turn.latest_result = Some(PromptResult {
                request,
                outcome: outcome_kind,
                has_stop_reason,
            });
        }
        if turn.latest_result.as_ref().is_some_and(|result| {
            turn.requests
                .last()
                .is_none_or(|pending| result.has_stop_reason && *pending < result.request)
        }) && let Some(result) = turn.latest_result.take()
        {
            self.end_turn(result.request, result.outcome, step);
        } else if still_waits && self.steered.is_empty() {
            self.awaits_background(&mut step.events);
        }
    }

    fn turn_outcome(
        &self,
        outcome: Result<&Value, &Value>,
        cancelling: bool,
    ) -> (Kind, Option<String>) {
        match outcome {
            Ok(result) => match result["stopReason"].as_str() {
                Some("end_turn") => (Kind::Succeeded, None),
                Some("cancelled") => (Kind::Cancelled, None),
                Some("max_tokens") => (
                    Kind::Failed,
                    Some(format!(
                        "{} stopped: it reached its output limit.",
                        self.profile.label
                    )),
                ),
                Some("max_turn_requests") => (
                    Kind::Failed,
                    Some(format!(
                        "{} stopped: the turn reached its limit of model requests.",
                        self.profile.label
                    )),
                ),
                Some("refusal") => (
                    Kind::Failed,
                    Some(format!("{} declined to continue.", self.profile.label)),
                ),
                other => (
                    Kind::Failed,
                    Some(format!(
                        "{} ended the turn for a reason cagents does not know ({}).",
                        self.profile.label,
                        other.unwrap_or("none given")
                    )),
                ),
            },
            // A turn cancelled before the agent could answer is still the
            // cancellation the reader asked for.
            Err(error) if cancelling && error["code"].as_i64() == Some(rpc::REQUEST_CANCELLED) => {
                (Kind::Cancelled, None)
            }
            Err(error) => (Kind::Failed, Some(self.failure(error))),
        }
    }

    fn end_turn(&mut self, request: u64, kind: Kind, step: &mut Step) {
        self.clear_unshown_answer(&mut step.events);
        let Some(turn) = self.turn.take() else {
            return;
        };
        self.activity.end_turn();
        let cancelling = turn.phase == TurnPhase::Cancelling;
        let goes_after_stop = turn.queue_goes_after_stop();
        if kind == Kind::Succeeded && goes_after_stop {
            // The agent answered these as finished in spite of the stop. The
            // queue goes by itself, and must not give it them a second time.
            for steered in &mut self.steered {
                let answered = !steered.courier && steered.request <= request;
                steered.written |= answered;
                steered.after_response = !answered;
            }
            self.read_steered(&mut step.events);
        }
        // A turn the agent finished took what it had yet to read to its end.
        // A stop forgets it, and one that failed may never have reached
        // it: it waits for the next turn, held for the reader.
        let returned = if kind == Kind::Succeeded && !cancelling {
            // Its answer proves that every prompt before it arrived.
            for steered in &mut self.steered {
                steered.written = true;
                steered.after_response = false;
            }
            self.read_steered(&mut step.events);
            false
        } else {
            let label = self.profile.label;
            self.unread_steered(
                |_| true,
                || {
                    use crate::chat::runtime::Rejection::{Refused, Unacknowledged};
                    if kind == Kind::Cancelled || cancelling {
                        Refused(format!("{label} was stopped before it read the message"))
                    } else {
                        Unacknowledged(format!(
                            "{label} ended the turn before it showed it read the message"
                        ))
                    }
                },
                step,
            )
        };
        self.responding = false;
        self.response_message = None;
        self.generating = false;
        self.segment = None;
        // Ending a steered turn can settle it through a different
        // prompt's receipt. The provider may never reply to the original.
        if self
            .compaction
            .requested()
            .is_some_and(|id| turn.requests.contains(id))
        {
            use crate::agent_execution::CompactionOutcome::{Failed, Unconfirmed};
            self.compaction.reset();
            step.compaction = Some(if kind == Kind::Cancelled {
                Failed("The provider cancelled compaction".into())
            } else {
                Unconfirmed(
                    "The provider settled another prompt before confirming compaction".into(),
                )
            });
        }
        for (id, content) in self.calls.stop_running() {
            step.events.push(Event::Item(tool_item(id, content)));
        }
        let stop_background = cancelling && self.profile.cancel_stops_background;
        // A child can retain its request after a successful parent reply,
        // or if the provider has shown that another of its tools is running.
        if !cancelling && kind != Kind::Cancelled {
            for permission in self.permissions.values_mut() {
                if permission.subagent.as_deref().is_some_and(|child| {
                    (kind == Kind::Succeeded && self.subagents.is_live(child))
                        || self
                            .subagents
                            .calls(&permission.call)
                            .is_some_and(tools::Calls::has_confirmed_work)
                }) {
                    permission.background = true;
                }
            }
        }
        self.cancel_requests("The turn ended before it was answered", false, step);
        step.events.extend(
            self.subagents
                .settle(kind, self.session.as_deref(), stop_background),
        );
        // Settlement can resolve a provisional child's identity. Keep
        // its surviving requests bound to the row where its tools now go.
        for permission in self.permissions.values_mut() {
            if let Some(owner) = self.subagents.owner(&permission.call) {
                permission.subagent = Some(owner.to_owned());
            }
        }
        TurnBoundary::Settled.publish(&mut step.events);
        // Keep the busy projection while a queued turn waits behind this
        // settlement. The actor cannot admit other work in that gap.
        // A refusal to work or a stop, however the turn then ended, leaves the
        // queue for the reader's next message or an explicit queue action. A
        // message they wrote since the Stop is that next message.
        let hold = if cancelling {
            (!goes_after_stop).then_some(QueueHold::Other)
        } else {
            let blocked = turn
                .queue_blocked_at
                .filter(|&(blocked, _)| request <= blocked || kind != Kind::Succeeded)
                .map(|(_, reason)| reason);
            // Held through a command, which lets go of nothing.
            let mut hold = self.queue.hold_reason();
            let combine = |current: Option<QueueHold>, next: QueueHold| {
                Some(current.map_or(next, |existing| existing.combine(next)))
            };
            if kind == Kind::Cancelled {
                hold = combine(hold, QueueHold::Other);
            }
            if let Some(reason) = blocked {
                hold = combine(hold, reason);
            }
            if returned && blocked != Some(QueueHold::SignIn) {
                hold = combine(hold, QueueHold::Other);
            }
            hold
        };
        self.queue.set_hold(hold);
        let held = hold.is_some();
        // A mode change waiting on this turn goes first: the new process
        // takes the queue and starts it once it is ready.
        let follows = !held && !self.queue.is_empty() && self.restart_to.is_none();
        if follows {
            self.activity.set_reserved(true);
            self.queue.reserve_next();
        } else {
            step.events
                .push(self.activity.status(if kind == Kind::Cancelled {
                    chat::TURN_INTERRUPTED
                } else {
                    "Ready"
                }));
        }
        if let Some(run) = turn.run.run_id() {
            run_execution::publish_settled(run, &mut step.events);
            run_execution::publish_finished(run, kind, &mut step.events);
        }
        // Once a stop is over, what waits does so for the reader.
        if turn.goes_after_stop {
            step.events.push(self.capabilities());
        }
        TurnBoundary::Finished {
            key: Some(turn.key),
            outcome: kind,
        }
        .publish(&mut step.events);
        if !follows {
            self.refresh_title(MAX_TURN_TITLE_LIST_PAGES, step);
        }
    }
}

/// Whether Antigravity refused a steer only because the running turn waits for
/// an answer: it takes the message once that is given.
fn waiting_for_answer_refusal(error: &Value) -> bool {
    let message = rpc::error_message(error);
    message.starts_with("Can't add this prompt to session ")
        && message.contains("the running prompt is waiting for a permission or question answer")
}

/// What an agent lists in `available_commands_update`, its own commands
/// apart from its skills (see [`Profile::commands`]). Of skills with one name
/// the first is kept, as a name is all they are asked for by.
fn catalog(own: &[&str], listed: &Value) -> (Vec<SlashCommand>, Vec<chat::Skill>) {
    let mut commands: Vec<SlashCommand> = Vec::new();
    let mut skills: Vec<chat::Skill> = Vec::new();
    for entry in listed.as_array().into_iter().flatten().take(MAX_COMMANDS) {
        let Some(name) = entry["name"]
            .as_str()
            .map(|name| name.trim_start_matches('/'))
            .filter(|name| !name.is_empty())
        else {
            continue;
        };
        let description = entry["description"].as_str().unwrap_or_default().to_owned();
        let command = entry["input"].is_object()
            || (own.contains(&name) && !commands.iter().any(|command| command.name == name));
        if command {
            commands.push(SlashCommand {
                name: name.to_owned(),
                description,
            });
        } else if !skills.iter().any(|skill| skill.name == name) {
            skills.push(chat::Skill {
                name: name.to_owned(),
                description,
                invocation: format!("/{name}"),
            });
        }
    }
    (commands, skills)
}

impl Profile {
    /// Resolves the executable that starts this profile's ACP server from a
    /// terminal launch recipe, honoring a separate [`Self::acp_program`] or
    /// provider subcommand program when configured.
    pub fn resolve_program(&self, recipe: &crate::model::LaunchRecipe) -> String {
        let path = recipe
            .environment
            .get("PATH")
            .map_or("/usr/bin:/bin", String::as_str);
        let acp_program = self
            .acp_program
            .or_else(|| self.provider.acp().and_then(|acp| acp.acp_program));
        crate::agent::resolve_acp_program(
            self.provider,
            acp_program,
            &recipe.program,
            &recipe.working_directory,
            path,
        )
    }

    /// The cagents mode the agent's own mode `mode` means.
    pub fn mode_meaning<'a>(&self, mode: &'a str) -> &'a str {
        self.modes
            .iter()
            .find(|(own, _)| *own == mode)
            .map_or(mode, |(_, meaning)| *meaning)
    }

    /// The agent's own mode for the cagents mode `meaning`.
    pub fn own_mode<'a>(&self, meaning: &'a str) -> &'a str {
        self.modes
            .iter()
            .find(|(_, candidate)| *candidate == meaning)
            .map_or(meaning, |(own, _)| *own)
    }
}

/// Names `id` as the conversation `arguments` resume, in place of any other
/// they named, so the terminal command and the native conversation agree.
/// The profile's `launch` takes the conversation from the launch's session
/// ID, never from these arguments.
pub fn align_resume_identity(
    provider: crate::agent::Provider,
    arguments: &mut Vec<String>,
    id: String,
) {
    let mut kept = Vec::with_capacity(arguments.len() + 2);
    let mut given = std::mem::take(arguments).into_iter();
    while let Some(argument) = given.next() {
        let (flag, inline) = argument
            .split_once('=')
            .map_or((argument.as_str(), false), |(flag, _)| (flag, true));
        if provider.is_identity_option(flag) {
            if !inline {
                given.next();
            }
        } else if provider.is_latest_selector(flag) {
            // The conversation is named, never the most recent one.
        } else if provider.is_value_option(flag) && !inline {
            // An option's value is never mistaken for an option.
            let value = given.next();
            kept.push(argument);
            kept.extend(value);
        } else {
            kept.push(argument);
        }
    }
    provider.append_resume(&mut kept, id);
    *arguments = kept;
}

fn tool_item(id: String, content: ItemContent) -> Item {
    Item {
        started_at: None,
        id,
        role: Role::Assistant,
        content,
        at: None,
    }
}

/// What the reader calls Antigravity's mode `meaning`, as its picker says.
fn restart_mode_label(meaning: &str) -> &str {
    match meaning {
        BYPASS => "Always proceed",
        "default" => "Ask before edits",
        "acceptEdits" => "Auto-accept edits",
        "auto" => "Auto",
        "plan" => "Plan",
        other => other,
    }
}

/// The profile the adapter's own tests and the fake agent run under. It
/// passes the command line through, taking the session settings from
/// `--model`, `--reasoning` and `--mode`.
#[cfg(test)]
const TEST_PROFILE_INIT: Profile = Profile {
    provider: crate::agent::Provider::Antigravity,
    label: "Fake ACP agent",
    acp_program: None,
    acp_args: &[],
    launch: test_launch,
    max_image_bytes: 1024 * 1024,
    modes: &[
        ("default", "default"),
        ("accept-edits", "acceptEdits"),
        ("auto", "auto"),
        ("plan", "plan"),
    ],
    offers_model: |model| !model.ends_with("-contributor"),
    sign_in_required: auth_required,
    sign_in_advice: None,
    rereads_sign_in: true,
    steers: true,
    cancel_stops_background: true,
    backgrounds_commands: true,
    subagents: true,
    picks_names: false,
    thoughts_narrate: false,
    commands: &["compact"],
    skill_reach: SkillReach::Leading,
    tracks_timers: true,
    prefer_loaded_model: false,
    logs: None,
};

#[cfg(test)]
pub(crate) static TEST_PROFILE: Profile = TEST_PROFILE_INIT;

#[cfg(test)]
fn test_launch(launch: &Launch) -> Result<Startup, String> {
    let mut settings = Settings::default();
    let mut arguments = Vec::new();
    let mut given = launch.recipe.arguments.iter();
    while let Some(argument) = given.next() {
        let slot = match argument.as_str() {
            "--model" => &mut settings.model,
            "--reasoning" => &mut settings.reasoning,
            "--mode" => &mut settings.mode,
            _ => {
                arguments.push(argument.clone());
                continue;
            }
        };
        *slot = Some(
            given
                .next()
                .ok_or_else(|| format!("Missing value for {argument}"))?
                .clone(),
        );
    }
    Ok(Startup {
        bypass: false,
        program: launch.recipe.program.clone(),
        arguments,
        settings,
    })
}
