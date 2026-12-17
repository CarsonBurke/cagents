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
//! to start: their next message goes after it. An agent
//! whose profile [steers](Profile::steers) also takes a message mid-turn:
//! Antigravity 1.5.17 answers the running `session/prompt` at once, as
//! `end_turn`, and carries on with its work, background commands included,
//! under the new one, whose reply then ends the turn. The model reads such a
//! message only when its next response begins, so until then it stays in the
//! queue, and it joins the transcript there; see [`Steered`].
//!
//! Antigravity's subagents are listed apart from the parent, with the steps
//! of theirs that reach its session; see [`subagents`].
use super::{Adapter, MetadataWake, ProcessSpec, QueuedInput, Step};
use crate::chat::activity::{ParentActivity, RunActivity, TurnBoundary};
use crate::chat::json_size::encoded_len;
use crate::chat::{
    self, Capabilities, Choice, Command, Event, Item, ItemContent, Launch, PlanState, PlanStep,
    PromptMode, Request, RequestKind, Role, SkillReach, SlashCommand, ToolStatus,
};
use crate::notifications::Kind;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::time::{Duration, Instant};

pub mod antigravity;
mod config;
use super::elicitation;
mod antigravity_records;
pub use antigravity_records::AntigravityTranscriptHome;
mod history;
pub mod muse;
mod prompt;
mod rpc;
mod subagent_records;
mod subagents;
#[cfg(test)]
mod tests;
mod tools;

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
/// Bound recoverable input until it reaches the transport, including inline images.
const MAX_QUEUED: usize = 32;
const MAX_QUEUED_BYTES: usize = 64 * 1024 * 1024;
/// Let the actor retire an unconfirmed start before its command wait expires.
const FIRST_MODEL_SETTINGS_TIMEOUT: Duration = Duration::from_secs(8);

fn title_text(value: &Value) -> Option<&str> {
    let title = value.as_str()?;
    let title = title[..title.floor_char_boundary(title.len().min(MAX_TITLE_BYTES))].trim();
    (!title.is_empty() && !PLACEHOLDER_TITLES.contains(&title)).then_some(title)
}

/// What one agent needs beyond the protocol itself.
pub struct Profile {
    /// The agent's name in what cagents tells the reader.
    pub label: &'static str,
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
    /// if the turn is stopped first.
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
}

/// The ACP server's command line, and the settings to apply once its
/// session is open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Startup {
    pub program: String,
    pub arguments: Vec<String>,
    pub settings: Settings,
    pub bypass: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    pub model: Option<String>,
    pub reasoning: Option<String>,
    pub mode: Option<String>,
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

fn prepare(profile: &'static Profile, launch: &Launch) -> Result<(ProcessSpec, Acp), String> {
    let startup = (profile.launch)(launch)?;
    let records = (launch.provider == crate::agent::Provider::Antigravity)
        .then(|| antigravity_records::Records::for_launch(&launch.recipe))
        .flatten();
    prepare_startup(profile, launch, startup, records)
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
    let (mut spec, mut adapter) = prepare_startup(&antigravity::PROFILE, launch, startup, records)?;
    if adapter.bypass {
        adapter.bypass_restriction = antigravity::bypass_restriction(launch, &spec.arguments);
    } else {
        let start = spec.arguments.len();
        adapter.permission_settings = Some(antigravity::pin_permission_settings(
            launch,
            &mut spec.arguments,
            previous.and_then(|policy| policy.pinned.as_deref()),
        )?);
        adapter.permission_arguments = spec.arguments[start..].to_vec();
        adapter.asking_settings = adapter
            .permission_settings
            .as_ref()
            .map(|settings| settings.document.clone());
    }
    adapter.antigravity_startup_policy = Some(antigravity::StartupPermissionPolicy {
        mode,
        pinned: adapter
            .permission_settings
            .as_ref()
            .map(|settings| settings.document.clone()),
    });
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
    let mut spec = ProcessSpec::from(&launch.recipe);
    spec.program = startup.program;
    spec.arguments = startup.arguments;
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
            antigravity_records,
            subagents: subagents::Subagents::new(subagent_records),
            separate_antigravity_home: launch.provider == crate::agent::Provider::Antigravity
                && crate::agent::antigravity::selected_home(&launch.recipe.arguments)?.is_some(),
            bypass,
            antigravity_launch: (launch.provider == crate::agent::Provider::Antigravity)
                .then(|| launch.clone()),
            permission_arguments,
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
            Self::Mode(mode) => ("mode", mode),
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
    /// The newest request that could not run without sign-in or allowance,
    /// or that was a steer the agent refused, back in the queue.
    queue_blocked_at: Option<u64>,
    key: String,
    phase: TurnPhase,
    run: Option<crate::model::RunId>,
    /// The turn runs a slash command, such as `/compact`, rather than a
    /// conversation the agent can be told more in.
    command: bool,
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

/// Why the queue cannot be sent into a turn that answers a correlated run:
/// it would change the answer the run's caller is waiting for.
const RUN_TURN_REFUSAL: &str = "This turn is answering a message that waits for its reply, and \
     sending more into it would change that reply. The queue goes when the turn ends.";

/// A message written during a turn, held for the next one.
struct Queued {
    input: QueuedInput,
    blocks: Vec<Value>,
    /// The message as the transcript shows it once it is sent.
    items: Vec<Item>,
    /// Its blocks' serialized size, which the queue's bound counts.
    bytes: usize,
}

struct StagedQueue {
    inputs: Vec<QueuedInput>,
    bytes: usize,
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
/// ahead of it.
struct Steered {
    /// The `session/prompt` that carried it.
    request: u64,
    message: Queued,
    /// It was sent while a model response was being generated. That
    /// response had begun without it, so the one after it reads it.
    after_response: bool,
    /// The courier's message from another session, not the reader's: it
    /// never joins the reader's queue, and the courier hears whether it ran.
    courier: bool,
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
    pending: HashMap<u64, Pending>,
    session: Option<String>,
    list_titles: bool,
    load_session: bool,
    title: Option<String>,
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
    /// What still restricts a conversation started with the bypass switch,
    /// whose account settings stay unpinned.
    bypass_restriction: Option<crate::agent_execution::permission::Restriction>,
    antigravity_startup_policy: Option<antigravity::StartupPermissionPolicy>,
    /// Set once ready, then advanced only by an acknowledged mode request.
    antigravity_authorized_mode: Option<String>,
    /// Whether the agent approves every tool request itself, which it shows
    /// no sign of: its mode stays the one it started in.
    bypass: bool,
    /// The conversation's launch, kept to start Antigravity again with or
    /// without its bypass switch, which lasts as long as the process.
    antigravity_launch: Option<Launch>,
    /// What this process's command line carries for its permission policy:
    /// the bypass switch, or the private settings directory pinning Ask.
    permission_arguments: Vec<String>,
    /// The mode, by its meaning, the reader chose last, so a saved receipt
    /// of it says it was their choice rather than the agent's own change.
    chosen_mode: Option<String>,
    /// A chosen mode across the bypass boundary, which takes a new process:
    /// it is started once the running one is idle.
    restart_to: Option<String>,
    /// This adapter took over a conversation from a process it replaced in
    /// place: the transcript already shows what `session/load` replays.
    resumed_in_place: bool,
    /// The private settings the conversation last asked under, which a
    /// return from Always proceed keeps rather than reading the account's
    /// settings again.
    asking_settings: Option<std::sync::Arc<antigravity::SettingsDocument>>,
    calls: tools::Calls,
    subagents: subagents::Subagents,
    segment: Option<Segment>,
    /// How many items each message identifier has opened, so a message the
    /// agent resumes after a tool call continues below it in a new item.
    segment_ids: HashMap<String, u32>,
    next_item: u64,
    activity: ParentActivity,
    turn: Option<Turn>,
    tracked_compaction: Option<u64>,
    permissions: BTreeMap<String, Permission>,
    next_permission: u64,
    usage: chat::Usage,
    queued: Vec<Queued>,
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
    /// The agent's answer to the courier's steer, once it has read it or
    /// let it go; see [`Adapter::take_courier_steer`].
    courier_steer: Option<Result<(), crate::chat::runtime::Rejection>>,
    queued_turn_reserved: bool,
    /// A reply can arrive before its request is fully written. Keep transport
    /// custody separate from settlement, ordered by ACP request ID.
    staged_queue: BTreeMap<u64, StagedQueue>,
    next_queued: u64,
    /// Names this adapter's queued messages apart from those of the one
    /// before it, whose queue went with its process: removing one of those
    /// cannot be answered as if it had been delivered.
    queue_tag: String,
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
            pending: HashMap::new(),
            session: None,
            list_titles: false,
            load_session: false,
            title: None,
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
            bypass_restriction: None,
            antigravity_startup_policy: None,
            antigravity_authorized_mode: None,
            bypass: false,
            antigravity_launch: None,
            permission_arguments: Vec::new(),
            chosen_mode: None,
            restart_to: None,
            resumed_in_place: false,
            asking_settings: None,
            calls: tools::Calls::default(),
            subagents: subagents::Subagents::default(),
            segment: None,
            segment_ids: HashMap::new(),
            next_item: 0,
            activity: ParentActivity::default(),
            turn: None,
            tracked_compaction: None,
            permissions: BTreeMap::new(),
            next_permission: 0,
            usage: chat::Usage::default(),
            queued: Vec::new(),
            steered: Vec::new(),
            responding: false,
            response_message: None,
            generating: false,
            courier_steer: None,
            queued_turn_reserved: false,
            staged_queue: BTreeMap::new(),
            next_queued: 0,
            queue_tag: uuid::Uuid::new_v4().simple().to_string()[..8].to_owned(),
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

    fn fail(&mut self, message: String, step: &mut Step) {
        self.stage = Stage::Failed;
        step.events.push(Event::Error {
            message,
            fatal: true,
        });
    }

    fn capabilities(&self) -> Event {
        // A turn answering a correlated run takes no message into it, which
        // would change the reply the run's caller waits for: what is written
        // meanwhile is queued for the next turn.
        let steers =
            self.profile.steers && !self.turn.as_ref().is_some_and(|turn| turn.run.is_some());
        Event::Capabilities(Capabilities {
            steer: steers,
            // A message queued during a turn waits here for the next one.
            queue: true,
            queue_remove: true,
            // One queued message can go ahead of the rest, or, held between
            // turns by a stop or a refusal, start the next turn.
            queue_start: true,
            queue_holds: true,
            // Sending what is queued now steers it into the running turn.
            send_queued_now: steers,
            interrupt_stops_background: self.profile.cancel_stops_background,
            // Files go as resource links, which every agent takes; an image
            // goes inline when the agent advertises images, and otherwise
            // as a resource link like any other file, so none is refused.
            attachments: true,
            refuses_images: false,
            compact: self.compacts(),
            model_selection: self.config.model_selection(),
            reasoning_selection: self.config.reasoning_selection(),
            permission_modes: self.permission_modes(),
            skill_reach: self.profile.skill_reach,
            ..Capabilities::default()
        })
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
        modes
            .iter()
            .map(|mode| self.profile.mode_meaning(mode).to_owned())
            .chain(restarts.then(|| BYPASS.to_owned()))
            .collect()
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
            || self.queued_turn_reserved
            || !self.staged_queue.is_empty()
            || self.tracked_compaction.is_some()
            || self.first_model_deadline.is_some()
            || self
                .pending
                .values()
                .any(|pending| !matches!(pending, Pending::ListTitle { .. }))
    }

    /// The status that says a mode change waits on the running turn.
    fn restart_status(&self) -> Option<Event> {
        Some(self.activity.status(self.restart_notice()?))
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
        if !bypass {
            // Should the new process never confirm it, the saved receipt
            // already asks, so a reopened conversation does not bypass.
            self.guard_antigravity_mode_change(self.profile.own_mode(target))
                .map_err(|error| {
                    format!("Could not protect Antigravity's saved permission mode: {error}. The mode change was not made.")
                })?;
        }
        let mut startup = (self.profile.launch)(&launch)?;
        startup.bypass = bypass;
        startup.settings = Settings {
            model: self.config.current_model().map(str::to_owned),
            reasoning: self.config.current_reasoning().map(str::to_owned),
            mode: (!bypass).then(|| self.profile.own_mode(target).to_owned()),
        };
        let base = startup.arguments.clone();
        let (fresh_spec, mut fresh) = prepare_startup(
            self.profile,
            &launch,
            startup,
            self.antigravity_records.clone(),
        )?;
        fresh.asking_settings = self.asking_settings.clone();
        if bypass {
            fresh.bypass_restriction =
                antigravity::bypass_restriction(&launch, &fresh_spec.arguments);
        } else {
            let mut arguments = base;
            let start = arguments.len();
            let settings = antigravity::pin_permission_settings(
                &launch,
                &mut arguments,
                self.asking_settings.as_deref(),
            )?;
            fresh.asking_settings = Some(settings.document.clone());
            fresh.permission_settings = Some(settings);
            fresh.permission_arguments = arguments.split_off(start);
        }
        fresh.antigravity_startup_policy = Some(antigravity::StartupPermissionPolicy {
            mode: target.to_owned(),
            pinned: fresh
                .permission_settings
                .as_ref()
                .map(|settings| settings.document.clone()),
        });
        fresh.resumed_in_place = true;
        fresh.chosen_mode = Some(target.to_owned());
        fresh.title = self.title.clone();
        fresh.usage = self.usage.clone();
        fresh.next_item = self.next_item;
        fresh.first_prompt_started = self.first_prompt_started;
        fresh.last_saved_antigravity_mode = self.last_saved_antigravity_mode.clone();
        fresh.last_saved_chosen = self.last_saved_chosen;
        fresh.commands = self.commands.clone();
        fresh.next_queued = self.next_queued;
        fresh.queue_tag = self.queue_tag.clone();
        let mut initial = fresh.initialize()?;
        // Nothing fallible follows: what moves cannot be lost to a failure.
        fresh.segment_ids = std::mem::take(&mut self.segment_ids);
        fresh.queued = std::mem::take(&mut self.queued);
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
        fresh.queue_changed(&mut initial);
        Ok(super::ProviderRestart {
            remove: self.permission_arguments.clone(),
            add: fresh.permission_arguments.clone(),
            adapter: Box::new(fresh),
            initial,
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

    fn guard_antigravity_mode_change(&mut self, requested: &str) -> std::io::Result<()> {
        let Some((records, session)) = self.antigravity_records.as_ref().zip(self.session.as_ref())
        else {
            return Ok(());
        };
        // A crash or failed write after the setter cannot revive a broader
        // mode. Keep Plan if the request or either known prior choice needs it.
        let fallback = if requested == "plan"
            || self.config.current_mode() == Some("plan")
            || self.last_saved_antigravity_mode.as_deref() == Some("plan")
        {
            "plan"
        } else {
            "default"
        };
        self.last_saved_antigravity_mode = records
            .save_permission_mode(session, fallback, false)?
            .then(|| fallback.into());
        self.last_saved_chosen = false;
        Ok(())
    }

    fn save_antigravity_mode(&mut self, mode: &str, step: &mut Step) {
        let Some((records, session)) = self.antigravity_records.as_ref().zip(self.session.as_ref())
        else {
            return;
        };
        let chosen = self.chosen_mode.as_deref() == Some(mode);
        if self.stage != Stage::Ready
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
        self.last_saved_chosen = false;
        let protected = match previous.as_deref() {
            Some("plan") => true,
            Some("default") => fallback == "default",
            _ => false,
        } && records.permission_mode(session) == previous;
        if protected {
            self.last_saved_antigravity_mode = previous;
        } else {
            // An unsolicited change had no guard. Try to replace or clear the
            // older receipt before reporting a failure to save the new mode.
            if records
                .save_permission_mode(session, fallback, false)
                .is_ok_and(|saved| saved)
            {
                self.last_saved_antigravity_mode = Some(fallback.into());
            } else if records.invalidate_permission_mode(session).is_ok() && fallback == "default" {
                self.last_saved_antigravity_mode = None;
            } else {
                self.fail_settings(
                    format!("Antigravity stopped because its saved permission mode could not be updated safely: {error}. Repair access to cagents' local data before reopening the conversation."),
                    step,
                );
                return;
            }
        }
        step.events.push(Event::Error {
            message: format!("Antigravity could not save its current permission mode: {error}. The conversation will reopen in a safer mode."),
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
                let message = format!(
                    "{} does not offer the {what} {value:?} in this conversation.",
                    self.profile.label
                );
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
                && (self.stage == Stage::Ready || self.resume.is_some())
                && let Err(error) = self.guard_antigravity_mode_change(requested)
            {
                self.setting_failed(
                    &setting,
                    format!("Could not protect Antigravity's saved permission mode: {error}. The mode change was not sent."),
                    step,
                );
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

    fn setting_failed(&mut self, setting: &Setting, message: String, step: &mut Step) {
        let required = match setting {
            Setting::Mode(_) => self.stage == Stage::Configuring,
            _ => self.choosing_first_model(),
        };
        if required {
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
        format!("{} did not confirm {what} {value:?}.", self.profile.label)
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
                    && (self.stage == Stage::Configuring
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
                "permission mode"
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
        self.antigravity_authorized_mode = self
            .antigravity_startup_policy
            .as_ref()
            .map(|policy| policy.mode().to_owned());
        step.events.push(self.capabilities());
        step.events.push(Event::Ready(true));
        // What was queued behind the turn the restart waited on goes now.
        if self.resumed_in_place && !self.queued.is_empty() {
            self.activity.set_reserved(true);
            self.queued_turn_reserved = true;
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
        self.turn = Some(Turn {
            requests: vec![id],
            first_request: id,
            observed_steer: None,
            latest_result: None,
            queue_blocked_at: None,
            key: format!("acp-prompt:{}:{id}", self.session_id()),
            phase: TurnPhase::Working,
            run: None,
            command: false,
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
        let blocks = messages
            .iter()
            .flat_map(|message| message.blocks.iter().cloned())
            .collect::<Vec<_>>();
        let params = json!({"sessionId": self.session_id(), "prompt": blocks});
        let (id, frame) = self.request("session/prompt", params, Pending::Prompt);
        step.writes.push(frame);
        if let Some(turn) = &mut self.turn {
            turn.requests.push(id);
        }
        let after_response = self.generating;
        self.steered.extend(messages.into_iter().map(|mut message| {
            message.input.preview.delivery = chat::QueueDelivery::WithAgent;
            Steered {
                request: id,
                message,
                after_response,
                courier,
            }
        }));
        if !courier {
            self.queue_changed(step);
        }
        self.at_work(&mut step.events);
    }

    /// A model response began after the messages steered into the turn
    /// before it: the agent has read them, and they join the transcript here.
    fn read_steered(&mut self, events: &mut Vec<Event>) {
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
            self.courier_steer = Some(Ok(()));
        }
        events.extend(
            read.into_iter()
                .flat_map(|steered| steered.message.items)
                .map(Event::Item),
        );
        if listed {
            events.push(self.queue_listing());
        }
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

    /// Returns the reader's steered messages `which` selects to the front of
    /// the queue, unread, to go as the next turn, and says whether there were
    /// any. The courier's goes back to the courier, answered with `courier`.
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
            self.courier_steer = Some(Err(courier()));
        }
        if unread.is_empty() {
            return false;
        }
        self.queued.splice(
            0..0,
            unread.into_iter().map(|steered| {
                let mut message = steered.message;
                message.input.preview.delivery = chat::QueueDelivery::NextTurn;
                message
            }),
        );
        self.queue_changed(step);
        true
    }

    /// The agent is at work again after waiting on its background commands.
    fn at_work(&mut self, events: &mut Vec<Event>) {
        if let Some(turn) = self
            .turn
            .as_mut()
            .filter(|turn| turn.phase == TurnPhase::WaitingOnBackground)
        {
            turn.phase = TurnPhase::Working;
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
            events.push(self.activity.status(chat::WAITING_ON_BACKGROUND_WORK));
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
        self.queued.push(message);
        let mut step = Step::default();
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
        let message = self.message(text, attachments, blocks, items);
        let listed = self.listed_steers().map(|steered| &steered.message);
        let (count, held) = self.staged_queue.values().fold(
            (
                self.queued.len() + listed.clone().count(),
                self.queued
                    .iter()
                    .chain(listed)
                    .map(|queued| queued.bytes)
                    .sum::<usize>(),
            ),
            |(count, held), staged| (count + staged.inputs.len(), held + staged.bytes),
        );
        if count >= MAX_QUEUED || held + message.bytes > MAX_QUEUED_BYTES {
            self.next_queued -= 1;
            return Err(format!(
                "{} has as many messages waiting as it can hold; wait for them to go, or remove one.",
                self.profile.label
            ));
        }
        Ok(message)
    }

    /// The reader's messages steered into the turn that the agent has yet
    /// to read, which wait in their queue.
    fn listed_steers(&self) -> impl Iterator<Item = &Steered> + Clone {
        self.steered.iter().filter(|steered| !steered.courier)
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
        self.next_queued += 1;
        let input = QueuedInput::new(
            self.queued_id(self.next_queued),
            text,
            attachments,
            chat::QueueDelivery::NextTurn,
        );
        Queued {
            input,
            blocks,
            items,
            bytes,
        }
    }

    fn queued_id(&self, number: u64) -> String {
        format!("acp-queued:{}:{number}", self.queue_tag)
    }

    /// Whether `id` names a message this adapter queued, whether or not it
    /// is still queued.
    fn queued_here(&self, id: &str) -> bool {
        id.strip_prefix("acp-queued:")
            .and_then(|rest| rest.strip_prefix(self.queue_tag.as_str()))
            .and_then(|rest| rest.strip_prefix(':'))
            .and_then(|number| number.parse::<u64>().ok())
            .is_some_and(|number| (1..=self.next_queued).contains(&number))
    }

    fn queue_changed(&self, step: &mut Step) {
        step.events.push(self.queue_listing());
    }

    /// What waits for the agent: first what it has yet to read of the
    /// running turn, then the queue for the next.
    fn queue_listing(&self) -> Event {
        Event::QueueChanged(
            self.listed_steers()
                .map(|steered| &steered.message)
                .chain(&self.queued)
                .map(|queued| queued.input.preview.clone())
                .collect(),
        )
    }

    /// Everything queued, as one prompt: each message's blocks in the order
    /// they were written, and each message shown as it was written.
    fn take_queued(&mut self, step: &mut Step) -> Option<(Vec<Value>, Vec<Item>)> {
        if self.queued.is_empty() {
            return None;
        }
        let (mut blocks, mut items) = (Vec::new(), Vec::new());
        for queued in std::mem::take(&mut self.queued) {
            blocks.extend(queued.blocks);
            items.extend(queued.items);
        }
        self.queue_changed(step);
        Some((blocks, items))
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
        let blocks_queue = outcome
            .is_err_and(|error| (self.profile.sign_in_required)(error) || no_allowance(error));
        let refused_steer = request != turn.first_request
            && outcome.is_err()
            && (blocks_queue || turn.observed_steer != Some(request));
        let has_stop_reason = outcome.is_ok_and(|result| result["stopReason"].is_string());
        let (outcome, notice) = self.turn_outcome(outcome, cancelling);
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
        if let Some(message) = notice.filter(|_| !courier) {
            step.events.push(Event::Error {
                message,
                fatal: false,
            });
        }
        // A refused steer never reached the agent. It waits in the queue,
        // held for the reader unless later work shows the agent takes more.
        let label = self.profile.label;
        let returned = refused_steer
            && self.unread_steered(
                |steered| steered.request == request,
                || crate::chat::runtime::Rejection::Refused(format!("{label} refused the message")),
                step,
            );
        let turn = self.turn.as_mut().expect("active prompt");
        turn.requests.retain(|pending| *pending != request);
        if blocks_queue || returned {
            turn.queue_blocked_at = Some(turn.queue_blocked_at.unwrap_or(request).max(request));
        }
        // Antigravity may answer only one of several prompts after
        // session/cancel. The first exact cancellation confirms the Stop.
        if cancelling && outcome == Kind::Cancelled {
            return self.end_turn(request, outcome, step);
        }
        if !refused_steer
            && turn
                .latest_result
                .as_ref()
                .is_none_or(|latest| latest.request < request)
        {
            turn.latest_result = Some(PromptResult {
                request,
                outcome,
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
        let Some(turn) = self.turn.take() else {
            return;
        };
        self.activity.end_turn();
        let cancelling = turn.phase == TurnPhase::Cancelling;
        // A turn the agent finished took what it had yet to read to its end.
        // A stop forgets it, and one that failed may never have reached
        // it: it waits for the next turn, held for the reader.
        let returned = if kind == Kind::Succeeded && !cancelling {
            for steered in &mut self.steered {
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
            .tracked_compaction
            .is_some_and(|id| turn.requests.contains(&id))
        {
            use crate::agent_execution::CompactionOutcome::{Failed, Unconfirmed};
            self.tracked_compaction = None;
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
        // A refusal to work or a cancelled turn leaves the queue for the
        // reader's next message or an explicit queue action.
        let queue_blocked = returned
            || turn
                .queue_blocked_at
                .is_some_and(|blocked| request <= blocked || kind != Kind::Succeeded);
        // A mode change waiting on this turn goes first: the new process
        // takes the queue and starts it once it is ready.
        let follows = !queue_blocked
            && kind != Kind::Cancelled
            && !self.queued.is_empty()
            && self.restart_to.is_none();
        if follows {
            self.activity.set_reserved(true);
            self.queued_turn_reserved = true;
        } else {
            step.events
                .push(self.activity.status(if kind == Kind::Cancelled {
                    chat::TURN_INTERRUPTED
                } else {
                    "Ready"
                }));
        }
        if let Some(run) = turn.run {
            RunActivity::Settled.publish(run, &mut step.events);
            RunActivity::Finished { outcome: kind }.publish(run, &mut step.events);
            // The run answered, the conversation takes steering again.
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

    fn respond(&mut self, id: u64, outcome: Result<&Value, &Value>, step: &mut Step) {
        let Some(pending) = self.pending.remove(&id) else {
            return;
        };
        match pending {
            Pending::Initialize => match outcome {
                Ok(result) => self.initialized(result, step),
                Err(error) => {
                    let message = self.failure(error);
                    self.fail(message, step);
                }
            },
            Pending::Open => match outcome {
                Ok(result) => self.opened(result, step),
                Err(error) => {
                    let message = match &self.resume {
                        Some(_) if !(self.profile.sign_in_required)(error) => format!(
                            "{} could not resume this conversation: {}",
                            self.profile.label,
                            self.failure(error)
                        ),
                        _ => self.failure(error),
                    };
                    self.replay = None;
                    self.fail(message, step);
                }
            },
            Pending::ListTitle { pages_left } => self.listed_title(outcome, pages_left, step),
            Pending::Setting {
                setting,
                setter,
                prior_mode,
            } => {
                self.setting_in_flight = false;
                match outcome {
                    Ok(result) => self.setting_applied(&setting, setter, result, step),
                    Err(error) => {
                        let (what, value) = setting.choice();
                        let message =
                            if (self.profile.sign_in_required)(error) || no_allowance(error) {
                                self.failure(error)
                            } else {
                                format!(
                                    "{} did not change its {what} to {value:?}: {}",
                                    self.profile.label,
                                    rpc::error_message(error)
                                )
                            };
                        self.setting_failed(&setting, message, step);
                        if let Some(prior_mode) = prior_mode
                            && self.config.current_mode() == Some(prior_mode.as_str())
                        {
                            self.save_current_antigravity_mode(step);
                        }
                    }
                }
                self.advance_settings(step);
            }
            Pending::Prompt => {
                if self.tracked_compaction == Some(id) {
                    self.tracked_compaction = None;
                    use crate::agent_execution::CompactionOutcome::{Failed, Unconfirmed};
                    // ACP confirms how a prompt ended but does not report
                    // whether a slash command replaced the model's context.
                    step.compaction = Some(match outcome {
                        Err(error) => Failed(self.failure(error)),
                        Ok(result) if result["stopReason"] == "end_turn" => Unconfirmed(
                            "This provider finished /compact without confirming context compaction"
                                .into(),
                        ),
                        Ok(result) => Failed(format!(
                            "{} ended /compact with {}",
                            self.profile.label,
                            result["stopReason"]
                                .as_str()
                                .unwrap_or("an unknown stop reason")
                        )),
                    });
                }
                self.answered(id, outcome, step);
            }
        }
    }

    fn initialized(&mut self, result: &Value, step: &mut Step) {
        let version = result["protocolVersion"].as_u64();
        if version != Some(PROTOCOL_VERSION) {
            let version =
                version.map_or_else(|| "an unknown version".into(), |v| format!("version {v}"));
            return self.fail(
                format!(
                    "{} speaks Agent Client Protocol {version}; cagents supports version {PROTOCOL_VERSION}.",
                    self.profile.label
                ),
                step,
            );
        }
        self.agent_version = result["agentInfo"]["version"]
            .as_str()
            .filter(|version| version.len() <= 64)
            .map(str::to_owned);
        if self.separate_antigravity_home
            && !self
                .agent_version
                .as_deref()
                .is_some_and(crate::agent::antigravity::supports_account_home)
        {
            return self.fail(
                crate::agent::antigravity::ACCOUNT_HOME_UNSUPPORTED.into(),
                step,
            );
        }
        let capabilities = &result["agentCapabilities"];
        self.images = capabilities["promptCapabilities"]["image"].as_bool();
        self.list_titles = capabilities["sessionCapabilities"]["list"].is_object();
        self.load_session = capabilities["loadSession"].as_bool() == Some(true);
        self.stage = Stage::Opening;
        let cwd = self.cwd.clone();
        match self.resume.clone() {
            Some(id) => {
                if !self.load_session {
                    return self.fail(
                        format!(
                            "This version of {} cannot resume a conversation in cagents.",
                            self.profile.label
                        ),
                        step,
                    );
                }
                self.session = Some(id.clone());
                self.replay = Some(history::Replay::default());
                if !self.resumed_in_place {
                    step.events.push(Event::HistoryLoading(true));
                }
                let (_, frame) = self.request(
                    "session/load",
                    json!({"sessionId": id, "cwd": cwd, "mcpServers": []}),
                    Pending::Open,
                );
                step.writes.push(frame);
            }
            None => {
                let (_, frame) = self.request(
                    "session/new",
                    json!({"cwd": cwd, "mcpServers": []}),
                    Pending::Open,
                );
                step.writes.push(frame);
            }
        }
    }

    fn opened(&mut self, result: &Value, step: &mut Step) {
        if self.resume.is_none() {
            let Some(id) = result["sessionId"]
                .as_str()
                .filter(|id| chat::valid_acp_session_id(id))
            else {
                return self.fail(
                    format!("{} did not name its new conversation.", self.profile.label),
                    step,
                );
            };
            self.session = Some(id.to_owned());
        }
        if self.resumed_in_place {
            // The transcript already holds what was replayed.
            self.replay = None;
            self.calls.stop_running();
        }
        if let Some(mut replay) = self.replay.take() {
            // A step the saved conversation left running ended with the
            // process that ran it; it is not running now.
            for (id, content) in self.calls.stop_running() {
                replay.absorb(Event::Item(tool_item(id, content)));
            }
            let (items, opening_title) = replay.finish();
            if let Some(title) = opening_title {
                step.events.push(Event::OpeningTitle(title));
            }
            step.events.push(Event::History {
                items,
                has_earlier: false,
                unfetched: None,
            });
            // The transcript store consumes History before it reaches the
            // snapshot. End loading after the replay has been saved.
            step.events.push(Event::HistoryLoading(false));
        }
        self.segment = None;
        step.events.push(Event::Session {
            id: self.session_id().to_owned(),
            title: None,
        });
        if self.resume.is_none() {
            step.events.push(Event::OpeningHistoryComplete);
        }
        self.config.learn(result);
        self.config.retain_models(self.profile.offers_model);
        if self.prefer_loaded_model && self.resume.is_some() && self.config.has_current_model() {
            // The saved model's own effort is bound to it. Keep enforcing
            // the launch's permission mode before any prompt is admitted.
            self.settings
                .retain(|setting| matches!(setting, Setting::Mode(_)));
        }
        self.configuration_changed(step, result["configOptions"].is_array());
        self.stage = Stage::Configuring;
        self.advance_settings(step);
        // Session load replays messages, but an agent may only publish a
        // saved conversation's title in session/list.
        if self.stage != Stage::Failed && self.resume.is_some() {
            self.refresh_title(MAX_SAVED_TITLE_LIST_PAGES, step);
        }
    }

    fn permission(&mut self, rpc: &Value, params: &Value, step: &mut Step) {
        let call = &params["toolCall"];
        let call_id = call["toolCallId"].as_str().unwrap_or_default().to_owned();
        let known_parent_call = self.calls.contains(&call_id);
        let live = self.activity.turn_is_busy() && self.replay.is_none();
        let session = self.session.as_deref().filter(|_| self.replay.is_none());
        let child = if self.profile.subagents {
            self.subagents.step(false, call, live, session, None)
        } else {
            None
        };
        let subagent = match child {
            Some(events) => {
                step.events.extend(events);
                let owner = self.subagents.owner(&call_id).map(str::to_owned);
                if owner
                    .as_deref()
                    .is_some_and(|id| self.subagents.is_live(id))
                {
                    self.at_work(&mut step.events);
                }
                owner
            }
            None => {
                if self.profile.subagents {
                    step.events.extend(self.subagents.invoked(call, live));
                }
                if let Some((id, content)) = self.calls.merge(true, call, None) {
                    self.segment = None;
                    step.events.push(Event::Item(tool_item(id, content)));
                }
                self.at_work(&mut step.events);
                None
            }
        };
        let options = params["options"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|option| {
                Some((
                    option["optionId"].as_str()?.to_owned(),
                    option["name"].as_str().unwrap_or_default().to_owned(),
                    option["kind"].as_str().unwrap_or_default().to_owned(),
                ))
            })
            .take(16)
            .collect::<Vec<_>>();
        let background = self.background_request(subagent.as_deref());
        // Explicit Stop takes background requests with it when the
        // profile's session cancellation also stops background work.
        let stopping = self.outcome_pending();
        if options.is_empty()
            || (stopping && (!background || self.profile.cancel_stops_background))
            || self.permissions.len() >= MAX_PERMISSIONS
        {
            step.writes.push(rpc::result(
                rpc,
                json!({"outcome": {"outcome": "cancelled"}}),
            ));
            self.declined(&call_id, ToolStatus::Stopped, &mut step.events);
            if background && !self.has_request(&call_id) {
                step.events
                    .extend(self.subagents.settle_request(&call_id, ToolStatus::Stopped));
            }
            return;
        }
        if background {
            step.events.extend(self.subagents.reopen_request(&call_id));
        }
        if live && !call_id.is_empty() && subagent.is_none() && !known_parent_call {
            self.observe_prompt_work(&mut step.events);
        }
        self.next_permission += 1;
        let id = format!("acp-permission:{}", self.next_permission);
        let actions = options
            .iter()
            .map(|(option, name, kind)| Choice {
                id: option.clone(),
                label: if name.is_empty() {
                    option.clone()
                } else {
                    name.clone()
                },
                description: match kind.as_str() {
                    "allow_once" => chat::ACP_ALLOW_ONCE_DESCRIPTION,
                    "allow_always" => "Allow from now on",
                    "reject_once" => chat::ACP_REJECT_ONCE_DESCRIPTION,
                    "reject_always" => "Refuse from now on",
                    _ => "",
                }
                .into(),
            })
            .collect();
        let calls = self.subagents.calls(&call_id).unwrap_or(&self.calls);
        // A subagent's request says which subagent asks: the agent's own
        // says only what it asks to do.
        let title = match (&subagent, calls.title(&call_id)) {
            (Some(subagent), Some(title)) => format!("{}: {title}", self.subagents.name(subagent)),
            (Some(subagent), None) => format!("{} asks to continue", self.subagents.name(subagent)),
            (None, Some(title)) => title.to_owned(),
            (None, None) => format!("{} asks to continue", self.profile.label),
        };
        step.events.push(Event::Request(Request {
            kind: RequestKind::Approval,
            id: id.clone(),
            title,
            description: calls.summary(&call_id),
            fields: Vec::new(),
            actions,
        }));
        step.events.push(Event::Waiting(true));
        if let Some(subagent) = &subagent {
            step.events
                .push(subagents::waiting(subagent.clone(), true, background));
        }
        self.subagents.request_open(&call_id, true);
        self.permissions.insert(
            id,
            Permission {
                rpc: rpc.clone(),
                asks: Asks::Approval(
                    options
                        .into_iter()
                        .map(|(option, _, kind)| (option, kind))
                        .collect(),
                ),
                call: call_id,
                subagent,
                background,
            },
        );
    }

    /// The agent asks the reader to fill in a form, as Antigravity asks its
    /// questions. It is shown as a question card and stays open until the
    /// reader answers, the agent withdraws it, or the turn stops or ends.
    fn elicitation(&mut self, rpc: &Value, params: &Value, step: &mut Step) {
        let call = params["toolCallId"].as_str().unwrap_or_default().to_owned();
        let stopping = self.outcome_pending();
        // MCP takes a request that names no mode for a form, as an agent
        // that predates URL elicitation sends it.
        if !matches!(params["mode"].as_str(), Some("form") | None) {
            // Only forms were offered; a link to open is not.
            step.writes.push(rpc::error(
                rpc,
                rpc::INVALID_PARAMS,
                "cagents offers form elicitation only",
            ));
            return;
        }
        let child = self.profile.subagents && subagents::child_of(&call).is_some();
        if self.permissions.len() >= MAX_PERMISSIONS
            || (!self.activity.turn_is_busy() && (!child || self.stage != Stage::Ready))
        {
            step.writes
                .push(rpc::result(rpc, json!({"action": "cancel"})));
            return;
        }
        // A child can ask before its tool call update. Give the question a
        // transcript step so its answer has a place to go.
        if child
            && !self
                .subagents
                .calls(&call)
                .is_some_and(|calls| !calls.needs_question_title(&call))
        {
            let update =
                json!({"toolCallId": call, "title": "Run ask_question", "status": "pending"});
            let questions = self
                .antigravity_records
                .as_ref()
                .zip(self.session.as_deref());
            step.events.extend(
                self.subagents
                    .step(
                        false,
                        &update,
                        self.activity.turn_is_busy(),
                        self.session.as_deref(),
                        questions,
                    )
                    .into_iter()
                    .flatten(),
            );
        }
        let message = params["message"].as_str().unwrap_or_default().trim();
        let (asks, fields, actions, description) =
            match elicitation::form(&params["requestedSchema"], elicitation::Dialect::Acp) {
                Ok((form, fields)) => {
                    let actions = vec![
                        Choice {
                            id: "accept".into(),
                            label: if fields.len() == 1 {
                                "Submit answer"
                            } else {
                                "Submit answers"
                            }
                            .into(),
                            description: String::new(),
                        },
                        Choice {
                            id: "decline".into(),
                            label: if fields.len() == 1 {
                                "Skip question"
                            } else {
                                "Skip questions"
                            }
                            .into(),
                            description: String::new(),
                        },
                    ];
                    let shown = fields.clone();
                    // Antigravity introduces its questions only by counting
                    // them, under a title that already says it asks.
                    let description = if elicitation::counts_questions(message) {
                        String::new()
                    } else {
                        message.to_owned()
                    };
                    (
                        Asks::Form {
                            form: Some(form),
                            fields,
                        },
                        shown,
                        actions,
                        description,
                    )
                }
                // A form that cannot be shown faithfully is still the
                // agent's question: the reader sees it, and can only skip it.
                Err(reason) => {
                    (
                        Asks::Form {
                            form: None,
                            fields: Vec::new(),
                        },
                        Vec::new(),
                        vec![Choice {
                            id: "decline".into(),
                            label: "Skip".into(),
                            description: String::new(),
                        }],
                        format!(
                            "{message}\n\ncagents can't show this form: {reason}. Skip it, or stop the turn and answer in a message."
                        )
                        .trim_start()
                        .to_owned(),
                    )
                }
            };
        let subagent = self.subagents.owner(&call).map(str::to_owned);
        let background = self.background_request(subagent.as_deref());
        let permission = Permission {
            rpc: rpc.clone(),
            asks,
            call,
            subagent,
            background,
        };
        if stopping && (!background || self.profile.cancel_stops_background) {
            step.writes.push(rpc::result(rpc, permission.cancelled()));
            self.unanswered(
                &permission,
                "Stopped before it was answered",
                &mut step.events,
            );
            return;
        }
        if background {
            step.events
                .extend(self.subagents.reopen_request(&permission.call));
        }
        if !background {
            self.at_work(&mut step.events);
        }
        self.next_permission += 1;
        let id = format!("acp-permission:{}", self.next_permission);
        let subagent = &permission.subagent;
        let who = match subagent {
            Some(subagent) => self.subagents.name(subagent).to_string(),
            None => self.profile.label.to_owned(),
        };
        step.events.push(Event::Request(Request {
            kind: RequestKind::Question,
            id: id.clone(),
            title: format!("{who} asks"),
            description,
            fields,
            actions,
        }));
        step.events.push(Event::Waiting(true));
        if let Some(subagent) = subagent {
            step.events
                .push(subagents::waiting(subagent.clone(), true, background));
        }
        self.subagents.request_open(&permission.call, true);
        self.permissions.insert(id, permission);
    }

    /// Keeps `record`, what became of a form's questions, as the output of
    /// the call that asked them, so the transcript still says so once the
    /// card is gone.
    fn record(&mut self, permission: &Permission, record: String, events: &mut Vec<Event>) {
        // A subagent's call is kept with the subagent's own steps.
        let questions = self
            .antigravity_records
            .as_ref()
            .zip(self.session.as_deref());
        if permission.subagent.is_some() {
            events.extend(self.subagents.answered(&permission.call, record, questions));
        } else if let Some((id, content)) = self.calls.answered(&permission.call, record, questions)
        {
            events.push(Event::Item(tool_item(id, content)));
        }
    }

    /// Records a form that went unanswered, saying `why`.
    fn unanswered(&mut self, permission: &Permission, why: &str, events: &mut Vec<Event>) {
        if let Some(record) = permission.asks.record(Outcome::Unanswered(why)) {
            self.record(permission, record, events);
        }
    }

    /// Notes that the call `id`, the parent's or a subagent's, will not run:
    /// the reader refused it, or its request was cancelled. A subagent it
    /// would have started ends as `status`.
    fn declined(&mut self, id: &str, status: ToolStatus, events: &mut Vec<Event>) {
        if !self.subagents.declined(id) {
            self.calls.declined(id);
            events.extend(self.subagents.unstarted(id, status));
        }
    }

    fn background_request(&self, subagent: Option<&str>) -> bool {
        self.stage == Stage::Ready && subagent.is_some_and(|id| !self.subagents.is_live(id))
    }

    fn has_request(&self, call: &str) -> bool {
        self.permissions.values().any(|open| open.call == call)
    }

    /// The subagents of `answered` requests no longer wait, unless another
    /// of theirs is still open.
    fn released(
        &mut self,
        answered: impl IntoIterator<Item = Permission>,
        events: &mut Vec<Event>,
    ) {
        let mut asked = BTreeMap::new();
        for permission in answered {
            let Some(subagent) = permission.subagent else {
                continue;
            };
            if !self.has_request(&permission.call) {
                self.subagents.request_open(&permission.call, false);
            }
            asked.insert(subagent, permission.background);
        }
        for (subagent, background) in asked {
            if !self
                .permissions
                .values()
                .any(|open| open.subagent.as_ref() == Some(&subagent))
            {
                events.push(self.subagents.request_released(subagent, background));
            }
        }
    }

    fn cancel_requests(&mut self, why: &str, include_background: bool, step: &mut Step) {
        let cancelled: Vec<_> = self
            .permissions
            .extract_if(.., |_, request| include_background || !request.background)
            .collect();
        if cancelled.is_empty() {
            return;
        }
        for (id, permission) in &cancelled {
            step.writes
                .push(rpc::result(&permission.rpc, permission.cancelled()));
            self.unanswered(permission, why, &mut step.events);
            self.settle_background_request(permission, ToolStatus::Stopped, &mut step.events);
            step.events.push(Event::RequestResolved { id: id.clone() });
        }
        self.released(
            cancelled.into_iter().map(|(_, permission)| permission),
            &mut step.events,
        );
        if self.permissions.is_empty() {
            step.events.push(Event::Waiting(false));
        }
    }

    fn settle_background_request(
        &mut self,
        permission: &Permission,
        status: ToolStatus,
        events: &mut Vec<Event>,
    ) {
        if permission.background && !self.has_request(&permission.call) {
            events.extend(self.subagents.settle_request(&permission.call, status));
        }
    }

    /// The agent no longer wants an answer to an approval it asked for.
    fn withdrawn(&mut self, rpc: &Value, step: &mut Step) {
        let Some(id) = self
            .permissions
            .iter()
            .find(|(_, permission)| permission.rpc == *rpc)
            .map(|(id, _)| id.clone())
        else {
            return;
        };
        let withdrawn = self.permissions.remove(&id);
        if let Some(permission) = &withdrawn {
            self.unanswered(
                permission,
                "Withdrawn before it was answered",
                &mut step.events,
            );
            self.settle_background_request(permission, ToolStatus::Stopped, &mut step.events);
        }
        step.writes
            .push(rpc::error(rpc, rpc::REQUEST_CANCELLED, "Request cancelled"));
        step.events.push(Event::RequestResolved { id });
        self.released(withdrawn, &mut step.events);
        if self.permissions.is_empty() {
            step.events.push(Event::Waiting(false));
        }
    }

    fn update(&mut self, params: &Value, step: &mut Step) {
        let update = &params["update"];
        let mut events = Vec::new();
        // What the agent does live, rather than replays, says whether it is
        // at work or waits on its background commands.
        let live = self.activity.turn_is_busy() && self.replay.is_none();
        match update["sessionUpdate"].as_str().unwrap_or_default() {
            kind @ ("user_message_chunk" | "agent_message_chunk" | "agent_thought_chunk") => {
                let role = if kind == "user_message_chunk" {
                    Role::User
                } else {
                    Role::Assistant
                };
                // The reader's own message is shown when it is sent; an agent
                // that echoes it during the turn would show it twice.
                if role == Role::User && live {
                    return;
                }
                if live {
                    self.went_on();
                    self.at_work(&mut events);
                    // The first words of a model response: one that began
                    // after a steer has read it. Words of the response last
                    // written go on with it and read nothing: a steer joins
                    // the transcript between responses, never inside one.
                    let message = update["messageId"].as_str();
                    let goes_on = message.is_some() && message == self.response_message.as_deref();
                    if !self.responding && !goes_on {
                        self.read_steered(&mut events);
                    }
                    self.responding = true;
                    self.response_message = message.map(str::to_owned);
                    self.generating = true;
                }
                let voice = match kind {
                    "agent_thought_chunk" if self.profile.thoughts_narrate => Voice::Narration,
                    "agent_thought_chunk" => Voice::Reasoning,
                    _ => Voice::Message,
                };
                self.chunk(role, voice, update, &mut events);
                if live
                    && events
                        .iter()
                        .any(|event| matches!(event, Event::Item(_) | Event::TextDelta { .. }))
                {
                    self.observe_prompt_work(&mut step.events);
                }
            }
            "tool_call" | "tool_call_update" => {
                let questions = self
                    .antigravity_records
                    .as_ref()
                    .zip(self.session.as_deref());
                // A subagent's step is its own, not the parent's, though the
                // turn is at work on it.
                let child = if self.profile.subagents {
                    let session = self.session.as_deref().filter(|_| self.replay.is_none());
                    let observe_start =
                        session.is_some() && self.stage == Stage::Ready && !self.outcome_pending();
                    self.subagents
                        .step(observe_start, update, live, session, questions)
                } else {
                    None
                };
                if let Some(child) = child {
                    events.extend(child);
                    if live
                        && update["toolCallId"]
                            .as_str()
                            .and_then(|call| self.subagents.owner(call))
                            .is_some_and(|owner| self.subagents.is_live(owner))
                    {
                        self.at_work(&mut events);
                    }
                } else {
                    // Only an actual new parent call can establish this
                    // turn. Earlier calls and child work can continue here.
                    let new_parent_call = live
                        && update["sessionUpdate"] == "tool_call"
                        && update["toolCallId"]
                            .as_str()
                            .is_some_and(|id| !id.is_empty() && !self.calls.contains(id));
                    if self.profile.subagents {
                        if new_parent_call {
                            // It may give a finished subagent more work.
                            self.subagents.stir();
                        }
                        events.extend(self.subagents.invoked(update, live));
                    }
                    // A response that wrote nothing, and whose usage was not
                    // taken for its own, still began: its call shows it, after
                    // what it read.
                    if live && new_parent_call && self.generating && !self.responding {
                        self.read_steered(&mut events);
                    }
                    let questions = self
                        .antigravity_records
                        .as_ref()
                        .zip(self.session.as_deref());
                    let waited = self.calls.foreground_live();
                    if let Some((id, content)) = self.calls.merge(true, update, questions) {
                        self.segment = None;
                        events.push(Event::Item(tool_item(id, content)));
                    }
                    // Antigravity runs the calls a model response made once
                    // the response has ended, and begins the next response
                    // once those it waits on finish, though that may not
                    // show for a while. Words after the call belong to the
                    // next response, whatever ID they carry.
                    if live && new_parent_call {
                        self.response_ended();
                        self.response_message = None;
                    }
                    if live && (waited || new_parent_call) && !self.calls.foreground_live() {
                        self.generating = true;
                    }
                    if new_parent_call {
                        self.observe_prompt_work(&mut step.events);
                    }
                    // A background command's own progress is not the agent
                    // at work; its end, or any other step, is.
                    if live && !self.calls.only_background_live() {
                        self.at_work(&mut events);
                    }
                }
            }
            "plan" => events.push(Event::Plan {
                steps: update["entries"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .take(MAX_PLAN_STEPS)
                    .filter_map(|entry| {
                        Some(PlanStep {
                            text: entry["content"].as_str()?.to_owned(),
                            status: match entry["status"].as_str() {
                                Some("in_progress") => PlanState::Active,
                                Some("completed") => PlanState::Done,
                                _ => PlanState::Pending,
                            },
                        })
                    })
                    .collect(),
            }),
            "available_commands_update" => {
                let skills;
                (self.commands, skills) =
                    catalog(self.profile.commands, &update["availableCommands"]);
                events.push(Event::Commands(self.commands.clone()));
                events.push(Event::Skills(skills));
                if self.stage == Stage::Ready {
                    events.push(self.capabilities());
                }
            }
            "current_mode_update" => {
                if let Some(mode) = update["currentModeId"].as_str() {
                    self.config.mode_changed(mode);
                    let mode = self.shown_mode(mode);
                    events.push(Event::PermissionMode(Some(mode.clone())));
                    self.save_antigravity_mode(&mode, step);
                }
            }
            "config_option_update" => {
                if let Some(options) = update["configOptions"].as_array() {
                    self.config.learn_options(options);
                    self.config.retain_models(self.profile.offers_model);
                    let mut changed = Step::default();
                    self.configuration_changed(&mut changed, true);
                    self.save_current_antigravity_mode(&mut changed);
                    events.extend(changed.events);
                }
            }
            "session_info_update" => {
                if let Some(title) = title_text(&update["title"]) {
                    // An agent that publishes title changes live needs no
                    // listing, and an outstanding list may be older.
                    self.list_titles = false;
                    self.discard_title_request();
                    self.set_title(title, &mut events);
                }
            }
            "usage_update" => {
                if let (Some(used), Some(size)) = (update["used"].as_u64(), update["size"].as_u64())
                {
                    self.usage.context_tokens = used;
                    self.usage.context_limit = size;
                    if update["cost"]["currency"] == "USD"
                        && let Some(amount) = update["cost"]["amount"]
                            .as_f64()
                            .filter(|amount| amount.is_finite() && *amount >= 0.0)
                    {
                        self.usage.cost_microusd = Some((amount * 1_000_000.0) as u64);
                    }
                    events.push(Event::Usage(self.usage.clone()));
                }
                // A model response ended: what it left running runs on in
                // the background, and may be all the turn waits for.
                if live {
                    // Commands the agent went on from run in the background:
                    // a response began as it stopped waiting on them.
                    let waited = self.calls.foreground_live();
                    self.went_on();
                    let began = self.generating || (waited && !self.calls.foreground_live());
                    // Subagents working while the agent waits on no call of
                    // its own, and has written nothing since, may report
                    // their usage here: it is not known whether Antigravity
                    // sends theirs on the parent's session. That says
                    // nothing of the parent's response.
                    let child_may_report = self.subagents.working() && !waited && !self.responding;
                    if !child_may_report {
                        // One that wrote nothing, only calling tools, began
                        // after a steer sent while none was under way, and
                        // read it. Usage while the agent waits on its tools,
                        // such as a subagent's, says nothing of a response.
                        if began && !self.responding {
                            self.read_steered(&mut events);
                        }
                        self.response_ended();
                    }
                    self.awaits_background(&mut events);
                }
            }
            // A kind from a later protocol revision, or an agent's own
            // extension, says nothing this client can show.
            _ => {}
        }
        match &mut self.replay {
            // A replay into a transcript that already shows it adds only
            // what the session says of itself now.
            Some(_) if self.resumed_in_place => step.events.extend(
                events
                    .into_iter()
                    .filter(|event| matches!(event, Event::Commands(_) | Event::Session { .. })),
            ),
            Some(replay) => step
                .events
                .extend(events.into_iter().filter_map(|event| replay.absorb(event))),
            None => step.events.extend(events),
        }
    }

    fn chunk(&mut self, role: Role, voice: Voice, update: &Value, events: &mut Vec<Event>) {
        let content = &update["content"];
        // A file the reader sent reads as that file, as an image does.
        if role == Role::User
            && content["type"] == "resource_link"
            && let Some(path) = content["uri"]
                .as_str()
                .and_then(prompt::uri_path)
                .filter(|path| path.starts_with('/'))
        {
            let id = self.item_id();
            events.push(Event::Item(super::file_references::item(id, path, None)));
            return;
        }
        let delta = match content["type"].as_str() {
            Some("text") => content["text"].as_str().map(str::to_owned),
            Some("resource_link") => content["uri"]
                .as_str()
                .map(|uri| prompt::uri_path(uri).unwrap_or_else(|| uri.to_owned())),
            Some("resource") => content["resource"]["text"].as_str().map(str::to_owned),
            Some("image") => {
                let (Some(mime), Some(data)) =
                    (content["mimeType"].as_str(), content["data"].as_str())
                else {
                    return;
                };
                let path = format!("data:{mime};base64,{data}");
                if path.len() > chat::MAX_INLINE_IMAGE_URL_BYTES || !mime.starts_with("image/") {
                    return;
                }
                // An image interrupts an agent's text, but belongs to the
                // reader's message it came with.
                if role != Role::User {
                    self.segment = None;
                }
                let id = self.item_id();
                events.push(Event::Item(Item {
                    started_at: None,
                    id,
                    role,
                    content: ItemContent::Image {
                        path,
                        description: "Image".into(),
                        reference: None,
                    },
                    at: None,
                }));
                return;
            }
            _ => None,
        };
        let Some(delta) = delta.filter(|delta| !delta.is_empty()) else {
            return;
        };
        let message = update["messageId"].as_str().map(str::to_owned);
        let continues = self.segment.as_ref().is_some_and(|segment| {
            segment.role == role
                && segment.voice == voice
                && (message.is_none() || segment.message == message)
        });
        if !continues {
            let base = message.as_ref().map(|message| {
                format!(
                    "acp-{}:{message}",
                    match (role, voice) {
                        (Role::User, _) => "user",
                        (_, Voice::Reasoning | Voice::Narration) => "thought",
                        _ => "message",
                    }
                )
            });
            let id = match base {
                Some(base)
                    if self.segment_ids.len() < MAX_SEGMENT_IDS
                        || self.segment_ids.contains_key(&base) =>
                {
                    let opened = self.segment_ids.entry(base.clone()).or_default();
                    *opened += 1;
                    match *opened {
                        1 => base,
                        n => format!("{base}:{n}"),
                    }
                }
                // Past the bound, a message is told apart by its order alone.
                _ => self.item_id(),
            };
            self.segment = Some(Segment {
                role,
                voice,
                message,
                id,
            });
        }
        let id = self
            .segment
            .as_ref()
            .map(|segment| segment.id.clone())
            .unwrap_or_default();
        // ACP never closes a message with a whole item. The first chunk
        // opens it as one, so the transcript holds an authoritative start
        // that later chunks extend and Copy can read; a bare delta with no
        // such start is only a suffix the store won't offer to copy. The
        // reader's own message stays a delta stream for history replay.
        // A delta carries no phase, so the opening item is also what says
        // narration is narration, live and replayed alike.
        events.push(if continues || role == Role::User {
            Event::TextDelta {
                id,
                role,
                thinking: voice == Voice::Reasoning,
                delta,
            }
        } else {
            Event::Item(Item {
                id,
                role,
                content: ItemContent::Text {
                    text: delta,
                    thinking: voice == Voice::Reasoning,
                    phase: match voice {
                        Voice::Narration => chat::Phase::Commentary,
                        Voice::Message | Voice::Reasoning => chat::Phase::Final,
                    },
                },
                started_at: None,
                at: None,
            })
        });
    }
}

/// What an agent lists in `available_commands_update`, its own commands
/// apart from its skills (see [`Profile::commands`]).
fn catalog(own: &[&str], listed: &Value) -> (Vec<SlashCommand>, Vec<chat::Skill>) {
    let mut commands: Vec<SlashCommand> = Vec::new();
    let mut skills = Vec::new();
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
        } else {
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

impl Acp {
    /// The reader's message as the agent takes it and the transcript shows it.
    fn prompt(
        &mut self,
        text: &str,
        attachments: &[chat::Attachment],
    ) -> Result<prompt::Prompt, String> {
        let mut next = 0;
        let base = self.next_item;
        let prompt = prompt::build(
            text,
            attachments,
            self.images == Some(true),
            self.profile.max_image_bytes,
            &mut || {
                next += 1;
                format!("acp:{}", base + next)
            },
        )?;
        self.next_item += next;
        Ok(prompt)
    }

    fn dispatch_command(&mut self, command: Command) -> Result<Step, String> {
        let label = self.profile.label;
        match command {
            Command::Prompt {
                text,
                attachments,
                mode,
            } => {
                if self.stage != Stage::Ready {
                    self.accepts_turn()?;
                }
                // A message written for a running turn that has just ended
                // starts the next one.
                let mode = match (&self.turn, mode) {
                    (None, _) => PromptMode::Send,
                    (Some(turn), PromptMode::Steer) if turn.phase == TurnPhase::Cancelling => {
                        return Err(format!(
                            "{label} is stopping this turn; send the message once it has stopped."
                        ));
                    }
                    (Some(_), PromptMode::Steer) if !self.profile.steers => {
                        return Err(format!(
                            "{label} cannot take a message mid-turn; queue it for the next turn."
                        ));
                    }
                    // Steered into a turn that answers a correlated run, it
                    // would change the reply the run's caller waits for; it
                    // waits for the next turn instead.
                    (Some(turn), PromptMode::Steer) if turn.run.is_some() => PromptMode::Queue,
                    (Some(_), mode) => mode,
                };
                if mode == PromptMode::Send {
                    self.accepts_turn()?;
                }
                let prompt = self.prompt(&text, &attachments)?;
                let step = match mode {
                    // What a stop or a refusal held in the queue was written
                    // first, so it goes first, in the same prompt.
                    PromptMode::Send => {
                        let mut step = Step::default();
                        let (mut blocks, mut items) =
                            self.take_queued(&mut step).unwrap_or_default();
                        blocks.extend(prompt.blocks);
                        items.extend(prompt.items);
                        self.begin_turn(blocks, items, &mut step);
                        step
                    }
                    PromptMode::Queue => {
                        self.queue(text, attachments, prompt.blocks, prompt.items)?
                    }
                    PromptMode::Steer => {
                        let message =
                            self.waiting_message(text, attachments, prompt.blocks, prompt.items)?;
                        let mut step = Step::default();
                        self.steer(vec![message], false, &mut step);
                        step
                    }
                };
                Ok(step)
            }
            Command::Slash { command } => {
                let text = command.trim();
                let text = if text.starts_with('/') {
                    text.to_owned()
                } else {
                    format!("/{text}")
                };
                let id = self.item_id();
                let step = self.start_turn(
                    vec![json!({"type": "text", "text": text})],
                    vec![Item {
                        started_at: None,
                        id,
                        role: Role::User,
                        content: ItemContent::Text {
                            text,
                            thinking: false,
                            phase: chat::Phase::Final,
                        },
                        at: None,
                    }],
                )?;
                if let Some(turn) = &mut self.turn {
                    turn.command = true;
                }
                Ok(step)
            }
            Command::Compact if self.compacts() => self.command(Command::Slash {
                command: "/compact".into(),
            }),
            Command::Compact => Err(format!(
                "{label} does not offer a way to compact this conversation."
            )),
            Command::Interrupt => {
                let mut step = Step::default();
                let Some(turn) = self
                    .turn
                    .as_mut()
                    .filter(|turn| turn.phase != TurnPhase::Cancelling)
                else {
                    return Ok(step);
                };
                turn.phase = TurnPhase::Cancelling;
                step.writes.push(rpc::notification(
                    "session/cancel",
                    json!({"sessionId": self.session.as_deref().unwrap_or_default()}),
                ));
                self.cancel_requests(
                    "Stopped before it was answered",
                    self.profile.cancel_stops_background,
                    &mut step,
                );
                step.events.push(self.activity.status(chat::TURN_STOPPING));
                Ok(step)
            }
            Command::Answer {
                request_id,
                action,
                answers,
            } => {
                let permission = self
                    .permissions
                    .get(&request_id)
                    .ok_or("This request is no longer pending.")?;
                let (result, record) = match &permission.asks {
                    Asks::Approval(options) => {
                        let outcome = if options.iter().any(|(option, _)| *option == action) {
                            json!({"outcome": "selected", "optionId": action})
                        } else if action == "cancel" {
                            json!({"outcome": "cancelled"})
                        } else {
                            return Err(format!("{label} did not offer that choice."));
                        };
                        (json!({"outcome": outcome}), None)
                    }
                    Asks::Form { form, .. } => match (action.as_str(), form) {
                        ("accept", Some(form)) => {
                            let content = form.content(&answers)?;
                            let record = permission.asks.record(Outcome::Answered(&content));
                            (json!({"action": "accept", "content": content}), record)
                        }
                        ("decline" | "cancel", _) => (
                            json!({"action": action}),
                            permission
                                .asks
                                .record(Outcome::Unanswered("Skipped without answering")),
                        ),
                        _ => return Err(format!("{label} did not offer that choice.")),
                    },
                };
                let declined = self.answer_declines(&request_id, &action);
                let permission = self.permissions.remove(&request_id).unwrap();
                let mut step = Step::default();
                // A call refused is over, whether or not the agent says so.
                if declined && matches!(permission.asks, Asks::Approval(_)) {
                    self.declined(&permission.call, ToolStatus::Denied, &mut step.events);
                    self.settle_background_request(
                        &permission,
                        ToolStatus::Denied,
                        &mut step.events,
                    );
                }
                // The question goes with its card; its call keeps what was
                // asked and answered.
                if let Some(record) = record {
                    self.record(&permission, record, &mut step.events);
                }
                step.writes.push(rpc::result(&permission.rpc, result));
                step.events.push(Event::RequestResolved { id: request_id });
                self.released([permission], &mut step.events);
                if self.permissions.is_empty() {
                    step.events.push(Event::Waiting(false));
                }
                Ok(step)
            }
            Command::SetModel { model, reasoning } => {
                if self.stage != Stage::Ready {
                    return Err(format!("{label} is still starting its conversation."));
                }
                if !self.config.offers_model(&model) {
                    return Err(format!("{label} does not offer the model {model:?}."));
                }
                if self.first_model_pending() {
                    return Err(format!("{label} is still applying the first model choice."));
                }
                if self.choosing_first_model() {
                    if !self.setting_in_flight
                        && self.confirm_current_first_selection(&model, reasoning.as_deref())
                    {
                        return Ok(Step::default());
                    }
                    self.first_model_deadline = Some(Instant::now() + FIRST_MODEL_SETTINGS_TIMEOUT);
                }
                self.settings.push_back(Setting::Model { model, reasoning });
                let mut step = Step::default();
                self.advance_settings(&mut step);
                Ok(step)
            }
            Command::SetPermissionMode { mode } => {
                if self.stage != Stage::Ready {
                    return Err(format!("{label} is still starting its conversation."));
                }
                let mut step = Step::default();
                // Antigravity takes bypass only as a switch of its process:
                // crossing it starts the conversation again in a new one,
                // once the running one is idle.
                if (mode == BYPASS) != self.bypass {
                    if !self.restarts() {
                        return Err(if self.bypass {
                            format!(
                                "{label} was started to approve every action itself and can't be put back to asking. Start a new conversation to change that."
                            )
                        } else {
                            format!("{label} does not offer the mode {mode:?}.")
                        });
                    }
                    if mode != BYPASS
                        && !self
                            .profile
                            .modes
                            .iter()
                            .any(|(_, meaning)| *meaning == mode)
                    {
                        return Err(format!("{label} does not offer the mode {mode:?}."));
                    }
                    // The new process records the choice once it confirms it.
                    self.restart_to = Some(mode);
                    if self.restart_waits() {
                        step.events.extend(self.restart_status());
                    }
                    return Ok(step);
                }
                // Choosing the side the process is on withdraws a change
                // still waiting for the turn to end.
                let withdrawn = self.restart_to.take().is_some();
                if withdrawn {
                    step.events
                        .push(self.activity.status(if self.activity.is_busy() {
                            "Working"
                        } else {
                            "Ready"
                        }));
                }
                self.chosen_mode = Some(mode.clone());
                if self.bypass {
                    return Ok(step);
                }
                let own = self.profile.own_mode(&mode).to_owned();
                if !self.config.offers_mode(&own) {
                    return Err(format!("{label} does not offer the mode {mode:?}."));
                }
                self.settings.push_back(Setting::Mode(own));
                self.advance_settings(&mut step);
                Ok(step)
            }
            Command::Refresh => Ok(Step::default()),
            Command::DismissPermissionDenial { tool_use_id } => Ok(Step {
                events: vec![Event::PermissionDenialDismissed { tool_use_id }],
                ..Step::default()
            }),
            Command::LoadEarlier => Err(format!(
                "{label} loads a resumed conversation completely when it opens."
            )),
            // ACP has no request for a question beside the conversation.
            Command::SideQuestion(_) => Err(format!("{label} doesn't support side questions.")),
            Command::StopScheduled(_)
            | Command::RunMissed(_)
            | Command::ShowSchedule(_)
            | Command::RunScheduled { .. } => Err(crate::chat::SCHEDULE_UNOWNED.into()),
            Command::LoadLater => Err("Newer history is served by the transcript cache".into()),
            Command::Seek { .. } => {
                Err("History positions are served by the transcript cache".into())
            }
            Command::ReadTextCopy { .. } => {
                Err("Text copies are served by the transcript cache".into())
            }
            Command::LoadFileChanges { .. } | Command::LoadFileChangePatches { .. } => {
                Err("File changes are served by the transcript cache".into())
            }
            Command::ResumeAfterLogin { .. } if !self.profile.rereads_sign_in => Err(format!(
                "Signing in again is not yet available for {label} chats."
            )),
            Command::ResumeAfterLogin { failure, expected } => {
                if self.stage != Stage::Ready || self.activity.is_busy() {
                    return Err("Finish the active turn before resuming".into());
                }
                if !failure.starts_with(SIGN_IN_PREFIX) {
                    return Err("This conversation has no recognized sign-in failure".into());
                }
                if chat::sign_in_needs_update(crate::agent::Provider::Antigravity, &failure) {
                    return Err("Update Antigravity before resuming this conversation".into());
                }
                if self.antigravity_login_version().is_none() {
                    return Err("The running Antigravity version could not be verified".into());
                }
                if expected.is_some_and(|identity| {
                    identity.email.is_some()
                        || identity.organization.is_some()
                        || identity.disputed_by.is_some()
                }) {
                    return Err("Antigravity does not report which login opened its session".into());
                }
                // The runtime checks the exact launch account before clearing the failure.
                Ok(Step::default())
            }
            Command::StopSubagent { .. } => Err(format!("{label} cannot stop a single subagent.")),
            Command::SetFastMode { .. } => Err(format!("{label} has no fast mode.")),
            Command::SetInterruptMode { .. } => Err(format!("{label} stops a turn only one way.")),
            Command::RemoveQueued { id } => {
                // Queued by an earlier process of the agent, it went with it.
                if !self.queued_here(&id) {
                    return Err(format!("That message is no longer queued with {label}."));
                }
                let mut step = Step::default();
                let position = self
                    .queued
                    .iter()
                    .position(|queued| queued.input.preview.id == id);
                if let Some(position) = position {
                    self.queued.remove(position);
                }
                // One already sent has left the queue without being removed.
                step.events.push(Event::QueueRemoval(chat::QueueRemoval {
                    id,
                    removed: position.is_some(),
                }));
                self.queue_changed(&mut step);
                Ok(step)
            }
            Command::SendQueuedNow => {
                let mut step = Step::default();
                match &self.turn {
                    // Held by a stop or a refusal, what is queued starts a
                    // turn of its own.
                    None => {
                        self.accepts_turn()?;
                        if let Some((blocks, items)) = self.take_queued(&mut step) {
                            self.begin_turn(blocks, items, &mut step);
                        }
                    }
                    Some(turn) if turn.phase == TurnPhase::Cancelling => {
                        return Err(format!(
                            "{label} is stopping this turn; send them once it has stopped."
                        ));
                    }
                    Some(_) if !self.profile.steers => {
                        return Err(format!("{label} cannot take a message mid-turn."));
                    }
                    Some(turn) if turn.run.is_some() => {
                        return Err(RUN_TURN_REFUSAL.into());
                    }
                    Some(_) => {
                        if !self.queued.is_empty() {
                            let queued = std::mem::take(&mut self.queued);
                            self.steer(queued, false, &mut step);
                        }
                    }
                }
                Ok(step)
            }
            Command::StartQueued { id } => {
                if self
                    .steered
                    .iter()
                    .any(|steered| steered.message.input.preview.id == id)
                {
                    return Err(format!(
                        "{label} already has that message; it reads it at its next step."
                    ));
                }
                let position = self
                    .queued
                    .iter()
                    .position(|queued| queued.input.preview.id == id)
                    .ok_or_else(|| format!("That message is no longer queued with {label}."))?;
                let between = self.turn.is_none();
                if between {
                    self.accepts_turn()?;
                }
                let mut step = Step::default();
                let queued = self.queued.remove(position);
                if between {
                    // Between turns, as a stop or a refusal leaves them, it
                    // starts the next turn, and the rest follow it.
                    self.queue_changed(&mut step);
                    self.begin_turn(queued.blocks, queued.items, &mut step);
                } else {
                    // During one, it goes first when the turn ends.
                    self.queued.insert(0, queued);
                    self.queue_changed(&mut step);
                }
                Ok(step)
            }
            Command::ListBranches | Command::Branch { .. } => {
                Err(format!("{label} cannot branch a conversation."))
            }
            Command::RefreshPermissions | Command::UpdatePermissionSettings { .. } => {
                Err("Permission rule settings are available for Claude sessions".into())
            }
        }
    }
}

impl Adapter for Acp {
    fn expendable_write(&self, frame: &Value) -> bool {
        frame["method"] == "session/list"
            && frame["id"]
                .as_u64()
                .and_then(|id| self.pending.get(&id))
                .is_some_and(|request| matches!(request, Pending::ListTitle { .. }))
    }

    fn antigravity_transcript_home(&self) -> Option<AntigravityTranscriptHome> {
        self.antigravity_records
            .as_ref()
            .map(|records| records.pinned_home())
    }

    fn antigravity_startup_policy(&self) -> Option<antigravity::StartupPermissionPolicy> {
        self.antigravity_startup_policy.clone()
    }

    fn stopped_antigravity_policy(&self) -> Option<antigravity::StartupPermissionPolicy> {
        let mut policy = self.antigravity_startup_policy.clone()?;
        if let Some(mode) = self.antigravity_authorized_mode.as_ref() {
            if !self.bypass
                && self
                    .config
                    .current_mode()
                    .map(|mode| self.shown_mode(mode))
                    .as_ref()
                    != Some(mode)
            {
                return None;
            }
            policy.mode.clone_from(mode);
        }
        Some(policy)
    }

    fn delegation_restriction(&self) -> Option<crate::agent_execution::permission::Restriction> {
        self.permission_settings
            .as_ref()
            .and_then(|settings| settings.delegation_restriction)
            .or(self.bypass_restriction)
    }

    fn interrupt_interactive_turn(&mut self) -> Result<Step, String> {
        // ACP's queue lives here. A successor prompt cannot reach the
        // provider before this actor processes the current turn's result.
        self.command(Command::Interrupt)
    }

    fn queued_turn_pending(&self) -> bool {
        self.queued_turn_reserved
    }

    fn defer_queued_turn(&mut self) {
        debug_assert!(self.queued_turn_pending());
        self.queued_turn_reserved = false;
        self.activity.set_reserved(false);
    }

    fn prepare_queued_turn(&mut self) -> Result<Step, String> {
        if !self.queued_turn_pending() || self.queued.is_empty() {
            return Err("ACP has no reserved queued turn to prepare".into());
        }
        // Only this transition can consume the queue's admission reservation.
        self.check_turn_admission(self.activity.turn_is_busy())?;
        let (mut blocks, mut items) = (Vec::new(), Vec::new());
        let mut staged = StagedQueue {
            inputs: Vec::with_capacity(self.queued.len()),
            bytes: 0,
        };
        for queued in std::mem::take(&mut self.queued) {
            blocks.extend(queued.blocks);
            items.extend(queued.items);
            staged.inputs.push(queued.input);
            staged.bytes += queued.bytes;
        }
        self.queued_turn_reserved = false;

        let mut step = Step::default();
        self.queue_changed(&mut step);
        let request = self.begin_turn(blocks, items, &mut step);
        self.staged_queue.insert(request, staged);
        self.refresh_title(MAX_TURN_TITLE_LIST_PAGES, &mut step);
        Ok(step)
    }

    fn queued_turn_written(&mut self, request: u64) {
        self.staged_queue.remove(&request);
    }

    fn recovery_queue(&self) -> Option<Vec<chat::QueuedMessage>> {
        Some(
            self.staged_queue
                .values()
                .flat_map(|staged| &staged.inputs)
                .map(QueuedInput::recovery)
                // What the agent had yet to read went with it, held as a
                // stop would leave it.
                .chain(self.listed_steers().map(|steered| chat::QueuedMessage {
                    delivery: chat::QueueDelivery::NextTurn,
                    ..steered.message.input.recovery()
                }))
                .chain(self.queued.iter().map(|queued| queued.input.recovery()))
                .collect(),
        )
    }

    fn initialize(&mut self) -> Result<Step, String> {
        let (_, frame) = self.request(
            "initialize",
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                // The agent works with its own tools; it asks cagents only
                // to approve what its permission mode leaves to the reader.
                "clientCapabilities": {
                    "fs": {"readTextFile": false, "writeTextFile": false},
                    "terminal": false,
                    // Without forms, Antigravity 1.5.20 writes its questions
                    // into the chat as numbered prose and ends the turn.
                    "elicitation": {"form": {}},
                },
                "clientInfo": {
                    "name": "cagents",
                    "title": "cagents",
                    "version": crate::build_version::PRODUCT,
                },
            }),
            Pending::Initialize,
        );
        Ok(Step {
            writes: vec![frame],
            events: vec![
                self.activity.status("Starting"),
                // A new process starts with nothing queued: what an earlier
                // one held went with it.
                Event::QueueChanged(Vec::new()),
            ],
            ..Step::default()
        })
    }

    fn initialization_pending(&self) -> bool {
        !matches!(self.stage, Stage::Ready | Stage::Failed)
    }

    fn antigravity_login_version(&self) -> Option<&str> {
        self.profile.rereads_sign_in.then_some(())?;
        self.agent_version.as_deref()
    }

    fn first_model_pending(&self) -> bool {
        self.first_model_deadline.is_some()
    }

    fn metadata_wake(&self) -> Option<MetadataWake<'_>> {
        self.first_model_deadline.map(MetadataWake::retry)
    }

    fn refresh_metadata(&mut self) -> Option<Step> {
        self.first_model_deadline
            .filter(|at| *at <= Instant::now())?;
        let mut step = Step::default();
        // A late reply could apply the settings after a prompt. Retire the
        // session so the draft can retry with a fresh one.
        self.fail_settings(
            format!(
                "{} did not confirm the first message's model settings in time.",
                self.profile.label
            ),
            &mut step,
        );
        Some(step)
    }

    fn can_reopen_after_idle_retirement(&self) -> bool {
        self.load_session && self.stopped_antigravity_policy().is_some()
    }

    fn control_pending(&self) -> bool {
        self.setting_in_flight
            || !self.settings.is_empty()
            || self.restart_to.is_some()
            || self
                .pending
                .values()
                .any(|pending| !matches!(pending, Pending::ListTitle { .. }))
    }

    fn outcome_pending(&self) -> bool {
        self.turn
            .as_ref()
            .is_some_and(|turn| turn.phase == TurnPhase::Cancelling)
    }

    fn observation_deadline(&self) -> Option<Instant> {
        self.subagents.next_look()
    }

    fn observe(&mut self, now: Instant) -> Option<Step> {
        let mut events = self.subagents.look(now, self.session.as_deref());
        if !events.is_empty() {
            // The last subagent at work may have finished, leaving the turn
            // waiting only on background commands.
            self.awaits_background(&mut events);
        }
        (!events.is_empty()).then(|| Step {
            events,
            ..Step::default()
        })
    }

    fn answer_declines(&self, request_id: &str, action: &str) -> bool {
        // The same reading of the action as answering it: an offered option
        // by its kind, and otherwise the request cancelled.
        self.permissions
            .get(request_id)
            .is_some_and(|permission| match &permission.asks {
                Asks::Approval(options) => {
                    match options.iter().find(|(option, _)| option == action) {
                        Some((_, kind)) => kind.starts_with("reject"),
                        None => action == "cancel",
                    }
                }
                // Skipping a form refuses nothing the agent would do; it
                // goes on without the answers.
                Asks::Form { .. } => matches!(action, "decline" | "cancel"),
            })
    }

    fn answer_lasts(&self, request_id: &str, action: &str) -> bool {
        // An option remembered from now on, either way, by its kind.
        self.permissions
            .get(request_id)
            .is_some_and(|permission| match &permission.asks {
                Asks::Approval(options) => options
                    .iter()
                    .any(|(option, kind)| option == action && kind.ends_with("_always")),
                Asks::Form { .. } => false,
            })
    }

    fn plain_answer(
        &self,
        request: &crate::chat::Request,
        action: &str,
    ) -> Option<crate::chat::PlainAnswer> {
        use crate::chat::PlainAnswer;
        // An agent's option IDs are its own; their kinds say what they give.
        let permission = self.permissions.get(&request.id)?;
        let reading = match &permission.asks {
            Asks::Approval(options) => {
                let (_, kind) = options.iter().find(|(option, _)| option == action)?;
                match kind.as_str() {
                    "allow_once" => PlainAnswer::Allow,
                    "reject_once" => PlainAnswer::Refuse,
                    _ => return None,
                }
            }
            Asks::Form { .. } => match action {
                "accept" => PlainAnswer::Allow,
                "decline" => PlainAnswer::Refuse,
                _ => return None,
            },
        };
        request.answers_alone(action).then_some(reading)
    }

    fn command_for_run(
        &mut self,
        run: crate::model::RunId,
        command: Command,
    ) -> Result<Step, String> {
        if !matches!(
            &command,
            Command::Prompt {
                mode: PromptMode::Send,
                ..
            }
        ) {
            return Err(format!(
                "A correlated {} run requires one idle direct prompt",
                self.profile.label
            ));
        }
        // A prompt sent now takes what the reader's queue holds with it;
        // the run must not answer for messages the reader never sent it.
        if !self.queued.is_empty() {
            return Err(format!(
                "{} has the reader's queued messages to send first",
                self.profile.label
            ));
        }
        self.require_first_run_mode()?;
        let mut step = self.command(command)?;
        let turn = self
            .turn
            .as_mut()
            .ok_or("The prompt did not start a turn")?;
        turn.run = Some(run);
        step.events.insert(
            0,
            RunActivity::Started {
                key: turn.key.clone(),
            }
            .event(run),
        );
        // While it answers the run, the turn takes nothing steered into it.
        step.events.push(self.capabilities());
        Ok(step)
    }

    fn command(&mut self, command: Command) -> Result<Step, String> {
        let mut step = self.dispatch_command(command)?;
        self.annotate_restart(&mut step);
        Ok(step)
    }

    fn tracked_compaction(&mut self) -> Result<Step, String> {
        let step = self.command(Command::Compact)?;
        self.tracked_compaction = self
            .turn
            .as_ref()
            .and_then(|turn| turn.requests.first().copied());
        Ok(step)
    }

    fn compaction_pending(&self) -> bool {
        self.tracked_compaction.is_some()
    }

    /// A steer starts a `session/prompt` the agent answers in the running
    /// turn, once the agent has taken that turn up. A turn answering a
    /// correlated run, being stopped, or running a slash command such as
    /// `/compact` takes none.
    /// It waits for the agent to read it, or to let it go, before the
    /// courier counts it delivered, and the turn takes one at a time.
    fn courier_steers(&self) -> bool {
        self.profile.steers
            && self.activity.turn_started()
            && self.turn.as_ref().is_some_and(|turn| {
                turn.run.is_none() && turn.phase != TurnPhase::Cancelling && !turn.command
            })
            && self.courier_steer.is_none()
            && !self.courier_steer_pending()
    }

    fn courier_steer(&mut self, command: Command) -> Result<Step, String> {
        let Command::Prompt {
            text,
            attachments,
            mode: PromptMode::Steer,
        } = command
        else {
            return Err("The courier steers only a prompt".into());
        };
        let label = self.profile.label;
        if !self.courier_steers() {
            return Err(format!("{label} is not taking messages into this turn"));
        }
        let prompt = self.prompt(&text, &attachments)?;
        let message = self.message(text, attachments, prompt.blocks, prompt.items);
        let mut step = Step::default();
        self.steer(vec![message], true, &mut step);
        Ok(step)
    }

    /// Until the agent reads the message, or lets it go unread.
    fn courier_steer_pending(&self) -> bool {
        self.steered.iter().any(|steered| steered.courier)
    }

    fn take_courier_steer(&mut self) -> Option<Result<(), crate::chat::runtime::Rejection>> {
        self.courier_steer.take()
    }

    /// An agent that exits forgets what it had yet to read, and showed
    /// each response that began.
    fn courier_steer_unrun_at_close(&self) -> bool {
        self.courier_steer_pending()
    }

    fn receive(&mut self, frame: Value) -> Result<Step, String> {
        let mut step = Step::default();
        let run = self
            .turn
            .as_ref()
            .and_then(|turn| turn.run)
            .filter(|_| self.replay.is_none());
        let mut scoped = false;
        match rpc::classify(&frame) {
            rpc::Frame::Request { id, method, params } => match method {
                "session/request_permission"
                    if self.session.is_some()
                        && params["sessionId"].as_str() == self.session.as_deref() =>
                {
                    scoped = true;
                    self.permission(id, params, &mut step);
                }
                "elicitation/create"
                    if self.session.is_some()
                        && params["sessionId"].as_str() == self.session.as_deref() =>
                {
                    scoped = true;
                    self.elicitation(id, params, &mut step);
                }
                "session/request_permission" | "elicitation/create" => step.writes.push(
                    rpc::error(id, rpc::INVALID_PARAMS, "cagents has no such session"),
                ),
                // Files and terminals were not offered, and anything newer
                // is not known; the agent hears so rather than waiting.
                _ => step.writes.push(rpc::error(
                    id,
                    rpc::METHOD_NOT_FOUND,
                    &format!("cagents does not provide {method}"),
                )),
            },
            rpc::Frame::Notification {
                method: "session/update",
                params,
            } if self.session.is_some()
                && params["sessionId"].as_str() == self.session.as_deref() =>
            {
                scoped = true;
                self.update(params, &mut step);
            }
            rpc::Frame::Notification {
                method: "$/cancel_request",
                params,
            } => self.withdrawn(&params["requestId"], &mut step),
            rpc::Frame::Notification { .. } | rpc::Frame::Other => {}
            rpc::Frame::Response { id: None, .. } => {}
            rpc::Frame::Response {
                id: Some(id),
                outcome,
            } => {
                scoped = self
                    .turn
                    .as_ref()
                    .is_some_and(|turn| turn.requests.contains(&id));
                self.respond(id, outcome, &mut step);
            }
        }
        if scoped && let Some(run) = run {
            RunActivity::Scope.publish(run, &mut step.events);
        }
        self.annotate_restart(&mut step);
        Ok(step)
    }

    fn take_restart(&mut self) -> Option<Result<super::ProviderRestart, String>> {
        if self.restart_to.is_none() || self.restart_waits() {
            return None;
        }
        let target = self.restart_to.take()?;
        let restarted = self.restarted(&target);
        if restarted.is_err() && !self.queued.is_empty() {
            // The turn this change waited on held the queue back for it.
            self.activity.set_reserved(true);
            self.queued_turn_reserved = true;
        }
        Some(restarted)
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
pub(crate) static TEST_PROFILE: Profile = Profile {
    label: "Fake ACP agent",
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
    thoughts_narrate: false,
    commands: &["compact"],
    skill_reach: SkillReach::Leading,
};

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
