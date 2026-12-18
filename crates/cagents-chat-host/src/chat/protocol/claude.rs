//! Claude Code's bidirectional stream-json protocol (not terminal output).
//! Wire reference: anthropics/claude-agent-sdk-python, _internal/query.py,
//! _internal/transport/subprocess_cli.py and types.py; matched SDK 0.3.236.
//! https://unpkg.com/@anthropic-ai/claude-agent-sdk@0.3.236/sdk.d.ts
use super::{Adapter, EmbeddedFrame, ProcessSpec, QueuedInput, Step};
use crate::account::{self, LiveReport};
use crate::agent::Provider;
use crate::agent::claude::attribution::{launch_attribution_argument, managed_attribution};
use crate::agent::claude::{element, model_only_note, stop_record, without_preface};
use crate::chat;
use crate::chat::activity::{ParentActivity, RunActivity, TurnBoundary, TurnStart};
use crate::chat::{
    AgentAddress, Answer, Attachment, Capabilities, Choice, Command, CommandAction, DeliveryKind,
    Event, Field, Item, ItemContent, Launch, Model, Phase, PromptMode, Request, Role, Skill,
    SkillReach, SlashCommand, ToolStatus, Usage, clock_label,
};
use crate::fs_watch::{FileWatch, FileWatches};
use base64::Engine as _;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs::File,
    io::{Read, Seek, SeekFrom},
    os::fd::AsFd,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime},
};
use stop_markers::Receipt as StopReceipt;
use streaming::{ActiveMessages, StreamEventIds};
use tool_bodies::{Bodies, Body, Kind as ToolKind, Tool};

/// The first Claude Code release whose async input contract (`next` and
/// `later` priorities, with lifecycle acknowledgments and removal) was
/// verified. Later releases are assumed to keep it.
const ASYNC_INPUT_SINCE: semver::Version = semver::Version::new(2, 1, 286);

/// Whether a reported `claude_code_version` is at or after
/// [`ASYNC_INPUT_SINCE`]. A version that is not semver enables nothing, and a
/// pre-release sorts before its release, which is all that was verified.
fn supports_async_input(version: &str) -> bool {
    semver::Version::parse(version).is_ok_and(|version| version >= ASYNC_INPUT_SINCE)
}

/// The first Claude Code release with the `side_question` control request,
/// the native form of `/btw`: an answer from the conversation's context, with
/// no tools, that neither enters the transcript nor waits for a running turn.
const SIDE_QUESTIONS_SINCE: semver::Version = semver::Version::new(2, 1, 268);

fn supports_side_questions(version: &str) -> bool {
    semver::Version::parse(version).is_ok_and(|version| version >= SIDE_QUESTIONS_SINCE)
}
const MAX_PENDING: usize = 64;
const MAX_TOOLS: usize = 512;
/// Skill calls still waiting for their instructions; see `skill_loads`.
const MAX_SKILL_LOADS: usize = 32;
/// Files handed over by path whose reads are granted; see `attached_files`.
const MAX_ATTACHED_FILES: usize = 256;
/// The largest image Claude's API takes inline.
const MAX_IMAGE: u64 = 5 * 1024 * 1024;
/// The most pixels Claude's API takes on either side of an image.
const MAX_IMAGE_SIDE: u32 = 8000;
/// The most pixels an image put inline has on either side. Claude's API
/// holds every image in a request carrying more than 20 to this, and each
/// request carries the whole conversation, so a larger image is scaled to
/// fit, as Claude Code scales an image it reads, rather than failing every
/// later request once the conversation holds that many.
const INLINE_IMAGE_SIDE: u32 = 2000;
/// The largest PDF sent inline. Claude's API takes up to 32 MB in a request,
/// but a larger document goes by its path, where the agent reads the pages
/// it needs rather than carrying every page in the conversation.
const MAX_INLINE_PDF: u64 = 10 * 1024 * 1024;
/// The largest text file sent inline; a longer one the agent reads by path.
const MAX_INLINE_TEXT: u64 = 256 * 1024;
const MAX_PAYLOAD: usize = 30 * 1024 * 1024;
/// Room kept beside a prompt's content for the frame that carries it, so
/// attachments put inline never push the serialized frame past
/// [`MAX_PAYLOAD`].
const FRAME_ROOM: usize = 64 * 1024;
/// The most images and documents one prompt carries inline; any more go by
/// their paths. Claude's API takes 100 in a request (600 with a 1M context),
/// counting those earlier in the conversation, and holds every image in a
/// request with more than 20 to a smaller size; Claude Code leaves out the
/// oldest past its limit. Claude Code's Read scales each image it opens by
/// path to fit, so a prompt of any number of files stays within both.
const MAX_INLINE_MEDIA: usize = 20;
const HISTORY_PAGE: u64 = 4 * 1024 * 1024;
const STOP_REPLY_GRACE: Duration = Duration::from_secs(5);
/// How long a permission settings read may go unanswered before asking for
/// the settings again sends a fresh read rather than waiting on it.
const PERMISSION_READ_GRACE: Duration = Duration::from_secs(30);
const IDLE_RESULT_GRACE: Duration = Duration::from_secs(5);
/// How long an agent waiting on its own background work may go without any
/// of that work left in Claude Code's level before it counts as ended. Claude
/// Code resumes an agent within a level or two of its last task ending; one it
/// doesn't resume by then won't report again.
const STRANDED_AGENT_GRACE: Duration = Duration::from_secs(120);
const TRANSCRIPT_WRITE_GRACE: Duration = Duration::from_secs(5);
const TRANSCRIPT_RETRY_MAX: Duration = Duration::from_secs(300);
/// How much of each recorded background task's summary a restored history
/// keeps; a summary quotes a command that has no description.
const RECORDED_SUMMARY_BYTES: usize = 4 * 1024;
const MAX_TEXT: usize = 1024 * 1024;
const MODES: &[&str] = &[
    "manual",
    "acceptEdits",
    "auto",
    "plan",
    "dontAsk",
    "bypassPermissions",
];

pub fn create(launch: &Launch) -> Result<(ProcessSpec, Box<dyn Adapter>), String> {
    create_for_start(launch).map_err(|error| error.to_string())
}

pub(crate) fn create_for_start(
    launch: &Launch,
) -> Result<(ProcessSpec, Box<dyn Adapter>), super::SetupError> {
    create_inner(launch, None, false)
}

pub(super) fn create_history_for_start(
    launch: &Launch,
) -> Result<(ProcessSpec, Box<dyn Adapter>), super::SetupError> {
    create_inner(launch, None, true)
}

/// Whether a non-JSON stdout line carries a complete Claude frame next to other
/// text, as when a wrapper prints without a newline. Skipping that line would
/// lose the frame, and a lost `result` or `control_request` never settles. A
/// candidate must be a whole JSON object with the shape of a real frame, so
/// ordinary text that merely has braces or mentions a frame type is still noise.
pub(crate) fn embedded_protocol_frame(line: &[u8]) -> EmbeddedFrame {
    if !line.windows(6).any(|window| window == b"\"type\"") {
        return EmbeddedFrame::Absent;
    }
    super::embedded_frame(line, has_frame_shape)
}

/// The whole record at the end of a line that opens with a damaged one, and
/// where it starts. Claude Code appends to a file a crash left mid-record,
/// so the next record shares that record's line.
fn trailing_record(line: &[u8]) -> Option<(usize, Value)> {
    let end = line.len()
        - line
            .iter()
            .rev()
            .take_while(|byte| byte.is_ascii_whitespace())
            .count();
    if line.get(end.checked_sub(1)?) != Some(&b'}') {
        return None;
    }
    // A valid trailing object has balanced braces and quoted strings even
    // when everything before it is damaged. Match its opening brace from the
    // end, then parse that candidate once. No prefix can make us repeatedly
    // parse the same large suffix.
    let mut position = end;
    let mut depth = 0usize;
    let mut quoted = false;
    while position > 0 {
        position -= 1;
        match line[position] {
            b'"' => {
                let mut escapes = position;
                while escapes > 0 && line[escapes - 1] == b'\\' {
                    escapes -= 1;
                }
                if (position - escapes).is_multiple_of(2) {
                    quoted = !quoted;
                }
                // Count every escape run only once during the reverse scan.
                position = escapes;
            }
            b'}' if !quoted => depth += 1,
            b'{' if !quoted => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    if position == 0 {
                        return None;
                    }
                    let value: Value = serde_json::from_slice(&line[position..end]).ok()?;
                    return value["type"].is_string().then_some((position, value));
                }
            }
            _ => {}
        }
    }
    None
}

fn has_frame_shape(value: &Value) -> bool {
    match value["type"].as_str() {
        Some("result" | "system") => value["subtype"].is_string(),
        Some("control_request") => value["request_id"].is_string() && value["request"].is_object(),
        Some("control_cancel_request") => value["request_id"].is_string(),
        Some("control_response") => value["response"].is_object(),
        Some("assistant" | "user") => value["message"].is_object(),
        Some("stream_event") => value["event"].is_object(),
        _ => false,
    }
}

/// Transient identity selected by the original adapter during preparation.
/// A fresh UUID is not provider confirmation or a disk-resume descriptor.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct PreparedIdentity {
    session_id: String,
    resumed: bool,
    #[serde(default)]
    settings: ResumeSettings,
}
impl PreparedIdentity {
    fn validate(&self, launch: &Launch) -> Result<(), String> {
        validate_id(&self.session_id)?;
        if self.resumed != launch.session_id.is_some()
            || launch
                .session_id
                .as_deref()
                .is_some_and(|id| id != self.session_id)
        {
            return Err(
                "Retained Claude identity differs from its issued launch mode or session".into(),
            );
        }
        Ok(())
    }
}

/// Settings confirmed by the running Claude process after launch. Keep the
/// overlay private to the actor so it cannot change an issued launch recipe.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct ResumeSettings {
    model: Option<String>,
    permission_mode: Option<String>,
    flags: serde_json::Map<String, Value>,
}

impl ResumeSettings {
    pub(crate) fn is_empty(&self) -> bool {
        self.model.is_none() && self.permission_mode.is_none() && self.flags.is_empty()
    }

    fn controls(&self) -> VecDeque<Value> {
        let mut requests = VecDeque::new();
        if let Some(model) = &self.model {
            requests.push_back(json!({"subtype":"set_model", "model":model}));
        }
        if !self.flags.is_empty() {
            requests.push_back(json!({"subtype":"apply_flag_settings", "settings":self.flags}));
        }
        if let Some(mode) = &self.permission_mode {
            requests.push_back(json!({"subtype":"set_permission_mode", "mode":mode}));
        }
        requests
    }
}

pub fn create_with_resume_settings(
    launch: &Launch,
    settings: ResumeSettings,
) -> Result<(ProcessSpec, Box<dyn Adapter>), super::SetupError> {
    let session_id = launch
        .session_id
        .clone()
        .ok_or("Claude settings require an exact conversation to resume")?;
    create_inner(
        launch,
        Some(PreparedIdentity {
            session_id,
            resumed: true,
            settings,
        }),
        false,
    )
}

pub(crate) fn create_prepared(
    launch: &Launch,
    identity: PreparedIdentity,
) -> Result<(ProcessSpec, Box<dyn Adapter>), String> {
    identity.validate(launch)?;
    create_inner(launch, Some(identity), false).map_err(|error| error.to_string())
}

fn create_inner(
    launch: &Launch,
    prepared: Option<PreparedIdentity>,
    forced_history: bool,
) -> Result<(ProcessSpec, Box<dyn Adapter>), super::SetupError> {
    if forced_history
        && (launch
            .session_id
            .as_deref()
            .is_none_or(|id| id.len() != 36 || uuid::Uuid::parse_str(id).is_err())
            || !launch.recipe.working_directory.is_absolute()
            || launch.recipe.working_directory.components().any(|part| {
                matches!(
                    part,
                    std::path::Component::ParentDir | std::path::Component::CurDir
                )
            }))
    {
        return Err(
            "Read-only history requires an exact saved conversation and absolute working directory"
                .into(),
        );
    }
    let mut spec = ProcessSpec::from(&launch.recipe);
    spec.stdout_noise = Some(embedded_protocol_frame);
    spec.arguments = arguments(launch).map_err(super::SetupError::Invalid)?;
    let history_only = forced_history || launch.needs_read_only_history();
    // A conversation whose saved history cannot be shown still resumes: the
    // provider keeps its own copy. Only a reader with no provider needs it.
    // An unresolvable launch fails here; only reading the transcript it
    // names may fall short.
    let transcript = launch
        .session_id
        .as_deref()
        .map(|id| History::locate(launch, id).map(|place| (place, id)))
        .transpose()?;
    let saved_root = saved::root();
    let identity = prepared.unwrap_or_else(|| PreparedIdentity {
        session_id: launch
            .session_id
            .clone()
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
        resumed: launch.session_id.is_some(),
        settings: ResumeSettings::default(),
    });
    let session_id = identity.session_id.clone();
    let saved_source = saved_root.as_ref().and_then(|_| {
        let (config, cwd) = match &transcript {
            Some(((config, cwd), _)) => (config.clone(), cwd.clone()),
            None => History::locate(launch, &session_id).ok()?,
        };
        Some(saved::Source::claude(config, cwd))
    });
    let (history, history_error) = match transcript
        .map(|((config, cwd), id)| History::open(&config, &cwd, id, saved_root.as_deref()))
        .transpose()
    {
        Ok(history) => (history, None),
        Err(HistoryUnavailable::Unreadable(error)) if !history_only => {
            tracing::warn!(%error, "Resuming a Claude conversation without its saved history");
            (None, Some(error.to_string()))
        }
        Err(HistoryUnavailable::Missing(diagnostic)) => {
            return Err(super::SetupError::Unavailable(
                crate::chat::failure::missing_claude_transcript(&diagnostic),
            ));
        }
        Err(HistoryUnavailable::Unconfirmed(error) | HistoryUnavailable::Unreadable(error)) => {
            return Err(error);
        }
    };
    if history_only {
        spec.transport = super::TransportSpec::History;
    }
    let owned_schedule = !history_only && schedule_tools(&mut spec.arguments);
    if launch.session_id.is_none() {
        spec.arguments.push(format!("--session-id={session_id}"));
    }
    Ok((
        spec,
        Box::new(Claude {
            restore_settings: identity.settings.controls(),
            prepared_identity: Some(identity),
            session_id: Some(session_id),
            resumed: launch.session_id.is_some(),
            restore_durable_schedule: !owned_schedule
                && identity_resumes_schedule(launch, history_only),
            owned_schedule,
            history_only,
            forced_history,
            turn_unsupported_content: false,
            turn_visible_content: false,
            cwd: launch.recipe.working_directory.clone(),
            history,
            history_error,
            saved_root,
            saved_source,
            titles: super::claude_titles::ClaudeTitles::new(launch),
            selected: launch_model(&launch.recipe.arguments),
            plans: config_dir(launch, &launch.recipe.working_directory)
                .map(|config| plan::directory(&config)),
            ..Claude::default()
        }),
    ))
}

/// Launches Claude Code with cagents' scheduling tools in place of its own,
/// served by the CLI paired with the daemon that serves the chat, and says
/// whether it did: without that CLI, Claude Code schedules by itself.
fn schedule_tools(arguments: &mut Vec<String>) -> bool {
    let Some(cli) = cagents::agent_execution::bundled::serving_cli() else {
        return false;
    };
    arguments.extend(schedule_tool_arguments(&cli));
    true
}

/// The options that give Claude Code `cli`'s scheduling tools in place of
/// its own, which it may use unasked as it does its own.
fn schedule_tool_arguments(cli: &Path) -> Vec<String> {
    use cagents::agent_execution::schedule::{SERVER, TOOLS, TOOLS_ARG, qualified};
    let config = json!({
        "mcpServers": {
            SERVER: {
                "type": "stdio",
                "command": cli,
                "args": [TOOLS_ARG],
            }
        }
    });
    std::iter::once("--disallowedTools".to_owned())
        .chain(TOOLS.map(str::to_owned))
        .chain(["--mcp-config".to_owned(), config.to_string()])
        .chain(std::iter::once("--allowedTools".to_owned()))
        .chain(TOOLS.map(qualified))
        .collect()
}

fn identity_resumes_schedule(launch: &Launch, history_only: bool) -> bool {
    !history_only
        && launch.session_id.is_some()
        && (launch
            .recipe
            .unset_environment
            .contains("CLAUDE_CODE_DISABLE_CRON")
            || launch
                .recipe
                .environment
                .get("CLAUDE_CODE_DISABLE_CRON")
                .is_none_or(|value| {
                    !matches!(
                        value.to_ascii_lowercase().as_str(),
                        "1" | "true" | "yes" | "on"
                    )
                }))
}

/// The Claude Code configuration directory a launch runs with, which holds
/// its account, transcripts and plans. Resolve either `CLAUDE_CONFIG_DIR`
/// or the default `$HOME/.claude` from the provider's working directory.
pub(super) fn config_dir(launch: &Launch, cwd: &Path) -> Option<PathBuf> {
    let recipe = &launch.recipe;
    let value = |key: &str| {
        recipe
            .environment
            .get(key)
            .filter(|value| !value.is_empty() && !recipe.unset_environment.contains(key))
    };
    match value("CLAUDE_CONFIG_DIR") {
        Some(config) => Some(cwd.join(config)),
        None => value("HOME").map(|home| cwd.join(home).join(".claude")),
    }
}

/// The model a launch asks for with `--model`, the last one where it repeats,
/// as Claude Code reads it: until a turn reports what runs, this is the
/// conversation's model.
fn launch_model(arguments: &[String]) -> Option<String> {
    let mut model = None;
    let mut args = arguments.iter();
    while let Some(arg) = args.next() {
        if let Some(value) = arg.strip_prefix("--model=") {
            model = Some(value);
        } else if arg == "--model" {
            model = args.next().map(String::as_str);
        }
    }
    model.filter(|model| !model.is_empty()).map(str::to_owned)
}

/// Record a provider-confirmed rotation in the recipe: after an
/// interrupt-driven reset the live conversation differs from the originally
/// launched `--resume` ID. Rewrites the same flags `arguments()` validates
/// so a checkpointed launch stays self-consistent. Forgery checks stay in
/// `arguments()` — only call this with the live provider's own identity.
pub fn align_resume_identity(arguments: &mut [String], id: &str) -> Result<(), String> {
    let mut index = 0;
    while index < arguments.len() {
        let (flag, inline) = match arguments[index].split_once('=') {
            Some((key, _)) => (key.to_string(), true),
            None => (arguments[index].clone(), false),
        };
        if matches!(flag.as_str(), "--resume" | "-r" | "--session-id") {
            if inline {
                arguments[index] = format!("{flag}={id}");
            } else {
                index += 1;
                *arguments
                    .get_mut(index)
                    .ok_or("Claude resume requires an exact session ID")? = id.to_string();
            }
        }
        index += 1;
    }
    Ok(())
}

pub(crate) fn apply_spawn_attribution(spec: &mut ProcessSpec, store: &Path) {
    let recipe = spawn_attribution_recipe(spec);
    apply_spawn_attribution_with(
        &mut spec.arguments,
        &recipe,
        || Ok(store.to_path_buf()),
        managed_attribution,
    );
}

fn spawn_attribution_recipe(spec: &ProcessSpec) -> crate::model::LaunchRecipe {
    // The provider's spawn clears the inherited environment. A missing
    // key belongs to this exact execution, never the helper's own account.
    let mut unset_environment = spec.unset_environment.clone();
    for name in ["HOME", "CLAUDE_CONFIG_DIR"] {
        if !spec.environment.contains_key(name) {
            unset_environment.insert(name.to_owned());
        }
    }
    crate::model::LaunchRecipe {
        program: spec.program.clone(),
        arguments: Vec::new(),
        working_directory: spec.working_directory.clone(),
        environment: spec.environment.clone(),
        unset_environment,
    }
}

fn apply_spawn_attribution_with(
    arguments: &mut Vec<String>,
    recipe: &crate::model::LaunchRecipe,
    directory: impl FnOnce() -> std::io::Result<PathBuf>,
    attribution: impl FnOnce(&crate::model::LaunchRecipe, &str) -> Option<Value>,
) {
    use crate::chat::fresh::{ArgumentArity, claude_arity};

    let mut settings = None;
    let mut sources = "user,project,local";
    let mut args = arguments.iter().enumerate().peekable();
    while let Some((_, flag)) = args.next() {
        match claude_arity(flag) {
            Some(ArgumentArity::Value) => {
                let Some((index, value)) = args.next() else {
                    break;
                };
                match flag.as_str() {
                    "--settings" => settings = Some(index),
                    "--setting-sources" => sources = value,
                    _ => {}
                }
            }
            Some(ArgumentArity::Values) => {
                while args.next_if(|(_, value)| !value.starts_with('-')).is_some() {}
            }
            _ => {}
        }
    }
    if let Some(value) = launch_attribution_argument(
        settings.map(|index| arguments[index].as_str()),
        || attribution(recipe, sources),
        directory,
    ) {
        if let Some(index) = settings {
            arguments[index] = value;
        } else {
            arguments.extend(["--settings".into(), value]);
        }
    }
}

fn arguments(launch: &Launch) -> Result<Vec<String>, String> {
    if launch.recipe.arguments.len() > 128
        || launch
            .recipe
            .arguments
            .iter()
            .map(String::len)
            .sum::<usize>()
            > 64 * 1024
    {
        return Err("Claude launch arguments exceed the native transport limit".into());
    }
    if launch.recipe.arguments.iter().any(|arg| arg.contains('\0')) {
        return Err("Claude arguments contain a NUL byte".into());
    }
    if let Some(id) = &launch.session_id {
        validate_id(id)?;
    }
    let mut result = Vec::new();
    let mut chooses_permissions = false;
    let mut chooses_thinking_display = false;
    let mut args = launch.recipe.arguments.iter().peekable();
    while let Some(arg) = args.next() {
        let (flag, inline) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(k, v)| (k, Some(v)));
        if matches!(flag, "--resume" | "-r" | "--session-id") {
            let value = inline
                .or_else(|| args.next().map(String::as_str))
                .ok_or("Claude resume requires an exact session ID")?;
            validate_id(value)?;
            if launch.session_id.as_deref() != Some(value) {
                return Err("Claude launch identity differs from the selected session".into());
            }
        } else if matches!(
            flag,
            "--input-format" | "--output-format" | "--permission-prompt-tool"
        ) {
            let value = inline
                .or_else(|| args.next().map(String::as_str))
                .ok_or("Missing Claude transport argument value")?;
            if (flag == "--permission-prompt-tool" && value != "stdio")
                || (flag != "--permission-prompt-tool"
                    && value != "stream-json"
                    && value != "text"
                    && value != "json")
            {
                return Err(format!(
                    "Unsupported Claude transport option {flag}={value}"
                ));
            }
        } else if matches!(
            flag,
            "--print"
                | "-p"
                | "--verbose"
                | "--include-partial-messages"
                | "--replay-user-messages"
        ) && inline.is_none()
        {
            // Replaced below; never replay the positional prompt from the TUI recipe.
        } else if crate::chat::fresh::claude_arity(flag)
            == Some(crate::chat::fresh::ArgumentArity::Value)
        {
            let value = inline
                .or_else(|| args.next().map(String::as_str))
                .ok_or_else(|| format!("Missing value for Claude {flag}"))?;
            if (value.is_empty() && flag != "--setting-sources") || value.contains('\0') {
                return Err(format!("Invalid value for Claude {flag}"));
            }
            if flag == "--permission-mode"
                && !matches!(value, "default" | "manual" | "auto" | "bypassPermissions")
                && !MODES.contains(&value)
            {
                return Err(format!("Unknown Claude launch permission mode {value}"));
            }
            chooses_permissions |= matches!(
                flag,
                "--permission-mode" | "--settings" | "--setting-sources"
            );
            chooses_thinking_display |= flag == "--thinking-display";
            result.extend([flag.into(), value.into()]);
        } else if crate::chat::fresh::claude_arity(flag)
            == Some(crate::chat::fresh::ArgumentArity::Values)
        {
            if inline.is_some() {
                // Keep variadic inline values distinct from subsequent options.
                result.push(arg.clone());
            } else {
                result.push(flag.into());
                let start = result.len();
                while args.peek().is_some_and(|value| !value.starts_with('-')) {
                    result.push(args.next().unwrap().clone());
                }
                if result.len() == start {
                    return Err(format!("Missing value for Claude {flag}"));
                }
            }
        } else if crate::chat::fresh::claude_arity(flag)
            == Some(crate::chat::fresh::ArgumentArity::Switch)
            && inline.is_none()
        {
            chooses_permissions |= flag == "--dangerously-skip-permissions";
            result.push(arg.clone());
        } else if !flag.starts_with('-') {
            // Original one-shot prompt, intentionally not resubmitted.
        } else {
            return Err(format!(
                "Claude option {flag} cannot safely transfer to native chat; remove it before connecting"
            ));
        }
    }
    // Older stored chats and terminal conversions may predate native launch
    // defaults. Apply the account choice only when the parsed options leave
    // permission mode to that account.
    if !chooses_permissions
        && (!launch
            .recipe
            .environment
            .contains_key("CLAUDE_CODE_PERMISSION_MODE")
            || launch
                .recipe
                .unset_environment
                .contains("CLAUDE_CODE_PERMISSION_MODE"))
        && let Some(mode) = crate::chat::claude_configured_default_mode(&launch.recipe)
    {
        result.extend(["--permission-mode".into(), mode]);
    }
    // Headless Claude Code omits its reasoning text unless the session asks
    // for it on the command line; its showThinkingSummaries setting is not
    // honored in print mode. Without it, the transcript can show only how
    // long each thought took.
    if !chooses_thinking_display {
        result.extend(["--thinking-display".into(), "summarized".into()]);
    }
    result.extend(
        [
            "--print",
            "--verbose",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--include-partial-messages",
            "--replay-user-messages",
            "--permission-prompt-tool",
            "stdio",
        ]
        .map(str::to_owned),
    );
    if let Some(id) = &launch.session_id {
        result.push(format!("--resume={id}"));
    }
    Ok(result)
}

fn validate_id(id: &str) -> Result<(), String> {
    uuid::Uuid::parse_str(id).map_err(|_| {
        "Claude requires an exact UUID session ID (not a path or latest selector)".to_owned()
    })?;
    if id.len() != 36 || id.bytes().any(|byte| byte.is_ascii_uppercase()) {
        return Err("Claude session ID must be a canonical lowercase UUID".into());
    }
    Ok(())
}

/// Provider IDs are opaque and local to their parent transcript. Keep the
/// namespace structural: concatenating a parent and ID can itself collide.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct ScopedId {
    parent: Option<String>,
    id: String,
}

impl ScopedId {
    fn new(parent: Option<&str>, id: &str) -> Self {
        Self {
            parent: parent.filter(|id| !id.is_empty()).map(str::to_owned),
            id: id.into(),
        }
    }

    fn settlement(
        self,
        status: ToolStatus,
        exit_code: Option<i32>,
        output: Option<String>,
    ) -> Event {
        self.settlement_with(
            status,
            exit_code,
            output.map(chat::ToolSettlementDetail::Output),
        )
    }

    fn settlement_with(
        self,
        status: ToolStatus,
        exit_code: Option<i32>,
        detail: Option<chat::ToolSettlementDetail>,
    ) -> Event {
        Event::ToolSettlement {
            parent: self.parent,
            id: self.id,
            status,
            exit_code,
            detail,
        }
    }
}

/// The tools whose call can start a conversation of its own, which Claude
/// Code forwards under that call: an agent, by its current or former name, a
/// message that resumes one, and a skill that forks.
const SPAWNING_TOOLS: &[&str] = &["Agent", "Task", "SendMessage", "Skill"];

/// The spawning calls an assistant frame makes, whole or as a streamed
/// block, by name and call ID.
fn spawning_calls(frame: &Value) -> Vec<(&str, &str)> {
    let spawning = |block: &&Value| {
        string(block, "type") == "tool_use" && SPAWNING_TOOLS.contains(&string(block, "name"))
    };
    let blocks: Vec<&Value> = match string(frame, "type") {
        "assistant" => frame["message"]["content"]
            .as_array()
            .into_iter()
            .flatten()
            .collect(),
        "stream_event" if string(&frame["event"], "type") == "content_block_start" => {
            vec![&frame["event"]["content_block"]]
        }
        _ => Vec::new(),
    };
    blocks
        .into_iter()
        .filter(spawning)
        .map(|block| (string(block, "name"), string(block, "id")))
        .collect()
}

/// How many nested calls or tasks are remembered. They are agents and forked
/// skills only, so this outlasts any team's helpers by far while bounding a
/// conversation that runs for weeks.
const MAX_NESTED: usize = 8 * MAX_TOOLS;

/// IDs, oldest first, of what runs inside one of this conversation's agents.
#[derive(Default)]
struct NestedIds {
    known: HashSet<String>,
    order: VecDeque<String>,
}

impl NestedIds {
    fn contains(&self, id: &str) -> bool {
        self.known.contains(id)
    }

    fn insert(&mut self, id: &str) {
        if id.is_empty() || !self.known.insert(id.to_owned()) {
            return;
        }
        self.order.push_back(id.to_owned());
        if self.order.len() > MAX_NESTED
            && let Some(oldest) = self.order.pop_front()
        {
            self.known.remove(&oldest);
        }
    }
}

struct Submission {
    input: QueuedInput,
    mode: PromptMode,
    /// Queued input enters the transcript only when the provider consumes it.
    deferred: Option<Vec<Item>>,
    /// Encoded input bounds retained text and image data across the queue.
    deferred_bytes: usize,
    /// Claude Code has reported this message as queued. Until then it is
    /// still being admitted, and a request to send it now would find nothing.
    admitted: bool,
    /// The courier steered it in from another session. It is not the
    /// person's to edit or remove, so it never joins the visible queue.
    courier: bool,
    /// A courier message Claude Code left out of what it still holds when
    /// it answered a Stop: it had taken it off its queue for the turn being
    /// stopped. The courier has its answer, and the message no longer keeps
    /// the conversation busy, though it is still shown should Claude Code
    /// say it started.
    released: bool,
}

/// A written request to send what is queued now.
struct SendNowRequest {
    /// The control request, to tell its answer from another's.
    id: String,
    /// The messages it was for. One queued after it waits its own turn.
    messages: Vec<String>,
}

#[derive(Clone, Copy)]
enum ReportTask {
    Agent,
    Workflow,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TaskNotificationSource {
    System,
    Replay,
}

struct DeliveredTaskEnding {
    task: String,
    status: ToolStatus,
    run: String,
    tool: String,
    source: TaskNotificationSource,
    current: bool,
}

impl DeliveredTaskEnding {
    fn same_run(&self, run: &str, tool: &str) -> bool {
        if !self.run.is_empty() && !run.is_empty() {
            self.run == run
        } else if !self.tool.is_empty() && !tool.is_empty() {
            self.tool == tool
        } else {
            self.current
        }
    }
}

/// How a background task ended, as its notification reported it.
#[derive(Clone, Debug, PartialEq)]
struct TaskOutcome {
    status: ToolStatus,
    exit_code: Option<i32>,
    summary: String,
}

struct RememberedOutcome {
    status: ToolStatus,
    exit_code: Option<i32>,
    summary: Body<String>,
}

impl TaskOutcome {
    fn new(status: ToolStatus, summary: &str) -> Self {
        Self {
            status,
            exit_code: summary_exit_code(summary),
            summary: summary.trim().to_owned(),
        }
    }

    /// The outcome as a restored history keeps it for every background task
    /// it records: a summary long enough to say how the task ended, rather
    /// than one quoting a whole command.
    fn recorded(mut self) -> Self {
        if self.summary.len() > RECORDED_SUMMARY_BYTES {
            self.summary
                .truncate(self.summary.floor_char_boundary(RECORDED_SUMMARY_BYTES));
            self.summary.push('…');
            self.summary.shrink_to_fit();
        }
        self
    }

    /// Settle the call that started the task. A command shows how it exited;
    /// any other call, such as a Monitor, only how it ended.
    fn settle(&self, content: &mut ItemContent) {
        match content {
            ItemContent::Command {
                status,
                exit_code,
                output,
                action: CommandAction::Run,
                ..
            } => {
                *status = self.status;
                *exit_code = self.exit_code.or(*exit_code);
                if output.is_empty() {
                    output.clone_from(&self.summary);
                }
            }
            ItemContent::Command { status, .. } | ItemContent::Tool { status, .. } => {
                *status = self.status;
            }
            _ => {}
        }
    }
}

struct ManualCompaction {
    prompt: String,
    boundary: bool,
}

struct DeferredAttention {
    deadline: Instant,
    key: Option<String>,
    outcome: crate::notifications::Kind,
    execution: Option<crate::model::RunId>,
    session: Option<String>,
    stop: StopReceipt,
    abort_diagnostic: Option<String>,
}

/// The fields that can make a projected message fail validation. Preparing
/// these borrows the frame and leaves transcript and correlation state alone.
struct PreparedMessage<'a> {
    frame: &'a Value,
    carrier: &'a str,
    indexed: Option<&'a HistoryRecord>,
    role: Role,
    content: MessageContent<'a>,
}

enum MessageContent<'a> {
    Stop,
    Hidden,
    Skill {
        directory: &'a str,
        body: String,
    },
    Visible {
        content: VisibleContent<'a>,
        context: bool,
    },
}

enum VisibleContent<'a> {
    Deliveries(Vec<ItemContent>),
    Text(&'a str),
    Blocks {
        values: &'a [Value],
        tools: Vec<PreparedTool<'a>>,
    },
    Empty,
}

enum PreparedTool<'a> {
    Call {
        id: &'a str,
        call: PreparedToolCall<'a>,
    },
    Result {
        id: &'a str,
        call: Option<PreparedToolCall<'a>>,
    },
}

#[derive(Clone, Copy)]
struct PreparedToolCall<'a> {
    name: &'a str,
    input: &'a Value,
    cache_input: bool,
}

impl<'a> PreparedToolCall<'a> {
    fn prepare(block: &'a Value) -> Result<Self, String> {
        let name = cagents::agent_execution::schedule::native_name(required(block, "name")?);
        let input = &block["input"];
        Ok(Self {
            name,
            input,
            cache_input: cacheable_tool_input(input)?,
        })
    }
}

impl<'a> PreparedMessage<'a> {
    fn prepare(
        frame: &'a Value,
        carrier: &'a str,
        indexed: Option<&'a HistoryRecord>,
        history: bool,
        indexed_calls: &mut HashMap<*const Value, PreparedToolCall<'a>>,
    ) -> Result<Self, String> {
        let role = if string(frame, "type") == "user" {
            Role::User
        } else {
            Role::Assistant
        };
        let content = Self::content(frame, role, indexed, history, indexed_calls)?;
        Ok(Self {
            frame,
            carrier,
            indexed,
            role,
            content,
        })
    }

    fn content(
        frame: &'a Value,
        role: Role,
        indexed: Option<&'a HistoryRecord>,
        history: bool,
        indexed_calls: &mut HashMap<*const Value, PreparedToolCall<'a>>,
    ) -> Result<MessageContent<'a>, String> {
        if role == Role::User && stop_record(&frame["message"]) {
            return Ok(MessageContent::Stop);
        }
        // A prompt cagents ran on schedule is not the person's message.
        if role == Role::User
            && let Some(notice) =
                schedule::fired_notice(frame, message_text(&frame["message"]["content"]))
        {
            return Ok(MessageContent::Visible {
                content: VisibleContent::Deliveries(vec![notice]),
                context: false,
            });
        }
        // Peer deliveries take the place of the original content, including
        // hand-backs Claude marks as meta.
        if role == Role::User && !model_only(frame) {
            let delivered = delivery(frame);
            if !delivered.is_empty() {
                return Ok(MessageContent::Visible {
                    content: VisibleContent::Deliveries(delivered),
                    context: false,
                });
            }
        }
        let meta = frame["isMeta"].as_bool() == Some(true);
        if meta
            && role == Role::User
            && let Some(notice) =
                schedule::recorded_notice(frame, message_text(&frame["message"]["content"]))
        {
            return Ok(MessageContent::Visible {
                content: VisibleContent::Deliveries(vec![notice]),
                context: false,
            });
        }
        if meta && (role != Role::User || !saved_context_shown(frame)) {
            return Ok(MessageContent::Hidden);
        }
        let context = role == Role::User
            && (meta
                || [
                    "isSynthetic",
                    "isCompactSummary",
                    "isVisibleInTranscriptOnly",
                ]
                .iter()
                .any(|key| frame[*key].as_bool() == Some(true)));
        let value = &frame["message"]["content"];
        if context && frame["isCompactSummary"].as_bool() != Some(true) {
            match injected(value) {
                Injected::Skill { directory, body } => {
                    return Ok(MessageContent::Skill { directory, body });
                }
                Injected::ModelOnly => return Ok(MessageContent::Hidden),
                Injected::Other => {}
            }
        }
        let content = if let Some(text) = value.as_str() {
            VisibleContent::Text(text)
        } else if let Some(values) = value.as_array() {
            let mut tools = Vec::new();
            for (index, block) in values.iter().enumerate() {
                // Untyped saved blocks are skipped. Live frames stay strict.
                let kind = if history {
                    string(block, "type")
                } else {
                    required(block, "type")?
                };
                match kind {
                    "tool_use" | "server_tool_use" => tools.push(PreparedTool::Call {
                        id: required(block, "id")?,
                        call: PreparedToolCall::prepare(block)?,
                    }),
                    "tool_result" => {
                        let id = required(block, "tool_use_id")?;
                        let call = if let Some(call) =
                            indexed.and_then(|record| record.tool_calls.get(&index))
                        {
                            // The page can share a large call across results.
                            // Count its serialized input once for this page.
                            use std::collections::hash_map::Entry;
                            Some(match indexed_calls.entry(std::sync::Arc::as_ptr(call)) {
                                Entry::Occupied(entry) => *entry.get(),
                                Entry::Vacant(entry) => {
                                    *entry.insert(PreparedToolCall::prepare(call)?)
                                }
                            })
                        } else {
                            None
                        };
                        tools.push(PreparedTool::Result { id, call });
                    }
                    _ => {}
                }
            }
            VisibleContent::Blocks { values, tools }
        } else {
            VisibleContent::Empty
        };
        Ok(MessageContent::Visible { content, context })
    }
}

/// What became of a side question Claude answered. Claude Code marks an
/// answer it wrote itself, such as an API error, as synthetic, and answers
/// nothing when the model gave no text.
fn side_answer(id: &str, response: &Value) -> chat::SideAnswer {
    match response["response"].as_str().map(str::trim) {
        Some(text) if !text.is_empty() && response["synthetic"] != true => {
            chat::SideAnswer::answered(id, text)
        }
        // Claude Code's own "no answer" note is a parenthesised sentence;
        // anything else synthetic is an API error.
        Some(text) if text.starts_with('(') && text.ends_with(')') => {
            match text[1..text.len() - 1].trim() {
                "" => chat::SideAnswer::failed(id, no_side_answer()),
                note => chat::SideAnswer::failed(id, note),
            }
        }
        Some(text) if !text.is_empty() => {
            chat::SideAnswer::failed(id, chat::SideQuestion::refused(Provider::Claude, text))
        }
        _ => chat::SideAnswer::failed(id, no_side_answer()),
    }
}

fn no_side_answer() -> String {
    format!(
        "{} didn't answer. Try asking another way.",
        Provider::Claude.label()
    )
}

/// Why Claude refused a side question, in words for the person who asked.
/// The CLI's own refusals name its request plumbing, so the known ones are
/// said plainly and anything else is reduced to its one-line summary.
fn side_failure(response: &Value) -> String {
    let error = response["error"].as_str().unwrap_or_default().trim();
    if response["code"] == "side_question_busy" || error.contains("side_question_busy") {
        return format!(
            "{} is already answering as many side questions as it can. Ask again when one finishes.",
            Provider::Claude.label()
        );
    }
    if error.contains("timed out") {
        return format!(
            "{} took too long to answer. Try again.",
            Provider::Claude.label()
        );
    }
    if error.contains("not supported in this context") {
        return format!(
            "{} can't answer side questions in this session.",
            Provider::Claude.label()
        );
    }
    if error.is_empty() || error.starts_with("side_question") {
        if !error.is_empty() {
            tracing::debug!(error, "Claude refused a side question");
        }
        return chat::SideQuestion::refused(Provider::Claude, "");
    }
    chat::SideQuestion::refused(Provider::Claude, error)
}

#[derive(Default)]
struct Claude {
    session_id: Option<String>,
    prepared_identity: Option<PreparedIdentity>,
    settings: ResumeSettings,
    restore_settings: VecDeque<Value>,
    reported_permission_mode: Option<String>,
    titles: Option<super::claude_titles::ClaudeTitles>,
    /// Whether this process was launched to resume `session_id`, as opposed
    /// to being handed a new one that names nothing until its first prompt.
    resumed: bool,
    cwd: PathBuf,
    ready: bool,
    activity: ParentActivity,
    /// Only advertised for a CLI whose async input contract we have verified.
    async_input: bool,
    /// The CLI answers `side_question`; see [`SIDE_QUESTIONS_SINCE`].
    side_questions: bool,
    /// The CLI's `system/init` advertises `interrupt_send_now_v1`. Any other
    /// CLI reads the same request as a plain interrupt, which would stop the
    /// turn and its background agents.
    send_now_advertised: bool,
    send_now: Option<chat::SendNow>,
    /// What was written for the current request. Until every queued message
    /// has been admitted the request is held back, and this stays empty.
    send_now_request: Option<SendNowRequest>,
    /// The notification key of a turn that made way for a Send now, while
    /// the messages it made way for have yet to start. Their turn carries on
    /// its run and settles it; should none start, this one settles then.
    hand_over: Option<String>,
    submissions: HashMap<String, Submission>,
    queued: Vec<chat::QueuedMessage>,
    /// What became of the courier's last steer, once Claude Code said:
    /// taken as it starts the message, refused as it drops it.
    courier_steer: Option<Result<(), crate::chat::runtime::Rejection>>,
    /// The turn ended before taking a message the courier steered in, which
    /// starts the next; the conversation stays busy until it does.
    awaiting_courier: bool,
    /// The turn in which Claude Code refused a courier steer. That turn takes
    /// no further one, which the courier delivers after it instead.
    courier_refused_turn: Option<u64>,
    interruption: Option<StopProgress>,
    /// Unanswered Stops, including recent controls already retired by a
    /// result or the other attempt's answer.
    stop_requests: VecDeque<StopRequest>,
    /// A between-turn Stop can share the next turn's generation.
    between_turn_stop_generation: Option<u64>,
    /// What Claude Code last reported of the turn. The status shows it
    /// unless the turn is being stopped or compacting the conversation, and
    /// goes back to it should Claude Code refuse the Stop or the compaction
    /// end.
    reported: String,
    /// The last turn ended because the reader stopped it, which neither the
    /// idle state Claude reports after its result nor the last decision it
    /// left being answered may turn back into a finished turn. Cleared when
    /// the next turn starts.
    ended_interrupted: bool,
    /// Whether this turn has shown where it was stopped: Claude Code records
    /// a stop as a user message, which is drawn as the marker in its place.
    stop_marked: bool,
    /// The marker of a stop Claude Code recorded before it answered the
    /// person's Stop, while it held a courier message: its answer says
    /// whether the stopped turn took the message in, which then shows ahead
    /// of the marker.
    held_stop_notice: Option<HeldStopNotice>,
    /// The calls the last tool results refused, in the conversation they
    /// ran in. Claude Code words a call cut short by a stop as the person
    /// declining it, and only the stop's record, which follows, tells the
    /// two apart.
    refused_calls: Vec<ScopedId>,
    attention_generation: u64,
    suggestion_turn: Option<(u64, String)>,
    /// The published start of the current result-delimited turn. Busy may
    /// stay true between turns while background permission decisions remain.
    turn_start: TurnStart,
    /// The command that owns this result, even after the start is confirmed.
    turn_prompt: Option<String>,
    /// Claude reported this exact prompt, even if it has no async queue entry
    /// or confirmed model turn yet.
    turn_prompt_received: bool,
    /// An idle report may arrive before the person presses Stop, before its
    /// acknowledgement, or before the turn's result.
    idle_result: Option<IdleResult>,
    retired_prompts: VecDeque<String>,
    root_message_starts: VecDeque<[u8; 32]>,
    root_results: VecDeque<[u8; 32]>,
    deferred_attention: HashMap<u64, DeferredAttention>,
    saved_root: Option<PathBuf>,
    saved_source: Option<saved::Source>,
    turn_carriers: stop_markers::Carriers,
    execution: Option<crate::model::RunId>,
    pending: HashMap<String, Value>,
    retired: VecDeque<String>,
    controls: HashMap<String, Value>,
    unknown_frames: HashSet<String>,
    streams: ActiveMessages,
    stream_events: StreamEventIds,
    carrier_offsets: HashMap<String, usize>,
    message_offsets: HashMap<ScopedId, usize>,
    message_order: VecDeque<ScopedId>,
    carrier_items: HashMap<String, Vec<String>>,
    carrier_parent: HashMap<String, String>,
    carrier_order: VecDeque<String>,
    retracted: std::collections::HashSet<String>,
    retracted_order: VecDeque<String>,
    tools: HashMap<ScopedId, Tool>,
    tool_bodies: Bodies,
    /// Agent calls that published what their agent goes by. A child's own
    /// frames carry its type and task, which must not rename it. Bounded by
    /// `tools`.
    labelled_agents: HashSet<String>,
    /// Synthetic task rows shown before their Agent tool is known. Bounded by
    /// the same cache as task tools, so late correlation can retract one row.
    visible_task_rows: HashSet<String>,
    /// The tool each call shown as a file change was made with. A change has
    /// no place for the name, and an edit that fails is shown as its call
    /// again; the input says which tool that was only while it is still
    /// held, which a large write's never is.
    edit_tools: HashMap<ScopedId, String>,
    /// Skill calls whose instructions have not arrived, with the skill each
    /// asked for, oldest first. Only the transcript names the call a skill's
    /// instructions belong to; the wire names just the skill's directory.
    skill_loads: VecDeque<(ScopedId, String)>,
    /// The files this conversation handed Claude by their path, newest last
    /// (see `file_references`). Reading one is what the reader asked for in
    /// attaching it, so Claude Code's request to read it, which it makes for
    /// a file outside its working directories, is granted without asking
    /// again. Bounded by `MAX_ATTACHED_FILES`.
    attached_files: VecDeque<PathBuf>,
    /// Skill calls whose output is the instructions they loaded, which the
    /// call's "Launching skill" result must not replace. Bounded by `tools`.
    loaded_skills: HashSet<ScopedId>,
    /// The conversation's own calls that change its plan, by call ID, until
    /// their results say whether they did. Bounded by `MAX_TOOLS`.
    plan_calls: HashMap<String, PlanCall>,
    /// The conversation's to-do list as Claude Code's task tools built it,
    /// which is its plan.
    plan_tasks: PlanTasks,
    tool_inputs: HashMap<ScopedId, String>,
    tool_input_order: VecDeque<ScopedId>,
    dismissed_denials: VecDeque<String>,
    /// Calls Claude Code's permission check blocked, from its advisory, whose
    /// failed result is then the block rather than the call failing.
    /// Bounded by `MAX_TOOLS`.
    blocked_calls: VecDeque<ScopedId>,
    /// The blocked calls saved for the restored conversation, which its
    /// transcript does not record. Kept whole, as the history is.
    history_blocked_calls: HashSet<ScopedId>,
    permissions: Option<super::claude_permissions::Snapshot>,
    /// When the permission settings read or change still unanswered was
    /// sent; a reply this late is taken as lost.
    permissions_asked: Option<Instant>,
    /// The account's plans directory, the only place a proposed plan's file
    /// is read from; unknown when the launch names no configuration.
    plans: Option<PathBuf>,
    /// The last permission mode other than plan the session reported, which
    /// a plan may be approved back into.
    mode_before_plan: Option<String>,
    /// Plans proposed for the person to answer, oldest first, until their
    /// calls' results are settled from them.
    proposals: VecDeque<plan::Proposal>,
    tool_order: VecDeque<ScopedId>,
    /// Direct agents share the tool body budget but have their own eviction
    /// order. A busy child can make hundreds of calls before it returns.
    agent_order: VecDeque<ScopedId>,
    /// Running background tasks, oldest first.
    tasks: VecDeque<String>,
    /// Bounded origin metadata, not running state. Preserve the explicit
    /// native kind and the name the task started with through progress and
    /// terminal-notification replay: a progress frame's description is what
    /// the agent is doing now, such as "Running cat > …", not its name.
    report_tasks: VecDeque<(String, ReportTask, Body<String>)>,
    /// Background tasks Claude Code reported a shell command started, and
    /// those a subagent started, oldest first. Only a task's start says
    /// either; its progress and notification frames do not repeat it.
    command_tasks: VecDeque<String>,
    subagent_tasks: VecDeque<String>,
    /// Commands still running in the foreground of the call that started
    /// them. Claude Code reports a long foreground command as a task too, and
    /// names it by the command when it has no description; its notification
    /// is that call's own progress, which its result settles, and never
    /// reaches the model. Moving it to the background makes it a background
    /// task like any other.
    foreground_tasks: VecDeque<String>,
    /// How each background task a call started ended, by that call, oldest
    /// first: its status, the exit status its summary gave, and the summary.
    /// A replayed launch acknowledgement is settled from it.
    task_outcomes: VecDeque<(String, RememberedOutcome)>,
    /// How each background task ended, by the call that started it, as the
    /// restored transcript and its agents' sidecars recorded it. It is kept
    /// whole rather than bounded by count, since a replayed launch it does not
    /// name is shown as never having been settled.
    history_outcomes: HashMap<String, TaskOutcome>,
    /// Background commands still waiting for their task's notification, by
    /// the call that launched them, oldest first.
    launches: VecDeque<ScopedId>,
    /// The rows of those commands that the tool cache has since let go of.
    /// A long command can outlast hundreds of later calls; its row is still
    /// on screen as Running, and its notification must still settle it.
    evicted_launches: HashMap<ScopedId, Tool>,
    /// Exact successful child failure/result and task-notification receipts,
    /// not bodies or running work. Changed payloads remain observable.
    failure_receipts: VecDeque<[u8; 32]>,
    /// Recent live deliveries in arrival order, with separate limits for
    /// pending pauses and final reports.
    delivered_task_endings: VecDeque<DeliveredTaskEnding>,
    /// Agents whose report was handed back as a peer message, newest last,
    /// so the notification that follows it does not show it again.
    handed_back: VecDeque<String>,
    background_agents: HashSet<String>,
    /// Agents whose settled run `SendMessage` started again: their tool row
    /// still shows the earlier outcome, which the next receipt must replace.
    restarted_agents: VecDeque<String>,
    /// The background agents last reported as waiting on background work of
    /// their own. Any sign of life from one means it has resumed.
    waiting_agents: HashSet<String>,
    /// The agent ID Claude Code gave each agent it runs in the background,
    /// with the Agent tool call that started it, oldest first. A task's frames
    /// name the agent by this ID, and after `SendMessage` resumes it, by no
    /// tool call of its own.
    agent_calls: VecDeque<(String, String)>,
    /// The Agent tool calls whose agent ID this conversation has reported,
    /// so a replayed page does not report again what its history did.
    addressed_agents: HashSet<String>,
    /// The Agent tool call each agent task Claude reported was started by,
    /// with the task, oldest first: what stopping one subagent addresses,
    /// whether it runs in the foreground or the background.
    agent_task_calls: VecDeque<(String, String)>,
    /// Agent tool calls whose agent ended, with how, oldest first, so a
    /// delayed launch acknowledgement cannot reopen it and a refused result
    /// cannot turn a stop into a failure.
    ended_agents: VecDeque<(String, ToolStatus)>,
    /// Earlier tool occurrences of an explicitly resumed provider agent.
    /// Receipts for them must not revive or fail the current occurrence.
    superseded_agents: VecDeque<String>,
    /// Calls that started an agent or a forked skill inside another agent.
    /// Claude Code forwards their conversations with `parent_tool_use_id`
    /// naming that call; they are a worker's helpers, never children of this
    /// conversation. Kept apart from the tool cache, which a busy team of
    /// workers turns over long before their helpers finish.
    nested_calls: NestedIds,
    /// Messages sent inside another agent, which can resume a helper under
    /// that call. Only its forwarded conversation is set aside by them: a
    /// worker can also message one of this conversation's own agents, whose
    /// lifecycle then names that call.
    nested_messages: NestedIds,
    /// The tasks of those helpers, and the tasks they start. Their lifecycle
    /// frames reach this conversation too, the later ones naming only the
    /// task.
    nested_tasks: NestedIds,
    /// Agents the background level ended before their notice arrived. That
    /// notice, when it comes, still says how they went.
    unreported_agents: VecDeque<String>,
    /// Every live background task, by task ID, as Claude Code's last
    /// `background_tasks_changed` level reported it in this process; `None`
    /// until the first one. A task that leaves it is no longer running,
    /// whether or not its own notification arrived.
    background_level: Option<HashSet<String>>,
    /// The tasks in that level that are activity, unlike a watcher: what an
    /// agent can be waiting on.
    level_activity: HashSet<String>,
    /// The task that started each task Claude Code reported, oldest first, at
    /// any depth, so work started by a waiting agent's helper still counts as
    /// that agent's.
    task_parents: VecDeque<(String, String)>,
    /// Waiting agents with no work of their own left in the level, with when
    /// each counts as ended unless Claude Code resumes it first.
    stranded_agents: HashMap<String, Instant>,
    /// Every task seen to start and not yet to end, of any type, for the
    /// count before Claude Code reports its level. Oldest first. A
    /// conversation reset keeps them: they belong to the process.
    started_tasks: VecDeque<String>,
    /// The live background task count last published; see
    /// [`Self::background_tasks`].
    published_background_tasks: usize,
    /// What Claude Code will run in this conversation by itself.
    schedule: schedule::Tracker,
    restore_durable_schedule: bool,
    /// Whether cagents keeps the conversation's schedule: Claude Code was
    /// launched with cagents' scheduling tools in place of its own.
    owned_schedule: bool,
    /// The call each background shell task Claude Code reported belongs to,
    /// oldest first, so the level can settle that call's row.
    command_task_calls: VecDeque<(String, String)>,
    /// Historical runs with no live process evidence yet. A fresh child
    /// carrier or API stream can prove that this occurrence resumed.
    unconfirmed_agents: HashSet<String>,
    /// Current failure notices, retired only by an accepted human prompt.
    recent_failed_agents: VecDeque<String>,
    /// Consumed human inputs; replay acknowledgements must not advance scope.
    accepted_user_prompts: VecDeque<String>,
    models: Vec<Model>,
    /// The full model ID each listed model resolves to, where Claude Code
    /// said: `opus` to `claude-opus-5-5`, `fable` to `claude-fable-5-1`.
    resolved: HashMap<String, String>,
    resolved_labels: HashMap<String, String>,
    /// The listed model the conversation is on: the one launched with,
    /// chosen since, or the listed model the latest turn's full ID stands for.
    selected: Option<String>,
    /// The full model ID the latest turn reported running on, which keys the
    /// result's per-model usage.
    running: Option<String>,
    running_reasoning: Option<String>,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
    reasoning: Option<String>,
    fast_mode: Option<chat::FastMode>,
    commands: Vec<SlashCommand>,
    /// The commands the session's latest described list names without
    /// Claude Code's mark for its own: the user's, the project's and
    /// plugins'. Empty when the list marks none, as a version without the
    /// mark sends it, since then nothing tells them apart.
    authored: HashSet<String>,
    /// The skills the session reported when it began its latest turn.
    skills: HashSet<String>,
    /// The name each command goes by in a turn's lists, keyed to the name
    /// Claude Code shows for it. A plugin's skill is shown by its own name
    /// but listed by the plugin's, and the session gives the second as an
    /// alias of the first.
    aliases: HashMap<String, String>,
    usage: Usage,
    /// The last observed root model and the last window from a turn result.
    /// Context reports can give a different window, so compare results with
    /// one another even across a conversation reset.
    context_model: Option<String>,
    context_result_window: Option<u64>,
    context_usage_stale: bool,
    history: Option<History>,
    /// Why a resumed conversation's saved history could not be read. The
    /// provider still resumes it; the transcript says what is missing.
    history_error: Option<String>,
    /// A saved directory is gone; only its exact persisted history is readable.
    history_only: bool,
    forced_history: bool,
    /// A compaction boundary arrived, so the provider context that follows
    /// is the summary standing in for the turns before it.
    compaction_summary_due: bool,
    tracked_compaction: Option<ManualCompaction>,
    /// The compaction Claude Code last reported failed, which the status
    /// says until the turn reports something else.
    compaction_failed: bool,
    /// The running main turn received content this version cannot show.
    turn_unsupported_content: bool,
    /// The running main turn produced something the transcript can show.
    turn_visible_content: bool,
}

impl Claude {
    /// Reads what a live message's schedule calls and their results change;
    /// see [`schedule`]. Historical tool results do not establish that their
    /// jobs still exist.
    fn observe_schedule(&mut self, frame: &Value) {
        let Some(blocks) = frame["message"]["content"].as_array() else {
            return;
        };
        let now = self.schedule.now();
        for block in blocks {
            match string(block, "type") {
                "tool_use" if schedule::schedules(string(block, "name")) => {
                    self.schedule
                        .call(string(block, "id"), string(block, "name"), &block["input"]);
                }
                "tool_result" => {
                    // The structured result is the frame's, so it is this
                    // block's only when the frame has no other; otherwise the
                    // tracker reads what it can from the result's text.
                    let structured = if blocks.len() == 1 {
                        structured_result(frame)
                    } else {
                        &Value::Null
                    };
                    self.schedule.result(
                        string(block, "tool_use_id"),
                        block["is_error"].as_bool() == Some(true),
                        structured,
                        &content_text(&block["content"]),
                        now,
                        self.session_id
                            .as_deref()
                            .map(|session| (self.cwd.as_path(), session)),
                    );
                }
                _ => {}
            }
        }
    }
}

/// A usage-limit notice as a sentence, or nothing while the limit is not
/// biting.
///
/// The frame carries a tagged object, and interpolating it put a JSON object
/// on the status line - the one row a reader watches while a turn runs. An
/// allowed request is silent for the same reason an idle thread is: a session
/// inside its limit has nothing to report. The reset time is named where the
/// frame carries one, because "wait" without "until when" is not actionable;
/// both spellings are read because the field has travelled under each.
fn rate_limit_detail(info: &Value) -> String {
    let resets = info["resets_at"]
        .as_u64()
        .or_else(|| info["resetsAt"].as_u64())
        .map(|at| format!(", resets at {}", clock_label(at * 1_000)))
        .unwrap_or_default();
    match info["status"].as_str() {
        Some("allowed") | None => String::new(),
        Some("allowed_warning") => format!("Approaching Claude's usage limit{resets}"),
        Some("rejected") => format!("Claude's usage limit is reached{resets}"),
        Some(other) => format!("Claude usage limit {other}{resets}"),
    }
}

/// Only a provider-suggested allow rule scoped to this tool action can be
/// remembered. Never accept mode changes, whole-tool rules or directory grants.
fn session_permission_suggestions(request: &Value) -> Option<Value> {
    if request["suppress_always_allow_rule"].as_bool() == Some(true) {
        return None;
    }
    let suggestions = request["permission_suggestions"].as_array()?;
    if suggestions.is_empty() || suggestions.len() > 16 {
        return None;
    }
    let tool = request["tool_name"].as_str()?;
    let mut scoped = Vec::new();
    for suggestion in suggestions {
        if string(suggestion, "type") != "addRules" || string(suggestion, "behavior") != "allow" {
            return None;
        }
        let rules = suggestion["rules"].as_array()?;
        if rules.is_empty() || rules.len() > 16 {
            return None;
        }
        for rule in rules {
            let content = rule["ruleContent"].as_str()?.trim();
            if string(rule, "toolName") != tool
                || content.is_empty()
                || content.starts_with('*')
                || matches!(content, "/**" | "/*" | "*:*" | ":*")
                || content.len() > 4096
                || content.chars().any(char::is_control)
            {
                return None;
            }
        }
        scoped.push(
            json!({"type":"addRules", "rules":rules, "behavior":"allow", "destination":"session"}),
        );
    }
    Some(Value::Array(scoped))
}

/// SDK permission reasons can carry ANSI escapes. Keep them plain on every surface.
/// What a permission request asks, as the surface sets it: the sentences
/// Claude Code gave, then what would be done as a fenced block.
///
/// The surface sets what precedes the first fence as prose and the block as
/// literal text, so the block is where a command or a patch can be read as
/// what it is. The input used to follow the sentences as one line of JSON,
/// which the surface could only set as more of the sentence. A command is
/// shown as the command, an edit as the patch it would make, and anything
/// else as its input with one argument to a line.
fn permission_description(name: &str, input: &Value, sentences: &[&str]) -> String {
    let mut question: Vec<&str> = sentences
        .iter()
        .map(|sentence| sentence.trim())
        .filter(|sentence| !sentence.is_empty())
        .collect();
    let changes = super::claude_edits::changes(name, input);
    let bash_notes = if name == "Bash" {
        bash_notes(input)
    } else {
        Vec::new()
    };
    let (language, payload) = match (&changes, name) {
        (Some(changes), _) => {
            // A patch does not say which file it is for.
            question.extend(changes.iter().map(|change| change.path.as_str()));
            (
                "diff",
                changes
                    .iter()
                    .map(|change| change.diff.as_str())
                    .collect::<String>(),
            )
        }
        (None, "Bash") if !string(input, "command").is_empty() => {
            // Claude's own account of the command, where it gave one, then
            // what else the command is asked with.
            question.push(string(input, "description").trim());
            question.extend(bash_notes.iter().map(String::as_str));
            question.retain(|sentence| !sentence.is_empty());
            ("sh", string(input, "command").to_owned())
        }
        // Any other tool's arguments read one to a line, as its step shows
        // them.
        _ => ("text", crate::chat::readable::value(input)),
    };
    // A call without arguments has nothing to show beneath the question.
    if payload.trim().is_empty() {
        return question.join("\n");
    }
    // The surface reads the block as running from the first fence to the
    // last, so a fence inside the payload is part of it and needs no longer
    // fence around it.
    format!(
        "{}\n\n```{language}\n{}\n```",
        question.join("\n"),
        payload.trim_end_matches('\n')
    )
}

/// What a tool call would do, as the line that summarizes its approval:
/// the command `Bash` runs, or another tool's single argument. Whole only
/// when the call carries nothing else that changes what it does. `None`
/// for an edit, whose patch a line can't show, or a call of several
/// arguments.
fn approval_line(name: &str, input: &Value) -> Option<chat::ApprovalLine> {
    if matches!(
        name,
        "Edit" | "MultiEdit" | "Write" | "NotebookEdit" | "AskUserQuestion"
    ) || super::claude_edits::changes(name, input).is_some()
    {
        return None;
    }
    if name == "Bash" {
        let command = string(input, "command");
        return (!command.trim().is_empty()).then(|| chat::ApprovalLine {
            tool: name.to_owned(),
            target: chat::ApprovalTarget::Command(command.to_owned()),
            whole: command_alone(input),
        });
    }
    chat::ApprovalLine::single_argument(name, input)
}

/// The arguments of Claude's Bash that its command and Claude's account
/// of it fully convey. A time limit is conveyed only up to Claude's own
/// default; see [`BASH_DEFAULT_TIMEOUT_MS`].
const BASH_CONVEYED: [&str; 3] = ["command", "description", "timeout"];

/// How long Claude's Bash lets a command run when no time limit is given.
/// A longer limit lets the command go on longer than the person expects.
const BASH_DEFAULT_TIMEOUT_MS: u64 = 120_000;

/// Bash arguments known to widen what a command does, with how the
/// request says so. Each counts only when set: Claude sends them as
/// `false` too.
const BASH_WIDENING: [(&str, &str); 2] = [
    (
        "dangerouslyDisableSandbox",
        "The command would run outside the sandbox.",
    ),
    (
        "run_in_background",
        "The command would keep running in the background.",
    ),
];

/// Whether a Bash call's input is its command and nothing that widens
/// it. Anything not known to be conveyed, including an argument Claude
/// adds later, keeps the request from reading as the command alone.
fn command_alone(input: &Value) -> bool {
    input.as_object().is_some_and(|input| {
        input.iter().all(|(key, value)| match key.as_str() {
            "timeout" => !long_timeout(value),
            key if BASH_CONVEYED.contains(&key) => true,
            key => BASH_WIDENING.iter().any(|(known, _)| *known == key) && absent(value),
        })
    })
}

/// A Bash time limit longer than Claude's default, or one that isn't a
/// number of milliseconds.
fn long_timeout(value: &Value) -> bool {
    !value.is_null()
        && value
            .as_u64()
            .is_none_or(|limit| limit > BASH_DEFAULT_TIMEOUT_MS)
}

/// What a Bash call is asked with beyond its command, as lines beside it:
/// a sentence for each flag known to widen it and a time limit longer
/// than the default, then any other argument as `key: value`.
fn bash_notes(input: &Value) -> Vec<String> {
    let mut notes: Vec<String> = BASH_WIDENING
        .iter()
        .filter(|(key, _)| !absent(&input[key]))
        .map(|(_, sentence)| (*sentence).to_owned())
        .collect();
    let timeout = &input["timeout"];
    let readable_limit = timeout.as_u64().filter(|_| long_timeout(timeout));
    if let Some(limit) = readable_limit {
        notes.push(format!(
            "The command may run for up to {}.",
            duration_words(limit)
        ));
    }
    let others: serde_json::Map<String, Value> = input
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(key, _)| match key.as_str() {
            "timeout" => readable_limit.is_none() && long_timeout(timeout),
            key => {
                !BASH_CONVEYED.contains(&key)
                    && !BASH_WIDENING.iter().any(|(known, _)| *known == key)
            }
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    if !others.is_empty() {
        notes.push(crate::chat::readable::value(&Value::Object(others)));
    }
    notes
}

/// `milliseconds` in words: `10 minutes`, `150 seconds`.
fn duration_words(milliseconds: u64) -> String {
    let (count, unit) = if milliseconds.is_multiple_of(60_000) {
        (milliseconds / 60_000, "minute")
    } else {
        (milliseconds.div_ceil(1_000), "second")
    };
    format!("{count} {unit}{}", if count == 1 { "" } else { "s" })
}

/// An argument given as unset.
fn absent(value: &Value) -> bool {
    matches!(value, Value::Null | Value::Bool(false))
}

fn clean_permission_text(value: &str) -> String {
    let mut chars = value.chars().peekable();
    let mut plain = String::new();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' {
            match chars.next() {
                Some('[') => {
                    for code in chars.by_ref() {
                        if ('@'..='~').contains(&code) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    while let Some(code) = chars.next() {
                        if code == '\u{7}' || (code == '\u{1b}' && chars.next() == Some('\\')) {
                            break;
                        }
                    }
                }
                _ => {}
            }
        } else if !ch.is_control() || ch == '\n' || ch == '\t' {
            plain.push(ch);
        }
    }
    plain
}

/// The note a refusal of a tool call carries to Claude: the reason, or what
/// to do instead.
fn denial_note_field() -> Field {
    Field {
        id: chat::DENIAL_NOTE.into(),
        label: "Note to Claude".into(),
        description: "Sent only if you deny: why, or what to do instead.".into(),
        choices: Vec::new(),
        multiple: false,
        secret: false,
        initial: String::new(),
        choices_only: false,
    }
}

/// What the person wrote in an answer's [`chat::DENIAL_NOTE`], trimmed.
fn denial_note(answers: &[chat::Answer]) -> Result<String, String> {
    let mut notes = answers
        .iter()
        .filter(|answer| answer.field == chat::DENIAL_NOTE);
    let Some(answer) = notes.next() else {
        return Ok(String::new());
    };
    if notes.next().is_some() || answer.values.len() > 1 {
        return Err("A refusal carries one note".into());
    }
    Ok(answer
        .values
        .first()
        .map(|note| note.trim().to_owned())
        .unwrap_or_default())
}

fn choice(id: &str, label: &str) -> Choice {
    Choice {
        id: id.into(),
        label: label.into(),
        description: String::new(),
    }
}
fn string<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or("")
}
/// What an Agent call names its agent and its task: the name its tab goes
/// by, as [`agent_label`] picks it, and the task's description, each as the
/// live call reports them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct AgentLabel {
    kind: String,
    description: String,
}
impl AgentLabel {
    /// The most of each kept, so indexing thousands of calls stays small.
    const LIMIT: usize = 256;

    fn of(input: &Value) -> Self {
        let bounded = |text: &str| text.chars().take(Self::LIMIT).collect::<String>();
        Self {
            kind: bounded(agent_label(
                string(input, "name"),
                string(input, "description"),
                string(input, "subagent_type"),
            )),
            description: bounded(string(input, "description").trim()),
        }
    }

    fn len(&self) -> usize {
        self.kind.len() + self.description.len()
    }

    fn is_empty(&self) -> bool {
        self.kind.is_empty() && self.description.is_empty()
    }
}
/// What an agent goes by: the name its Agent call asked for, else the first
/// line of the short task description it was given, else its agent type.
/// Several agents share a type, such as `general-purpose`, so the type, which
/// the call's own card still shows, is the last resort.
fn agent_label<'a>(name: &'a str, description: &'a str, agent_type: &'a str) -> &'a str {
    [name, description, agent_type]
        .into_iter()
        .find_map(|text| text.lines().map(str::trim).find(|line| !line.is_empty()))
        .unwrap_or_default()
}
fn required<'a>(value: &'a Value, key: &str) -> Result<&'a str, String> {
    value[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("Claude protocol frame is missing {key}"))
}
/// Explicit child API/result failures retain their original diagnostic in
/// history as well as transient status. A carrier identifies exact replay;
/// without one, distinct actual receipts must never share a fabricated ID.
fn child_failure_item(frame: &Value, source: &str, message: String) -> Item {
    let carrier = frame["uuid"]
        .as_str()
        .filter(|id| !id.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let mut item = text_item(
        format!("claude-{source}:{carrier}:0"),
        Role::System,
        message,
        false,
    );
    chat::failure::mark_provider_error(Provider::Claude, &mut item);
    item
}

/// Hash the already parsed frame without allocating another full diagnostic.
/// UUID-less receipts have no replay authority and are always processed.
fn scoped_failure_receipt(frame: &Value) -> Result<Option<[u8; 32]>, String> {
    if frame["uuid"]
        .as_str()
        .filter(|id| !id.trim().is_empty())
        .is_none()
    {
        return Ok(None);
    }
    struct HashWriter(sha2::Sha256);
    impl std::io::Write for HashWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            sha2::Digest::update(&mut self.0, bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut writer = HashWriter(<sha2::Sha256 as sha2::Digest>::new());
    serde_json::to_writer(&mut writer, frame).map_err(|error| error.to_string())?;
    Ok(Some(sha2::Digest::finalize(writer.0).into()))
}

/// A child frame belongs to its agent's transcript, even when Claude gives it
/// the wire role `user` for an internal prompt or tool result.
fn route_subagent_events(events: &mut Vec<Event>, start: usize, parent: &str) {
    let child: Vec<_> = events
        .drain(start..)
        .filter(|event| {
            // Helpers delegated by this worker are its own dependencies. Their
            // Agent tool rows remain in its transcript, but listing them as
            // peers double-counts the lead's direct delegated work.
            match event {
                Event::Subagent { id, .. } => id == parent,
                Event::AgentAddress(_) => false,
                Event::Status { .. }
                | Event::Usage(_)
                | Event::TurnStarted
                | Event::TurnSettled => false,
                _ => true,
            }
        })
        .map(|event| match event {
            Event::Item(mut item) => {
                if item.role == Role::User {
                    item.role = Role::System;
                }
                Event::SubagentItem {
                    id: parent.into(),
                    item,
                }
            }
            Event::TextDelta {
                id,
                role,
                thinking,
                delta,
            } => Event::SubagentTextDelta {
                id: parent.into(),
                item_id: id,
                role: if role == Role::User {
                    Role::System
                } else {
                    role
                },
                thinking,
                delta,
            },
            Event::ItemsRemoved { ids } => Event::SubagentItemsRemoved {
                id: parent.into(),
                ids,
            },
            Event::Error { message, .. } => Event::Subagent {
                id: parent.into(),
                kind: String::new(),
                description: String::new(),
                // A retryable API error is not proof that the task stopped, so
                // its status stays. Nor is it a question for the person: only
                // a request, or a provider asking for input, waits on them. A
                // usage limit is the account's, which the conversation reports
                // as limited until it resets; the error stays the agent's
                // detail until it shows signs of life or its task settles.
                status: None,
                background: None,
                model: None,
                waiting: None,
                detail: Some(message),
            },
            event => event,
        })
        .collect();
    events.extend(child);
}
fn slash_command_prompt(content: &str) -> Option<String> {
    let (name, args, trailing) = crate::chat::claude_command_parts(content)?;
    if !trailing.trim().is_empty() {
        return None;
    }
    Some(if args.is_empty() {
        name.into()
    } else {
        format!("{name} {args}")
    })
}

/// Only a person's new prompt advances the scope of recent failures.
fn actual_user_prompt(frame: &Value) -> bool {
    if string(frame, "type") != "user"
        || model_only(frame)
        || frame["origin"]["kind"]
            .as_str()
            .is_some_and(|kind| kind != "human")
    {
        return false;
    }
    let content = &frame["message"]["content"];
    let prompt = content.is_string()
        || content.as_array().is_some_and(|blocks| {
            !blocks
                .iter()
                .any(|block| string(block, "type") == "tool_result")
                && blocks
                    .iter()
                    .any(|block| matches!(string(block, "type"), "text" | "image" | "document"))
        });
    prompt && delivery(frame).is_empty()
}

/// Name the opening from human text on the saved chain, using images
/// from the same submission to recognize a short attachment question.
fn opening_title(frame: &Value) -> Option<crate::chat::OpeningTitle> {
    if !actual_user_prompt(frame)
        || frame["isSidechain"] == true
        || !string(frame, "teamName").is_empty()
        || !string(frame, "parent_tool_use_id").is_empty()
        || [
            "isSynthetic",
            "isCompactSummary",
            "isVisibleInTranscriptOnly",
        ]
        .iter()
        .any(|key| frame[*key] == true)
        || stop_record(&frame["message"])
    {
        return None;
    }
    let content = &frame["message"]["content"];
    let has_image = content
        .as_array()
        .is_some_and(|blocks| blocks.iter().any(|block| block["type"] == "image"));
    let title = |text: &str| {
        let text = text.trim();
        if model_only_note(text)
            || text.starts_with(SKILL_DIRECTORY)
            || text.starts_with("<local-command-")
            || hook_feedback(text)
        {
            return None;
        }
        crate::chat::OpeningTitle::from_text_with_images(
            slash_command_prompt(text).as_deref().unwrap_or(text),
            has_image,
        )
    };
    if let Some(text) = content.as_str() {
        return title(text);
    }
    let mut fallback = None;
    for block in content.as_array()? {
        let candidate = match block["type"].as_str() {
            Some("text") => block["text"].as_str().and_then(title),
            Some("image") => Some(crate::chat::OpeningTitle::Image),
            Some("document") => Some(crate::chat::OpeningTitle::Conversation),
            _ => None,
        };
        if let Some(candidate) = candidate {
            if !candidate.provisional() {
                return Some(candidate);
            }
            fallback.get_or_insert(candidate);
        }
    }
    fallback
}

/// What a user frame Claude Code wrote on another agent's behalf delivers,
/// or nothing for a frame the user wrote.
///
/// The harness tags these frames with an `origin`: `peer` for a subagent's
/// hand-back, a teammate's message or another session's, and
/// `task-notification` for background work changing state. A frame without
/// one is recognized by the envelope the harness wraps around its content,
/// which is the only form a replayed or older frame is known to carry. A
/// frame cagents itself sent is marked `human` and never reinterpreted, so a
/// user quoting such an envelope still sees their own message.
fn delivery(frame: &Value) -> Vec<ItemContent> {
    let origin = &frame["origin"];
    let content = message_text(&frame["message"]["content"]);
    match string(origin, "kind") {
        "human" => Vec::new(),
        "peer" => {
            let mut peer = content
                .as_deref()
                .and_then(peer_envelope)
                .unwrap_or_default();
            if let Some(body) = origin["body"].as_str() {
                peer.body = body.into();
            }
            if let Some(name) = origin["name"].as_str() {
                peer.from = name.into();
            }
            if let Some(id) = origin["senderTaskId"].as_str() {
                peer.sender = id.into();
            }
            if peer.from.is_empty() {
                peer.from = string(origin, "from").into();
            }
            if peer.body.is_empty() {
                return Vec::new();
            }
            vec![peer.finish(origin["handback"].as_bool() == Some(true))]
        }
        "task-notification" => {
            let content = content.unwrap_or_default();
            let notices = task_notifications(&content);
            if notices.is_empty() && !content.trim().is_empty() {
                // Some changes are worded as plain text instead, such as the
                // user stopping background agents.
                let (summary, body) = content
                    .trim()
                    .split_once('\n')
                    .unwrap_or((content.trim(), ""));
                vec![ItemContent::Delivery {
                    kind: DeliveryKind::Notice,
                    from: String::new(),
                    sender: String::new(),
                    summary: summary.trim().into(),
                    body: body.trim().into(),
                }]
            } else {
                notices
            }
        }
        _ => {
            let Some(content) = content else {
                return Vec::new();
            };
            if let Some(peer) = peer_envelope(&content) {
                return vec![peer.finish(false)];
            }
            let teammates = teammate_messages(&content);
            if !teammates.is_empty() {
                return teammates;
            }
            // Without an origin, only a frame that is nothing but the
            // envelope is the harness's; a user may mention one in passing.
            if content.trim_start().starts_with(NOTIFICATION_OPEN) {
                task_notifications(&content)
            } else {
                Vec::new()
            }
        }
    }
}

/// Claude marks as meta what it injects for the model alone, such as a
/// skill's body. A peer's delivery is marked too, being meta to the model,
/// but is a message to the reader. The broader isSynthetic flag cannot prove
/// model-only intent: visible compact summaries carry that flag as well.
fn model_only(frame: &Value) -> bool {
    frame["isMeta"].as_bool() == Some(true) && string(&frame["origin"], "kind") != "peer"
}

/// Whether a record Claude Code saved as meta shows anything once read. Only
/// what Claude Code also streams does, so a reopened chat shows the steps the
/// live one did: the instructions a skill call loaded, and what a hook said
/// back. The rest it saves as meta never reaches the wire: a goal's setup
/// note, a scheduled wakeup's prompt, the prompt resuming a response a
/// classifier stopped or a stream cut off, and what a typed command expanded
/// into, whose instructions name no call.
fn saved_context_shown(frame: &Value) -> bool {
    let content = &frame["message"]["content"];
    string(frame, "type") == "user"
        && string(&frame["origin"], "kind").is_empty()
        && recorded_notification(frame).is_none()
        && match injected(content) {
            Injected::Skill { .. } => frame["sourceToolUseID"].is_string(),
            Injected::ModelOnly => false,
            Injected::Other => message_text(content).is_some_and(|text| hook_feedback(&text)),
        }
}

/// What Claude Code put in front of the model on its own, by what it says.
#[derive(Debug, PartialEq, Eq)]
enum Injected<'a> {
    /// The instructions a skill loads, which open by naming the skill's
    /// directory, followed by the body Claude Code read from it.
    Skill { directory: &'a str, body: String },
    /// Bookkeeping meant for the model alone, which says nothing a reader
    /// does not already see: how an image the reader sees was scaled or where
    /// it was saved, a harness reminder, the caveat before a local command's
    /// record, and a reloaded skill's note that its instructions follow.
    ModelOnly,
    /// Anything else, which is shown, compactly, as what it is.
    Other,
}

const SKILL_DIRECTORY: &str = "Base directory for this skill: ";
/// Where a reopened chat's page puts the call a saved skill's instructions
/// name, which may be on an earlier page.
const SKILL_CALL: &str = "_cagents_skill_call";
/// The block a saved skill's instructions stand for in the history index:
/// none of the record's own, as they name their call in `sourceToolUseID`.
const SKILL_INSTRUCTIONS: usize = usize::MAX;

fn injected(content: &Value) -> Injected<'_> {
    // A skill's body is a single text, which the transcript stores as a
    // string and the wire as one text block.
    let first = content.as_str().or_else(|| {
        content
            .as_array()
            .and_then(|blocks| blocks.first())
            .filter(|block| string(block, "type") == "text")
            .and_then(|block| block["text"].as_str())
    });
    if let Some(text) = first
        && let Some(rest) = text.strip_prefix(SKILL_DIRECTORY)
        && let Some(path) = rest.lines().next().map(str::trim)
        && let Some(directory) = path.rsplit('/').find(|part| !part.is_empty())
        && let Some(body) = message_text(content)
    {
        return Injected::Skill { directory, body };
    }
    let texts: Option<Vec<&str>> = match content {
        Value::String(text) => Some(vec![text.as_str()]),
        Value::Array(blocks) if !blocks.is_empty() => blocks
            .iter()
            .map(|block| (string(block, "type") == "text").then(|| string(block, "text")))
            .collect(),
        _ => None,
    };
    if texts.is_some_and(|texts| texts.iter().all(|text| model_only_note(text))) {
        Injected::ModelOnly
    } else {
        Injected::Other
    }
}

/// What a reader is told when the model refused and Claude Code withdrew its
/// reply to answer with another model. The frame is the harness's record of
/// the switch, not words for a reader.
const MODEL_REFUSAL_FALLBACK: &str = "The model declined this request, so Claude Code withdrew its reply and is answering with a fallback model.";

/// What a local slash command such as `/model` printed, which Claude Code
/// records as a user message wrapped in `<local-command-stdout>` or
/// `<local-command-stderr>` and coloured for a terminal. The reader is
/// shown the words, as a note from the app rather than as their own.
fn local_command_output(text: &str) -> Option<String> {
    let text = text.trim();
    let inner = ["local-command-stdout", "local-command-stderr"]
        .into_iter()
        .find_map(|tag| {
            text.strip_prefix(&format!("<{tag}>"))?
                .strip_suffix(&format!("</{tag}>"))
        })?;
    Some(clean_permission_text(inner).trim().to_owned())
}

/// The name Claude Code's context steps carry, as a call to no tool of the
/// agent's: what it put in front of the model that neither the reader nor
/// the agent wrote, kept with the work around it rather than as a notice.
const CONTEXT_STEP: &str = "Claude context";

/// Whether `text` is what a hook said back to the model, such as a Stop hook
/// keeping the turn going: `Stop hook feedback:` and what the hook said.
fn hook_feedback(text: &str) -> bool {
    text.split_once(" hook feedback:")
        .is_some_and(|(event, _)| {
            !event.is_empty() && event.chars().all(|c| c.is_ascii_alphabetic())
        })
}

/// Preserve opaque provider context without attributing it to the user, a
/// particular tool, or another agent: a finished step whose output is the
/// context itself, read on demand.
fn context_item(id: String, body: String) -> Item {
    // What a hook said back names the hook that said it.
    let hook = hook_feedback(&body);
    Item {
        id,
        role: Role::Assistant,
        content: ItemContent::Tool {
            name: if hook {
                super::HOOK_CONTEXT
            } else {
                CONTEXT_STEP
            }
            .into(),
            input: String::new(),
            output: body,
            status: ToolStatus::Succeeded,
        },
        started_at: None,
        at: None,
    }
}

/// Where compaction restarted the model's context, with the summary that
/// replaced the turns before it available on demand.
fn compaction_item(id: String, body: String) -> Item {
    notice_item(id, COMPACTED, body)
}

const COMPACTED: &str = "Context compacted";

/// The status while Claude Code compacts the conversation, by itself or
/// for `/compact`.
const COMPACTING: &str = "Claude is compacting the conversation";
/// The status once Claude Code says a compaction failed, until the turn
/// goes on to something else.
const COMPACTION_FAILED: &str = "Claude couldn't compact the conversation";
/// The status of a turn at work, with nothing more particular to say.
const WORKING: &str = "Claude is working";

fn notice_item(id: String, summary: &str, body: String) -> Item {
    Item {
        id,
        role: Role::System,
        content: ItemContent::Delivery {
            kind: DeliveryKind::Notice,
            from: String::new(),
            sender: String::new(),
            summary: summary.into(),
            body,
        },
        started_at: None,
        at: None,
    }
}

/// Why messages were skipped, in a sentence for each reason.
fn skipped_reasons(damaged: usize, oversized: usize) -> Vec<String> {
    let count = |count: usize| match count {
        1 => "One saved message".to_owned(),
        count => format!("{count} saved messages"),
    };
    let mut reasons = Vec::new();
    if damaged > 0 {
        reasons.push(format!(
            "{} could not be read: {} cut short, for example when Claude Code was stopped while saving.",
            count(damaged),
            if damaged == 1 { "it was" } else { "they were" }
        ));
    }
    if oversized > 0 {
        reasons.push(format!(
            "{} {} too large to show, such as a very long tool output.",
            count(oversized),
            if oversized == 1 { "is" } else { "are" }
        ));
    }
    reasons
}

/// What a transcript's skipped messages were, or `None` when none were
/// skipped. `marked` says each is marked where it was in the conversation.
fn skipped_records(
    damaged: usize,
    oversized: usize,
    marked: bool,
    resumes: bool,
) -> Option<String> {
    let mut lines = skipped_reasons(damaged, oversized);
    if lines.is_empty() {
        return None;
    }
    if marked {
        lines.push(
            if damaged + oversized == 1 {
                "It is marked where it was."
            } else {
                "Each is marked where it was."
            }
            .into(),
        );
    }
    lines.push(
        if resumes {
            "Everything else in the conversation is shown, and Claude Code continues it as usual."
        } else {
            "Everything else in the conversation is shown."
        }
        .into(),
    );
    Some(lines.join(" "))
}

/// Marks where messages that could not be shown were in a conversation.
fn gap_item(gap: Gap) -> Item {
    let Gap {
        at,
        damaged,
        oversized,
    } = gap;
    let total = damaged + oversized;
    let summary = match (damaged, oversized) {
        (1, 0) => "A message here could not be read".to_owned(),
        (_, 0) => format!("{damaged} messages here could not be read"),
        (0, 1) => "A message here is too large to show".to_owned(),
        (0, _) => format!("{oversized} messages here are too large to show"),
        _ => format!("{total} messages here are not shown"),
    };
    notice_item(
        format!("history-gap:{at}"),
        &summary,
        skipped_reasons(damaged, oversized).join(" "),
    )
}

/// A disclosure about the saved history itself, ahead of what it shows.
fn history_notice(summary: &str, body: String) -> Item {
    notice_item(format!("history-notice:{summary}"), summary, body)
}

fn unsupported_content_item(result: String) -> Item {
    Item {
        id: format!("{result}:unsupported-content"),
        role: Role::System,
        content: ItemContent::Delivery {
            kind: DeliveryKind::Notice,
            from: String::new(),
            sender: String::new(),
            summary: "Claude sent unsupported content, which was omitted".into(),
            body: String::new(),
        },
        started_at: None,
        at: None,
    }
}

/// The text of a message whose content is a string or a list of text blocks.
fn message_text(content: &Value) -> Option<String> {
    if let Some(text) = content.as_str() {
        return Some(text.into());
    }
    let blocks = content.as_array()?;
    let texts: Vec<&str> = blocks
        .iter()
        .filter(|block| string(block, "type") == "text")
        .map(|block| string(block, "text"))
        .collect();
    (texts.len() == blocks.len() && !texts.is_empty()).then(|| texts.concat())
}

/// A peer delivery as parsed, before its harness framing is removed.
#[derive(Default)]
struct Peer {
    from: String,
    sender: String,
    body: String,
}

impl Peer {
    /// The delivery with the framing the harness adds for the model removed.
    ///
    /// A hand-back opens with a paragraph telling the model the report is not
    /// the user's, then indents every line of the report so a forged frame
    /// inside it cannot sit at column zero. Neither is meant for a reader.
    fn finish(mut self, handback: bool) -> ItemContent {
        // An unnamed subagent is addressed by its task ID alone.
        if self.from == self.sender {
            self.from.clear();
        }
        let (report, body) = match self.body.strip_prefix("[Subagent hand-back]") {
            Some(framed) => (
                true,
                framed.split_once('\n').map_or("", |(_, report)| report),
            ),
            None => (handback, self.body.as_str()),
        };
        let body = if report {
            body.lines()
                .map(|line| line.strip_prefix("  ").unwrap_or(line.trim_start()))
                .collect::<Vec<_>>()
                .join("\n")
        } else {
            body.to_owned()
        };
        // A teammate's task ID repeats its name; only an opaque one tells
        // two senders of the same name apart.
        let sender = if !self.sender.is_empty()
            && self.sender.bytes().all(|byte| byte.is_ascii_alphanumeric())
        {
            self.sender
        } else {
            String::new()
        };
        ItemContent::Delivery {
            kind: if report {
                DeliveryKind::Report
            } else {
                DeliveryKind::Message
            },
            from: self.from,
            sender,
            summary: String::new(),
            body: body.trim().into(),
        }
    }
}

/// The value of attribute `name` among an element's `attributes`, with the
/// XML escapes the harness writes there undone.
fn attribute(attributes: &str, name: &str) -> Option<String> {
    let pattern = format!(" {name}=\"");
    let start = attributes.find(&pattern)? + pattern.len();
    let end = attributes[start..].find('"')?;
    Some(decode_xml_text(&attributes[start..start + end]))
}

/// Parses an `<agent-message>` or `<cross-session-message>` element, which is
/// how the harness presents a peer's message to the model. A queued
/// hand-back has no preface. Whatever follows the closing tag is the
/// harness's advice to the model and is dropped.
fn peer_envelope(content: &str) -> Option<Peer> {
    let content = without_preface(content);
    let (attributes, body) = ["agent-message", "cross-session-message"]
        .into_iter()
        .find_map(|tag| element(content, tag))
        .map(|(attributes, body, _)| (attributes, body))?;
    let from = attribute(attributes, "from").unwrap_or_default();
    Some(match attribute(attributes, "from-name") {
        Some(name) => Peer {
            from: name,
            sender: String::new(),
            body: body.into(),
        },
        None => Peer {
            from: from.clone(),
            sender: from,
            body: body.into(),
        },
    })
}

/// Parses the `<teammate-message>` elements an agent team's lead is sent,
/// one per message that arrived while it was busy.
///
/// A teammate going idle is announced the same way, as JSON. The final
/// message it carries is the teammate's report; an idle teammate with none
/// is only a notice.
fn teammate_messages(content: &str) -> Vec<ItemContent> {
    let mut rest = without_preface(content);
    let mut deliveries = Vec::new();
    while let Some((attributes, body, after)) = element(rest.trim_start(), "teammate-message") {
        rest = after;
        let from = attribute(attributes, "teammate_id").unwrap_or_default();
        let summary = attribute(attributes, "summary").unwrap_or_default();
        let event = serde_json::from_str::<Value>(body)
            .ok()
            .filter(|event| string(event, "type") == "idle_notification");
        let Some(event) = event else {
            deliveries.push(ItemContent::Delivery {
                kind: DeliveryKind::Message,
                from,
                sender: String::new(),
                summary,
                body: body.trim().into(),
            });
            continue;
        };
        let result = string(&event, "result").trim();
        let failure = string(&event, "failureReason").trim();
        // The event's own `summary` previews the last message the teammate
        // sent someone, not what it reports, so it is no heading.
        let summary = if failure.is_empty() {
            summary
        } else {
            format!("Stopped: {failure}")
        };
        deliveries.push(if result.is_empty() {
            ItemContent::Delivery {
                kind: DeliveryKind::Notice,
                summary: if summary.is_empty() {
                    format!("{from} is idle")
                } else {
                    format!("{from}: {summary}")
                },
                from,
                sender: String::new(),
                body: String::new(),
            }
        } else {
            ItemContent::Delivery {
                kind: DeliveryKind::Report,
                from,
                sender: String::new(),
                summary,
                body: result.into(),
            }
        });
    }
    deliveries
}

const NOTIFICATION_OPEN: &str = "<task-notification>";

/// What the harness answers for an agent that handed its report back as a
/// peer message, which the hand-back already showed.
const HANDED_BACK: &str = "This agent's report was delivered to you as a message";

/// What the harness answers for an agent that stopped before reporting.
const NOT_REPORTED: &str = "This agent has not reported yet";

/// What the harness answers for an agent that ended without handing a report
/// back, whose last words it withholds.
const UNSENT: &str = "The subagent ended without delivering a report";

/// What to show for a harness pointer in place of an agent's result: nothing
/// for a report already shown, and the pointer itself for one never made.
/// `None` when `result` is the report.
fn pointer(result: &str) -> Option<&str> {
    if result.starts_with(HANDED_BACK) {
        Some("")
    } else if result.starts_with(NOT_REPORTED) || result.starts_with(UNSENT) {
        Some(result)
    } else {
        None
    }
}

/// Parses the `<task-notification>` elements in `content`: the harness
/// telling the model a background command, monitor or agent finished or
/// produced an event. Text around them is the harness's advice to the model.
fn task_notifications(content: &str) -> Vec<ItemContent> {
    notification_elements(content)
        .into_iter()
        .map(task_notification)
        .collect()
}

/// The inner text of each `<task-notification>` element in `content`.
fn notification_elements(content: &str) -> Vec<&str> {
    const CLOSE: &str = "</task-notification>";
    let mut elements = Vec::new();
    let mut rest = content;
    while let Some(start) = rest.find(NOTIFICATION_OPEN) {
        let after = &rest[start + NOTIFICATION_OPEN.len()..];
        // A result or event quotes an agent or a command, either of which may
        // print the closing tag itself; the one the harness wrote is the last
        // before the next element.
        let next = after
            .find(&format!("\n{NOTIFICATION_OPEN}"))
            .unwrap_or(after.len());
        let Some(end) = after[..next].rfind(CLOSE) else {
            break;
        };
        elements.push(&after[..end]);
        rest = &after[next..];
    }
    elements
}

/// What a restored background command says when its session ended before
/// its notification was recorded.
const UNRECORDED_BACKGROUND_RESULT: &str =
    "Ran in the background until the session ended. Its result was not recorded.";

/// The calls a notification reports background work they started ended
/// for, each with how it ended. Only a notification that names its call and
/// says how it ended settles one: a Monitor's event names neither.
fn notified_calls(content: &str) -> Vec<(String, TaskOutcome)> {
    notified_call_tasks(content)
        .into_iter()
        .map(|(tool, _, outcome)| (tool, outcome))
        .collect()
}

fn notified_call_tasks(content: &str) -> Vec<(String, String, TaskOutcome)> {
    notification_heads(content)
        .into_iter()
        .filter_map(|head| {
            let tool = notification_field(head, "tool-use-id").filter(|tool| !tool.is_empty())?;
            let status = task_status(&notification_field(head, "status")?, false)?;
            let summary = notification_field(head, "summary").unwrap_or_default();
            Some((
                tool,
                notification_field(head, "task-id").unwrap_or_default(),
                TaskOutcome::new(status, &summary),
            ))
        })
        .collect()
}

/// The trimmed text of the `name` child of a task notification's `inner` text.
fn notification_field(inner: &str, name: &str) -> Option<String> {
    let open = format!("<{name}>");
    let close = format!("</{name}>");
    let start = inner.find(&open)? + open.len();
    let end = if matches!(name, "result" | "event") {
        inner[start..].rfind(&close)?
    } else {
        inner[start..].find(&close)?
    };
    Some(decode_xml_text(inner[start..start + end].trim()))
}

/// Decode one XML text/attribute boundary. Splitting the original input once
/// prevents a literal `&amp;lt;` from becoming `<`; malformed references survive.
fn decode_xml_text(text: &str) -> String {
    let mut parts = text.split('&');
    let mut decoded = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        let entity = part.split_once(';').and_then(|(name, rest)| {
            let value = match name {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                _ => name.strip_prefix('#').and_then(|number| {
                    let (digits, radix) = number
                        .strip_prefix('x')
                        .or_else(|| number.strip_prefix('X'))
                        .map_or((number, 10), |digits| (digits, 16));
                    (!digits.is_empty() && digits.chars().all(|c| c.is_digit(radix)))
                        .then(|| u32::from_str_radix(digits, radix).ok())
                        .flatten()
                        .and_then(char::from_u32)
                        .filter(|c| *c != '\0')
                }),
            }?;
            Some((value, rest))
        });
        match entity {
            Some((value, rest)) => {
                decoded.push(value);
                decoded.push_str(rest);
            }
            None => {
                decoded.push('&');
                decoded.push_str(part);
            }
        }
    }
    decoded
}

/// The tasks a notification's head names. A resumed session reports all its
/// orphaned agents in one element, with a `<task-id>` for each.
fn notification_tasks(head: &str) -> Vec<String> {
    let mut tasks = Vec::new();
    let mut rest = head;
    while let Some(task) = notification_field(rest, "task-id") {
        tasks.push(task);
        let Some((_, after)) = rest.split_once("</task-id>") else {
            break;
        };
        rest = after;
    }
    if tasks.is_empty() {
        tasks.push(String::new());
    }
    tasks
}

/// What a notification says its task is doing now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TaskNotice {
    /// It has ended, the same as if a system frame had said so.
    Ended(ToolStatus),
    /// It stopped with background work of its own still running, so it is alive
    /// and may report again, though it isn't certain to.
    Waiting,
    /// Another agent took it over; its completion won't be delivered here.
    Elsewhere,
    /// A check-in with no status: it's running.
    Running,
}

impl TaskNotice {
    fn report_status(self) -> Option<ToolStatus> {
        match self {
            Self::Ended(status) => Some(status),
            Self::Waiting => Some(ToolStatus::Waiting),
            Self::Elsewhere | Self::Running => None,
        }
    }
}

const WAITING_ON_BACKGROUND: &str =
    "Waiting on its own background work; the result so far may be interim";
const ENDED_UNREPORTED: &str = "Stopped running without reporting how it went";
const STRANDED: &str = "Its background work ended, but it never reported back";
const REPORTS_ELSEWHERE: &str = "Continued by another agent, which gets its result";
const WAITING_SUMMARY: &str = "is waiting on its own background work";
/// How Claude Code 2.1.296 words the same pause, for an agent that can hand
/// its report back later: its own pointer, in place of any description.
const WAITING_POINTER: &str =
    "This agent has not reported yet: it is waiting on its own background work";
const INTERIM_NOTE: &str = "may be interim";
const ELSEWHERE_SUMMARY: &str = "completion will not be delivered here";

/// Whether a `completed` report is only the agent pausing. Claude Code says so
/// at the end of the summary, after the agent's own description, at the start
/// of the summary when that is its own pointer, or on older versions only in
/// the note beside it.
fn interim_notice(status: &str, fields: &Value) -> bool {
    let summary = string(fields, "summary");
    status == "completed"
        && (summary
            .trim_end_matches(['.', ' ', '\n'])
            .ends_with(WAITING_SUMMARY)
            || summary.starts_with(WAITING_POINTER)
            || string(fields, "note").contains(INTERIM_NOTE))
}

/// The same notice's head as the fields `interim_notice` and friends read.
fn notice_fields(head: &str) -> Value {
    json!({
        "summary": notification_field(head, "summary").unwrap_or_default(),
        "note": notification_field(head, "note").unwrap_or_default(),
    })
}

/// What the recorded task notifications in `content` say of their tasks, as
/// each one's tool-use ID, task ID and status, `Waiting` for one still going. Claude Code records a
/// background agent finishing only this way: the streamed `task_notification`
/// frame never reaches its transcript.
fn notification_outcomes(content: &str) -> Vec<(String, String, ToolStatus)> {
    // The same heads the live notice is read from, so a notice quoted in a
    // result settles nothing here either.
    let mut heads = notification_heads(content);
    // A result quoting a notification can hide the element's end; the first
    // element's identity and status precede its result all the same.
    if heads.is_empty()
        && let Some(start) = content.find(NOTIFICATION_OPEN)
    {
        let inner = &content[start + NOTIFICATION_OPEN.len()..];
        let end = ["<result>", "<event>", "</task-notification>"]
            .into_iter()
            .filter_map(|tag| inner.find(tag))
            .min()
            .unwrap_or(inner.len());
        heads.push(&inner[..end]);
    }
    heads
        .into_iter()
        .flat_map(|head| {
            let tool = notification_field(head, "tool-use-id").unwrap_or_default();
            let status = notification_field(head, "status").unwrap_or_default();
            let fields = notice_fields(head);
            let outcome = if interim_notice(&status, &fields) {
                Some(ToolStatus::Waiting)
            } else if !status.is_empty() {
                task_status(&status, false)
            } else if string(&fields, "summary").contains(ELSEWHERE_SUMMARY) {
                Some(ToolStatus::Stopped)
            } else {
                // A check-in without a status, such as a resume, says the agent
                // was still going, as it does live. History reads it like a
                // pause: the agent was alive at its last word, and ends as one
                // left waiting does unless a later notice settles it.
                Some(ToolStatus::Waiting)
            };
            notification_tasks(head)
                .into_iter()
                .filter_map(move |task| Some((tool.clone(), task, outcome?)))
                .collect::<Vec<_>>()
        })
        .collect()
}

fn bounded_failure_detail<'a>(parts: impl IntoIterator<Item = &'a str>) -> String {
    let mut detail = String::new();
    for part in parts {
        let part = part.trim();
        if part.is_empty() || detail == part {
            continue;
        }
        if !detail.is_empty() {
            detail.push_str("\n\n");
        }
        let remaining = RECORDED_SUMMARY_BYTES.saturating_sub(detail.len());
        detail.push_str(&part[..part.floor_char_boundary(remaining.min(part.len()))]);
        if detail.len() >= RECORDED_SUMMARY_BYTES {
            break;
        }
    }
    if detail.is_empty() {
        "The agent failed without reporting a reason".into()
    } else {
        detail
    }
}

fn notification_failure_detail(element: &str) -> String {
    let summary = notification_field(element, "summary").unwrap_or_default();
    let result = notification_field(element, "result").unwrap_or_default();
    bounded_failure_detail([summary.as_str(), result.as_str()])
}

fn task_notice(head: &str) -> Option<TaskNotice> {
    let status = notification_field(head, "status").unwrap_or_default();
    let fields = notice_fields(head);
    if interim_notice(&status, &fields) {
        Some(TaskNotice::Waiting)
    } else if let Some(ended) = task_status(&status, false) {
        Some(TaskNotice::Ended(ended))
    } else if !status.is_empty() {
        None
    } else if string(&fields, "summary").contains(ELSEWHERE_SUMMARY) {
        Some(TaskNotice::Elsewhere)
    } else {
        Some(TaskNotice::Running)
    }
}

/// What the tasks in a live notification are doing, as tool-use ID, task ID and
/// notice. Only the head of the element says so: Claude Code also sends
/// statusless check-ins for work that is still running, and a Monitor's
/// `<event>` may carry text of its own.
fn live_notifications(content: &str) -> Vec<(String, String, TaskNotice)> {
    let mut outcomes = Vec::new();
    for head in notification_heads(content) {
        let Some(notice) = task_notice(head) else {
            continue;
        };
        let tool = notification_field(head, "tool-use-id").unwrap_or_default();
        for task in notification_tasks(head) {
            outcomes.push((tool.clone(), task, notice));
        }
    }
    outcomes
}

/// The head of each `<task-notification>` element in `content`: what precedes
/// its result or event. A result is opaque and may quote a notification, so
/// an element counts only once its result has closed and the harness's close
/// follows; a truncated report says nothing.
fn notification_heads(content: &str) -> Vec<&str> {
    // Well beyond any real report, which current versions escape anyway. Each
    // candidate end rescans what follows it, on the provider's reader thread.
    const MAX_RESULT_ENDS: usize = 64;
    const CLOSE: &str = "</task-notification>";
    const RESULT_OPEN: &str = "<result>";
    const RESULT_END: &str = "</result>";
    // The length of a run of complete harness elements such as `<usage>` and
    // `<worktree>` through the close that follows them. Prose or a nested
    // notification means this wasn't the end of the element.
    let closed = |tail: &str| -> Option<usize> {
        // Harness elements never hold a close, so nothing past the first one
        // needs reading.
        let tail = &tail[..tail.find(CLOSE)? + CLOSE.len()];
        let mut at = tail;
        loop {
            at = at.trim_start();
            if let Some(after) = at.strip_prefix(CLOSE) {
                return Some(tail.len() - after.len());
            }
            let (name, _) = at.strip_prefix('<')?.split_once('>')?;
            if name.is_empty()
                || name == "task-notification"
                || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
            {
                return None;
            }
            at = at.split_once(&format!("</{name}>"))?.1;
        }
    };
    let mut heads = Vec::new();
    let mut rest = content;
    while let Some(start) = rest.find(NOTIFICATION_OPEN) {
        let inner = &rest[start + NOTIFICATION_OPEN.len()..];
        // The head ends before the first close, so the other tags are only
        // looked for up to there rather than through every later element.
        let close = inner.find(CLOSE).unwrap_or(inner.len());
        let head_end = [RESULT_OPEN, "<event>"]
            .into_iter()
            .filter_map(|tag| inner[..close].find(tag))
            .min()
            .unwrap_or(close);
        let head = &inner[..head_end];
        let body = &inner[head_end..];
        let next = if body.starts_with(RESULT_OPEN) {
            // Prefer the end that balances the result's tags and that another
            // element follows; otherwise any end a close follows.
            let (mut balanced, mut boundary, mut last) = (None, None, None);
            let (mut opens, mut ends, mut counted) = (0, 0, 0);
            let candidates = body
                .match_indices(RESULT_END)
                .map(|(at, _)| at)
                .take(MAX_RESULT_ENDS)
                // Only when no nearer end closed the element.
                .chain(std::iter::once_with(|| body.rfind(RESULT_END)).flatten());
            for at in candidates {
                if at < counted {
                    continue;
                }
                opens += body[counted..at].matches(RESULT_OPEN).count();
                ends += 1;
                counted = at + RESULT_END.len();
                let tail = &body[counted..];
                let Some(end) = closed(tail) else {
                    continue;
                };
                let after = &tail[end..];
                last = Some(after);
                if opens == ends {
                    balanced = Some(after);
                    if after.trim_start().starts_with(NOTIFICATION_OPEN) {
                        boundary = balanced;
                        break;
                    }
                }
            }
            boundary.or(balanced).or(last)
        } else if let Some(rest) = body.strip_prefix(CLOSE) {
            Some(rest)
        } else if body.starts_with("<event>") {
            body.split_once("</event>")
                .and_then(|(_, tail)| closed(tail).map(|end| &tail[end..]))
        } else {
            None
        };
        let Some(next) = next else {
            return heads;
        };
        heads.push(head);
        if !next.trim_start().starts_with(NOTIFICATION_OPEN) {
            break;
        }
        rest = next;
    }
    heads
}

/// A background agent's status change, with nothing else about it changing.
fn subagent_status(
    id: String,
    status: ToolStatus,
    detail: Option<&str>,
    background: bool,
) -> Event {
    Event::Subagent {
        model: None,
        waiting: None,
        detail: detail.map(str::to_owned),
        id,
        kind: String::new(),
        description: String::new(),
        status: Some(status),
        background: background.then_some(true),
    }
}

/// What a Claude task status says of the task, or `None` while it runs. A
/// notification is sent when a task stops, so one without a status reports
/// that it finished.
fn task_status(status: &str, notification: bool) -> Option<ToolStatus> {
    match status {
        "completed" => Some(ToolStatus::Succeeded),
        "failed" => Some(ToolStatus::Failed),
        "killed" | "stopped" | "cancelled" | "canceled" => Some(ToolStatus::Stopped),
        _ if notification => Some(ToolStatus::Succeeded),
        _ => None,
    }
}

/// The agent ID Claude Code gave the agent an `Agent` call started, which
/// `SendMessage` and `TaskStop` name it by: the structured result's, or the
/// `agentId: ` line its text carries for the model.
fn agent_address(structured: &Value, output: &str) -> Option<String> {
    structured["agentId"]
        .as_str()
        .or_else(|| {
            output
                .lines()
                .find_map(|line| line.strip_prefix("agentId: "))
                .and_then(|rest| rest.split_whitespace().next())
        })
        .filter(|address| !address.is_empty())
        .map(str::to_owned)
}

/// What Claude Code reports about a tool's result beside its text:
/// `tool_use_result` on the wire and `toolUseResult` in a transcript.
fn structured_result(frame: &Value) -> &Value {
    match &frame["tool_use_result"] {
        Value::Null => &frame["toolUseResult"],
        result => result,
    }
}

/// Whether a user frame carrying a single tool result acknowledges an agent
/// Claude Code runs in the background, which it may do unasked. The structured
/// result is `tool_use_result` on the wire and `toolUseResult` in a transcript.
fn async_launch(frame: &Value) -> bool {
    frame["message"]["content"]
        .as_array()
        .is_some_and(|blocks| {
            blocks
                .iter()
                .filter(|block| string(block, "type") == "tool_result")
                .count()
                == 1
        })
        && ["tool_use_result", "toolUseResult"]
            .into_iter()
            .any(|key| string(&frame[key], "status") == "async_launched")
}

/// The task notification text a transcript record holds, if any. Claude Code
/// records one as the queued command that delivered it to the model, as the
/// queue operation that held it until then, or, in older transcripts, as a
/// user frame.
fn recorded_notification(record: &Value) -> Option<String> {
    let enveloped = |text: String| {
        text.trim_start()
            .starts_with(NOTIFICATION_OPEN)
            .then_some(text)
    };
    match string(record, "type") {
        "attachment" => {
            let attachment = &record["attachment"];
            let notification = string(attachment, "commandMode") == "task-notification"
                || string(&attachment["origin"], "kind") == "task-notification";
            (string(attachment, "type") == "queued_command" && notification)
                .then(|| message_text(&attachment["prompt"]))
                .flatten()
        }
        "queue-operation" if string(record, "operation") == "enqueue" => record["content"]
            .as_str()
            .filter(|text| text.trim_start().starts_with(NOTIFICATION_OPEN))
            .map(str::to_owned),
        "user" => {
            let content = message_text(&record["message"]["content"]);
            match string(&record["origin"], "kind") {
                "task-notification" => content,
                "" => content.and_then(enveloped),
                _ => None,
            }
        }
        _ => None,
    }
}

fn task_notification(inner: &str) -> ItemContent {
    let element = |name: &str| notification_field(inner, name);
    let mut summary = element("summary")
        .filter(|summary| !summary.trim().is_empty())
        .unwrap_or_else(|| background_task_heading(&element("status").unwrap_or_default(), ""));
    // A finished agent's result is its report: headless Claude Code hands a
    // background agent's final message back this way rather than as a peer's.
    let (kind, mut body) = match element("result") {
        Some(result) => match pointer(&result) {
            Some(shown) => (DeliveryKind::Notice, shown.to_owned()),
            None => (DeliveryKind::Report, result),
        },
        None => (DeliveryKind::Notice, element("event").unwrap_or_default()),
    };
    if kind == DeliveryKind::Notice
        && let Some((heading, command)) = command_notification(
            &summary,
            &element("status").unwrap_or_default(),
            "",
            "",
            false,
        )
    {
        summary = heading;
        body = command;
    }
    ItemContent::Delivery {
        kind,
        from: String::new(),
        sender: element("task-id").unwrap_or_default(),
        summary,
        body,
    }
}

/// A background completion's prose is a status, not a useful title or output.
/// Keep its command available once as literal detail and use only the original
/// Bash description as a human title. A lifecycle task's description can be the
/// raw shell command, so it is not sufficient provenance for a title.
fn command_notification(
    summary: &str,
    status: &str,
    description: &str,
    command: &str,
    known_command: bool,
) -> Option<(String, String)> {
    let rest = summary.strip_prefix("Background command ");
    if rest.is_none() && !known_command {
        return None;
    }
    let exit = summary_exit_code(summary);
    let outcome_text = background_command_outcome(summary);
    let failed = exit.is_some_and(|exit| exit != 0)
        || matches!(status, "failed" | "error")
        || outcome_text.is_some_and(|outcome| {
            outcome == "failed" || outcome.starts_with("failed with exit code ")
        });
    let outcome = if failed {
        exit.map_or_else(|| "failed".into(), |exit| format!("failed (exit {exit})"))
    } else if matches!(status, "stopped" | "killed")
        || outcome_text.is_some_and(|outcome| outcome.starts_with("was "))
    {
        "stopped".into()
    } else {
        "finished".into()
    };
    let heading = if description.trim().is_empty()
        || description.trim() == command.trim()
        || description.contains('\n')
    {
        format!("Background command {outcome}")
    } else {
        format!("{} · {outcome}", description.trim())
    };
    let detail = if command.trim().is_empty() {
        rest.zip(outcome_text)
            .and_then(|(text, outcome)| text.strip_suffix(outcome))
            .and_then(|subject| subject.trim_end().strip_prefix('"')?.strip_suffix('"'))
            .unwrap_or_default()
            .to_owned()
    } else {
        command.to_owned()
    };
    Some((heading, detail))
}

/// Use the same fallback when either transport omits an informative summary.
fn background_task_heading(status: &str, description: &str) -> String {
    let status = if status.trim().is_empty() {
        "updated"
    } else {
        status.trim()
    };
    if description.is_empty() {
        format!("Background task {status}")
    } else {
        format!("Background task \"{description}\" {status}")
    }
}

/// A streamed `task_notification` frame as the delivery its recorded turn
/// reads as. The frame carries an agent's result, or a command's account of
/// itself, as its `summary`; the agent's name is the description its task
/// started with.
fn live_notification(frame: &Value, description: &str, kind: Option<ReportTask>) -> ItemContent {
    let summary = string(frame, "summary").trim();
    let status = string(frame, "status");
    let task = string(frame, "task_id").to_owned();
    let Some(task_kind) = kind else {
        // Stream-json fields are JSON strings, not XML text. Their literal
        // entities must survive; only the recorded wrapper is decoded.
        let command = command_notification(summary, status, "", "", false);
        return ItemContent::Delivery {
            kind: DeliveryKind::Notice,
            from: String::new(),
            sender: task,
            summary: command
                .as_ref()
                .map(|(heading, _)| heading.clone())
                .unwrap_or_else(|| {
                    if summary.is_empty() {
                        background_task_heading(status, description)
                    } else {
                        summary.into()
                    }
                }),
            body: command
                .map(|(_, detail)| detail)
                .unwrap_or_else(|| string(frame, "event").to_owned()),
        };
    };
    let origin = match task_kind {
        ReportTask::Agent => "Agent",
        ReportTask::Workflow => "Workflow",
    };
    let subject = if description.is_empty() {
        origin.to_owned()
    } else {
        format!("{origin} \"{description}\"")
    };
    let outcome = match status {
        "failed" => "failed",
        "stopped" | "killed" => "was stopped",
        _ => "finished",
    };
    let heading = format!("{subject} {outcome}");
    let (kind, body) = match pointer(summary) {
        _ if summary.is_empty() => (DeliveryKind::Notice, ""),
        Some(shown) => (DeliveryKind::Notice, shown),
        None => (DeliveryKind::Report, summary),
    };
    ItemContent::Delivery {
        kind,
        from: String::new(),
        sender: task,
        summary: heading,
        body: body.into(),
    }
}

fn text_item(id: String, role: Role, text: String, thinking: bool) -> Item {
    Item {
        id,
        role,
        // A Claude text block carries no turn-phase label: it is shaped
        // identically whether it narrates progress or answers the question,
        // and the closing `result` frame only repeats text that was already
        // delivered as its own block. A guessed phase would demote real
        // answers into narration, so a text block is final. The narration
        // Claude does label arrives as thinking blocks; see
        // [`commentary_item`].
        content: ItemContent::Text {
            text,
            thinking,
            phase: Phase::Final,
        },
        started_at: None,
        at: None,
    }
}

/// A thinking block the server labelled narration (see [`narration`]): the
/// agent's progress prose between tool calls, not its reasoning.
fn commentary_item(id: String, text: String) -> Item {
    Item {
        id,
        role: Role::Assistant,
        content: ItemContent::Text {
            text,
            thinking: false,
            phase: Phase::Commentary,
        },
        started_at: None,
        at: None,
    }
}
/// A call of one of Claude Code's to-do tools, which together keep the
/// conversation's plan: `TodoWrite` replaces the whole list, and its
/// successors `TaskCreate` and `TaskUpdate` add one task or change one.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PlanCall {
    Replace(Vec<chat::PlanStep>),
    Create {
        subject: String,
    },
    Update {
        id: String,
        subject: Option<String>,
        /// `None` leaves the status; `Some(None)` deletes the task.
        status: Option<Option<chat::PlanState>>,
    },
}

/// A to-do item's state as Claude Code names it.
fn todo_state(status: &str) -> chat::PlanState {
    match status {
        "completed" => chat::PlanState::Done,
        "in_progress" => chat::PlanState::Active,
        _ => chat::PlanState::Pending,
    }
}

/// A task's ID, which Claude Code writes as a string and older calls may
/// write as a number.
fn task_id(value: &Value) -> Option<String> {
    match value {
        Value::String(id) if !id.trim().is_empty() => Some(id.trim().to_owned()),
        Value::Number(id) => Some(id.to_string()),
        _ => None,
    }
}

impl PlanCall {
    /// What a call of `name` with `input` does to the plan. `None` for any
    /// other tool, or a call whose input has not arrived.
    fn of(name: &str, input: &Value) -> Option<Self> {
        let text = |value: &Value| {
            value
                .as_str()
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
        };
        match name {
            "TodoWrite" => Some(Self::Replace(
                input["todos"]
                    .as_array()?
                    .iter()
                    .filter_map(|todo| {
                        Some(chat::PlanStep {
                            text: text(&todo["content"])?,
                            status: todo_state(todo["status"].as_str().unwrap_or_default()),
                        })
                    })
                    .collect(),
            )),
            "TaskCreate" => Some(Self::Create {
                subject: text(&input["subject"])?,
            }),
            "TaskUpdate" => Some(Self::Update {
                id: task_id(&input["taskId"])?,
                subject: text(&input["subject"]),
                status: input["status"]
                    .as_str()
                    .map(|status| (status != "deleted").then(|| todo_state(status))),
            }),
            _ => None,
        }
    }
}

/// The tasks Claude Code's `TaskCreate` and `TaskUpdate` keep, in the order
/// they were created, as the conversation's plan.
#[derive(Debug, Default)]
struct PlanTasks {
    tasks: Vec<(String, chat::PlanStep)>,
}

impl PlanTasks {
    /// Apply a call that succeeded with the structured result `result` and
    /// the text `said`, returning the plan it leaves when it changed one.
    fn apply(&mut self, call: PlanCall, result: &Value, said: &str) -> Option<Vec<chat::PlanStep>> {
        match call {
            PlanCall::Replace(steps) => return Some(steps),
            PlanCall::Create { subject } => {
                // Claude Code numbers the task in its result:
                // {"task":{"id":"1",…}}, or "Task #1 created successfully".
                let id = task_id(&result["task"]["id"]).or_else(|| {
                    let rest = said.trim().strip_prefix("Task #")?;
                    let digits = rest.split(|c: char| !c.is_ascii_digit()).next()?;
                    (!digits.is_empty()).then(|| digits.to_owned())
                })?;
                let step = chat::PlanStep {
                    text: subject,
                    status: chat::PlanState::Pending,
                };
                match self.tasks.iter_mut().find(|(known, _)| *known == id) {
                    Some((_, known)) => *known = step,
                    None => {
                        if self.tasks.len() >= MAX_PLAN_TASKS {
                            self.tasks.remove(0);
                        }
                        self.tasks.push((id, step));
                    }
                }
            }
            PlanCall::Update {
                id,
                subject,
                status,
            } => {
                let at = self.tasks.iter().position(|(known, _)| *known == id)?;
                match status {
                    Some(None) => {
                        self.tasks.remove(at);
                    }
                    status => {
                        let step = &mut self.tasks[at].1;
                        if let Some(subject) = subject {
                            step.text = subject;
                        }
                        if let Some(Some(status)) = status {
                            step.status = status;
                        }
                    }
                }
            }
        }
        Some(self.tasks.iter().map(|(_, step)| step.clone()).collect())
    }
}

/// The most tasks a conversation's plan keeps; past it the oldest go.
const MAX_PLAN_TASKS: usize = 256;

/// Map a Claude tool call onto the transcript's richer variants.
///
/// Only Claude's own built-in tools are classified, because the tool's name is
/// what makes the intent unambiguous; an arbitrary tool's arguments are not
/// evidence of what it does. MCP tools and subagent tasks stay a tool
/// disclosure, and so does a built-in whose defining input has not arrived
/// yet, since a command item without its command tells the view less than the
/// tool call it came from.
fn tool_content(name: &str, input: &Value, cwd: &Path) -> ItemContent {
    // Older Claude Code versions called the Agent tool Task.
    let name = if name == "Task" { "Agent" } else { name };
    if let Some(changes) = super::claude_edits::changes(name, input) {
        return ItemContent::Changes {
            changes,
            status: ToolStatus::Running,
        };
    }
    let session = || cwd.to_string_lossy().into_owned();
    // Claude's search tools walk `path` and fall back to the session directory
    // when it is absent, which is what the provider itself does.
    let scope = || match input["path"].as_str().filter(|path| !path.is_empty()) {
        Some(path) => path.to_owned(),
        None => session(),
    };
    let pattern = string(input, "pattern");
    let file = string(input, "file_path");
    match name {
        "Bash" if !string(input, "command").is_empty() => command_content(
            // Claude writes its own short summary of the command it is running.
            string(input, "description").into(),
            string(input, "command").into(),
            session(),
            CommandAction::Run,
        ),
        // What a read, a search or a listing acted on is its label; the view
        // supplies the verb, from the action.
        "Read" if !file.is_empty() => {
            command_content(file.into(), file.into(), session(), CommandAction::Read)
        }
        "Grep" if !pattern.is_empty() => command_content(
            pattern.into(),
            pattern.into(),
            scope(),
            CommandAction::Search,
        ),
        "Glob" if !pattern.is_empty() => {
            command_content(pattern.into(), pattern.into(), scope(), CommandAction::List)
        }
        _ => ItemContent::Tool {
            name: name.into(),
            input: input.to_string(),
            output: String::new(),
            status: ToolStatus::Running,
        },
    }
}
fn command_content(
    label: String,
    command: String,
    working_directory: String,
    action: CommandAction,
) -> ItemContent {
    ItemContent::Command {
        label,
        command,
        working_directory,
        action,
        status: ToolStatus::Running,
        // Claude reports no duration for its tools, and an exit status only
        // for a command that failed or ran in the background; an inferred one
        // would be indistinguishable in the view from a measured one.
        exit_code: None,
        duration_ms: None,
        output: String::new(),
    }
}
/// A history page's items, each once: where it first appeared, as it last
/// stood. Replaying a tool reports its call and then its result as the same
/// item, and a page keeps an item's first copy.
fn settled(events: Vec<Event>) -> Vec<Item> {
    let mut positions: HashMap<String, usize> = HashMap::new();
    let mut page: Vec<Item> = Vec::new();
    for event in events {
        match event {
            Event::Item(item) => {
                if let Some(&position) = positions.get(&item.id) {
                    page[position] = item;
                } else {
                    positions.insert(item.id.clone(), page.len());
                    page.push(item);
                }
            }
            Event::ToolSettlement {
                parent: None,
                id,
                status,
                exit_code,
                detail,
            } => {
                if let Some(&position) = positions.get(&id) {
                    let item = &mut page[position];
                    item.settle_tool(status, exit_code, detail, item.at);
                }
            }
            _ => {}
        }
    }
    page
}
fn command_exit_code(text: &str) -> Option<i32> {
    text.strip_prefix("Exit code ")
        .and_then(|rest| rest.split(['\n', ' ']).next())
        .and_then(|code| code.parse().ok())
}

/// `blocked` is whether Claude Code's permission check reported blocking the
/// call, so that its failing is the block.
fn tool_result_status(failed: bool, blocked: bool, text: &str, structured: &Value) -> ToolStatus {
    if failed {
        refusal(text, structured)
            .or(blocked.then_some(ToolStatus::Denied))
            .unwrap_or(ToolStatus::Failed)
    } else {
        ToolStatus::Succeeded
    }
}

/// Attach a tool result to whichever variant the call was mapped to, so that a
/// richer mapping never costs the result the provider reported.
///
/// `edit` is the tool an edit was made with, `input` the call's own input
/// where it is still held, and `structured` what Claude Code reported beside
/// the result's text.
fn apply_result(
    content: &mut ItemContent,
    text: String,
    failed: bool,
    blocked: bool,
    edit: Option<&str>,
    input: Option<&str>,
    structured: &Value,
) {
    let result = tool_result_status(failed, blocked, &text, structured);
    let text = harness_framing(text);
    let text = if failed { harness_error(text) } else { text };
    match content {
        ItemContent::Changes { changes, status } if !failed => {
            super::claude_edits::applied(changes, structured);
            *status = result;
        }
        // An edit that failed changed nothing, and why it failed is the one
        // thing a reader needs: a patch has nowhere to say it, so the step
        // goes back to being the tool call it was, carrying the message.
        ItemContent::Changes { changes, .. } => {
            let input = input.map(str::to_owned).unwrap_or_else(|| {
                json!({"file_path": changes.first().map(|change| change.path.as_str())}).to_string()
            });
            *content = ItemContent::Tool {
                name: edit.unwrap_or("Edit").into(),
                input,
                output: text,
                status: result,
            };
        }
        // Only a shell command's result is what a terminal was written to: a
        // file that was read is shown as the bytes it holds.
        ItemContent::Command {
            output,
            status,
            exit_code,
            action: CommandAction::Run,
            ..
        } => {
            // Claude Code puts a failed command's exit status at the head of
            // its output, which is the only place it reports one.
            if failed {
                *exit_code = command_exit_code(&text);
            }
            *output = super::terminal_output::display(match result {
                // The tags around an abort are Claude Code's framing for the
                // model; the reader is shown the sentence.
                ToolStatus::Stopped => text
                    .trim()
                    .strip_prefix("<error>")
                    .and_then(|inner| inner.strip_suffix("</error>"))
                    .map(str::to_owned)
                    .unwrap_or(text),
                _ => text,
            });
            *status = result;
        }
        ItemContent::Tool {
            name,
            output,
            status,
            ..
        } if name == "WebSearch" => {
            *output = search_links(text);
            *status = result;
        }
        ItemContent::Command { output, status, .. } | ItemContent::Tool { output, status, .. } => {
            *output = text;
            *status = result;
        }
        // `tool_content` maps a Claude tool call to `Command`, `Changes` or
        // `Tool` and to nothing else, so the remaining variants never hold a
        // Claude tool result.
        ItemContent::Text { .. }
        | ItemContent::WebSearch { .. }
        | ItemContent::Image { .. }
        | ItemContent::Delivery { .. } => {}
    }
}

/// A web search's result with its `Links: [...]` line, a JSON array of the
/// pages found, as one page to a line pair: its title, then its address.
fn search_links(text: String) -> String {
    let mut readable = String::with_capacity(text.len());
    let mut changed = false;
    for (index, line) in text.split('\n').enumerate() {
        if index > 0 {
            readable.push('\n');
        }
        let links = line
            .strip_prefix("Links: ")
            .and_then(|links| serde_json::from_str::<Vec<Value>>(links).ok());
        let Some(links) = links else {
            readable.push_str(line);
            continue;
        };
        changed = true;
        readable.push_str("Links:");
        // A blank line between pages, as between a search's results.
        for (index, link) in links.iter().enumerate() {
            if index > 0 {
                readable.push('\n');
            }
            for part in [string(link, "title"), string(link, "url")] {
                let part = part.trim();
                if !part.is_empty() {
                    readable.push('\n');
                    readable.push_str(part);
                }
            }
        }
    }
    if changed { readable } else { text }
}

/// A result without the elements Claude Code adds around it for the model:
/// a long output it saved to a file arrives as `<persisted-output>` holding
/// where and a preview, an agent's report is led by the tools it used and
/// followed by its token `<usage>`, and a reminder can trail any result. The
/// reader is shown the result. Only whole elements at either end are
/// framing; the same tags inside are what the tool returned.
fn harness_framing(text: String) -> String {
    fn element<'a>(text: &'a str, name: &str) -> Option<(&'a str, &'a str)> {
        let rest = text
            .strip_prefix('<')?
            .strip_prefix(name)?
            .strip_prefix('>')?;
        rest.split_once(&format!("</{name}>"))
    }
    // Whitespace is the tool's own unless framing is taken from beside it:
    // a listing's first line may be indented.
    // A line of its own is left whole, so only line breaks go with a tag.
    const BREAKS: &[char] = &['\n', '\r'];
    let mut body = text.as_str();
    let mut framed = false;
    // Reminders follow everything else, persisted output included.
    loop {
        let trimmed = body.trim_end();
        let Some(open) = ["usage", "system-reminder"].into_iter().find_map(|name| {
            let open = trimmed
                .strip_suffix(&format!("</{name}>"))?
                .rfind(&format!("<{name}>"))?;
            element(&trimmed[open..], name)
                .is_some_and(|(_, after)| after.is_empty())
                .then_some(open)
        }) else {
            break;
        };
        (body, framed) = (&trimmed[..open], true);
    }
    if let Some((inner, "")) = element(body.trim(), "persisted-output") {
        (body, framed) = (inner.trim_start_matches(BREAKS), true);
    }
    if let Some((_, rest)) = element(body.trim_start(), "tools-used-before-summary") {
        (body, framed) = (rest.trim_start_matches(BREAKS), true);
    }
    if framed {
        body.trim_end().to_owned()
    } else {
        text
    }
}

/// A failed call's result without the `<tool_use_error>` tags Claude Code
/// wraps around an error its harness raised, rather than the tool, such as
/// a refused input or a blocked command. The tags and the `Error: ` they
/// often hold are framing for the model; the reader is shown the sentence.
/// A call to a tool Claude Code doesn't have says so plainly. An MCP tool
/// is missing the same way when its server failed to start or dropped, so
/// that case points at the server rather than at the model.
fn harness_error(text: String) -> String {
    let Some(inner) = text
        .trim()
        .strip_prefix("<tool_use_error>")
        .and_then(|rest| rest.strip_suffix("</tool_use_error>"))
    else {
        return text;
    };
    let inner = inner.trim();
    let inner = inner.strip_prefix("Error: ").unwrap_or(inner);
    let Some(rest) = inner.strip_prefix("No such tool available: ") else {
        return inner.to_owned();
    };
    // A suggestion may follow the name, as in `Tasks. Did you mean Task?`;
    // a tool's name holds no `. `.
    let (tool, hint) = rest.trim().split_once(". ").unwrap_or((rest.trim(), ""));
    let said = match Some(tool)
        .filter(|tool| !tool.is_empty() && !tool.contains(char::is_whitespace))
    {
        Some(tool) if tool.starts_with("mcp__") => {
            format!(
                "Claude called {tool}, which isn't available. Its MCP server may not be connected."
            )
        }
        Some(tool) => super::unknown_tool("Claude", tool),
        None => return inner.to_owned(),
    };
    if hint.is_empty() {
        said
    } else {
        format!("{said}\n{hint}")
    }
}

/// How long a stop Claude Code recorded waits for its answer to the
/// person's Stop before it shows all the same.
const HELD_STOP_NOTICE_WAIT: Duration = Duration::from_millis(1500);

/// A stop's marker held for Claude Code's answer to the person's Stop.
#[derive(Debug)]
struct HeldStopNotice {
    marker: Item,
    generation: u64,
    peer: String,
    since: Instant,
    /// Shown already, as the turn went idle or the wait ran out: a message
    /// the answer says the stopped turn took in then moves it below that.
    shown: bool,
}

enum IdleResult {
    /// An untagged idle that needs a Stop acknowledgement for this turn.
    AwaitingStop,
    WaitingForResult(Instant),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StopProgress {
    Pending,
    Accepted { reader: bool },
}

struct StopRequest {
    request_id: String,
    generation: u64,
    reader: bool,
    in_courier_gap: bool,
    held_message: Option<String>,
}

/// A request that reads or changes the permission settings.
fn permission_control(request: &Value) -> bool {
    string(request, "subtype") == "get_settings"
        || request["_cagents_permissions"].as_bool() == Some(true)
}

fn interrupt_generation(request: &Value) -> Option<u64> {
    if request["subtype"] == "interrupt" {
        request["_cagents_turn"].as_u64()
    } else {
        None
    }
}

fn publish_turn_outcome(
    key: Option<String>,
    outcome: crate::notifications::Kind,
    execution: Option<crate::model::RunId>,
    step: &mut Step,
) {
    TurnBoundary::Finished { key, outcome }.publish(&mut step.events);
    if let Some(run) = execution {
        RunActivity::Finished { outcome }.publish(run, &mut step.events);
    }
}

/// Whether a main-turn result says only that the turn was cut short: stopped
/// while streaming or running tools, as Claude Code ends a turn it interrupts.
/// Claude Code 2.1.296 words it as `error_during_execution` with nothing but
/// its own diagnostics, or as a success that stopped for tool use, and names
/// an abort as the terminal reason where it gives one.
fn cut_short(frame: &Value) -> bool {
    if frame
        .get("terminal_reason")
        .is_some_and(|reason| reason != "aborted_streaming" && reason != "aborted_tools")
    {
        return false;
    }
    match string(frame, "subtype") {
        // A named abort is cut short whatever it stopped for.
        "success" => {
            frame["is_error"] != true
                && (frame["stop_reason"] == "tool_use" || frame.get("terminal_reason").is_some())
        }
        // Without an abort named, only Claude Code's own diagnostics say
        // nothing else went wrong.
        "error_during_execution" => {
            let diagnostics = frame["errors"].as_array().is_some_and(|errors| {
                errors.iter().all(|error| {
                    error
                        .as_str()
                        .is_some_and(|error| error.starts_with("[ede_diagnostic]"))
                })
            });
            match frame.get("terminal_reason") {
                Some(_) => frame["errors"].is_null() || diagnostics,
                None => diagnostics && !frame["errors"].as_array().is_some_and(Vec::is_empty),
            }
        }
        _ => false,
    }
}

/// Whether a failed result is the call being refused or cut short rather
/// than failing: the person declined it, or it was interrupted before it
/// finished. Claude Code reports both as an error, in fixed wording. A
/// permission rule or mode blocking the call is `blocked_by_permissions`,
/// kept apart so that a stop's record never settles such a call as stopped.
fn refusal(text: &str, structured: &Value) -> Option<ToolStatus> {
    let text = text.trim_start();
    if text.starts_with("The user doesn't want to proceed with this tool use") {
        Some(ToolStatus::Denied)
    } else if structured["interrupted"].as_bool() == Some(true)
        || text.starts_with("<error>Command was aborted before completion")
        || text.starts_with("[Request interrupted by user")
        || text.starts_with("[Tool call interrupted")
    {
        Some(ToolStatus::Stopped)
    } else {
        None
    }
}

/// Whether a failed result is Claude Code's permission check refusing the
/// call, by a rule or the permission mode, rather than the person: "Permission
/// to use Bash has been denied ...". The wording names a tool, a single word
/// such as `Edit` or `mcp__forge__open`, so a tool's own error that reads
/// alike, such as "Permission to use repository foo has been denied", is not
/// taken for a block.
fn blocked_by_permissions(text: &str) -> bool {
    let text = text.trim_start();
    text.strip_prefix("<tool_use_error>")
        .unwrap_or(text)
        .strip_prefix("Permission to use ")
        .and_then(|rest| rest.split_once(" has been denied"))
        .is_some_and(|(tool, _)| !tool.is_empty() && !tool.contains(char::is_whitespace))
}

/// The harness's complete terminal outcome, excluding its quoted subject.
fn background_command_outcome(summary: &str) -> Option<&str> {
    let rest = summary.strip_prefix("Background command ")?.trim();
    let terminal = |outcome: &str| {
        matches!(
            outcome,
            "completed"
                | "failed"
                | "was stopped"
                | "was stopped because the system is running low on memory"
                | "was stopped after reaching its background time limit"
        ) || background_outcome_exit_code(outcome).is_some()
    };
    let Some(quoted) = rest.strip_prefix('"') else {
        return terminal(rest).then_some(rest);
    };
    quoted.rmatch_indices('"').find_map(|(at, _)| {
        let outcome = quoted[at + 1..].trim();
        terminal(outcome).then_some(outcome)
    })
}

/// Parse the whole exit clause so a quoted phrase in an explanation cannot
/// become the terminal outcome. Parentheses inside quotes are literal output.
fn background_outcome_exit_code(outcome: &str) -> Option<i32> {
    if let Some(code) = outcome.strip_prefix("failed with exit code ") {
        return code.parse().ok();
    }
    let clause = outcome
        .strip_prefix("completed (exit code ")
        .or_else(|| outcome.strip_prefix("failed (exit code "))?
        .strip_suffix(')')?;
    let (code, explanation) = clause.split_once(": ").unwrap_or((clause, ""));
    let code = code.parse().ok()?;
    let (mut depth, mut quoted, mut escaped) = (0usize, false, false);
    for character in explanation.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        match character {
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            '(' if !quoted => depth += 1,
            ')' if !quoted => depth = depth.checked_sub(1)?,
            _ => {}
        }
    }
    (depth == 0 && !quoted && !escaped).then_some(code)
}

/// The exit status in the outcome, never a phrase inside the command itself.
fn summary_exit_code(summary: &str) -> Option<i32> {
    background_outcome_exit_code(background_command_outcome(summary)?)
}

fn image_content(block: &Value) -> ItemContent {
    let source = &block["source"];
    let path = match string(source, "type") {
        "base64"
            if matches!(
                string(source, "media_type"),
                "image/png" | "image/jpeg" | "image/gif" | "image/webp"
            ) =>
        {
            format!(
                "data:{};base64,{}",
                string(source, "media_type"),
                string(source, "data")
            )
        }
        "url" => string(source, "url").to_owned(),
        _ => String::new(),
    };
    ItemContent::Image {
        reference: None,
        path,
        description: String::new(),
    }
}
fn content_text(value: &Value) -> String {
    if let Some(s) = value.as_str() {
        s.into()
    } else if let Some(blocks) = value.as_array() {
        blocks
            .iter()
            .map(|b| {
                if matches!(string(b, "type"), "image" | "document") {
                    format!("[{} attachment]", string(b, "type"))
                } else if string(b, "type") == "tool_reference" {
                    // A tool search answers with the tools it loaded.
                    string(b, "tool_name").to_owned()
                } else {
                    b.as_str()
                        .or_else(|| b["text"].as_str())
                        .map(str::to_owned)
                        .unwrap_or_else(|| b.to_string())
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    } else if value.is_null() {
        String::new()
    } else {
        value.to_string()
    }
}
// Question and option strings are provider-authored text, not attachment
// descriptors. Preserve them verbatim: they also serve as answer-map keys.
// A filename or shell pattern in a question does not authorize a file read.
fn question_fields(input: &Value) -> Result<Vec<Field>, String> {
    let questions = input["questions"]
        .as_array()
        .ok_or("Claude AskUserQuestion has no questions array")?;
    if questions.is_empty() || questions.len() > 4 {
        return Err("Claude AskUserQuestion has an invalid question count".into());
    }
    let mut fields = Vec::<Field>::new();
    for question in questions {
        let text = required(question, "question")?;
        if fields.iter().any(|f| f.id == text) {
            return Err("Claude AskUserQuestion has duplicate question keys".into());
        }
        let choices = question["options"]
            .as_array()
            .ok_or("Claude question is missing options")?
            .iter()
            .map(|o| {
                Ok(Choice {
                    id: required(o, "label")?.into(),
                    label: required(o, "label")?.into(),
                    description: string(o, "description").into(),
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        if !(2..=4).contains(&choices.len()) {
            return Err("Claude question must have two to four options".into());
        }
        fields.push(Field {
            id: text.into(),
            // The chip-sized header ("Report") names the question as Codex's
            // does; the question itself is what the reader answers.
            label: string(question, "header").into(),
            description: text.into(),
            choices,
            multiple: question["multiSelect"].as_bool().unwrap_or(false),
            secret: false,
            initial: String::new(),
            // Claude Code offers every AskUserQuestion an answer of the
            // reader's own beside its options.
            choices_only: false,
        });
    }
    Ok(fields)
}
/// How Claude is given one attached file.
enum Route {
    /// As a content block of the prompt.
    Inline(Value),
    /// By its absolute path, which the agent opens with its own tools.
    Path,
}

/// `bytes`, an image larger than [`INLINE_IMAGE_SIDE`] on a side, turned
/// upright as its EXIF orientation says and scaled to fit within it: as PNG
/// where that is within [`MAX_IMAGE`], otherwise as JPEG. An animated image
/// keeps its first frame. `None` where it doesn't decode or still doesn't
/// fit.
fn scaled_to_fit(bytes: &[u8]) -> Option<(&'static str, Vec<u8>)> {
    use image::ImageDecoder as _;
    let mut decoder = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?
        .into_decoder()
        .ok()?;
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut image = image::DynamicImage::from_decoder(decoder).ok()?;
    image.apply_orientation(orientation);
    // Area sampling, as the transcript's previews scale, is fast and sharp
    // enough for a downscale of this size.
    let image = image.thumbnail(INLINE_IMAGE_SIDE, INLINE_IMAGE_SIDE);
    let encode = |image: &image::DynamicImage, format| {
        let mut encoded = std::io::Cursor::new(Vec::new());
        image.write_to(&mut encoded, format).ok()?;
        let encoded = encoded.into_inner();
        (encoded.len() as u64 <= MAX_IMAGE).then_some(encoded)
    };
    encode(&image, image::ImageFormat::Png)
        .map(|png| ("image/png", png))
        .or_else(|| {
            let opaque = image::DynamicImage::ImageRgb8(image.to_rgb8());
            encode(&opaque, image::ImageFormat::Jpeg).map(|jpeg| ("image/jpeg", jpeg))
        })
}

/// A conservative bound on the document title Claude's API takes.
const MAX_DOCUMENT_TITLE: usize = 500;

/// A document's title: its absolute path, or its name where the path is
/// longer than Claude takes, which keeps the request valid at the cost of
/// the transcript's chip opening it.
fn document_title(path: &Path) -> String {
    let full = path.to_string_lossy();
    if full.chars().count() <= MAX_DOCUMENT_TITLE {
        return full.into_owned();
    }
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    name.chars().take(MAX_DOCUMENT_TITLE).collect()
}

/// Inline what Claude's API takes as a content block, within its limits: an
/// image, a PDF or a short UTF-8 text file. Any other file, a spreadsheet or
/// an archive or a larger document, goes by its path, as it would for a
/// person pointing Claude Code at it in a terminal.
fn attachment_block(path: &Path) -> Result<Route, String> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| format!("Cannot open attachment {}: {e}", path.display()))?;
    let metadata = file.metadata().map_err(|e| e.to_string())?;
    if !metadata.is_file() {
        return Err(format!("{} is not a file to attach", path.display()));
    }
    let size = metadata.len();
    let mut file = file;
    let mut head = Vec::with_capacity(12);
    (&mut file)
        .take(12)
        .read_to_end(&mut head)
        .map_err(|e| e.to_string())?;
    let media = if head.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if head.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if head.starts_with(b"RIFF") && head.get(8..12) == Some(b"WEBP") {
        Some("image/webp")
    } else {
        None
    };
    let pdf = head.starts_with(b"%PDF-");
    let limit = match (media, pdf) {
        (Some(_), _) => MAX_IMAGE,
        (None, true) => MAX_INLINE_PDF,
        (None, false) => MAX_INLINE_TEXT,
    };
    if size == 0 || size > limit {
        return Ok(Route::Path);
    }
    // The file may have grown since its size was read; one that outgrew its
    // limit goes by path too.
    let mut bytes = head;
    bytes.reserve(size as usize);
    file.take(limit + 1 - bytes.len() as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > limit {
        return Ok(Route::Path);
    }
    let encoded = || base64::engine::general_purpose::STANDARD.encode(&bytes);
    Ok(Route::Inline(match (media, pdf) {
        // An image whose header doesn't read, or that is larger than Claude
        // takes, would fail this request and every later one.
        (Some(_), _) => match super::file_references::image_type(&bytes, INLINE_IMAGE_SIDE) {
            Some(media) => {
                json!({"type":"image", "source":{"type":"base64", "media_type":media, "data":encoded()}})
            }
            None => match super::file_references::image_type(&bytes, MAX_IMAGE_SIDE)
                .and_then(|_| scaled_to_fit(&bytes))
            {
                Some((media, scaled)) => {
                    let data = base64::engine::general_purpose::STANDARD.encode(scaled);
                    json!({"type":"image", "source":{"type":"base64", "media_type":media, "data":data}})
                }
                None => return Ok(Route::Path),
            },
        },
        // A document is titled with its absolute path: the agent knows
        // where the file is, and the transcript's chip can open it.
        (None, true) => {
            json!({"type":"document", "title":document_title(path), "source":{"type":"base64", "media_type":"application/pdf", "data":encoded()}})
        }
        // Text has no NUL; a binary file can still be valid UTF-8.
        (None, false) => match std::str::from_utf8(&bytes) {
            Ok(text) if !text.contains('\0') => {
                json!({"type":"document", "title":document_title(path), "source":{"type":"text", "media_type":"text/plain", "data":text}})
            }
            _ => return Ok(Route::Path),
        },
    }))
}

fn cacheable_tool_input(input: &Value) -> Result<bool, String> {
    Ok(input.is_object() && encoded_len(input)? <= chat::PermissionDenial::INPUT_LIMIT)
}

/// Count encoded bytes without allocating another copy of a large attachment.
fn encoded_len(value: &impl serde::Serialize) -> Result<usize, String> {
    struct Counter(usize);
    impl std::io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.saturating_add(bytes.len());
            if self.0 >= MAX_PAYLOAD {
                return Err(std::io::Error::other(
                    "Claude serialized payload must be smaller than 30 MiB",
                ));
            }
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter(0);
    serde_json::to_writer(&mut counter, value).map_err(|e| e.to_string())?;
    Ok(counter.0)
}

impl Claude {
    fn permission_denied(
        &mut self,
        parent: Option<&str>,
        frame: &Value,
        step: &mut Step,
    ) -> Result<(), String> {
        let parent = parent.filter(|id| !id.is_empty());
        let id = required(frame, "tool_use_id")?;
        if self
            .dismissed_denials
            .iter()
            .any(|dismissed| dismissed == id)
        {
            return Ok(());
        }
        let name = required(frame, "tool_name")?;
        let agent = frame["agent_id"].as_str().filter(|id| !id.is_empty());
        let owner = if parent.is_none() {
            agent.and_then(|agent| self.task_agent(agent, None, false).ok().flatten())
        } else {
            None
        };
        let parent = parent.or(owner.as_deref());
        // An unidentified child can report a denial, but cannot mark a
        // top-level call with the same ID as blocked.
        let call = (parent.is_some() || agent.is_none()).then(|| ScopedId::new(parent, id));
        if let Some(call) = &call
            && !self.blocked_calls.contains(call)
        {
            // The transcript keeps only the result, which may be just the
            // reason, so the conversation read back later needs this too.
            if let (Some(root), Some(session)) = (&self.saved_root, &self.session_id)
                && let Err(error) =
                    blocked_calls::save(root, session, call, self.saved_source.as_ref())
            {
                tracing::warn!(%error, "Cannot save a Claude blocked call");
            }
            self.blocked_calls.push_back(call.clone());
            if self.blocked_calls.len() > MAX_TOOLS {
                self.blocked_calls.pop_front();
            }
        }
        let input = if frame["tool_input"].is_object() {
            Some(frame["tool_input"].to_string())
        } else {
            call.and_then(|call| self.tool_inputs.get(&call).cloned())
        }
        .filter(|input| input.len() <= chat::PermissionDenial::INPUT_LIMIT);
        let bounded = |value: &str| {
            let mut text = clean_permission_text(value);
            text.truncate(text.floor_char_boundary(4096));
            text
        };
        step.events
            .push(Event::PermissionDenied(chat::PermissionDenial {
                tool_use_id: bounded(id),
                tool_name: bounded(name),
                tool_input: input,
                reason: bounded(
                    frame["decision_reason"]
                        .as_str()
                        .unwrap_or(string(frame, "message")),
                ),
                reason_type: frame["decision_reason_type"].as_str().map(bounded),
                agent_id: frame["agent_id"].as_str().map(bounded),
            }));
        Ok(())
    }

    /// Keep a call the person answered by declining, by skipping Claude's
    /// questions or keeping it planning, out of the permissions Claude was
    /// refused, where its result would otherwise list it.
    fn answered_not_refused(&mut self, call: Option<String>) {
        let Some(call) = call else { return };
        if !self.dismissed_denials.contains(&call) {
            self.dismissed_denials.push_back(call);
            if self.dismissed_denials.len() > chat::PermissionDenial::LIMIT {
                self.dismissed_denials.pop_front();
            }
        }
    }

    /// Report the permission mode Claude says the session is in, remembering
    /// the last one other than plan for approving a plan back into.
    fn permission_mode(&mut self, mode: &str, changed: bool, step: &mut Step) {
        let mode = if mode == "default" { "manual" } else { mode };
        if MODES.contains(&mode) {
            if changed
                || (self.ready
                    && self
                        .reported_permission_mode
                        .as_deref()
                        .is_some_and(|previous| previous != mode))
            {
                self.settings.permission_mode = Some(mode.into());
            }
            self.reported_permission_mode = Some(mode.into());
        }
        if mode != "plan" && !mode.is_empty() {
            self.mode_before_plan = Some(mode.into());
        }
        step.events.push(Event::PermissionMode(Some(mode.into())));
    }

    fn system(&mut self, frame: &Value, step: &mut Step) -> Result<(), String> {
        let subtype = required(frame, "subtype")?;
        // Both initial metadata and autonomous plan-mode transitions report
        // the effective permission mode, independent of our control replies.
        if let Some(mode) = frame["permissionMode"].as_str()
            && frame["parent_tool_use_id"]
                .as_str()
                .is_none_or(str::is_empty)
            && frame["isReplay"] != true
        {
            self.permission_mode(mode, false, step);
        }
        match subtype {
            "permission_denied" => {
                self.permission_denied(frame["parent_tool_use_id"].as_str(), frame, step)?
            }
            "init" | "commands_changed" => {
                // The initialize response has a `capabilities` list of its
                // own, which never names this; only `system/init` speaks for
                // the input transport.
                if subtype == "init" {
                    self.send_now_advertised =
                        frame["capabilities"]
                            .as_array()
                            .is_some_and(|capabilities| {
                                capabilities
                                    .iter()
                                    .any(|capability| capability == "interrupt_send_now_v1")
                            });
                }
                self.metadata(frame, step)
            }
            "model_refusal_fallback" => {
                self.retract(&frame["retracted_message_uuids"], step)?;
                step.events.push(Event::Item(text_item(
                    required(frame, "uuid")?.into(),
                    Role::System,
                    MODEL_REFUSAL_FALLBACK.to_owned(),
                    false,
                )));
            }
            "session_state_changed" => {
                let state = string(frame, "state");
                if frame["parent_tool_use_id"]
                    .as_str()
                    .is_some_and(|parent| !parent.is_empty())
                    || !self.matches_turn_command(frame)
                {
                    return Ok(());
                }
                let exact_command = self.is_turn_prompt(frame["command_uuid"].as_str());
                if state != "idle" {
                    self.turn_prompt_received |= exact_command;
                }
                if state == "idle"
                    && (self.turn_start.needs_result()
                        || self.turn_prompt.is_some()
                        || self.execution.is_some()
                        || self.awaiting_courier
                        || self.hand_over.is_some()
                        || !self.pending.is_empty())
                {
                    // An untagged idle can trail the previous result while
                    // this prompt is still crossing the transport.
                    if self.can_recover_idle_prompt() {
                        if exact_command
                            || self.turn_start.is_confirmed()
                            || matches!(self.interruption, Some(StopProgress::Accepted { .. }))
                            || self.turn_prompt_received
                            || self
                                .turn_prompt
                                .as_ref()
                                .is_some_and(|id| self.accepted_user_prompts.contains(id))
                        {
                            self.arm_idle_result_grace();
                        } else {
                            self.idle_result.get_or_insert(IdleResult::AwaitingStop);
                        }
                    }
                    return Ok(());
                }
                step.events.push(Event::Waiting(state == "requires_action"));
                match state {
                    "idle" => {
                        let detail = if self.ended_interrupted {
                            chat::TURN_INTERRUPTED
                        } else {
                            "Claude is idle"
                        };
                        self.status(false, detail, step);
                    }
                    "requires_action" => {
                        self.start_turn(step);
                        self.status(true, "Claude is waiting for your response", step)
                    }
                    // `running`, or a state a later version adds, which reads
                    // as at work, as a status it adds does.
                    _ => {
                        self.start_turn(step);
                        self.status(true, WORKING, step);
                    }
                }
            }
            "status" => self.provider_status(frame, step),
            "local_command_output" => step.events.push(Event::Item(text_item(
                required(frame, "uuid")?.into(),
                Role::System,
                content_text(&frame["content"]),
                false,
            ))),
            "background_tasks_changed" => self.background_level(frame, step),
            "task_started" | "task_progress" | "task_notification" | "task_updated" => {
                let task = required(frame, "task_id")?;
                if let Some(parent) = frame["parent_task_id"].as_str() {
                    self.task_parent(task, parent);
                }
                // A worker's helper, or work a helper started: its own
                // transcript shows it.
                if self.nested_tasks.contains(task)
                    || frame["spawn_depth"].as_u64().is_some_and(|depth| depth > 1)
                    || frame["parent_task_id"]
                        .as_str()
                        .is_some_and(|parent| self.nested_tasks.contains(parent))
                {
                    self.nested_tasks.insert(task);
                    return Ok(());
                }
                let started = string(frame, "subtype") == "task_started";
                let Ok(known_tool) = self.task_agent(task, frame["tool_use_id"].as_str(), started)
                else {
                    // Contradictory advisory identities do not retarget an
                    // existing owner or make the conversation fail. A helper's
                    // later frames name only its task, so remember that too.
                    if frame["spawn_depth"].as_u64() != Some(1)
                        && frame["tool_use_id"]
                            .as_str()
                            .is_some_and(|tool| self.nested_call(tool))
                    {
                        self.nested_tasks.insert(task);
                    }
                    return Ok(());
                };
                let known_tool = known_tool.or_else(|| {
                    // Preserve unresolved local-agent lifecycle metadata and
                    // its fallback task row before the Agent tool arrives.
                    (started && string(frame, "task_type") == "local_agent")
                        .then(|| {
                            frame["tool_use_id"]
                                .as_str()
                                .filter(|tool| !tool.is_empty())
                                .map(str::to_owned)
                        })
                        .flatten()
                });
                if started {
                    let run = string(frame, "run_id");
                    let tool = string(frame, "tool_use_id");
                    self.delivered_task_endings.retain_mut(|ending| {
                        if ending.task != task {
                            return true;
                        }
                        // A queued pause can replay after the same tool starts
                        // again, even when Claude omitted the earlier run ID.
                        ending.current = !run.is_empty() && ending.run == run;
                        !ending.run.is_empty()
                            || (!ending.tool.is_empty()
                                && (ending.tool != tool || ending.status == ToolStatus::Waiting))
                    });
                    let remember = |tasks: &mut VecDeque<String>, kept: bool| {
                        tasks.retain(|known| known != task);
                        if kept {
                            tasks.push_back(task.into());
                            if tasks.len() > MAX_TOOLS {
                                tasks.pop_front();
                            }
                        }
                    };
                    remember(
                        &mut self.command_tasks,
                        string(frame, "task_type") == "local_bash",
                    );
                    if string(frame, "task_type") == "local_bash"
                        && let Some(tool) = frame["tool_use_id"].as_str()
                    {
                        self.command_task_call(task, tool);
                    }
                    remember(
                        &mut self.subagent_tasks,
                        frame["owned_by_subagent"].as_bool() == Some(true),
                    );
                    remember(
                        &mut self.foreground_tasks,
                        string(frame, "task_type") == "local_bash"
                            && frame["is_backgrounded"].as_bool() == Some(false),
                    );
                }
                let command = self.command_tasks.iter().any(|known| known == task);
                // A subagent's task is work in that subagent's transcript,
                // which shows the call that started it; its notification is
                // delivered to that subagent rather than to this conversation.
                let subagent = self.subagent_tasks.iter().any(|known| known == task);
                // The call that started a task other than an agent, such as a
                // background command or a Monitor, is already its row.
                let call = known_tool
                    .is_none()
                    .then(|| frame["tool_use_id"].as_str())
                    .flatten()
                    .filter(|tool| self.task_call(tool).is_some());
                let id = format!("claude-task:{task}");
                let key = ScopedId::new(None, &id);
                let known = self.tools.get(&key).filter(|tool| {
                    !started || matches!(tool.kind, ToolKind::Command(_)) == command
                });
                let previous = known.and_then(|tool| tool.load(&self.tool_bodies));
                let missing_body = known.is_some() && previous.is_none();
                let mut item = previous.unwrap_or_else(|| Item {
                    id,
                    role: Role::Assistant,
                    // Shown only while nothing else stands for the task: a
                    // command is the command it ran, as far as its
                    // description tells, and anything else the task it is.
                    content: if command {
                        command_content(
                            String::new(),
                            String::new(),
                            self.cwd.to_string_lossy().into_owned(),
                            CommandAction::Run,
                        )
                    } else {
                        ItemContent::Tool {
                            name: "Subagent task".into(),
                            input: String::new(),
                            output: String::new(),
                            status: ToolStatus::Running,
                        }
                    },
                    started_at: None,
                    at: None,
                });
                if missing_body && let Some(status) = item.content.status_mut() {
                    *status = known.and_then(|tool| tool.status).unwrap_or(*status);
                }
                let patch = if frame["patch"].is_object() {
                    &frame["patch"]
                } else {
                    frame
                };
                if patch["is_backgrounded"].as_bool() == Some(true) {
                    self.foreground_tasks.retain(|known| known != task);
                }
                let foreground = self.foreground_tasks.iter().any(|known| known == task);
                if string(frame, "subtype") == "task_started"
                    && !self.started_tasks.iter().any(|known| known == task)
                {
                    self.started_tasks.push_back(task.into());
                    if self.started_tasks.len() > MAX_TOOLS {
                        self.started_tasks.pop_front();
                    }
                }
                if string(frame, "subtype") == "task_started"
                    && matches!(string(frame, "task_type"), "local_agent" | "local_workflow")
                {
                    if string(frame, "task_type") == "local_agent"
                        && let Some(tool) = frame["tool_use_id"].as_str()
                    {
                        self.agent_task_calls.retain(|(known, _)| known != tool);
                        self.agent_task_calls.push_back((tool.into(), task.into()));
                        if self.agent_task_calls.len() > MAX_TOOLS {
                            self.agent_task_calls.pop_front();
                        }
                    }
                    if !self.tasks.iter().any(|running| running == task) {
                        self.tasks.push_back(task.into());
                    }
                    // A task whose completion never arrived must not end the
                    // conversation; the oldest is the likeliest to be one.
                    if self.tasks.len() > MAX_TOOLS {
                        self.tasks.pop_front();
                    }
                }
                let notification = string(frame, "subtype") == "task_notification";
                let waiting = known_tool
                    .as_deref()
                    .is_some_and(|tool| self.waiting_agents.contains(tool));
                let ended = task_status(string(patch, "status"), notification).map(|status| {
                    if notification && interim_notice(string(patch, "status"), patch) {
                        ToolStatus::Waiting
                    } else if !notification && waiting && status == ToolStatus::Succeeded {
                        // The order of these against the notice isn't known, so
                        // only a notice can say a waiting agent has finished
                        // its work. A stop or an interrupt still ends it, with
                        // a `killed` patch and no notice of its own.
                        ToolStatus::Waiting
                    } else {
                        status
                    }
                });
                if let Some(status) = ended {
                    self.tasks.retain(|running| running != task);
                    self.task_ended(task, status);
                    self.foreground_tasks.retain(|known| known != task);
                }
                let resumed = ended.is_none() && waiting;
                let fields = match &mut item.content {
                    ItemContent::Tool {
                        input,
                        output,
                        status,
                        ..
                    } => {
                        if let Some(text) = patch["description"].as_str() {
                            *input = text.into();
                        }
                        Some((output, status))
                    }
                    ItemContent::Command {
                        label,
                        command,
                        output,
                        status,
                        exit_code,
                        ..
                    } => {
                        if let Some(summary) = patch["summary"].as_str() {
                            *exit_code = summary_exit_code(summary).or(*exit_code);
                        }
                        // Claude Code names a command that has no description
                        // by the command itself. A description of several
                        // lines is that command, kept whole where the row's
                        // detail and copy show it rather than cut to the
                        // heading's one line.
                        if let Some(text) = patch["description"].as_str() {
                            if text.trim().contains('\n') {
                                label.clear();
                                *command = text.trim().into();
                            } else {
                                *label = text.into();
                            }
                        }
                        Some((output, status))
                    }
                    _ => None,
                };
                if let Some((output, status)) = fields {
                    // A foreground command's summary repeats the command.
                    if let Some(summary) = patch["summary"].as_str()
                        && !foreground
                    {
                        *output = summary.into();
                    }
                    // `SendMessage` restarts a finished agent under the same task.
                    *status =
                        ended.unwrap_or(if resumed || string(frame, "subtype") == "task_started" {
                            ToolStatus::Running
                        } else {
                            *status
                        });
                }
                // Lifecycle bookkeeping and notification summaries still need
                // the synthetic tool. Only its duplicate presentation is hidden.
                // A subagent's command is shown in its transcript when Claude
                // Code forwards the call; until then this row is all that
                // shows it ran, or how it failed.
                let represented = call.is_some()
                    || known_tool
                        .as_deref()
                        .or_else(|| frame["tool_use_id"].as_str())
                        .is_some_and(|tool| self.agent_tool(tool));
                // A restart under a call that isn't the Agent's own, or after it
                // ended, runs apart from any turn: no tool result will settle it.
                if started
                    && let Some(tool) = &known_tool
                    && (frame["tool_use_id"].as_str() != Some(tool.as_str())
                        || self.ended_agent(tool).is_some()
                        // Its foreground result has already been delivered.
                        || self
                            .tools
                            .get(&ScopedId::new(None, tool))
                            .and_then(|call| call.status)
                            .is_some_and(|status| status != ToolStatus::Running))
                {
                    self.background_agents.insert(tool.clone());
                }
                let failure_detail = (ended == Some(ToolStatus::Failed)).then(|| {
                    bounded_failure_detail([string(patch, "summary"), string(patch, "result")])
                });
                let status = self.update_task_agent(
                    task,
                    known_tool.as_deref(),
                    started,
                    ended,
                    item.content.status().unwrap_or(ToolStatus::Running),
                    failure_detail.as_deref().or_else(|| {
                        (ended == Some(ToolStatus::Waiting)).then_some(WAITING_ON_BACKGROUND)
                    }),
                    step,
                );
                if let ItemContent::Tool {
                    status: current, ..
                }
                | ItemContent::Command {
                    status: current, ..
                } = &mut item.content
                {
                    *current = status;
                }
                if missing_body {
                    if let Some(tool) = self.tools.get_mut(&key) {
                        tool.status = Some(status);
                    }
                    if !represented && self.visible_task_rows.contains(&item.id) {
                        let exit_code = patch["summary"].as_str().and_then(summary_exit_code);
                        let output = patch["summary"]
                            .as_str()
                            .filter(|_| !foreground)
                            .map(str::to_owned);
                        step.events.push(key.settlement(status, exit_code, output));
                    }
                } else {
                    self.tool(None, &item);
                }
                if let (Some(tool), Some(ended)) = (frame["tool_use_id"].as_str(), ended)
                    && known_tool.is_none()
                    && (notification || patch["status"].is_string())
                {
                    let outcome = TaskOutcome::new(ended, string(patch, "summary"));
                    if foreground {
                        // The call's own result settles it, unless that result
                        // says a timeout moved the command to the background
                        // after all: the acknowledgement then needs this.
                        self.remember_outcome(tool, &outcome.recorded());
                    } else {
                        self.settle_task_call(tool, outcome, step);
                    }
                }
                if represented {
                    if self.visible_task_rows.remove(&item.id) {
                        step.events.push(Event::ItemsRemoved {
                            ids: vec![item.id.clone()],
                        });
                    }
                } else if !missing_body {
                    self.visible_task_rows.insert(item.id.clone());
                    step.events.push(Event::Item(item.clone()));
                }
                if string(frame, "subtype") == "task_started" {
                    // A new task identity binding retires any prior native
                    // origin, including reuse for a Bash or unknown task.
                    if let Some(index) = self
                        .report_tasks
                        .iter()
                        .position(|(known, ..)| known == task)
                    {
                        let (_, _, old) = self.report_tasks.remove(index).unwrap();
                        self.tool_bodies.remove(old);
                    }
                    if matches!(string(frame, "task_type"), "local_agent" | "local_workflow") {
                        let kind = if string(frame, "task_type") == "local_workflow" {
                            ReportTask::Workflow
                        } else {
                            ReportTask::Agent
                        };
                        let name = string(frame, "description").trim().to_owned();
                        let body = self.tool_bodies.save(&name, name.len(), None);
                        self.report_tasks.push_back((task.into(), kind, body));
                        if self.report_tasks.len() > MAX_TOOLS {
                            let (_, _, old) = self.report_tasks.pop_front().unwrap();
                            self.tool_bodies.remove(old);
                        }
                    }
                }
                // Show the notice the model acts on, even when the system
                // frame is the only copy Claude streams.
                if notification && !subagent && !foreground {
                    let recorded = ["skip_transcript", "ambient"]
                        .iter()
                        .all(|key| frame.get(key).and_then(Value::as_bool) != Some(true));
                    let outcome = ended.filter(|_| {
                        string(frame, "parent_tool_use_id").is_empty()
                            && task_status(string(patch, "status"), false).is_some()
                    });
                    if !recorded
                        || outcome.is_some_and(|status| {
                            !self.show_task_ending(
                                task,
                                status,
                                string(frame, "run_id"),
                                string(frame, "tool_use_id"),
                                TaskNotificationSource::System,
                                true,
                            )
                        })
                    {
                        return Ok(());
                    }
                    let report = self
                        .report_tasks
                        .iter()
                        .find(|(known, ..)| known == task)
                        .map(|(_, kind, name)| {
                            (*kind, self.tool_bodies.load(name).unwrap_or_default())
                        });
                    let (kind, description) = match report {
                        Some((kind, name)) => (Some(kind), name),
                        None => (
                            None,
                            match &item.content {
                                ItemContent::Tool { input, .. } => input.clone(),
                                ItemContent::Command { label, .. } => label.clone(),
                                _ => String::new(),
                            },
                        ),
                    };
                    let mut content = live_notification(frame, &description, kind);
                    self.command_delivery(
                        &mut content,
                        string(frame, "tool_use_id"),
                        string(frame, "status"),
                        string(frame, "summary"),
                    );
                    self.deduplicate(&mut content);
                    step.events.push(Event::Item(Item {
                        id: format!("claude-notification:{task}:{}", string(frame, "uuid")),
                        role: Role::User,
                        content,
                        started_at: None,
                        at: None,
                    }));
                }
            }
            // The summary that follows marks the boundary in the transcript.
            // Only a root compaction changes this conversation's usage.
            "compact_boundary" => {
                if frame["parent_tool_use_id"]
                    .as_str()
                    .is_none_or(str::is_empty)
                {
                    self.compaction_summary_due = true;
                    self.context_usage_stale = true;
                    // Only the active, root manual command owns this
                    // ordered boundary, never an automatic compaction.
                    if frame["compact_metadata"]["trigger"] == "manual"
                        && let Some(compaction) = &mut self.tracked_compaction
                        && frame["command_uuid"]
                            .as_str()
                            .is_none_or(|id| id == compaction.prompt)
                    {
                        compaction.boundary = true;
                    }
                    // The boundary is the compaction's result, should the
                    // status that ends it not come.
                    self.end_compaction(false, step);
                }
            }
            // Auxiliary session frames are not transcript data. Each one used
            // to reach the transcript as a system item holding the raw JSON of
            // the frame, so a session with hooks, a retry or a background task
            // narrated its own plumbing at the reader - and the surface pinned
            // the newest of them above the conversation as though it were the
            // chat's subtitle. A failure still reaches the reader through the
            // error surface, and what the session is doing is the status
            // line's job.
            "informational"
            | "notification"
            | "hook_started"
            | "hook_progress"
            | "hook_response"
            | "api_retry"
            // A side question's progress; its answer is the control response.
            | "control_request_progress"
            | "thinking_tokens"
            | "vcs_state_changed"
            | "elicitation_complete" => {}
            other => self.warn_unknown("system", other),
        }
        Ok(())
    }
}

/// A subagent's sidecar metadata, which is small and never a link.
fn sidecar_meta(path: &Path) -> Option<Value> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    if !file
        .metadata()
        .is_ok_and(|meta| meta.is_file() && meta.len() <= 16 * 1024)
    {
        return None;
    }
    // At once: serde_json reads an unbuffered file one byte per read(2).
    let mut metadata = Vec::new();
    std::io::Read::read_to_end(&mut std::io::Read::take(file, 16 * 1024), &mut metadata).ok()?;
    serde_json::from_slice(&metadata).ok()
}

// Port of the official SDK's _build_conversation_chain, with a bounded offset
// index rather than retaining the full transcript. Never scan other sessions.
struct History {
    file: File,
    /// An incomplete final write can still finish on this open descriptor.
    tail: Option<PendingTail>,
    /// One completed tail can still arrive live after ordinary carriers age out.
    recovered_tail: Option<(String, usize)>,
    chain: Vec<Link>,
    offset: usize,
    session_id: String,
    subagent_dir: Option<PathBuf>,
    /// Calls the permission check blocked, as cagents saved them.
    blocked_calls: HashSet<ScopedId>,
    /// Each Agent tool call, with the order it was made in.
    agent_tools: HashMap<String, usize>,
    /// Provider IDs for historical call occurrences that needed a scope.
    agent_raw_tools: HashMap<String, String>,
    /// The agent ID Claude Code gave each background agent, which names its
    /// sidecar files.
    agent_ids: HashMap<String, String>,
    /// The agent ID Claude Code gave each agent, in the foreground or the
    /// background, which a later `SendMessage` or `TaskStop` addresses it by.
    agent_addresses: HashMap<String, String>,
    /// What each Agent call named its agent and its task. Every launch in
    /// the history is listed on resume, and a sidecar out of reach, or one
    /// that records only the agent's type, must not leave it nameless.
    agent_labels: HashMap<String, AgentLabel>,
    agent_status: HashMap<String, ToolStatus>,
    /// Latest actual user prompt on the displayed chain; provider notices and
    /// tool-result carriers never advance the current failure scope.
    latest_prompt: Option<u64>,
    opening_title: Option<crate::chat::OpeningTitle>,
    background_agent_tools: HashSet<String>,
    /// How the background work other calls started ended, by call, as the
    /// transcript's notifications recorded it. One entry per notified call,
    /// each with a bounded summary, so that any page replayed later can tell
    /// a launch that was settled from one that never was.
    call_outcomes: HashMap<String, TaskOutcome>,
    /// Result carriers' ancestor calls across the visible branches. Offset
    /// metadata only; no input or patch bodies are retained.
    result_calls: history_branches::ResultCalls,
    stop_markers: HashMap<u64, Vec<String>>,
    stopped_tools: HashMap<u64, HashMap<usize, u64>>,
    unavailable_results: HashMap<u64, HashSet<usize>>,
    tool_identities: history_branches::ToolIdentities,
    /// Messages in this conversation that were skipped because they were
    /// damaged, such as cut short by a crash.
    damaged: usize,
    /// Messages in this conversation too large to show, such as a huge tool
    /// output.
    oversized: usize,
    /// Whether each skipped message is marked where it was. One whose
    /// parent could not be read has no known place.
    marked: bool,
    /// How many links and items the pages handed over so far held.
    handed: (usize, usize),
}
/// One step of the conversation, oldest first once indexed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Link {
    /// A record's offset, length and first content block.
    Record(u64, u64, usize),
    /// Where messages that could not be shown were.
    Gap(Gap),
}
/// Messages skipped at one place in a conversation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Gap {
    /// Where the first of them was written, which names the gap.
    at: u64,
    damaged: usize,
    oversized: usize,
}
impl Link {
    fn offset(&self) -> Option<u64> {
        match self {
            Self::Record(offset, ..) => Some(*offset),
            Self::Gap(_) => None,
        }
    }
}
impl Gap {
    fn add(&mut self, skipped: &Skipped) {
        if skipped.oversized {
            self.oversized += 1;
        } else {
            self.damaged += 1;
        }
    }
    fn is_empty(&self) -> bool {
        self.damaged + self.oversized == 0
    }
}

struct PendingTail {
    at: u64,
    end: u64,
    after: Option<String>,
    /// The logical message ID and its next block at the saved boundary.
    message: Option<(String, usize)>,
    visible: bool,
    shown: bool,
    retry_at: Option<Instant>,
    retry_delay: Duration,
    watch: Option<FileWatch>,
}

impl PendingTail {
    fn arm(&mut self, file: &File) {
        self.watch = None;
        self.watch = FileWatches::shared().and_then(|watches| watches.watch(file));
    }

    fn retry_with_backoff(&mut self) {
        self.retry_at = Some(Instant::now() + self.retry_delay);
        self.retry_delay = (self.retry_delay * 2).min(TRANSCRIPT_RETRY_MAX);
    }

    fn item(&self) -> Item {
        gap_item(Gap {
            at: self.at,
            damaged: 1,
            oversized: 0,
        })
    }
}
/// A record that could not be read, with what its start still says. Claude
/// Code writes a record's parent, branch and kind before its content, so a
/// record cut short, or one too large to read, usually still names them.
#[derive(Debug, Default)]
struct Skipped {
    /// Where the record started.
    at: usize,
    uuid: Option<String>,
    message_id: Option<String>,
    /// The record's parent, `Some(None)` when it recorded none.
    parent: Option<Option<String>>,
    logical_parent: Option<String>,
    /// The record's `type`, or its message's role when its type, written
    /// after the message, was lost.
    kind: Option<String>,
    subtype: Option<String>,
    sidechain: bool,
    team: bool,
    oversized: bool,
    oversized_tool_result: Option<String>,
}
impl Skipped {
    /// Whether the record could have been a message shown in this
    /// conversation: a cut progress or system record, or a subagent's or
    /// teammate's message, loses nothing the reader would have seen.
    fn shown(&self) -> bool {
        !self.sidechain
            && !self.team
            && self
                .kind
                .as_deref()
                .is_none_or(|kind| matches!(kind, "user" | "assistant"))
    }
    /// Whether the record began a compacted conversation, which leads back
    /// to the turns it summarised rather than to a parent.
    fn compaction(&self) -> bool {
        self.parent == Some(None)
            && (self.subtype.as_deref() == Some("compact_boundary")
                || self.logical_parent.is_some())
    }
}

fn old_unterminated_tail(file: &File, end: u64, read_started: SystemTime) -> bool {
    // A recent write or a size change may leave a record incomplete in this
    // read. Report damage once the observed end is old and still present.
    let Ok(current) = file.metadata() else {
        return false;
    };
    current.len() == end
        && current
            .modified()
            .ok()
            .and_then(|modified| read_started.duration_since(modified).ok())
            .is_some_and(|age| age >= TRANSCRIPT_WRITE_GRACE)
}

/// Reads what the start of a record that could not be read still says.
fn skipped_record(bytes: &[u8], at: usize, oversized: bool) -> Skipped {
    struct Record<'a>(&'a mut Skipped);
    impl<'de> serde::de::DeserializeSeed<'de> for Record<'_> {
        type Value = ();
        fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
            deserializer.deserialize_map(self)
        }
    }
    impl<'de> serde::de::Visitor<'de> for Record<'_> {
        type Value = ();
        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("a transcript record")
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
            use serde::de::IgnoredAny;
            let record = self.0;
            // Each field is kept as soon as it is read, so whatever came
            // before the point the record was cut at survives the error.
            while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
                match &*key {
                    "parentUuid" => record.parent = Some(map.next_value()?),
                    "logicalParentUuid" => record.logical_parent = map.next_value()?,
                    "uuid" => record.uuid = map.next_value()?,
                    "type" => record.kind = map.next_value()?,
                    "subtype" => record.subtype = map.next_value()?,
                    "isSidechain" => {
                        record.sidechain = map.next_value::<Option<bool>>()? == Some(true);
                    }
                    "teamName" => {
                        record.team = map
                            .next_value::<Option<String>>()?
                            .is_some_and(|team| !team.is_empty());
                    }
                    "message" => map.next_value_seed(Message(record))?,
                    // An attachment's or progress record's body comes before
                    // its type, and only those records have one, so a record
                    // cut inside it is known not to be a message.
                    "attachment" => {
                        record.kind.get_or_insert_with(|| "attachment".into());
                        map.next_value::<IgnoredAny>()?;
                    }
                    "data" => {
                        record.kind.get_or_insert_with(|| "progress".into());
                        map.next_value::<IgnoredAny>()?;
                    }
                    _ => {
                        map.next_value::<IgnoredAny>()?;
                    }
                }
            }
            Ok(())
        }
    }
    struct Message<'a>(&'a mut Skipped);
    impl<'de> serde::de::DeserializeSeed<'de> for Message<'_> {
        type Value = ();
        fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
            deserializer.deserialize_any(self)
        }
    }
    impl<'de> serde::de::Visitor<'de> for Message<'_> {
        type Value = ();
        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("a message")
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
            while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
                match key.as_ref() {
                    "role" => {
                        let role = map.next_value::<Option<String>>()?;
                        // The record's own type, when it came first, decides.
                        if self.0.kind.is_none() {
                            self.0.kind = role;
                        }
                    }
                    "id" => {
                        let id = map.next_value::<Option<std::borrow::Cow<'de, str>>>()?;
                        self.0.message_id =
                            id.filter(|id| id.len() <= 1024).map(|id| id.into_owned());
                    }
                    _ => {
                        map.next_value::<serde::de::IgnoredAny>()?;
                    }
                }
            }
            Ok(())
        }
        fn visit_unit<E>(self) -> Result<(), E> {
            Ok(())
        }
        fn visit_str<E>(self, _: &str) -> Result<(), E> {
            Ok(())
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
            while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
            Ok(())
        }
    }
    let mut skipped = Skipped {
        at,
        oversized,
        ..Skipped::default()
    };
    let mut deserializer = serde_json::Deserializer::from_slice(bytes);
    let _ = serde::de::DeserializeSeed::deserialize(Record(&mut skipped), &mut deserializer);
    skipped
}
/// The skipped record that was a message's parent: the one with the parent's
/// UUID, or else, as Claude Code writes a record just after its parent, the
/// latest one written before the message, unless a main conversation message
/// came between them. A subagent's or teammate's record is never a main
/// conversation message's parent.
fn skipped_parent(
    skipped: &[Skipped],
    crossed: &[bool],
    written: &[(usize, &str)],
    parent: &str,
    before: usize,
) -> Option<usize> {
    let open = |index: &usize| {
        let record = &skipped[*index];
        !crossed[*index] && !record.sidechain && !record.team
    };
    if let Some(index) = (0..skipped.len())
        .filter(open)
        .find(|index| skipped[*index].uuid.as_deref() == Some(parent))
    {
        return Some(index);
    }
    let message = written[..written.partition_point(|(order, _)| *order < before)]
        .last()
        .map(|(order, _)| *order);
    (0..skipped.len())
        .rev()
        .filter(open)
        .find(|index| skipped[*index].at < before && skipped[*index].uuid.is_none())
        .filter(|index| message.is_none_or(|message| message < skipped[*index].at))
}
/// Why a conversation's saved history cannot be shown.
#[derive(Debug)]
enum HistoryUnavailable {
    /// There is no transcript, so Claude Code has nothing to resume either.
    Missing(String),
    /// The lookup could not confirm a source. Do not start a provider based on
    /// an inaccessible or invalid location.
    Unconfirmed(super::SetupError),
    /// The transcript is there, but cagents cannot read it, for example
    /// because it is too large to index. Claude Code may still resume from
    /// it.
    Unreadable(super::SetupError),
}
type HistoryCalls = HashMap<usize, std::sync::Arc<Value>>;
#[derive(Debug)]
struct HistoryRecord {
    frame: Value,
    stop_markers: Vec<String>,
    stopped_tools: HashSet<usize>,
    unavailable_results: HashSet<usize>,
    tool_calls: HistoryCalls,
    /// Messages that could not be shown at this point, in place of a record.
    gap: Option<Gap>,
}
impl std::ops::Deref for HistoryRecord {
    type Target = Value;
    fn deref(&self) -> &Value {
        &self.frame
    }
}
struct HistoryNode {
    parent: Option<String>,
    /// Whether the record belongs to the main conversation rather than to a
    /// subagent or teammate.
    main: bool,
    /// The parent this record was first written with, when a rewrite moved
    /// it. On resume Claude Code rewrites the messages a compaction kept
    /// with the summary as their parent; only this still leads to the turns
    /// before them.
    // Outer None means no parent rewrite; Some(None) preserves a root.
    first_parent: Option<Option<String>>,
    /// Where this record was first written; a rewrite moves `order`.
    first_order: usize,
    /// Where a compaction boundary leads back to. Compaction starts a new
    /// parent chain, so only this leads to the turns it summarised.
    compaction: Option<Compaction>,
    /// The record's part in a manual compaction, when it has one.
    compact_record: Option<CompactRecord>,
    visible: bool,
    message: bool,
    task_notice: bool,
    top_level: bool,
    turn_boundary: bool,
    tool_result_carrier: bool,
    range: (u64, u64, usize),
    order: usize,
    tool_refs: Vec<(String, usize, bool)>,
    agents: Vec<history_branches::AgentCall>,
    result: history_branches::ResultDetails,
}
impl HistoryNode {
    fn original_parent(&self) -> Option<&str> {
        self.first_parent
            .as_ref()
            .unwrap_or(&self.parent)
            .as_deref()
    }
}
/// Claude Code records a manual compaction's summary before the `/compact`
/// the user typed; the live stream shows the command first.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CompactRecord {
    Summary,
    Command,
}
struct Compaction {
    /// The record Claude Code names as the boundary's predecessor.
    logical_parent: Option<String>,
    /// The main conversation's newest message before the boundary. Claude
    /// Code sometimes names a logical parent recorded after its boundary,
    /// within the new chain, or one it never kept; the summarised turns
    /// continue from here then.
    preceding: Option<String>,
}
/// Attach each receipt to its last surviving carrier on the displayed
/// history. A native stop record in that turn is authoritative.
fn index_stop_markers(
    stops: Vec<StopReceipt>,
    nodes: &HashMap<String, HistoryNode>,
    chain: &[Link],
    provider_stops: &HashMap<u64, String>,
    refused_results: &HashSet<u64>,
) -> HashMap<u64, Vec<String>> {
    let mut markers = HashMap::<u64, Vec<String>>::new();
    for stop in stops {
        if let Some(node) = stop
            .anchors
            .iter()
            .filter_map(|id| nodes.get(id))
            .find(|node| node.visible)
        {
            markers.entry(node.range.0).or_default().push(stop.id);
        }
    }
    if !markers.is_empty() {
        // Walk the saved ancestry so a stop on a later automatic
        // turn or a sibling branch cannot absorb an earlier receipt.
        let mut crossed = HashSet::new();
        for id in chain
            .iter()
            .filter_map(Link::offset)
            .filter_map(|at| provider_stops.get(&at))
        {
            let mut parent = nodes.get(id).and_then(HistoryNode::original_parent);
            while let Some((id, node)) = parent.and_then(|id| nodes.get(id).map(|node| (id, node)))
            {
                markers.remove(&node.range.0);
                if !refused_results.contains(&node.range.0) || !crossed.insert(id) {
                    break;
                }
                parent = node.original_parent();
            }
        }
        for ids in markers.values_mut() {
            ids.sort_unstable();
        }
    }
    markers
}

/// Project a stop onto the calls of its saved turn. Walking the original
/// ancestry keeps sibling resumes out of the stop, and indexing exact blocks
/// lets a call, its result and the marker be read on different pages.
fn index_stopped_tools(
    nodes: &HashMap<String, HistoryNode>,
    markers: &HashMap<u64, Vec<String>>,
    provider_stops: &HashMap<u64, String>,
    result_calls: &history_branches::ResultCalls,
) -> HashMap<u64, HashMap<usize, u64>> {
    let mut stopped = HashMap::<u64, HashMap<usize, u64>>::new();
    if markers.is_empty() && provider_stops.is_empty() {
        return stopped;
    }
    let parent = |node: &HistoryNode| node.original_parent().and_then(|id| nodes.get(id));
    let conversation_message = |node: &HistoryNode| node.message && !node.task_notice;
    let mut children = HashMap::new();
    if !markers.is_empty() {
        // A progress or task record can point to a message without being
        // part of a reply. Index only paths that lead to another message.
        for (id, node) in nodes
            .iter()
            .filter(|(_, node)| node.top_level && conversation_message(node))
        {
            let mut child = (id.as_str(), node);
            while let Some(parent_id) = child.1.original_parent() {
                match children.entry(parent_id) {
                    std::collections::hash_map::Entry::Occupied(mut entry) => {
                        entry.insert(None);
                        break;
                    }
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        entry.insert(Some(child));
                    }
                }
                let Some(parent) = nodes.get(parent_id).filter(|parent| {
                    parent.top_level
                        && !conversation_message(parent)
                        && parent.first_order < child.1.first_order
                }) else {
                    break;
                };
                child = (parent_id, parent);
            }
        }
    }
    for (id, anchor) in nodes
        .iter()
        .filter(|(_, node)| node.visible && node.top_level)
    {
        let mut cursor = if provider_stops.contains_key(&anchor.range.0) {
            parent(anchor)
        } else if markers.contains_key(&anchor.range.0) {
            // The carrier UUID seen live need not survive in the transcript.
            // Follow only consecutive results on an unbranched continuation.
            let mut id = id.as_str();
            let mut tail = anchor;
            let mut order = anchor.first_order;
            while let Some(Some((next_id, next))) = children.get(id)
                && (!conversation_message(next) || next.tool_result_carrier)
                && !next.turn_boundary
                && next.first_order > order
            {
                id = next_id;
                order = next.first_order;
                if next.tool_result_carrier {
                    tail = next;
                }
            }
            Some(tail)
        } else {
            continue;
        };
        let stop_offset = cursor.map_or(anchor.range.0, |tail| tail.range.0.max(anchor.range.0));
        let mut stop_tool = |offset, block| {
            stopped
                .entry(offset)
                .or_default()
                .entry(block)
                .and_modify(|latest| *latest = (*latest).max(stop_offset))
                .or_insert(stop_offset);
        };
        let mut results = HashMap::new();
        let mut refusal_suffix = true;
        while let Some(node) = cursor.filter(|node| node.main && !node.turn_boundary) {
            if node.range.0 != anchor.range.0 && markers.contains_key(&node.range.0) {
                break;
            }
            if node.top_level {
                let offset = node.range.0;
                let calls = result_calls.get(&offset).map_or(&[][..], Vec::as_slice);
                for &(block, (call, _, _, call_block)) in calls {
                    if block != SKILL_INSTRUCTIONS {
                        results.entry((call, call_block)).or_insert(
                            (refusal_suffix && node.result.denied(block))
                                .then_some((offset, block)),
                        );
                    }
                }
                if refusal_suffix && node.visible {
                    for block in node.result.denials() {
                        if calls
                            .binary_search_by_key(&block, |(known, _)| *known)
                            .is_err()
                        {
                            stop_tool(offset, block);
                        }
                    }
                }
                if node.visible {
                    for (_, block, result) in &node.tool_refs {
                        if !*result {
                            match results.get(&(offset, *block)) {
                                None if !history_branches::AgentCall::is_background(
                                    &node.agents,
                                    *block,
                                ) =>
                                {
                                    stop_tool(offset, *block);
                                }
                                Some(Some((result, result_block))) => {
                                    stop_tool(offset, *block);
                                    stop_tool(*result, *result_block);
                                }
                                _ => {}
                            }
                        }
                    }
                }
                if node.visible && conversation_message(node) && !node.tool_result_carrier {
                    refusal_suffix = false;
                }
            }
            cursor = parent(node);
        }
    }
    stopped
}

impl Claude {
    fn history_for_session(&self) -> Option<&History> {
        self.history.as_ref().filter(|history| {
            self.session_id
                .as_ref()
                .is_none_or(|id| id == &history.session_id)
        })
    }

    fn pending_tail_base(&self, message: &str) -> Option<usize> {
        let (saved, base) = self
            .history_for_session()?
            .tail
            .as_ref()?
            .message
            .as_ref()?;
        (saved == message).then_some(*base)
    }

    fn recovered_tail_base(&self, carrier: &str) -> Option<usize> {
        let (saved, base) = self.history_for_session()?.recovered_tail.as_ref()?;
        (saved == carrier).then_some(*base)
    }

    fn refresh_history_tail(&mut self) -> Step {
        let mut step = Step::default();
        let Some(history) = self.history.as_mut().filter(|history| {
            !self.activity.is_busy()
                && self
                    .session_id
                    .as_ref()
                    .is_none_or(|id| id == &history.session_id)
        }) else {
            return step;
        };
        let Some(tail) = history.tail.as_ref() else {
            return step;
        };
        let mut append = super::HistoryAppend {
            after: tail
                .shown
                .then(|| tail.item().id)
                .or_else(|| tail.after.clone()),
            items: Vec::new(),
            settles_tools: false,
            relocate: Vec::new(),
        };
        match history.refresh_tail(self.saved_root.as_deref(), &mut step, &mut append) {
            Ok(Some(record)) => {
                let carrier = string(&record.frame, "uuid").to_owned();
                let base = record["_cagents_block_base"]
                    .as_u64()
                    .map(|base| base as usize);
                let completed = if let Some(ids) = self.carrier_items.get(&carrier) {
                    // Live supplied the row bodies. The saved record now
                    // tells us where they belong, even if a new turn began
                    // before that carrier reached stdout.
                    if !self.carrier_parent.contains_key(&carrier) {
                        append.relocate.clone_from(ids);
                    }
                    self.carrier_offsets.get(&carrier).copied().or(base)
                } else {
                    let settles_tools =
                        record["message"]["content"]
                            .as_array()
                            .is_some_and(|blocks| {
                                blocks
                                    .iter()
                                    .any(|block| string(block, "type") == "tool_result")
                            });
                    match self.replay_history_page(&[record]) {
                        Ok(replay) => {
                            append.settles_tools = settles_tools;
                            for event in replay.events {
                                match event {
                                    Event::Item(item) => append.items.push(item),
                                    event => step.events.push(event),
                                }
                            }
                            base
                        }
                        Err(error) => {
                            tracing::warn!(%error, "Cannot replay a completed Claude transcript record");
                            None
                        }
                    }
                };
                if let Some(base) = completed
                    && let Some(history) = &mut self.history
                {
                    history.recovered_tail = Some((carrier, base));
                }
            }
            Err(error) => {
                if matches!(error, super::SetupError::Unavailable(_)) {
                    if let Some(tail) = history.tail.as_mut() {
                        tail.retry_with_backoff();
                    }
                } else {
                    history.tail = None;
                }
                tracing::warn!(%error, "Cannot reread a Claude transcript tail");
            }
            Ok(None) => {}
        }
        if !append.items.is_empty() || !append.relocate.is_empty() {
            self.stop_earlier_steps(&mut append.items);
            step.history_append = Some(append);
        }
        step
    }

    fn elicitation(&mut self, raw: Value) -> Result<Step, String> {
        let id = required(&raw, "request_id")?.to_owned();
        let request = &raw["request"];
        let mut step = Step::default();
        let fields = match string(request, "mode") {
            "url" => {
                let url = required(request, "url")?;
                let parsed = url::Url::parse(url)
                    .map_err(|_| "Claude elicitation supplied an invalid URL")?;
                if !matches!(parsed.scheme(), "http" | "https") {
                    return Err("Claude elicitation URL must use HTTP(S)".into());
                }
                step.events.push(Event::OpenUrl {
                    url: url.into(),
                    instructions: string(request, "message").into(),
                });
                Ok(vec![])
            }
            "form" | "" => super::elicitation::form(
                &request["requested_schema"],
                super::elicitation::Dialect::Mcp,
            )
            .map(|(_, fields)| fields)
            .map_err(|reason| format!("cagents can't show this Claude MCP form: {reason}")),
            mode => Err(format!("Unsupported Claude elicitation mode {mode}")),
        };
        let (fields, actions) = match fields {
            Ok(fields) => (
                fields,
                vec![
                    choice("accept", "Submit"),
                    choice("decline", "Decline"),
                    choice("cancel", "Cancel"),
                ],
            ),
            Err(message) => {
                step.events.push(Event::Error {
                    message,
                    fatal: false,
                });
                (
                    vec![],
                    vec![choice("decline", "Decline"), choice("cancel", "Cancel")],
                )
            }
        };
        step.events.push(Event::Request(Request {
            kind: chat::RequestKind::Consent,
            id: id.clone(),
            title: format!("Claude MCP: {}", string(request, "mcp_server_name")),
            description: string(request, "message").into(),
            fields,
            actions,
        }));
        self.pending.insert(id, raw);
        Ok(step)
    }
    fn answer_elicitation(
        &mut self,
        id: String,
        action: String,
        answers: Vec<Answer>,
    ) -> Result<Step, String> {
        let request = &self
            .pending
            .get(&id)
            .ok_or("Claude elicitation is no longer pending")?["request"];
        let response = match action.as_str() {
            "decline" | "cancel" => json!({"action":action}),
            "accept" => {
                if string(request, "mode") == "url" {
                    if !answers.is_empty() {
                        return Err("Claude URL elicitation does not accept form fields".into());
                    }
                    json!({"action":"accept"})
                } else {
                    let (form, _) = super::elicitation::form(
                        &request["requested_schema"],
                        super::elicitation::Dialect::Mcp,
                    )?;
                    let content = form.content(&answers)?;
                    json!({"action":"accept", "content":content})
                }
            }
            _ => return Err("Claude elicitation expects accept, decline, or cancel".into()),
        };
        if encoded_len(&response)? >= MAX_PAYLOAD {
            return Err("Claude elicitation response must be smaller than 30 MiB".into());
        }
        let mut step = Step {
            writes: vec![
                json!({"type":"control_response", "response":{"subtype":"success", "request_id":id, "response":response}}),
            ],
            ..Step::default()
        };
        self.retire(id, &mut step);
        Ok(step)
    }
}

mod adapter;
mod blocked_calls;
mod events;
mod history;
mod history_branches;
#[cfg(test)]
mod history_tests;
mod narration;
mod oversized_result;
mod plan;
mod session;
use super::saved;
mod schedule;
mod stop_markers;
mod streamed_input;
mod streaming;
mod tool_bodies;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod send_now_tests;

#[cfg(test)]
mod side_question_tests;

#[cfg(test)]
mod startup_history_retryability_tests {
    use super::*;
    use std::io::Write;

    const SESSION: &str = "00000000-0000-4000-8000-000000000001";

    fn indexed(path: &Path) -> History {
        History::index_for_start(File::open(path).unwrap(), SESSION, 4096, 16, Vec::new()).unwrap()
    }

    #[test]
    fn indexed_transcript_mutation_and_repair_keep_retryable_startup_errors() {
        let fixture = tempfile::NamedTempFile::new().unwrap();
        let original = format!(
            "{}\n",
            json!({
                "type":"user", "uuid":"prompt", "parentUuid":null, "sessionId":SESSION,
                "message":{"role":"user","content":"kept prompt"}
            })
        )
        .into_bytes();
        let mut malformed = original.clone();
        malformed[0] = b'[';
        let replaced = String::from_utf8(original.clone())
            .unwrap()
            .replace(SESSION, "00000000-0000-4000-8000-000000000002")
            .into_bytes();
        let padded = |bytes: &[u8]| {
            let mut bytes = bytes.to_vec();
            bytes.resize(original.len(), b' ');
            bytes
        };
        let truncated = original[..original.len() / 2].to_vec();
        for (case, changed) in [
            ("malformed rewrite", malformed),
            ("replaced session", replaced),
            ("null rewrite", padded(b"null")),
            ("array rewrite", padded(b"[]")),
            ("scalar rewrite", padded(b"1")),
            ("truncated during read", truncated),
        ] {
            std::fs::write(fixture.path(), &original).unwrap();
            let mut history = indexed(fixture.path());
            let mut startup = Claude {
                history: Some(indexed(fixture.path())),
                ..Claude::default()
            };
            let offset = history.offset;
            std::fs::write(fixture.path(), changed).unwrap();
            let failure = history.page_for_start().unwrap_err();
            assert!(
                matches!(failure, super::super::SetupError::Unavailable(_)),
                "{case}: {failure}"
            );
            assert_eq!(
                history.offset, offset,
                "a refused page must remain available after repair"
            );
            let failure = startup.initialize_for_start().unwrap_err();
            assert!(
                matches!(failure, super::super::SetupError::Unavailable(_)),
                "startup {case}: {failure}"
            );
            std::fs::write(fixture.path(), &original).unwrap();
            let page = history.page_for_start().unwrap();
            assert_eq!(page.len(), 1);
            assert_eq!(page[0]["sessionId"], SESSION);
            assert_eq!(page[0]["message"]["content"], "kept prompt");
            let mut repaired = Claude {
                history: Some(indexed(fixture.path())),
                ..Claude::default()
            };
            assert!(
                repaired.initialize_for_start().is_ok(),
                "startup repair: {case}"
            );
        }
    }

    fn padded_record(record: &Value) -> Vec<u8> {
        let mut bytes = serde_json::to_vec(record).unwrap();
        assert!(bytes.len() < 1024);
        bytes.resize(1023, b' ');
        bytes.push(b'\n');
        bytes
    }

    #[test]
    fn indexed_tool_mutation_and_repair_keep_retryable_startup_errors() {
        let fixture = tempfile::NamedTempFile::new().unwrap();
        let call = json!({"type":"assistant", "uuid":"call", "parentUuid":null,
        "sessionId":SESSION, "message":{"id":"call-message", "role":"assistant", "content":[
            {"type":"tool_use", "id":"tool-read", "name":"Read", "input":{"file_path":"/fixture/file"}}
        ]}});
        let result = json!({"type":"user", "uuid":"result", "parentUuid":"call",
        "sessionId":SESSION, "message":{"role":"user", "content":[
            {"type":"tool_result", "tool_use_id":"tool-read", "content":"kept result"}
        ]}});
        let original = [padded_record(&call), padded_record(&result)].concat();
        for case in 0..8 {
            std::fs::write(fixture.path(), &original).unwrap();
            let mut history = indexed(fixture.path());
            let mut startup = Claude {
                history: Some(indexed(fixture.path())),
                ..Claude::default()
            };
            let offset = history.offset;
            let mut changed_call = call.clone();
            let mut changed_result = result.clone();
            match case {
                0 => changed_call["message"]["content"] = json!([]),
                1 => changed_call["message"]["content"][0]["type"] = json!("text"),
                2 => {
                    changed_call["message"]["content"][0]
                        .as_object_mut()
                        .unwrap()
                        .remove("name");
                }
                3 => changed_result["message"]["content"] = json!([]),
                4 => changed_result["message"]["content"][0]["type"] = json!("text"),
                5 => {
                    changed_result["message"]["content"][0]["tool_use_id"] = json!("different-tool")
                }
                6 => {
                    changed_result["message"]["content"][0]
                        .as_object_mut()
                        .unwrap()
                        .remove("tool_use_id");
                }
                7 => {
                    changed_call["message"]["content"][0]
                        .as_object_mut()
                        .unwrap()
                        .remove("id");
                }
                _ => unreachable!(),
            }
            std::fs::write(
                fixture.path(),
                [padded_record(&changed_call), padded_record(&changed_result)].concat(),
            )
            .unwrap();
            let failure = history.page_for_start().unwrap_err();
            assert!(
                matches!(failure, super::super::SetupError::Unavailable(_)),
                "case {case}: {failure}"
            );
            assert_eq!(history.offset, offset);
            let failure = startup.initialize_for_start().unwrap_err();
            assert!(
                matches!(failure, super::super::SetupError::Unavailable(_)),
                "startup case {case}: {failure}"
            );
            std::fs::write(fixture.path(), &original).unwrap();
            let page = history.page_for_start().unwrap();
            assert_eq!(page.len(), 2);
            assert_eq!(page[1].tool_calls[&0]["id"], "tool-read");
            assert_eq!(page[1]["message"]["content"][0]["tool_use_id"], "tool-read");
            let mut repaired = Claude {
                history: Some(indexed(fixture.path())),
                ..Claude::default()
            };
            assert!(
                repaired.initialize_for_start().is_ok(),
                "startup repair case {case}"
            );
        }
    }

    #[test]
    fn transcript_read_failure_is_retryable_but_invalid_history_is_not() {
        let session = "00000000-0000-4000-8000-000000000001";
        let mut fixture = tempfile::NamedTempFile::new().unwrap();
        writeln!(
            fixture,
            "{}",
            json!({
                "type":"user", "uuid":"foreign-prompt", "parentUuid":null,
                "sessionId":"00000000-0000-4000-8000-000000000002",
                "message":{"role":"user","content":"foreign prompt"}
            })
        )
        .unwrap();
        assert!(matches!(
            History::index_for_start(
                File::open(fixture.path()).unwrap(),
                session,
                1024,
                16,
                Vec::new()
            ),
            Err(super::super::SetupError::Invalid(_))
        ));
        std::fs::write(
            fixture.path(),
            format!(
                "{}\n",
                json!({
                    "type":"user", "uuid":"prompt", "parentUuid":null, "sessionId":session,
                    "message":{"role":"user","content":"kept prompt"}
                })
            ),
        )
        .unwrap();
        // A regular file with an unusable read handle models the same OS read
        // failure as lost permissions/storage, without depending on test uid.
        let write_only = || {
            std::fs::OpenOptions::new()
                .write(true)
                .open(fixture.path())
                .unwrap()
        };
        assert!(matches!(
            History::index_for_start(write_only(), session, 1024, 16, Vec::new()),
            Err(super::super::SetupError::Unavailable(_))
        ));
        let mut history = History::index(File::open(fixture.path()).unwrap(), session).unwrap();
        history.file = write_only();
        let mut adapter = Claude {
            history: Some(history),
            ..Claude::default()
        };
        assert!(matches!(
            adapter.initialize_for_start(),
            Err(super::super::SetupError::Unavailable(_))
        ));
        // Repairing the read handle admits exactly the same saved history.
        let history = History::index(File::open(fixture.path()).unwrap(), session).unwrap();
        let mut adapter = Claude {
            history: Some(history),
            ..Claude::default()
        };
        assert!(adapter.initialize_for_start().is_ok());
    }
}

#[cfg(test)]
mod fresh_recipe_constructor_tests {
    use super::*;

    const SAVED: &str = "00000000-0000-4000-8000-000000000001";
    const FOREIGN: &str = "00000000-0000-4000-8000-000000000002";

    fn source(root: &Path, arguments: Vec<String>) -> chat::Session {
        let home = root.join("home");
        let cwd = root.join("project");
        let config = home.join(".claude");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        chat::Session {
            id: crate::model::TerminalId::new(),
            launch: Launch {
                provider: Provider::Claude,
                session_id: Some(SAVED.into()),
                recipe: crate::model::LaunchRecipe {
                    program: root.join("claude").to_string_lossy().into_owned(),
                    arguments,
                    working_directory: cwd,
                    environment: std::collections::BTreeMap::from([
                        ("HOME".into(), home.to_string_lossy().into_owned()),
                        (
                            "CLAUDE_CONFIG_DIR".into(),
                            config.to_string_lossy().into_owned(),
                        ),
                    ]),
                    unset_environment: ["ANTHROPIC_API_KEY".into()].into(),
                },
                draft_model: None,
            },
            proof: Some(crate::model::HostSessionProof {
                host_session_id: "old-host".into(),
                boot_id: "old-boot".into(),
                host_incarnation: "old-incarnation".into(),
            }),
            terminal: None,
            owned_codex_listener: None,
            native_continuity: chat::NativeContinuity::RetainedClaudeActor { protocol: 2 },
        }
    }

    #[test]
    fn fresh_recipe_constructor_admits_claude_selectors_without_reusing_identity_or_payload_flags()
    {
        let root = tempfile::tempdir().unwrap();
        for (model, system, tool) in [
            ("--resume", "resume", "--resume"),
            ("resume", "--resume", "resume"),
        ] {
            let payload = vec![
                "--model".to_owned(),
                model.to_owned(),
                "--system-prompt".to_owned(),
                system.to_owned(),
                format!("--tools={tool}"),
            ];
            let selectors = [
                vec!["--resume".into(), SAVED.into()],
                vec![format!("--resume={SAVED}")],
                vec!["-r".into(), SAVED.into()],
                vec![format!("-r={SAVED}")],
                vec!["--session-id".into(), SAVED.into()],
                vec![format!("--session-id={SAVED}")],
                vec![
                    "--resume".into(),
                    SAVED.into(),
                    format!("-r={SAVED}"),
                    "--session-id".into(),
                    SAVED.into(),
                ],
            ];
            for selector in selectors {
                let saved = source(root.path(), [payload.clone(), selector.clone()].concat());
                let original = saved.clone();
                let fresh = saved
                    .fresh_start()
                    .expect("an exact selector can be removed for Fresh");
                assert_eq!(saved, original, "Fresh must leave the saved card untouched");
                assert_eq!(
                    fresh.id, saved.id,
                    "Fresh replaces the same pane's conversation"
                );
                assert!(fresh.launch.session_id.is_none());
                assert!(fresh.proof.is_none());
                assert!(fresh.terminal.is_none());
                assert!(fresh.owned_codex_listener.is_none());
                assert_eq!(
                    fresh.native_continuity,
                    chat::NativeContinuity::ReconnectOnly
                );
                assert_eq!(fresh.launch.recipe.arguments, payload, "{selector:?}");
                assert_eq!(
                    fresh.launch.recipe.environment,
                    saved.launch.recipe.environment
                );
                assert_eq!(
                    fresh.launch.recipe.unset_environment,
                    saved.launch.recipe.unset_environment
                );
                assert_eq!(
                    fresh.launch.recipe.working_directory,
                    saved.launch.recipe.working_directory
                );
                let (spec, mut adapter) = create_for_start(&fresh.launch).unwrap();
                assert!(
                    spec.arguments
                        .windows(2)
                        .any(|pair| pair == ["--model", model])
                );
                assert!(
                    spec.arguments
                        .windows(2)
                        .any(|pair| pair == ["--system-prompt", system])
                );
                assert!(spec.arguments.contains(&format!("--tools={tool}")));
                let generated: Vec<_> = spec
                    .arguments
                    .iter()
                    .filter_map(|arg| arg.strip_prefix("--session-id="))
                    .collect();
                assert_eq!(generated.len(), 1);
                assert_ne!(generated[0], SAVED);
                assert!(uuid::Uuid::parse_str(generated[0]).is_ok());
                assert!(!spec.arguments.iter().any(|arg| arg == SAVED));
                let initial = adapter.initialize_for_start().unwrap();
                assert!(
                    !serde_json::to_string(&initial.writes)
                        .unwrap()
                        .contains(SAVED)
                );
                assert_eq!(saved, original);
                assert!(
                    !root.path().join("claude").exists(),
                    "constructors must not execute a provider"
                );
            }
        }
    }

    #[test]
    fn fresh_recipe_constructor_rejects_foreign_or_malformed_claude_selectors_without_mutating_source()
     {
        let root = tempfile::tempdir().unwrap();
        for arguments in [
            vec!["--resume".into()],
            vec!["--resume=".into()],
            vec!["-r=".into()],
            vec!["--session-id".into()],
            vec!["--resume".into(), FOREIGN.into()],
            vec![format!("--session-id={FOREIGN}")],
            vec!["--resume".into(), "latest".into()],
            vec!["--resume".into(), SAVED.into(), format!("-r={FOREIGN}")],
        ] {
            let saved = source(root.path(), arguments.clone());
            let original = saved.clone();
            assert!(saved.fresh_start().is_none(), "{arguments:?}");
            assert_eq!(saved, original);
        }
    }
}
