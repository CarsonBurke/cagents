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
    fn warn_unknown(&mut self, kind: &str, name: &str) {
        // Provider-controlled names cannot grow the rate-limit map forever.
        let key = format!("{kind}:{}", super::diagnostic_preview(name.as_bytes(), 128));
        if self.unknown_frames.len() < 64 && self.unknown_frames.insert(key.clone()) {
            tracing::warn!(frame_type = %key, "Skipping unknown Claude protocol frame");
        }
    }

    /// Replayed history comes from before this process started, so a step
    /// it leaves running ended with an earlier process, such as one the
    /// system stopped. A background agent stays running: another process on
    /// this conversation may still be running it. A read-only view shows the
    /// history as it is.
    fn stop_earlier_steps(&self, items: &mut [Item]) {
        if self.history_only {
            return;
        }
        for item in items {
            if !self.background_agents.contains(&item.id)
                && let Some(status) = item.content.status_mut()
                && *status == ToolStatus::Running
            {
                *status = ToolStatus::Stopped;
            }
        }
    }

    fn remember_failure_receipt(&mut self, receipt: Option<[u8; 32]>) {
        if let Some(receipt) = receipt {
            self.failure_receipts.push_back(receipt);
            if self.failure_receipts.len() > MAX_TOOLS {
                self.failure_receipts.pop_front();
            }
        }
    }

    fn observe_title(&mut self, step: &mut Step) {
        if let Some(id) = &self.session_id
            && let Some(titles) = &mut self.titles
            && let Some(title) = titles.update(id)
        {
            step.events.push(Event::Session {
                id: id.clone(),
                title: Some(title),
            });
        }
        if let Some(title) = self
            .history
            .as_mut()
            .and_then(|history| history.opening_title.take())
        {
            step.events.push(Event::OpeningTitle(title));
        }
    }

    fn control(&mut self, mut request: Value) -> Result<Step, String> {
        if self.controls.len() >= MAX_PENDING {
            return Err("Too many pending Claude control operations".into());
        }
        let id = uuid::Uuid::new_v4().to_string();
        self.controls.insert(id.clone(), request.clone());
        let wire = request
            .as_object_mut()
            .ok_or("Malformed native Claude control operation")?;
        wire.remove("_cagents_reasoning");
        wire.remove("_cagents_turn");
        wire.remove("_cagents_permissions");
        wire.remove("_cagents_permission_update");
        wire.remove("_cagents_deferred_update");
        wire.remove("_cagents_automatic");
        wire.remove("_cagents_side");
        wire.remove("_cagents_restore_setting");
        Ok(Step {
            writes: vec![json!({"type":"control_request","request_id":id,"request":request})],
            ..Step::default()
        })
    }

    /// Whether a permission settings read or change is still waiting on
    /// Claude. One unanswered past [`PERMISSION_READ_GRACE`] is retired, so a
    /// lost reply cannot hold the settings back for good; should it come
    /// after all, its request is no longer known and it is passed over.
    /// A change the retired request carried is reported as unconfirmed in
    /// `step`, rather than dropped unsaid.
    fn asking_permissions(&mut self, step: &mut Step) -> bool {
        if !self.controls.values().any(permission_control) {
            return false;
        }
        if self
            .permissions_asked
            .is_some_and(|at| at.elapsed() < PERMISSION_READ_GRACE)
        {
            return true;
        }
        let mut changed = false;
        self.controls.retain(|_, request| {
            let retired = permission_control(request);
            changed |= retired
                && (request.get("_cagents_permission_update").is_some()
                    || request.get("_cagents_deferred_update").is_some());
            !retired
        });
        if changed {
            step.events.push(Event::Error {
                message: "Claude didn't confirm the permission settings change; the panel shows the settings it reports now".into(),
                fatal: false,
            });
        }
        self.permissions_asked = None;
        false
    }

    fn ask_permissions(&mut self, request: Value) -> Result<Step, String> {
        let step = self.control(request)?;
        self.permissions_asked = Some(Instant::now());
        Ok(step)
    }

    fn restore_next_setting(&mut self, step: &mut Step) -> Result<(), String> {
        if let Some(mut request) = self.restore_settings.pop_front() {
            request["_cagents_restore_setting"] = json!(true);
            step.writes.extend(self.control(request)?.writes);
        } else {
            self.ready = true;
            step.events.push(Event::Ready(true));
            if self.resumed {
                // The initialize reply proves --resume loaded this exact
                // conversation. Publish it after restoring its settings.
                if let Some(id) = &self.session_id {
                    step.events.push(Event::Session {
                        id: id.clone(),
                        title: None,
                    });
                }
                self.observe_title(step);
            } else {
                step.events.push(Event::OpeningHistoryComplete);
            }
        }
        Ok(())
    }
    /// Ask `/btw` the way the CLI does: a control request beside the
    /// conversation, which Claude answers without tools, from the
    /// conversation's cached context, even during a turn.
    fn side_question(&mut self, question: chat::SideQuestion) -> Result<Step, String> {
        if !self.side_questions {
            return Err(chat::SideQuestion::unavailable(
                crate::agent::Provider::Claude,
            ));
        }
        question.validate()?;
        let history: Vec<Value> = question
            .history
            .iter()
            .map(|exchange| json!({"question": exchange.question, "response": exchange.answer}))
            .collect();
        let mut request = json!({
            "subtype": "side_question",
            "question": question.question,
            "_cagents_side": question.id,
        });
        if !history.is_empty() {
            request["history"] = Value::Array(history);
        }
        self.control(request)
    }
    fn observe_context_model(&mut self, model: &str, step: &mut Step) {
        if model.is_empty() || model == "<synthetic>" {
            return;
        }
        let model = self.resolved.get(model).map_or(model, String::as_str);
        let previous = self.context_model.as_deref().or(self.running.as_deref());
        if previous.map_or(
            self.usage.context_limit != 0 || self.usage.compact_limit.is_some(),
            |previous| previous != model,
        ) {
            self.context_usage_stale = true;
            self.context_result_window = None;
            self.usage.context_limit = 0;
            self.usage.compact_limit = None;
            step.events.push(Event::ContextBudgetInvalidated);
        }
        if self.context_model.as_deref() != Some(model) {
            self.context_model = Some(model.to_owned());
        }
    }

    /// Claude's own account of the context: `get_context_usage`'s answer, or
    /// the structured twin of a `/context` report.
    ///
    /// Its `maxTokens` is the auto-compaction window while auto-compaction is
    /// on, as Claude Code resolved it from its settings at every level,
    /// `CLAUDE_CODE_AUTO_COMPACT_WINDOW`, `/autocompact` and the model, and
    /// the model's whole window while it is off. Compaction starts at
    /// `autoCompactThreshold`, short of that window by the room the reply
    /// and a margin need, so that is the budget where it is reported. The
    /// whole window itself comes from each turn's result, which names the
    /// model's.
    fn context_report(&mut self, report: &Value) {
        if self.context_model.is_none()
            && let Some(model) = report["model"].as_str().filter(|model| !model.is_empty())
        {
            self.context_model = Some(
                self.resolved
                    .get(model)
                    .map_or(model, String::as_str)
                    .into(),
            );
        }
        if let Some(tokens) = report["totalTokens"].as_u64() {
            self.usage.context_tokens = tokens;
        }
        let Some(window) = report["maxTokens"].as_u64().filter(|window| *window > 0) else {
            return;
        };
        match report["isAutoCompactEnabled"].as_bool() {
            Some(true) => {
                self.usage.compact_limit = Some(
                    report["autoCompactThreshold"]
                        .as_u64()
                        .filter(|threshold| (1..=window).contains(threshold))
                        .unwrap_or(window),
                )
            }
            Some(false) => {
                self.usage.compact_limit = None;
                self.usage.context_limit = window;
            }
            // A CLI that does not say leaves the window it reports.
            None => self.usage.context_limit = window,
        }
    }

    fn fast_mode_metadata(&mut self, data: &Value, step: &mut Step) {
        if let Some(state) = data["fast_mode_state"]
            .as_str()
            .and_then(|state| match state {
                "off" => Some(chat::FastModeState::Off),
                "on" => Some(chat::FastModeState::On),
                "cooldown" => Some(chat::FastModeState::Cooldown),
                _ => None,
            })
        {
            let value = chat::FastMode {
                state,
                disabled_reason: data["fast_mode_disabled_reason"]
                    .as_str()
                    .map(str::to_owned),
            };
            if self.fast_mode.as_ref() != Some(&value) {
                self.fast_mode = Some(value.clone());
                step.events.push(Event::FastMode(value));
                step.events.push(Event::Capabilities(self.capabilities()));
            }
        }
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            steer: self.async_input,
            queue: self.async_input,
            queue_remove: self.async_input,
            attachments: true,
            compact: self.commands.iter().any(|c| c.name == "compact"),
            model_selection: !self.models.is_empty(),
            reasoning_selection: self.models.iter().any(|m| !m.reasoning.is_empty()),
            fast_mode: self
                .fast_mode
                .as_ref()
                .is_some_and(chat::FastMode::changeable),
            permission_modes: MODES.iter().map(|s| (*s).into()).collect(),
            skill_reach: SkillReach::Leading,
            stop_subagent: true,
            // Headless Claude Code's interrupt aborts the controller its
            // background agents run under, so it stops them with the turn.
            interrupt_stops_background: true,
            send_queued_now: self.async_input && self.send_now_advertised,
            side_questions: self.side_questions,
            stops_schedule: self.owned_schedule,
            ..Capabilities::default()
        }
    }
    fn set_send_now(&mut self, state: Option<chat::SendNow>, step: &mut Step) {
        if self.send_now != state {
            self.send_now = state;
            step.events.push(Event::SendNow(state));
        }
    }
    /// The person's Send now: hand everything queued to the running turn.
    fn request_send_now(&mut self) -> Result<Step, String> {
        if !self.async_input || !self.send_now_advertised {
            return Err("This Claude version cannot take queued messages early".into());
        }
        let mut step = Step::default();
        if self.send_now.is_some_and(chat::SendNow::in_flight) {
            return Ok(step);
        }
        if self.queued.is_empty() {
            self.set_send_now(None, &mut step);
            return Ok(step);
        }
        self.send_now_request = None;
        self.set_send_now(Some(chat::SendNow::Requested), &mut step);
        self.release_send_now(&mut step);
        Ok(step)
    }
    /// Writes the requested Send now once Claude Code counts every queued
    /// message as waiting: a request naming one it is still admitting would
    /// find nothing to send.
    fn release_send_now(&mut self, step: &mut Step) {
        if self.send_now != Some(chat::SendNow::Requested) || self.send_now_request.is_some() {
            return;
        }
        let admitted = self.queued.iter().all(|message| {
            self.submissions
                .get(&message.id)
                .is_none_or(|submission| submission.admitted)
        });
        if !admitted {
            return;
        }
        // A message on its way back to the composer is not sent.
        let messages: Vec<String> = self
            .queued
            .iter()
            .map(|message| message.id.clone())
            .filter(|id| !self.taking_back(id))
            .collect();
        // Once the request acts, everything queued goes with the message it
        // names, so it names the first to be delivered: messages for the
        // next step wait ahead of those for the turn's end.
        let Some(first) = messages.first().cloned() else {
            self.set_send_now(None, step);
            return;
        };
        match self.control(json!({"subtype":"interrupt", "send_now":true, "message_uuid":first})) {
            Ok(request) => {
                self.send_now_request = Some(SendNowRequest {
                    id: string(&request.writes[0], "request_id").into(),
                    messages,
                });
                step.writes.extend(request.writes);
            }
            Err(message) => {
                self.set_send_now(None, step);
                step.events.push(Event::Error {
                    message,
                    fatal: false,
                });
            }
        }
    }
    /// Whether the queued message `id` has been asked back and not yet left.
    fn taking_back(&self, id: &str) -> bool {
        self.controls.values().any(|request| {
            request["subtype"] == "cancel_async_message" && request["message_uuid"] == id
        })
    }
    /// The queue has changed under the request: it is over once the messages
    /// it was for have left, and a held request may now be written.
    fn settle_send_now(&mut self, step: &mut Step) {
        let done = match &self.send_now_request {
            // A refusal answered for what was waiting then, not for what
            // waits now.
            Some(request) if self.send_now == Some(chat::SendNow::Declined) => !self
                .queued
                .iter()
                .map(|queued| &queued.id)
                .eq(request.messages.iter()),
            Some(request) => !self
                .queued
                .iter()
                .any(|queued| request.messages.contains(&queued.id)),
            None => self.queued.is_empty(),
        };
        if done {
            self.send_now_request = None;
            self.set_send_now(None, step);
            return;
        }
        self.release_send_now(step);
    }
    /// Settles a turn that made way once nothing it made way for is left to
    /// start: its messages were taken back or dropped first.
    fn finish_hand_over(&mut self, step: &mut Step) {
        let Some(key) = self.hand_over.take() else {
            return;
        };
        let outcome = crate::notifications::Kind::Succeeded;
        let execution = self.execution.take();
        if let Some(run) = execution {
            RunActivity::Settled.publish(run, &mut step.events);
        }
        TurnBoundary::Finished {
            key: Some(key),
            outcome,
        }
        .publish(&mut step.events);
        if let Some(run) = execution {
            RunActivity::Finished { outcome }.publish(run, &mut step.events);
        }
        // A courier message held meanwhile starts the next turn instead.
        self.awaiting_courier = self.courier_held();
        let busy = !self.pending.is_empty() || self.awaiting_courier;
        self.status(
            busy,
            if !self.pending.is_empty() {
                "Claude turn ended; decisions remain"
            } else if busy {
                "Claude is starting a message from another session"
            } else {
                "Claude turn complete"
            },
            step,
        );
    }
    fn finish_rejected_prompt(&mut self, id: &str, state: &str, frame: &Value, step: &mut Step) {
        use crate::notifications::Kind;

        let outcome = if state == "cancelled" {
            Kind::Cancelled
        } else {
            Kind::Failed
        };
        let reason = (outcome == Kind::Failed).then(|| {
            let error = &frame["error"];
            error
                .as_str()
                .or_else(|| error["message"].as_str())
                .filter(|message| !message.trim().is_empty())
                .map_or_else(
                    || format!("Claude {state} the message before it started"),
                    str::to_owned,
                )
        });
        self.finish_without_result(id, outcome, reason, format!("Claude command {state}"), step);
    }

    fn finish_without_result(
        &mut self,
        id: &str,
        outcome: crate::notifications::Kind,
        reason: Option<String>,
        detail: String,
        step: &mut Step,
    ) {
        use crate::notifications::Kind;

        let run = self.execution.take();
        if let Some(run) = run {
            RunActivity::Scope.publish(run, &mut step.events);
            if !self.turn_start.is_confirmed() {
                step.execution_without_usage = Some(run);
            }
        }
        if let Some(message) = reason {
            step.events.push(Event::Error {
                message,
                fatal: false,
            });
        }
        TurnBoundary::Settled.publish(&mut step.events);
        if let Some(run) = run
            && outcome != Kind::Interrupted
        {
            RunActivity::Settled.publish(run, &mut step.events);
        }
        publish_turn_outcome(Some(format!("claude:{id}")), outcome, run, step);
        self.clear_between_turn_interrupts();
        self.advance_attention_generation();
        self.activity.end_turn();
        self.turn_carriers = Default::default();
        self.activity.set_compacting(false);
        self.awaiting_courier = self.courier_held();
        self.status(
            !self.pending.is_empty() || self.awaiting_courier,
            detail,
            step,
        );
    }

    fn can_recover_idle_prompt(&self) -> bool {
        self.turn_prompt.is_some()
            && self.pending.is_empty()
            && !self.awaiting_courier
            && !self.courier_held()
            && self.hand_over.is_none()
            && !self.activity.is_compacting()
    }

    fn idle_result_deadline(&self) -> Option<Instant> {
        match self.idle_result {
            Some(IdleResult::WaitingForResult(deadline)) => Some(deadline),
            Some(IdleResult::AwaitingStop) | None => None,
        }
    }

    fn arm_idle_result_grace(&mut self) {
        if self.idle_result_deadline().is_none() {
            self.idle_result = Some(IdleResult::WaitingForResult(
                Instant::now() + IDLE_RESULT_GRACE,
            ));
        }
    }

    fn retire_turn_submission(&mut self, step: &mut Step) {
        let Some(id) = self.turn_prompt.as_deref() else {
            return;
        };
        self.submissions.remove(id);
        let previous_len = self.queued.len();
        self.queued.retain(|queued| queued.id != id);
        if self.queued.len() != previous_len {
            step.events.push(Event::QueueChanged(self.queued.clone()));
        }
    }

    fn expire_idle_prompt(&mut self) -> Option<Step> {
        if !self.can_recover_idle_prompt() {
            return None;
        }
        let id = self.turn_prompt.clone()?;
        let mut step = Step::default();
        self.retire_turn_submission(&mut step);
        self.send_now_request = None;
        self.set_send_now(None, &mut step);
        if self
            .tracked_compaction
            .as_ref()
            .is_some_and(|compact| compact.prompt == id)
        {
            self.tracked_compaction = None;
            step.compaction = Some(crate::agent_execution::CompactionOutcome::Unconfirmed(
                "Claude went idle without confirming compaction".into(),
            ));
        }
        self.end_stream("", &mut step);
        if self.interruption == Some(StopProgress::Accepted { reader: true }) {
            step.events.push(Event::ReaderStopAccepted);
        }
        self.finish_without_result(
            &id,
            crate::notifications::Kind::Interrupted,
            Some("Claude went idle without reporting how the message ended.".into()),
            "Claude is idle".into(),
            &mut step,
        );
        Some(step)
    }

    /// Whether a main-turn result is how the turn made way for the person's
    /// Send now rather than an ending of its own: Claude Code stopped it, or
    /// cut it short to start the messages as a new turn. A Stop the person
    /// pressed meanwhile makes it their stop, and a failure with its own
    /// account of itself is still that failure.
    fn result_made_way(&self, frame: &Value) -> bool {
        self.send_now_request.is_some()
            && self.send_now.is_some_and(chat::SendNow::in_flight)
            && self.interruption.is_none()
            && cut_short(frame)
    }
    /// Settles a courier steer Claude Code dropped, which goes back to the
    /// courier to deliver after the turn. Only one a reset cleared after
    /// Claude Code held it may still run, so it stays delivered. One the
    /// courier was answered for at a Stop is not answered again.
    fn drop_courier_steer(&mut self, admitted: bool, released: bool, state: &str, step: &mut Step) {
        use crate::chat::runtime::Rejection;
        self.settle_awaiting_courier(step);
        if released {
            // Claude Code 2.1.325 says what it drops before its answer to a
            // Stop, so this is a later version's: the message stays
            // delivered, at most once.
            tracing::warn!(
                state,
                "Claude Code dropped a courier message it had let go of at a Stop"
            );
            return;
        }
        let reset = admitted && state == "cleared";
        if !reset && self.turn_start.is_confirmed() {
            // Steering the same turn again would only be dropped again, taken
            // in or not.
            self.courier_refused_turn = Some(self.attention_generation);
        }
        self.courier_steer = Some(Err(if reset {
            Rejection::Unacknowledged(
                "Claude Code reset the conversation holding the message".into(),
            )
        } else {
            Rejection::Refused(format!("Claude Code {state} the message"))
        }));
    }
    /// Whether Claude Code holds a message the courier steered in, which
    /// starts the next turn if the one it was meant for has ended.
    fn courier_held(&self) -> bool {
        self.submissions
            .values()
            .any(|submission| submission.courier && !submission.released)
    }
    /// Frees a conversation whose ended turn waited only on courier
    /// messages, once none is left. A turn Claude Code started since frees
    /// it with its own result.
    fn settle_awaiting_courier(&mut self, step: &mut Step) {
        if !self.awaiting_courier || self.courier_held() {
            return;
        }
        self.awaiting_courier = false;
        if self.pending.is_empty() && !self.turn_start.is_started() {
            let detail = if self.ended_interrupted {
                chat::TURN_INTERRUPTED
            } else {
                "Claude turn complete"
            };
            self.status(false, detail, step);
        }
    }
    /// The admitted peer whose Stop answer can place it before the marker
    /// Claude Code is recording now.
    fn peer_awaiting_stop_answer(&self) -> Option<&str> {
        self.stop_requests.iter().find_map(|stop| {
            if stop.generation != self.attention_generation
                || !self.controls.contains_key(&stop.request_id)
            {
                return None;
            }
            let id = stop.held_message.as_deref()?;
            self.submissions
                .get(id)
                .filter(|submission| submission.admitted && !submission.released)
                .map(|_| id)
        })
    }
    /// Shows a held stop's marker without waiting longer for the answer, as
    /// the turn goes idle or the wait runs out. It stays held, so a message
    /// the answer says the stopped turn took in still goes ahead of it.
    fn show_held_stop_notice(&mut self, step: &mut Step) {
        if let Some(held) = &mut self.held_stop_notice
            && !held.shown
        {
            held.shown = true;
            step.events.push(Event::Item(held.marker.clone()));
        }
    }
    /// Settles a held stop's marker once there is nothing more to wait for:
    /// it follows what the stopped turn took in, `moved` saying whether this
    /// step showed some.
    fn publish_held_stop_notice(&mut self, step: &mut Step, moved: bool) {
        let Some(held) = self.held_stop_notice.take() else {
            return;
        };
        if held.shown {
            if !moved {
                return;
            }
            step.events.push(Event::ItemsRemoved {
                ids: vec![held.marker.id.clone()],
            });
        }
        step.events.push(Event::Item(held.marker));
    }
    /// Claude Code answers a Stop with the commands it still holds. A courier
    /// message it took but no longer lists left its queue for the turn being
    /// stopped (Claude Code 2.1.325 lists every one still queued, held for
    /// the turn or being folded into it), so it is not coming later: the
    /// courier counts it delivered rather than wait on a start that may not
    /// be reported, and never gives it again.
    fn release_courier_steer(&mut self, id: &str, still_queued: &Value, step: &mut Step) {
        if let Some(submission) = self.submissions.get_mut(id)
            && submission.courier
            && submission.admitted
            && !submission.released
            && let Some(held) = still_queued.as_array()
            && !held.iter().any(|uuid| uuid.as_str() == Some(id))
        {
            submission.released = true;
            // The turn took it in, so the conversation shows it, and it
            // no longer counts toward what Claude Code holds.
            if let Some(items) = submission.deferred.take() {
                step.events.extend(items.into_iter().map(Event::Item));
            }
            submission.deferred_bytes = 0;
            self.courier_steer = Some(Err(crate::chat::runtime::Rejection::Unacknowledged(
                "Claude Code took the message into the turn that was stopped".into(),
            )));
        }
    }
    fn accept_user_prompt(&mut self, id: &str, step: &mut Step) {
        if self.accepted_user_prompts.iter().any(|known| known == id) {
            return;
        }
        self.accepted_user_prompts.push_back(id.into());
        if self.accepted_user_prompts.len() > 2048 {
            self.accepted_user_prompts.pop_front();
        }
        for id in self.recent_failed_agents.drain(..) {
            self.unconfirmed_agents.insert(id.clone());
            step.events.push(subagent_status(
                id,
                ToolStatus::Ended,
                Some("Failed before the current prompt; see its transcript"),
                false,
            ));
        }
    }

    fn start_turn(&mut self, step: &mut Step) {
        self.idle_result = None;
        self.ended_interrupted = false;
        if self.turn_start.begin() {
            if self.between_turn_stop_generation.take() == Some(self.attention_generation) {
                // A between-turn Stop may still answer for a courier
                // message, but it cannot settle this turn.
                self.clear_between_turn_interrupts();
            }
            // A stop's marker still held for an answer that never came
            // belongs to the turn before.
            self.publish_held_stop_notice(step, false);
            self.suggestion_turn = None;
            step.events.push(Event::PromptSuggestionCleared);
            self.stop_marked = false;
            TurnBoundary::Started.publish(&mut step.events);
        }
    }
    fn confirm_turn_start(&mut self, step: &mut Step) {
        self.start_turn(step);
        if self.turn_start.confirm() {
            self.activity.start_turn();
            TurnBoundary::StartConfirmed.publish(&mut step.events);
        }
    }

    fn advance_attention_generation(&mut self) {
        self.attention_generation = self.attention_generation.wrapping_add(1);
        self.turn_start.reset();
        self.turn_prompt_received = false;
        self.idle_result = None;
        if let Some(prompt) = self.turn_prompt.take() {
            self.retired_prompts.push_back(prompt);
            if self.retired_prompts.len() > chat::QueuedMessage::LIMIT {
                self.retired_prompts.pop_front();
            }
        }
    }

    fn is_turn_prompt(&self, id: Option<&str>) -> bool {
        id.is_some_and(|id| self.turn_prompt.as_deref() == Some(id))
    }

    fn matches_turn_command(&self, frame: &Value) -> bool {
        frame["command_uuid"]
            .as_str()
            .filter(|id| !id.is_empty())
            .is_none_or(|id| {
                self.turn_prompt
                    .as_deref()
                    .map_or(self.hand_over.is_none(), |prompt| prompt == id)
            })
    }

    /// Recognize a repeated terminal carrier before it can settle a newer turn.
    fn new_root_result(&mut self, uuid: Option<&str>) -> bool {
        use sha2::{Digest, Sha256};

        let Some(uuid) = uuid.filter(|id| !id.is_empty()) else {
            return true;
        };
        let id: [u8; 32] = Sha256::digest(uuid.as_bytes()).into();
        if self.root_results.contains(&id) {
            return false;
        }
        self.root_results.push_back(id);
        if self.root_results.len() > 2048 {
            self.root_results.pop_front();
        }
        true
    }

    fn confirm_root_message(&mut self, frame: &Value, id: &str, step: &mut Step) {
        use sha2::{Digest, Sha256};

        if frame["isReplay"] == true || !self.matches_turn_command(frame) {
            return;
        }
        let id: [u8; 32] = Sha256::digest(id.as_bytes()).into();
        if self.root_message_starts.contains(&id) {
            return;
        }
        self.root_message_starts.push_back(id);
        if self.root_message_starts.len() > 2048 {
            self.root_message_starts.pop_front();
        }
        self.confirm_turn_start(step);
    }
    fn status(&mut self, busy: bool, detail: impl Into<String>, step: &mut Step) {
        self.activity.set_reserved(busy);
        if !busy {
            // Claude Code compacts only within a turn, so one that has
            // ended has stopped compacting, whatever it last said.
            self.activity.set_compacting(false);
            step.events.push(Event::Waiting(false));
            // A Stop pressed while no turn ran stops nothing that is left,
            // and must not stop the next turn.
            self.clear_stop();
        }
        let event = self.progress(detail);
        step.events.push(event);
    }
    /// Whether the turn is being stopped: Claude Code accepted a Stop, or
    /// the person pressed one while the turn ran, and the turn has not ended.
    fn stopping(&self) -> bool {
        self.activity.is_busy()
            && match self.interruption {
                Some(StopProgress::Accepted { .. }) => true,
                Some(StopProgress::Pending) => self.turn_start.is_started(),
                None => false,
            }
    }
    /// Claude Code reported what the turn is doing: the status says so
    /// unless the turn is being stopped or compacting the conversation.
    fn progress(&mut self, detail: impl Into<String>) -> Event {
        self.reported = detail.into();
        self.compaction_failed = false;
        self.turn_status()
    }
    /// The status of the turn. A Stop decides the turn, and a compaction
    /// holds it until it ends: what else the turn reports meanwhile, such as
    /// a queued message's progress, waits beneath them.
    fn turn_status(&self) -> Event {
        let detail = if self.stopping() {
            chat::TURN_STOPPING
        } else if self.activity.is_compacting() {
            COMPACTING
        } else if self.compaction_failed {
            COMPACTION_FAILED
        } else if self.reported.is_empty() {
            // Nothing was reported yet: the turn is at work.
            WORKING
        } else {
            &self.reported
        };
        self.activity.status(detail)
    }
    /// Claude Code's `system/status`: what the running turn is doing, or,
    /// as `null`, that what it last named is over. A frame that only
    /// reports a permission mode carries `null` too, and changes nothing.
    fn provider_status(&mut self, frame: &Value, step: &mut Step) {
        // A subagent's compaction is its own, as its boundary is.
        if frame["parent_tool_use_id"]
            .as_str()
            .is_some_and(|parent| !parent.is_empty())
        {
            return;
        }
        if frame["status"].is_string() && self.matches_turn_command(frame) {
            self.turn_prompt_received |= self.is_turn_prompt(frame["command_uuid"].as_str());
            self.idle_result = None;
        }
        match frame["status"].as_str() {
            Some("compacting") => {
                if self.activity.is_compacting() {
                    // Claude Code repeats it while the compaction runs.
                    return;
                }
                // Claude Code compacts only within a turn. One that it
                // started by itself, such as for a background task's notice,
                // or the one that takes the messages a Send now made way for,
                // says nothing else of starting until its first model
                // request, which waits for the compaction: until then the
                // conversation would read as idle or as the turn before it,
                // and a Stop as stopping nothing.
                let was_busy = self.activity.is_busy();
                if !self.turn_start.is_started() || !was_busy {
                    self.confirm_turn_start(step);
                }
                if !was_busy {
                    self.status(true, WORKING, step);
                }
                self.activity.set_compacting(true);
                step.events.push(self.turn_status());
            }
            // Claude Code 2.1.325 names `requesting` too, which starts each
            // model request. A value a later version adds is an identifier,
            // not words, so the turn reads as at work, which any such status
            // is. Between turns there is nothing to report: the turn's own
            // start says it is at work.
            Some(_) if self.activity.is_busy() => {
                let event = self.progress(WORKING);
                step.events.push(event);
            }
            Some(_) => {}
            // Claude Code reports a change of permission mode, which `system`
            // has applied, with a `null` status of its own: that names no
            // compaction, and Claude Code may still be compacting.
            None if frame.get("permissionMode").is_some()
                && frame.get("compact_result").is_none() => {}
            None => {
                let failed = frame["compact_result"] == "failed";
                if failed {
                    tracing::warn!(
                        error = %super::diagnostic_preview(string(frame, "compact_error").as_bytes(), 256),
                        "Claude could not compact the conversation"
                    );
                }
                self.end_compaction(failed, step);
            }
        }
    }
    /// The compaction Claude Code reported is over: the status goes back to
    /// what the turn was doing, or says that it failed until the turn goes
    /// on to something else.
    fn end_compaction(&mut self, failed: bool, step: &mut Step) {
        if !self.activity.is_compacting() {
            return;
        }
        self.activity.set_compacting(false);
        self.compaction_failed = failed;
        step.events.push(self.turn_status());
    }
    fn retire(&mut self, id: String, step: &mut Step) {
        self.pending.remove(&id);
        step.events.push(Event::RequestResolved { id: id.clone() });
        // A background decision can arrive before or after the main result,
        // so the adapter may already be idle when it is answered. Once no
        // request or active turn remains, forget between-turn interruption:
        // this idle generation also identifies the next prompt.
        if self.pending.is_empty() && !self.turn_start.is_started() {
            self.clear_between_turn_interrupts();
            // A courier message Claude Code holds for its next turn still
            // keeps the conversation at work.
            let detail = if self.awaiting_courier {
                "Claude is starting a message from another session"
            } else if self.ended_interrupted {
                chat::TURN_INTERRUPTED
            } else {
                "Claude turn complete"
            };
            self.status(self.awaiting_courier, detail, step);
        }
        self.retired.push_back(id);
        if self.retired.len() > 512 {
            self.retired.pop_front();
        }
    }
    fn interrupt(&mut self, reader: bool) -> Result<Step, String> {
        let generation = self.attention_generation;
        // Either of two attempts can confirm Stop. Further presses
        // leave room for other controls if Claude never answers.
        if matches!(self.interruption, Some(StopProgress::Accepted { .. }))
            || self
                .controls
                .values()
                .filter(|request| interrupt_generation(request) == Some(generation))
                .nth(1)
                .is_some()
        {
            return Ok(Step::default());
        }
        let mut step = self.control(json!({"subtype":"interrupt", "_cagents_turn": generation}))?;
        let in_courier_gap = self.awaiting_courier && !self.turn_start.is_started();
        if in_courier_gap || !self.activity.is_busy() {
            self.between_turn_stop_generation = Some(generation);
        }
        let held_message = self
            .submissions
            .iter()
            .find(|(_, submission)| submission.courier && !submission.released)
            .map(|(id, _)| id.clone());
        self.stop_requests.push_back(StopRequest {
            request_id: string(&step.writes[0], "request_id").to_owned(),
            generation,
            reader,
            in_courier_gap,
            held_message,
        });
        // Make room for MAX_PENDING recent retired Stops even when
        // every control slot is occupied. Pending Stops keep their scope.
        if self.stop_requests.len() > 2 * MAX_PENDING
            && let Some(oldest_retired) = self
                .stop_requests
                .iter()
                .position(|stop| !self.controls.contains_key(&stop.request_id))
        {
            self.stop_requests.remove(oldest_retired);
        }
        self.interruption = self.activity.is_busy().then_some(StopProgress::Pending);
        // Until the turn ends it takes nothing more: what is written
        // meanwhile waits rather than steer into a turn being stopped.
        // What the turn last reported is over: should Claude Code
        // refuse the Stop, the turn goes on at work.
        if self.stopping() {
            self.status(true, WORKING, &mut step);
        }
        Ok(step)
    }

    fn clear_stop(&mut self) {
        self.interruption = None;
        if matches!(self.idle_result, Some(IdleResult::AwaitingStop)) {
            self.idle_result = None;
        }
    }

    fn clear_between_turn_interrupts(&mut self) {
        self.between_turn_stop_generation = None;
        self.clear_stop();
        // The same generation identifies the next turn and its own controls.
        self.controls
            .retain(|_, request| interrupt_generation(request) != Some(self.attention_generation));
    }
    fn save_stop(&self, session: Option<&str>, stop: &StopReceipt) {
        if let (Some(root), Some(session)) = (&self.saved_root, session)
            && let Err(error) = stop_markers::save(root, session, stop, self.saved_source.as_ref())
        {
            tracing::warn!(%error, "Cannot save Claude stop marker");
        }
    }

    fn interrupt_accepted(&mut self, generation: u64, reader: bool, step: &mut Step) {
        if let Some(ended) = self.deferred_attention.remove(&generation) {
            self.finish_deferred(generation, ended, true, step);
        } else if generation == self.attention_generation && self.interruption.is_some() {
            self.interruption = Some(StopProgress::Accepted { reader });
            if matches!(self.idle_result, Some(IdleResult::AwaitingStop)) {
                self.idle_result = None;
                if self.can_recover_idle_prompt() {
                    self.arm_idle_result_grace();
                }
            }
            // Claude Code has stopped the turn, which still has to end.
            step.events.push(self.turn_status());
        }
    }

    fn finish_deferred(
        &mut self,
        generation: u64,
        ended: DeferredAttention,
        accepted: bool,
        step: &mut Step,
    ) {
        let latest = generation.wrapping_add(1) == self.attention_generation
            && !self.turn_start.is_started()
            && self.session_id == ended.session;
        // Run outcomes retain their own identity even after a newer turn
        // owns the conversation and its notification preview.
        step.suppress_current_notification = !latest;
        let outcome = if accepted {
            self.save_stop(ended.session.as_deref(), &ended.stop);
            if latest {
                self.settle_stopped_calls(None, step);
                step.events
                    .push(Event::Item(chat::stopped_notice(ended.stop.id)));
                self.ended_interrupted = true;
                // A courier message the stopped turn took in no longer holds
                // the conversation.
                self.awaiting_courier &= self.courier_held();
                let busy = !self.pending.is_empty() || self.awaiting_courier;
                self.status(
                    busy,
                    if !self.pending.is_empty() {
                        "Claude turn ended; decisions remain"
                    } else if busy {
                        "Claude is starting a message from another session"
                    } else {
                        chat::TURN_INTERRUPTED
                    },
                    step,
                );
            }
            crate::notifications::Kind::Cancelled
        } else {
            if let Some(message) = ended.abort_diagnostic
                && (latest || ended.execution.is_some())
            {
                if let Some(run) = ended.execution {
                    RunActivity::Scope.publish(run, &mut step.events);
                }
                step.events.push(Event::Error {
                    message,
                    fatal: false,
                });
            }
            ended.outcome
        };
        publish_turn_outcome(ended.key, outcome, ended.execution, step);
    }

    fn tool(&mut self, parent: Option<&str>, item: &Item) {
        let key = ScopedId::new(parent, &item.id);
        let previous = self
            .tools
            .get(&key)
            .or_else(|| self.evicted_launches.get(&key));
        let saved = Tool::save(&mut self.tool_bodies, item, previous);
        if let Some(old) = self.tools.insert(key.clone(), saved) {
            self.tool_bodies.remove(old.body);
        } else {
            self.tool_order.push_back(key.clone());
        }
        self.forget_evicted_launch(&key);
        while self.tool_order.len() > MAX_TOOLS {
            let key = self.tool_order.pop_front().unwrap();
            self.forget_tool_metadata(&key);
            if let Some(tool) = self.tools.remove(&key) {
                if self.launches.contains(&key) {
                    self.evicted_launches.insert(key.clone(), tool);
                } else {
                    self.tool_bodies.remove(tool.body);
                }
            }
        }
    }

    /// Move a direct agent out of ordinary tool eviction. Return the call
    /// whose result we can no longer recognize if every slot was in use.
    fn retain_agent_call(&mut self, id: &str) -> Option<ScopedId> {
        let key = ScopedId::new(None, id);
        // The stream may have cached the call before its assistant envelope.
        let index = self.tool_order.iter().position(|known| known == &key)?;
        self.tool_order.remove(index);
        self.agent_order.push_back(key);
        if self.agent_order.len() <= MAX_TOOLS {
            return None;
        }
        let settled = self
            .agent_order
            .iter()
            .position(|key| !self.tools[key].status.is_some_and(ToolStatus::is_live));
        let oldest = self.agent_order.remove(settled.unwrap_or(0)).unwrap();
        self.forget_tool(&oldest);
        settled.is_none().then_some(oldest)
    }

    fn tool_item(&self, key: &ScopedId) -> Option<Item> {
        self.tools
            .get(key)
            .and_then(|tool| tool.load(&self.tool_bodies))
    }

    /// Remember a background command that is running until its task's
    /// notification arrives.
    fn launched(&mut self, key: ScopedId) {
        self.launches.retain(|known| known != &key);
        self.launches.push_back(key);
        if self.launches.len() > MAX_TOOLS
            && let Some(oldest) = self.launches.pop_front()
        {
            self.forget_evicted_launch(&oldest);
        }
    }
    fn forget_evicted_launch(&mut self, key: &ScopedId) {
        if let Some(tool) = self.evicted_launches.remove(key) {
            self.tool_bodies.remove(tool.body);
        }
    }
    fn forget_tool(&mut self, key: &ScopedId) {
        if let Some(tool) = self.tools.remove(key) {
            self.tool_order.retain(|known| known != key);
            self.agent_order.retain(|known| known != key);
            self.tool_bodies.remove(tool.body);
        }
        self.launches.retain(|known| known != key);
        self.forget_evicted_launch(key);
        self.forget_tool_metadata(key);
    }
    fn forget_tool_metadata(&mut self, key: &ScopedId) {
        self.labelled_agents.remove(&key.id);
        self.edit_tools.remove(key);
        self.loaded_skills.remove(key);
        self.skill_loads.retain(|(known, _)| known != key);
        self.tool_inputs.remove(key);
        self.tool_input_order.retain(|known| known != key);
        if key.parent.is_none() {
            self.visible_task_rows.remove(&key.id);
        }
    }
    /// Shows the instructions a skill loaded as its call's output, so that
    /// loading it is one "Read skill" step, its text read on demand. The
    /// transcript names the call; the wire names only the skill's directory,
    /// which is the skill the latest call in that conversation asked for.
    /// Instructions no call asked for were expanded from a command the
    /// reader typed, which their prompt already shows.
    fn skill_loaded(
        &mut self,
        frame: &Value,
        child: Option<&str>,
        directory: &str,
        body: String,
        step: &mut Step,
    ) {
        let call = match frame["sourceToolUseID"].as_str() {
            // The main chat's saved instructions load only into the call
            // their page found on their own branch; another branch's call may
            // share its ID. A helper's are replayed in order with its calls.
            Some(_) if child.is_none() && frame[SKILL_CALL].is_null() => return,
            Some(id) => ScopedId::new(child, id),
            None => {
                let scope = ScopedId::new(child, "").parent;
                let named = |skill: &str| {
                    skill == directory
                        || skill
                            .rsplit_once(':')
                            .is_some_and(|(_, name)| name == directory)
                };
                // The latest launch of the skill it names, or, when the
                // skill's name is not its directory's, the one skill this
                // agent is loading.
                let mut pending = self
                    .skill_loads
                    .iter()
                    .rev()
                    .filter(|(call, _)| call.parent == scope);
                let named_call = pending.clone().find(|(_, skill)| named(skill));
                match named_call.or_else(|| {
                    let only = pending.next();
                    pending.next().is_none().then_some(only).flatten()
                }) {
                    Some((call, _)) => call.clone(),
                    None => return,
                }
            }
        };
        self.skill_loads.retain(|(known, _)| known != &call);
        // A reopened chat's page carries the call when the call and its
        // result are on an earlier page; the call launched, as its
        // instructions loaded.
        let saved = &frame[SKILL_CALL];
        let Some(mut item) = self.tool_item(&call).or_else(|| {
            (string(saved, "name") == "Skill").then(|| {
                let mut content = tool_content("Skill", &saved["input"], &self.cwd);
                if let ItemContent::Tool { status, .. } = &mut content {
                    *status = ToolStatus::Succeeded;
                }
                Item {
                    id: call.id.clone(),
                    role: Role::Assistant,
                    content,
                    started_at: None,
                    at: None,
                }
            })
        }) else {
            // The live call was already published. Update its stored output
            // even when the adapter could not keep a copy of the call.
            if let Some(tool) = self
                .tools
                .get_mut(&call)
                .filter(|tool| tool.kind == ToolKind::Skill)
                && let Some(status) = tool.status
            {
                // A failed spill read can recover, but its body predates the
                // instructions and must never replace the transcript output.
                let stale = std::mem::replace(&mut tool.body, Body::Unavailable);
                self.tool_bodies.remove(stale);
                self.loaded_skills.insert(call.clone());
                step.events.push(call.settlement(status, None, Some(body)));
            }
            return;
        };
        let ItemContent::Tool { name, output, .. } = &mut item.content else {
            return;
        };
        if name != "Skill" {
            return;
        }
        *output = body;
        self.loaded_skills.insert(call);
        self.tool(child, &item);
        step.events.push(Event::Item(item));
    }
    fn completed_tool(tools: &HashMap<ScopedId, Tool>, parent: Option<&str>, id: &str) -> bool {
        tools
            .get(&ScopedId::new(parent, id))
            .and_then(|old| old.status)
            .is_some_and(|status| status != ToolStatus::Running)
    }
    fn task_rows_for_agent(&mut self, parent: Option<&str>, tool: &str) -> Vec<String> {
        let incoming = ScopedId::new(parent, tool);
        if self
            .tools
            .keys()
            .any(|known| known.id == tool && known.parent != incoming.parent)
        {
            // Task notifications carry no transcript. Keep their fallback row
            // while more than one scope could own the reported tool ID.
            return Vec::new();
        }
        self.agent_task_calls
            .iter()
            .filter(|(known, _)| known == tool)
            .map(|(_, task)| format!("claude-task:{task}"))
            .filter(|id| self.visible_task_rows.remove(id))
            .collect()
    }
    fn remember_tool_input(&mut self, parent: Option<&str>, id: &str, input: &Value) {
        let key = ScopedId::new(parent, id);
        if !self.tool_inputs.contains_key(&key) {
            self.tool_input_order.push_back(key.clone());
        }
        self.tool_inputs.insert(key, input.to_string());
        while self.tool_input_order.len() > chat::PermissionDenial::LIMIT {
            if let Some(expired) = self.tool_input_order.pop_front() {
                self.tool_inputs.remove(&expired);
            }
        }
    }
    fn send_prompt(
        &mut self,
        text: String,
        attachments: Vec<Attachment>,
        mode: PromptMode,
    ) -> Result<Step, String> {
        self.submit_prompt(text, attachments, mode, false, None)
    }
    /// Starts the turn of a prompt cagents kept on schedule, under an ID
    /// that says so wherever Claude Code echoes or saves it.
    fn run_scheduled(&mut self, prompt: String, wakeup: bool) -> Result<Step, String> {
        if !self.owned_schedule {
            return Err(chat::SCHEDULE_UNOWNED.into());
        }
        let fired = if wakeup {
            chat::schedule::Fired::Wakeup
        } else {
            chat::schedule::Fired::Job
        };
        self.submit_prompt(
            prompt,
            Vec::new(),
            PromptMode::Send,
            false,
            Some(fired.new_id()),
        )
    }
    /// Bytes of queued messages Claude Code has yet to take.
    fn retained_bytes(&self) -> usize {
        self.submissions
            .values()
            .map(|submission| submission.deferred_bytes)
            .sum()
    }

    /// Writes a prompt; `courier` marks one the courier steered in, and `id`
    /// is the ID to give it in place of a new random one.
    fn submit_prompt(
        &mut self,
        text: String,
        attachments: Vec<Attachment>,
        mode: PromptMode,
        courier: bool,
        id: Option<uuid::Uuid>,
    ) -> Result<Step, String> {
        if !self.ready {
            return Err("Claude is still initializing".into());
        }
        if self.activity.is_busy() && mode == PromptMode::Send {
            return Err("Claude is busy; interrupt or wait before sending another prompt".into());
        }
        if mode != PromptMode::Send && !self.async_input {
            return Err(
                "This Claude version does not advertise verified async message delivery".into(),
            );
        }
        if self.submissions.len() >= chat::QueuedMessage::LIMIT {
            return Err("Too many pending Claude messages".into());
        }
        if text.len() > MAX_TEXT {
            return Err("Claude prompt exceeds the native transport limit".into());
        }
        if text.trim().is_empty() && attachments.is_empty() {
            return Err("A Claude prompt cannot be empty".into());
        }
        if matches!(text.split_whitespace().next(), Some("/resume" | "/fork")) {
            return Err(
                "Claude resume/fork commands require opening a separate native session".into(),
            );
        }
        let mut content = vec![json!({"type":"text", "text":text})];
        let mut payload_size = encoded_len(&content)?;
        let mut by_path = Vec::new();
        let mut inline_media = 0;
        // A queued message shares the retained input limit with those
        // already waiting, so what goes inline must fit beside them; the
        // rest goes by path rather than refusing the message.
        let inline_budget = if mode == PromptMode::Send {
            MAX_PAYLOAD
        } else {
            MAX_PAYLOAD.saturating_sub(self.retained_bytes())
        }
        .saturating_sub(FRAME_ROOM);
        for attachment in super::image_references::ordered(&text, &attachments)? {
            let attachment = crate::chat::attachment_assets::resolve(attachment)?;
            let path = super::file_references::absolute(&self.cwd, &attachment.path);
            // Claude Code tells the model its own copy's path.
            let marker = attachment
                .reference
                .as_ref()
                .map(|reference| {
                    super::image_references::caption(reference)
                        .map(|caption| json!({"type":"text", "text":caption}))
                })
                .transpose()?;
            let marker_size = marker
                .as_ref()
                .map(|marker| encoded_len(marker).map(|size| size + 1))
                .transpose()?
                .unwrap_or(0);
            // What doesn't fit beside what is already inline goes by its
            // path, rather than refusing the whole prompt.
            let route = if inline_media < MAX_INLINE_MEDIA {
                attachment_block(&path)?
            } else {
                Route::Path
            };
            let block = match route {
                Route::Inline(block)
                    if payload_size
                        .saturating_add(encoded_len(&block)? + 1)
                        .saturating_add(marker_size)
                        < inline_budget =>
                {
                    inline_media += 1;
                    block
                }
                Route::Inline(_) | Route::Path => {
                    let caption = super::file_references::caption(&path)?;
                    by_path.push(path);
                    json!({"type":"text", "text":caption})
                }
            };
            payload_size = payload_size.saturating_add(encoded_len(&block)? + 1);
            if let Some(marker) = marker {
                if block["type"] == "document" {
                    return Err("An image reference must accompany an actual image".into());
                }
                payload_size = payload_size.saturating_add(marker_size);
                content.push(marker);
            }
            if payload_size >= MAX_PAYLOAD {
                return Err(
                    "Combined Claude prompt and attachments must be smaller than 30 MiB".into(),
                );
            }
            content.push(block);
        }
        let id = id.unwrap_or_else(uuid::Uuid::new_v4).to_string();
        let mut frame = json!({"type":"user", "uuid":id, "parent_tool_use_id":null, "origin":{"kind":"human"}, "message":{"role":"user", "content":content}});
        if let Some(session) = &self.session_id {
            frame["session_id"] = json!(session);
        }
        if encoded_len(&frame)? >= MAX_PAYLOAD {
            return Err("Serialized Claude prompt must be smaller than 30 MiB".into());
        }
        let mut step = Step::default();
        if self.async_input {
            frame["priority"] = match mode {
                PromptMode::Send | PromptMode::Steer => "next",
                PromptMode::Queue => "later",
            }
            .into();
        }
        let deferred_bytes = if mode != PromptMode::Send {
            let bytes = encoded_len(&frame)?;
            if bytes > MAX_PAYLOAD.saturating_sub(self.retained_bytes()) {
                return Err("Claude queued messages exceed the 30 MiB retained input limit; wait for delivery or remove a queued message".into());
            }
            bytes
        } else {
            0
        };
        for attachment in &attachments {
            crate::chat::attachment_assets::retain(attachment)?;
        }
        // Every file this prompt hands over keeps its grant, however many
        // there are; only older prompts' files make way.
        let mut seen = HashSet::new();
        let fresh: Vec<PathBuf> = by_path
            .into_iter()
            .filter(|path| seen.insert(path.clone()))
            .collect();
        let keep = MAX_ATTACHED_FILES.max(fresh.len());
        self.attached_files.retain(|known| !seen.contains(known));
        self.attached_files.extend(fresh);
        while self.attached_files.len() > keep {
            self.attached_files.pop_front();
        }
        self.suggestion_turn = None;
        step.events.push(Event::PromptSuggestionCleared);
        self.message(&frame, &mut step)?;
        if self.async_input {
            let delivery = if mode == PromptMode::Steer {
                chat::QueueDelivery::NextStep
            } else {
                chat::QueueDelivery::NextTurn
            };
            let input = QueuedInput::new(id.clone(), text, attachments, delivery);
            let deferred = if mode != PromptMode::Send {
                let mut items = Vec::new();
                for event in std::mem::take(&mut step.events) {
                    if let Event::Item(item) = event {
                        items.push(item);
                    } else {
                        step.events.push(event);
                    }
                }
                // "next" input precedes "later" input; preserve admission
                // order within each priority instead of reversing steers.
                let position = if mode == PromptMode::Steer {
                    self.queued
                        .iter()
                        .position(|queued| {
                            self.submissions
                                .get(&queued.id)
                                .is_some_and(|submission| submission.mode == PromptMode::Queue)
                        })
                        .unwrap_or(self.queued.len())
                } else {
                    self.queued.len()
                };
                if !courier {
                    self.queued.insert(position, input.preview.clone());
                    step.events.push(Event::QueueChanged(self.queued.clone()));
                }
                Some(items)
            } else {
                None
            };
            self.submissions.insert(
                id.clone(),
                Submission {
                    input,
                    mode,
                    deferred,
                    deferred_bytes,
                    admitted: false,
                    courier,
                    released: false,
                },
            );
        }
        step.writes.push(frame);
        if mode == PromptMode::Steer && self.tracked_compaction.take().is_some() {
            step.compaction = Some(crate::agent_execution::CompactionOutcome::Unconfirmed(
                "Claude accepted a steer before compaction could be confirmed".into(),
            ));
        }
        if !self.activity.is_busy() && mode == PromptMode::Send {
            // An untagged provider status can leave the turn reserved even
            // while the conversation is idle. This submission is a new turn.
            self.clear_between_turn_interrupts();
            self.start_turn(&mut step);
            self.turn_carriers.observe(&id);
            self.turn_prompt = Some(id.clone());
            self.turn_prompt_received = false;
            self.turn_start.submit(id);
            self.status(true, WORKING, &mut step);
        }
        Ok(step)
    }
    fn answer(&mut self, id: String, action: String, answers: Vec<Answer>) -> Result<Step, String> {
        if answers.len() > 32
            || answers.iter().any(|a| a.values.len() > 64)
            || answers
                .iter()
                .flat_map(|a| &a.values)
                .map(String::len)
                .sum::<usize>()
                > MAX_TEXT
        {
            return Err("Claude form response exceeds its bounded transport limit".into());
        }
        let raw = self
            .pending
            .get(&id)
            .ok_or("Claude request is stale, cancelled, or already answered")?;
        let request = &raw["request"];
        if string(request, "subtype") == "elicitation" {
            return self.answer_elicitation(id, action, answers);
        }
        if plan::is_plan(raw) {
            let response = plan::response(raw, &action, &answers)?;
            if encoded_len(&response)? >= MAX_PAYLOAD {
                return Err("Claude permission response must be smaller than 30 MiB".into());
            }
            let call = request["tool_use_id"].as_str().map(str::to_owned);
            if response["behavior"] == "deny" {
                self.answered_not_refused(call.clone());
            }
            // The session continues in the mode the approval names, which
            // Claude takes from it as it does from a mode set directly.
            let approved = response["updatedPermissions"][0]["mode"]
                .as_str()
                .map(str::to_owned);
            if let Some(call) = call
                && let Some(proposal) = self.proposals.iter_mut().find(|known| known.call == call)
            {
                proposal.approved = approved.clone();
            }
            let mut step = Step {
                writes: vec![
                    json!({"type":"control_response", "response":{"subtype":"success", "request_id":id, "response":response}}),
                ],
                ..Step::default()
            };
            if let Some(mode) = approved {
                self.permission_mode(&mode, true, &mut step);
            }
            self.retire(id, &mut step);
            return Ok(step);
        }
        if string(request, "subtype") != "can_use_tool"
            || (request["requires_user_interaction"].as_bool() == Some(true)
                && string(request, "tool_name") != "AskUserQuestion")
        {
            return Err("This Claude request requires an unsupported local consent dialog; it cannot be generically approved or denied".into());
        }
        // What the person told Claude in refusing; nothing else takes a note.
        let note = denial_note(&answers)?;
        if !note.is_empty() && action != chat::DENY {
            return Err("A note to Claude is sent only with Deny".into());
        }
        let response = match action.as_str() {
            "deny" => {
                let message = if string(request, "tool_name") == "AskUserQuestion" {
                    "The user skipped these questions".to_owned()
                } else if note.is_empty() {
                    "The user denied this request".to_owned()
                } else {
                    format!("The user denied this request and said:\n{note}")
                };
                json!({"behavior":"deny", "message": message})
            }
            "allow" | "allow_session" => {
                let mut input = request["input"].clone();
                if string(request, "tool_name") == "AskUserQuestion" {
                    let fields = question_fields(&input)?;
                    if answers.len() != fields.len() {
                        return Err("Answer every Claude question before submitting".into());
                    }
                    let mut result = serde_json::Map::new();
                    for field in fields {
                        let matching: Vec<_> =
                            answers.iter().filter(|a| a.field == field.id).collect();
                        if matching.len() != 1 {
                            return Err(format!("Missing or duplicate answer for “{}”", field.id));
                        }
                        let values = &matching[0].values;
                        if values.is_empty()
                            || (!field.multiple && values.len() != 1)
                            || values.iter().any(|s| s.trim().is_empty())
                        {
                            return Err(format!("Invalid answer for “{}”", field.id));
                        }
                        result.insert(field.id, Value::String(values.join(", ")));
                    }
                    input
                        .as_object_mut()
                        .ok_or("Claude question input is not an object")?
                        .insert("answers".into(), Value::Object(result));
                } else if answers
                    .iter()
                    .any(|answer| answer.field != chat::DENIAL_NOTE)
                {
                    return Err("This Claude approval does not accept form answers".into());
                }
                let mut response = json!({"behavior":"allow", "updatedInput":input});
                if action == "allow_session" {
                    response["updatedPermissions"] = session_permission_suggestions(request)
                        .ok_or("This request has no safe scoped session permission suggestion")?;
                }
                response
            }
            _ => return Err("Unsupported Claude decision; explicitly allow or deny".into()),
        };
        if encoded_len(&response)? >= MAX_PAYLOAD {
            return Err("Claude permission response must be smaller than 30 MiB".into());
        }
        let mut step = Step {
            writes: vec![
                json!({"type":"control_response", "response":{"subtype":"success", "request_id":id, "response":response}}),
            ],
            ..Step::default()
        };
        if action == "deny" && string(request, "tool_name") == "AskUserQuestion" {
            let call = request["tool_use_id"].as_str().map(str::to_owned);
            self.answered_not_refused(call);
        } else if action == "deny"
            && let Some(tool_use_id) = request["tool_use_id"].as_str()
        {
            let parent = request["parent_tool_use_id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .or_else(|| raw["parent_tool_use_id"].as_str());
            let denial = json!({
                "tool_use_id": tool_use_id,
                "tool_name": request["tool_name"],
                "tool_input": request["input"],
                "decision_reason_type": "userDenied",
                "decision_reason": "You denied this request",
                "agent_id": request["agent_id"],
                "parent_tool_use_id": parent,
            });
            self.permission_denied(denial["parent_tool_use_id"].as_str(), &denial, &mut step)?;
        }
        self.retire(id, &mut step);
        Ok(step)
    }
    /// Whether `request` asks only to read a file this conversation handed
    /// Claude by its path: the `Read` tool, on exactly that file. Any other
    /// tool, or any other path, asks the reader as usual.
    fn reads_attached_file(&self, request: &Value) -> bool {
        string(request, "tool_name") == "Read"
            && request["input"]["file_path"].as_str().is_some_and(|file| {
                let file = Path::new(file);
                file.is_absolute()
                    && !file
                        .components()
                        .any(|part| matches!(part, std::path::Component::ParentDir))
                    && self.attached_files.iter().any(|known| known == file)
            })
    }
    fn permission(&mut self, raw: Value) -> Result<Step, String> {
        let id = required(&raw, "request_id")?.to_owned();
        if self.retired.contains(&id) || self.pending.contains_key(&id) {
            return Ok(Step::default());
        }
        if self.pending.len() >= MAX_PENDING {
            return Err("Too many pending Claude permission requests".into());
        }
        let request = &raw["request"];
        if string(request, "subtype") == "elicitation" {
            return self.elicitation(raw);
        }
        if string(request, "subtype") == "can_use_tool"
            && string(request, "tool_name") == plan::TOOL
            && request["input"].is_object()
        {
            let mut raw = raw;
            let (prompt, proposal) = plan::request(
                &id,
                &mut raw,
                self.plans.as_deref(),
                self.mode_before_plan.as_deref(),
            );
            self.proposals.retain(|known| known.call != proposal.call);
            self.proposals.push_back(proposal);
            while self.proposals.len() > plan::MAX_PROPOSALS {
                self.proposals.pop_front();
            }
            self.pending.insert(id, raw);
            return Ok(Step {
                events: vec![Event::Request(prompt)],
                ..Step::default()
            });
        }
        if string(request, "subtype") == "request_user_dialog"
            || (request["requires_user_interaction"].as_bool() == Some(true)
                && string(request, "tool_name") != "AskUserQuestion")
        {
            let message = "Claude requested a local-only or unsupported consent dialog. It remains pending; interrupt to cancel this turn.";
            let prompt = Request {
                kind: chat::RequestKind::Consent,
                id: id.clone(),
                title: "Unsupported Claude consent dialog".into(),
                description: format!("{message}\n\n{}", crate::chat::readable::value(request)),
                fields: vec![],
                actions: vec![],
            };
            self.pending.insert(id, raw);
            return Ok(Step {
                events: vec![
                    Event::Request(prompt),
                    Event::Error {
                        message: message.into(),
                        fatal: false,
                    },
                ],
                ..Step::default()
            });
        }
        if string(request, "subtype") != "can_use_tool" {
            let error = format!(
                "Unsupported Claude control request: {}",
                string(request, "subtype")
            );
            return Ok(Step {
                writes: vec![
                    json!({"type":"control_response", "response":{"subtype":"error", "request_id":id, "error":error}}),
                ],
                events: vec![Event::Error {
                    message: error,
                    fatal: false,
                }],
                ..Step::default()
            });
        }
        let name = required(request, "tool_name")?;
        if !request["input"].is_object() {
            return Err("Claude permission request has malformed input".into());
        }
        if self.reads_attached_file(request) {
            return Ok(Step {
                writes: vec![
                    json!({"type":"control_response", "response":{"subtype":"success", "request_id":id, "response":{"behavior":"allow", "updatedInput":request["input"]}}}),
                ],
                ..Step::default()
            });
        }
        let question = name == "AskUserQuestion";
        let fields = if question {
            question_fields(&request["input"])?
        } else {
            // Claude reads a refusal's message, so the person can say why.
            vec![denial_note_field()]
        };
        let description = if question {
            crate::chat::CLAUDE_QUESTION_WAITING.to_owned()
        } else {
            permission_description(
                name,
                &request["input"],
                &[
                    string(request, "description"),
                    &clean_permission_text(string(request, "decision_reason")),
                ],
            )
        };
        // Claude answers questions through can_use_tool too, but the reader
        // is submitting answers, not granting permission to run a tool.
        let mut actions = vec![choice(
            "allow",
            if question {
                "Submit answers"
            } else {
                "Allow once"
            },
        )];
        if !question && let Some(suggestions) = session_permission_suggestions(request) {
            let mut session = choice("allow_session", "Allow for session");
            // The rules the choice would add, as Claude Code writes one in
            // settings: `Bash(git push:*)`.
            let rules: Vec<String> = suggestions
                .as_array()
                .into_iter()
                .flatten()
                .flat_map(|suggestion| suggestion["rules"].as_array().into_iter().flatten())
                .map(|rule| {
                    format!(
                        "{}({})",
                        string(rule, "toolName"),
                        string(rule, "ruleContent")
                    )
                })
                .collect();
            session.description = format!("Allows {} until this session ends.", rules.join(", "));
            actions.push(session);
        }
        actions.push(choice(
            "deny",
            match fields.len() {
                _ if !question => "Deny",
                1 => "Skip question",
                _ => "Skip questions",
            },
        ));
        let event = Request {
            kind: if question {
                chat::RequestKind::Question
            } else {
                chat::RequestKind::Approval
            },
            id: id.clone(),
            title: if question {
                "Claude questions".to_owned()
            } else {
                format!("Claude: {name}")
            },
            description,
            fields,
            actions,
        };
        self.pending.insert(id, raw);
        Ok(Step {
            events: vec![Event::Request(event)],
            ..Step::default()
        })
    }
    /// The listed model a turn running on `model` is on. A turn names the
    /// full ID it runs on, `claude-opus-5-5`, while the list offers aliases
    /// that resolve to it, such as `default` and `opus`. The model already
    /// chosen keeps its place when it resolves there, so choosing Opus goes
    /// on showing Opus; otherwise the first listed model that resolves there
    /// stands for it. A model the list does not name is shown as it is.
    fn listed<'a>(&'a self, model: &'a str) -> &'a str {
        let resolves = |id: &str| self.resolved.get(id).is_some_and(|full| full == model);
        if self.models.iter().any(|listed| listed.id == model) {
            return model;
        }
        if let Some(selected) = self.selected.as_deref().filter(|id| resolves(id)) {
            return selected;
        }
        self.models
            .iter()
            .map(|listed| listed.id.as_str())
            .find(|id| resolves(id))
            .unwrap_or(model)
    }

    fn metadata(&mut self, data: &Value, step: &mut Step) {
        if let Some(version) = data["claude_code_version"].as_str() {
            self.async_input = supports_async_input(version);
            self.side_questions = supports_side_questions(version);
        }
        if let Some(models) = data["models"].as_array() {
            self.models = models.iter().filter_map(Model::from_claude).collect();
            Model::resolve_claude_labels(&mut self.models, models);
            self.resolved_labels = models
                .iter()
                .filter_map(|model| {
                    let id = model["resolvedModel"].as_str()?;
                    Some((id.to_owned(), Model::claude_model_label(models, id)))
                })
                .collect();
            self.resolved = models
                .iter()
                .filter_map(|model| {
                    Some((
                        model["value"].as_str()?.to_owned(),
                        model["resolvedModel"].as_str()?.to_owned(),
                    ))
                })
                .collect();
        }
        if let Some(commands) = data["commands"].as_array() {
            let mut authored = HashSet::new();
            let mut marked = false;
            self.aliases.clear();
            self.commands = commands
                .iter()
                .filter_map(|c| {
                    let name: String = c["name"].as_str()?.trim_start_matches('/').into();
                    marked |= c.get("builtin").is_some();
                    for alias in c["aliases"].as_array().into_iter().flatten() {
                        if let Some(alias) = alias.as_str() {
                            self.aliases
                                .insert(alias.trim_start_matches('/').into(), name.clone());
                        }
                    }
                    if c["builtin"].as_bool() != Some(true) {
                        authored.insert(name.clone());
                    }
                    Some(SlashCommand {
                        name,
                        description: string(c, "description").into(),
                    })
                })
                .collect();
            if !marked {
                authored.clear();
            }
            self.authored = authored;
        } else if let Some(commands) = data["slash_commands"].as_array() {
            // The turn's own list names the commands without describing
            // them, so a description the session already gave is kept. A
            // command listed both by its name and by an alias of it is one.
            let described = std::mem::take(&mut self.commands);
            for listed in commands.iter().filter_map(Value::as_str) {
                let name = self.shown(listed);
                if self.commands.iter().any(|known| known.name == name) {
                    continue;
                }
                let description = described
                    .iter()
                    .find(|known| known.name == name)
                    .map(|known| known.description.clone())
                    .unwrap_or_default();
                self.commands.push(SlashCommand {
                    name: name.into(),
                    description,
                });
            }
        }
        if let Some(skills) = data["skills"].as_array() {
            self.skills = skills
                .iter()
                .filter_map(Value::as_str)
                .map(|name| self.shown(name).to_owned())
                .collect();
        }
        let terminal = data["terminal_slash_commands"].as_array();
        self.commands.retain(|c| {
            // The CLI refuses `/btw` as a prompt here; cagents asks it with
            // the native side question instead.
            !matches!(c.name.as_str(), "resume" | "fork" | "btw")
                && !terminal.is_some_and(|commands| {
                    commands.iter().any(|v| v.as_str() == Some(c.name.as_str()))
                })
        });
        if let Some(model) = data["model"].as_str() {
            self.observe_context_model(model, step);
            self.selected = Some(self.listed(model).to_owned());
            self.running = Some(
                self.resolved
                    .get(model)
                    .map_or(model, String::as_str)
                    .to_owned(),
            );
            self.running_reasoning = self.reasoning.clone();
        }
        let active = self
            .running
            .as_ref()
            .filter(|id| {
                !matches!(
                    id.as_str(),
                    "default" | "opus" | "sonnet" | "haiku" | "opusplan"
                )
            })
            .map(|id| {
                let label = self
                    .resolved_labels
                    .get(id)
                    .cloned()
                    .or_else(|| {
                        self.models
                            .iter()
                            .find(|model| model.id == *id)
                            .map(|model| model.label.clone())
                    })
                    .unwrap_or_else(|| id.clone());
                let mut aliases: Vec<_> = self
                    .resolved
                    .iter()
                    .filter(|&(_alias, resolved)| resolved == id)
                    .map(|(alias, _resolved)| alias.clone())
                    .collect();
                aliases.sort_unstable();
                aliases.dedup();
                chat::ActiveModel {
                    id: id.clone(),
                    label,
                    reasoning: self.running_reasoning.clone(),
                    default_reasoning: None,
                    aliases,
                }
            });
        step.events.push(Event::ActiveModel(active));
        step.events.extend([
            Event::Models {
                acp_reasoning_observed: None,
                models: self.models.clone(),
                selected: self.selected.clone(),
                reasoning: self.reasoning.clone(),
            },
            Event::Commands(
                self.commands
                    .iter()
                    .filter(|c| !self.is_skill(&c.name))
                    .cloned()
                    .collect(),
            ),
            Event::Skills(
                self.commands
                    .iter()
                    .filter(|c| self.is_skill(&c.name))
                    .map(|c| Skill {
                        name: c.name.clone(),
                        description: c.description.clone(),
                        invocation: format!("/{}", c.name),
                    })
                    .collect(),
            ),
            Event::Capabilities(self.capabilities()),
        ]);
    }
    /// The name Claude Code shows for a command a turn's list names.
    fn shown<'a>(&'a self, listed: &'a str) -> &'a str {
        let listed = listed.trim_start_matches('/');
        self.aliases.get(listed).map_or(listed, String::as_str)
    }
    /// Whether a listed command is a skill: a prompt the model can be pointed
    /// at from anywhere in a message, which Claude Code runs through its Skill
    /// tool, rather than a command it only runs as the whole of one.
    ///
    /// Claude Code lists its skills among its slash commands and names them
    /// apart only when a turn begins, and that list leaves out some the model
    /// can still be pointed at: a command in `.claude/commands`, and a skill
    /// without a description. So a command is also a skill when the latest
    /// described list does not mark it as Claude Code's own, as the user's,
    /// the project's and plugins' are, including one added mid-session. A
    /// command neither list vouches for stays a command, which is only ever
    /// offered where Claude Code acts on it, and so does every command of a
    /// list without the mark, which cannot tell `/clear` from a skill.
    ///
    /// An MCP server's prompt is shown as `server:prompt (MCP)` until a turn
    /// lists it as `mcp__server__prompt`; neither is ever a skill. A server
    /// reached over HTTP may show a prompt by its bare name, which nothing
    /// tells apart from a skill.
    ///
    /// A skill its author keeps from the model (`disable-model-invocation`)
    /// is still listed as one, and Claude Code refuses it when the model
    /// asks for it mid-message; nothing in the session tells it apart.
    fn is_skill(&self, name: &str) -> bool {
        if name.starts_with("mcp__") || name.ends_with(" (MCP)") {
            return false;
        }
        self.skills.contains(name) || self.authored.contains(name)
    }
    fn message(&mut self, frame: &Value, step: &mut Step) -> Result<(), String> {
        self.message_with_tools(frame, step, false)
    }
    fn replay_history_page(&mut self, records: &[HistoryRecord]) -> Result<Step, String> {
        // An indexed page already accounts for superseded records and strips
        // `supersedes` from its frames. Validate every message before replay
        // can update correlation or overwrite cached tool bodies.
        let mut indexed_calls = HashMap::new();
        let messages = records
            .iter()
            .map(|record| {
                if record.gap.is_some() {
                    return Ok(None);
                }
                let carrier = required(&record.frame, "uuid")?;
                if self.retracted.contains(carrier) {
                    return Ok(None);
                }
                PreparedMessage::prepare(
                    &record.frame,
                    carrier,
                    Some(record),
                    true,
                    &mut indexed_calls,
                )
                .map(Some)
            })
            .collect::<Result<Vec<_>, String>>()?;
        let mut step = Step::default();
        for (record, message) in records.iter().zip(messages) {
            if let Some(gap) = record.gap {
                step.events.push(Event::Item(gap_item(gap)));
                continue;
            }
            if let Some(message) = message {
                self.apply_message(message, &mut step, true, false);
            }
            step.events.extend(
                record
                    .stop_markers
                    .iter()
                    .map(|id| Event::Item(chat::stopped_notice(id.clone()))),
            );
        }
        Ok(step)
    }
    fn message_with_tools(
        &mut self,
        frame: &Value,
        step: &mut Step,
        history: bool,
    ) -> Result<(), String> {
        let carrier = required(frame, "uuid")?;
        if self.retracted.contains(carrier) {
            return Ok(());
        }
        // Capture provenance before retractions. A replayed answer is not
        // evidence that a blocked child resumed.
        let fresh_live_carrier = !history
            && !self.carrier_items.contains_key(carrier)
            && self.recovered_tail_base(carrier).is_none();
        self.retract(&frame["supersedes"], step)?;
        let message = PreparedMessage::prepare(frame, carrier, None, history, &mut HashMap::new())?;
        self.apply_message(message, step, history, fresh_live_carrier);
        Ok(())
    }
    fn apply_message(
        &mut self,
        message: PreparedMessage<'_>,
        step: &mut Step,
        history: bool,
        fresh_live_carrier: bool,
    ) {
        let PreparedMessage {
            frame,
            carrier,
            indexed,
            role,
            mut content,
        } = message;
        let child = frame["parent_tool_use_id"]
            .as_str()
            .filter(|id| !id.is_empty());
        // Indexed main history carries its own stop evidence, even when it is
        // replayed while a new turn is accumulating live refusals.
        let track_refusals = !history || child.is_some();
        if !history {
            self.observe_schedule(frame);
        }
        let event_start = step.events.len();
        let mut global_task_removals = Vec::new();
        let mut retired_agents = Vec::new();
        if matches!(content, MessageContent::Stop) {
            let id = frame["message"]["id"].as_str().unwrap_or(carrier);
            let marker = chat::stopped_notice(format!("{id}:0"));
            self.track_carrier(carrier, vec![marker.id.clone()], child);
            if track_refusals {
                self.settle_stopped_calls(child, step);
            }
            if child.is_none()
                && !history
                && let Some(peer) = self.peer_awaiting_stop_answer()
            {
                self.held_stop_notice = Some(HeldStopNotice {
                    marker,
                    generation: self.attention_generation,
                    peer: peer.to_owned(),
                    since: Instant::now(),
                    shown: false,
                });
                self.stop_marked = true;
                return;
            }
            step.events.push(Event::Item(marker));
            match child {
                // A subagent's own stop is drawn in its transcript.
                Some(parent) => route_subagent_events(&mut step.events, event_start, parent),
                None if !history => self.stop_marked = true,
                None => {}
            }
            return;
        }
        // Claude Code answers each call of a parallel batch in a message of
        // its own, so the refusals a stop leaves span the results that run
        // up to its record; anything else in between, in the same
        // conversation, means they were not. A subagent's frames interleave
        // with the lead's and say nothing of its refusals.
        if track_refusals
            && (role == Role::Assistant
                || !frame["message"]["content"]
                    .as_array()
                    .is_some_and(|blocks| {
                        blocks
                            .iter()
                            .all(|block| string(block, "type") == "tool_result")
                    }))
        {
            self.refused_calls
                .retain(|key| key.parent.as_deref() != child);
        }
        let fresh_assistant_output = fresh_live_carrier
            && role == Role::Assistant
            && frame["error"].is_null()
            && frame["isMeta"].as_bool() != Some(true)
            && (frame["message"]["content"]
                .as_str()
                .is_some_and(|text| !text.trim().is_empty())
                || frame["message"]["content"]
                    .as_array()
                    .is_some_and(|blocks| {
                        blocks.iter().any(|block| match string(block, "type") {
                            "text" => !string(block, "text").trim().is_empty(),
                            "thinking" => !string(block, "thinking").trim().is_empty(),
                            "redacted_thinking" => !string(block, "data").trim().is_empty(),
                            "tool_use" | "server_tool_use" => {
                                !string(block, "id").trim().is_empty()
                                    && !string(block, "name").trim().is_empty()
                            }
                            "tool_result" => !string(block, "tool_use_id").trim().is_empty(),
                            "image" => match string(&block["source"], "type") {
                                "url" => !string(&block["source"], "url").trim().is_empty(),
                                "base64" => {
                                    matches!(
                                        string(&block["source"], "media_type"),
                                        "image/png" | "image/jpeg" | "image/gif" | "image/webp"
                                    ) && !string(&block["source"], "data").trim().is_empty()
                                }
                                _ => false,
                            },
                            "document" => ["data", "url", "text"]
                                .iter()
                                .any(|field| !string(&block["source"], field).trim().is_empty()),
                            _ => false,
                        })
                    }));
        if let Some(parent) = child
            && fresh_assistant_output
        {
            step.events.push(Event::Subagent {
                id: parent.into(),
                kind: String::new(),
                description: String::new(),
                status: self
                    .unconfirmed_agents
                    .remove(parent)
                    .then_some(ToolStatus::Running),
                background: None,
                model: None,
                waiting: Some(false),
                detail: Some(String::new()),
            });
        }
        if child.is_none()
            && fresh_assistant_output
            && frame["isSynthetic"] != true
            && let Some(id) = frame["message"]["id"].as_str().filter(|id| !id.is_empty())
            // The saved transcript already identified this root message
            // before the live connection saw the completed carrier.
            && self.pending_tail_base(id).is_none()
        {
            // A provider may deliver a complete answer without partial events.
            let was_busy = self.activity.is_busy();
            self.confirm_root_message(frame, id, step);
            if !was_busy && self.activity.is_busy() {
                self.status(true, WORKING, step);
            }
        }
        let notification = matches!(
            content,
            MessageContent::Visible {
                content: VisibleContent::Deliveries(_),
                ..
            }
        )
        .then(|| recorded_notification(frame))
        .flatten();
        let heads = notification
            .as_deref()
            .map(notification_heads)
            .unwrap_or_default();
        if let MessageContent::Visible {
            content: VisibleContent::Deliveries(delivered),
            ..
        } = &mut content
        {
            for (delivery, head) in delivered.iter_mut().zip(&heads) {
                self.command_delivery(
                    delivery,
                    &notification_field(head, "tool-use-id").unwrap_or_default(),
                    &notification_field(head, "status").unwrap_or_default(),
                    &notification_field(head, "summary").unwrap_or_default(),
                );
            }
        }
        if fresh_live_carrier && role == Role::User && child.is_none() && !model_only(frame) {
            self.settle_live_notifications(frame, step);
        }
        let (content, context) = match content {
            MessageContent::Hidden => {
                self.track_carrier(carrier, Vec::new(), child);
                return;
            }
            MessageContent::Skill { directory, body } => {
                self.skill_loaded(frame, child, directory, body, step);
                if let Some(parent) = child {
                    route_subagent_events(&mut step.events, event_start, parent);
                }
                self.track_carrier(carrier, Vec::new(), child);
                return;
            }
            MessageContent::Visible { content, context } => (content, context),
            MessageContent::Stop => unreachable!(),
        };
        // The transcript names its compaction summary; the wire folds that
        // flag away, so there the summary is the context that follows a
        // compaction boundary.
        let compaction = context
            && (frame["isCompactSummary"].as_bool() == Some(true)
                || (!history && child.is_none() && self.compaction_summary_due));
        if !history && child.is_none() {
            self.compaction_summary_due = false;
        }
        let context_item = if compaction {
            compaction_item
        } else {
            context_item
        };
        let content_role = if context { Role::System } else { role };
        let message = &frame["message"];
        let id = message["id"].as_str().unwrap_or(carrier);
        if let VisibleContent::Deliveries(delivered) = content {
            let replay = !history
                && child.is_none()
                && frame["isReplay"] == true
                && string(&frame["origin"], "kind") == "task-notification";
            for (index, mut content) in delivered.into_iter().enumerate() {
                let item_id = format!("{id}:{index}");
                if replay
                    && let Some(head) = heads.get(index)
                    && let ItemContent::Delivery { sender, .. } = &content
                    && !sender.is_empty()
                    && matches!(notification_tasks(head).as_slice(), [task] if task == sender)
                    && let Some(status) = task_notice(head).and_then(TaskNotice::report_status)
                {
                    let show = if status == ToolStatus::Waiting && !fresh_live_carrier {
                        // A paired-off replay must stay hidden if Claude
                        // sends its carrier again.
                        self.carrier_items
                            .get(carrier)
                            .is_none_or(|items| items.contains(&item_id))
                    } else {
                        self.show_task_ending(
                            sender,
                            status,
                            string(&frame["origin"], "runId"),
                            &notification_field(head, "tool-use-id").unwrap_or_default(),
                            TaskNotificationSource::Replay,
                            fresh_live_carrier,
                        )
                    };
                    if !show {
                        continue;
                    }
                }
                self.deduplicate(&mut content);
                step.events.push(Event::Item(Item {
                    id: item_id,
                    role,
                    content,
                    started_at: None,
                    at: None,
                }));
            }
        } else if let VisibleContent::Text(content) = content {
            let local = (!context && role == Role::User)
                .then(|| local_command_output(content))
                .flatten();
            // A command that printed nothing, such as `/clear`, leaves no note.
            let item = if local.as_deref() == Some("") {
                None
            } else if context {
                Some(context_item(format!("{id}:0"), content.into()))
            } else if let Some(output) = local {
                Some(text_item(format!("{id}:0"), Role::System, output, false))
            } else {
                Some(text_item(
                    format!("{id}:0"),
                    role,
                    if role == Role::User {
                        slash_command_prompt(content).unwrap_or_else(|| content.into())
                    } else {
                        content.into()
                    },
                    false,
                ))
            };
            step.events.extend(item.map(Event::Item));
        } else if let VisibleContent::Blocks {
            values: content,
            tools,
        } = content
        {
            let message_key = ScopedId::new(child, id);
            let recovered_base = self.recovered_tail_base(carrier);
            let base = frame["_cagents_block_base"]
                .as_u64()
                .map(|v| v as usize)
                .or(recovered_base)
                .or_else(|| self.carrier_offsets.get(carrier).copied())
                .unwrap_or_else(|| {
                    let pending = (!history && child.is_none())
                        .then(|| self.pending_tail_base(id))
                        .flatten();
                    pending
                        .max(self.message_offsets.get(&message_key).copied())
                        .unwrap_or(0)
                });
            // Carrier offsets age out with `carrier_order`. A message's carriers
            // arrive together, so evicting the message first seen longest ago
            // leaves any message still arriving with its offset.
            if !self.carrier_offsets.contains_key(carrier) {
                self.carrier_offsets.insert(carrier.into(), base);
                let mut end = base + content.len();
                if (indexed.is_some() || recovered_base.is_some())
                    && let Some(current) = self.message_offsets.get(&message_key)
                {
                    end = end.max(*current);
                }
                if self
                    .message_offsets
                    .insert(message_key.clone(), end)
                    .is_none()
                {
                    self.message_order.push_back(message_key.clone());
                }
                while self.message_order.len() > 2048 {
                    if let Some(old) = self.message_order.pop_front() {
                        self.message_offsets.remove(&old);
                    }
                }
            }
            let mut synthetic = std::collections::HashSet::new();
            let mut references = std::collections::HashMap::new();
            let mut unverified = std::collections::HashMap::new();
            if role == Role::User {
                for (index, pair) in content.windows(2).enumerate() {
                    let marker = string(&pair[0], "text");
                    // A stored image too large to go inline went by its path.
                    let source = match string(&pair[1], "type") {
                        "image" => match image_content(&pair[1]) {
                            ItemContent::Image { path, .. } => Some(path),
                            _ => None,
                        },
                        "text" => super::file_references::path(string(&pair[1], "text")),
                        _ => None,
                    };
                    if string(&pair[0], "type") == "text"
                        && let Some(path) = source
                        && super::image_references::claims(marker, &path)
                    {
                        if let Some(reference) = super::image_references::restore(marker, &path) {
                            synthetic.insert(index);
                            references.insert(index + 1, reference);
                        } else if !path.starts_with("data:image/") {
                            // A structured owned-image claim cannot authorize
                            // a coincident local path after receipt failure.
                            // Self-contained actual inline pixels remain safe.
                            unverified.insert(
                                index + 1,
                                super::image_references::unverified(marker, &path),
                            );
                        }
                    }
                }
            }
            let mut tools = tools.into_iter();
            for (index, block) in content.iter().enumerate() {
                if synthetic.contains(&index) {
                    continue;
                }
                let reference = references.get(&index).cloned();
                let unavailable = unverified.get(&index);
                let stopped = indexed.is_some_and(|record| record.stopped_tools.contains(&index));
                let position = index;
                let index = self
                    .streams
                    .items(child.unwrap_or(""), id)
                    .filter(|(index, item)| {
                        *index >= base as u64
                            && match (&item.content, string(block, "type")) {
                                (
                                    ItemContent::Text {
                                        text,
                                        thinking: false,
                                        ..
                                    },
                                    "text",
                                ) => text == string(block, "text"),
                                (
                                    ItemContent::Text {
                                        text,
                                        thinking: true,
                                        ..
                                    },
                                    "thinking",
                                ) => text == string(block, "thinking"),
                                (
                                    ItemContent::Command { .. }
                                    | ItemContent::Changes { .. }
                                    | ItemContent::WebSearch { .. }
                                    | ItemContent::Tool { .. },
                                    "tool_use" | "server_tool_use",
                                ) => item.id == string(block, "id"),
                                _ => false,
                            }
                    })
                    .map(|(index, _)| index as usize)
                    .min()
                    .unwrap_or(base + index);
                let block_type = string(block, "type");
                match block_type {
                    "" => self.warn_unknown("content", "<untyped>"),
                    "text" | "thinking" | "redacted_thinking" => {
                        let text = match block_type {
                            "redacted_thinking" => "[Redacted thinking]",
                            "thinking" => string(block, "thinking"),
                            _ => string(block, "text"),
                        };
                        // Prose between tool calls that the server sends as a
                        // thinking block. A streamed block started out as
                        // thinking; this item, under the same id, replaces it.
                        let narration = role == Role::Assistant
                            && !context
                            && narration::is_narration(frame, position, block);
                        let thinking = block_type != "text" && !narration;
                        // A reader's prompt from another Claude client can
                        // carry the client's notes to the model as blocks
                        // of their own, and a fork's first turn its setup.
                        if !context && !thinking && role == Role::User && model_only_note(text) {
                            continue;
                        }
                        // A file handed over by its path is the attachment
                        // the reader sent, not words they wrote.
                        if !context
                            && block_type == "text"
                            && role == Role::User
                            && let Some(path) = super::file_references::path(text)
                        {
                            let path = if unavailable.is_some() {
                                String::new()
                            } else {
                                path
                            };
                            let mut item = super::file_references::item(
                                format!("{id}:{index}"),
                                path,
                                reference,
                            );
                            if let (Some(reason), ItemContent::Image { description, .. }) =
                                (unavailable, &mut item.content)
                            {
                                description.clone_from(reason);
                            }
                            step.events.push(Event::Item(item));
                            continue;
                        }
                        let local = (!context && !thinking && role == Role::User)
                            .then(|| local_command_output(text))
                            .flatten();
                        if local.as_deref() == Some("") {
                            continue;
                        }
                        step.events.push(Event::Item(if context {
                            context_item(format!("{id}:{index}"), text.into())
                        } else if let Some(output) = local {
                            text_item(format!("{id}:{index}"), Role::System, output, false)
                        } else if narration {
                            commentary_item(format!("{id}:{index}"), text.into())
                        } else {
                            text_item(format!("{id}:{index}"), role, text.into(), thinking)
                        }));
                    }
                    "tool_use" | "server_tool_use" => {
                        let Some(PreparedTool::Call { id: tool_id, call }) = tools.next() else {
                            unreachable!("tool calls are prepared in content order")
                        };
                        let tool_id = tool_id.to_owned();
                        let PreparedToolCall {
                            name,
                            input,
                            cache_input,
                        } = call;
                        // The call is whole now, however its stream ends.
                        self.streams.carried(child.unwrap_or(""), &tool_id);
                        let item = Item {
                            id: tool_id.clone(),
                            role: Role::Assistant,
                            content: tool_content(name, input, &self.cwd),
                            started_at: None,
                            at: None,
                        };
                        // A replayed background command whose acknowledgement
                        // the history lacks still ended as its recorded
                        // notification says; the acknowledgement, when it
                        // follows, settles it the same way.
                        let mut item = item;
                        if history
                            && block["input"]["run_in_background"].as_bool() == Some(true)
                            && matches!(item.content, ItemContent::Command { .. })
                            && let Some(outcome) = self.history_outcomes.get(&tool_id)
                        {
                            outcome.settle(&mut item.content);
                        }
                        if let Some(status @ ToolStatus::Running) = item.content.status_mut() {
                            if indexed.is_some_and(|record| {
                                record.unavailable_results.contains(&position)
                            }) {
                                *status = ToolStatus::Ended;
                            } else if stopped {
                                *status = ToolStatus::Stopped;
                            }
                        }
                        // Replayed assistant envelopes must not reset a completed tool result.
                        if !Self::completed_tool(&self.tools, child, &item.id) {
                            if cache_input {
                                self.remember_tool_input(child, &tool_id, input);
                            }
                            let agent = matches!(&item.content, ItemContent::Tool { name, .. } if name == "Agent");
                            if agent {
                                global_task_removals
                                    .extend(self.task_rows_for_agent(child, &tool_id));
                                let background = child.is_none().then(|| {
                                    block["input"]["run_in_background"].as_bool() == Some(true)
                                });
                                if background == Some(true) {
                                    self.background_agents.insert(tool_id.clone());
                                }
                                let input = &block["input"];
                                let kind = agent_label(
                                    string(input, "name"),
                                    string(input, "description"),
                                    string(input, "subagent_type"),
                                );
                                if !kind.is_empty() {
                                    self.labelled_agents.insert(tool_id.clone());
                                }
                                step.events.push(Event::Subagent {
                                    model: block["input"]["model"].as_str().map(str::to_owned),
                                    waiting: None,
                                    detail: None,
                                    id: tool_id.clone(),
                                    kind: kind.into(),
                                    description: string(&block["input"], "description").into(),
                                    status: item.content.status(),
                                    background,
                                });
                            }
                            if matches!(item.content, ItemContent::Changes { .. }) {
                                self.edit_tools
                                    .insert(ScopedId::new(child, &tool_id), name.into());
                            }
                            // The conversation's own to-do list is its plan;
                            // a subagent's is its own and not the
                            // conversation's. Its result says whether the
                            // call changed it.
                            if child.is_none()
                                && let Some(call) = PlanCall::of(name, input)
                            {
                                if self.plan_calls.len() >= MAX_TOOLS {
                                    self.plan_calls.clear();
                                }
                                self.plan_calls.insert(tool_id.clone(), call);
                            }
                            if name == "Skill" {
                                let call = ScopedId::new(child, &tool_id);
                                if self.loaded_skills.contains(&call) {
                                    // A repeated call keeps what it loaded.
                                    let Some(ItemContent::Tool { output: loaded, .. }) =
                                        self.tool_item(&call).map(|known| known.content)
                                    else {
                                        // The instructions are already in the transcript.
                                        if let Some(status) =
                                            self.tools.get(&call).and_then(|tool| tool.status)
                                        {
                                            step.events.push(call.settlement(status, None, None));
                                        }
                                        continue;
                                    };
                                    if let ItemContent::Tool { output, .. } = &mut item.content {
                                        *output = loaded;
                                    }
                                } else {
                                    self.skill_loads.retain(|(known, _)| known != &call);
                                    self.skill_loads
                                        .push_back((call, string(&block["input"], "skill").into()));
                                    while self.skill_loads.len() > MAX_SKILL_LOADS {
                                        self.skill_loads.pop_front();
                                    }
                                }
                            }
                            self.tool(child, &item);
                            if child.is_none()
                                && agent
                                && item.content.status() == Some(ToolStatus::Running)
                            {
                                retired_agents.extend(self.retain_agent_call(&tool_id));
                            }
                            step.events.push(Event::Item(item));
                        } else if history {
                            // Keep the original call position as an overlap
                            // anchor without changing its confirmed outcome.
                            if let Some(completed) = self.tool_item(&ScopedId::new(child, &tool_id))
                            {
                                step.events.push(Event::Item(completed));
                            }
                        }
                    }
                    "tool_result" => {
                        let Some(PreparedTool::Result { id: tool_id, call }) = tools.next() else {
                            unreachable!("tool results are prepared in content order")
                        };
                        let tool_id = tool_id.to_owned();
                        let key = ScopedId::new(child, &tool_id);
                        let previous = self.tool_item(&key);
                        let failed = block["is_error"].as_bool() == Some(true);
                        // The structured result is the frame's, so it is
                        // this block's only when the frame has no other.
                        let structured = if content.len() == 1 {
                            structured_result(frame)
                        } else {
                            &Value::Null
                        };
                        // A call that changed the conversation's plan
                        // publishes it once it succeeds; a refused or
                        // failed one changed nothing.
                        if child.is_none() {
                            let plan_call = self.plan_calls.remove(&tool_id).or_else(|| {
                                call.as_ref()
                                    .and_then(|call| PlanCall::of(call.name, call.input))
                            });
                            if let Some(plan_call) = plan_call.filter(|_| !failed)
                                && let Some(steps) = self.plan_tasks.apply(
                                    plan_call,
                                    structured,
                                    &content_text(&block["content"]),
                                )
                            {
                                step.events.push(Event::Plan { steps });
                            }
                        }
                        let kind = self.tools.get(&key).map(|tool| tool.kind);
                        let needs_call = previous.is_none() || kind == Some(ToolKind::Placeholder);
                        let recovered = if needs_call {
                            if let Some(PreparedToolCall {
                                name,
                                input,
                                cache_input,
                            }) = call
                            {
                                if cache_input {
                                    self.remember_tool_input(child, &tool_id, input);
                                }
                                let content = tool_content(name, input, &self.cwd);
                                if matches!(&content, ItemContent::Changes { .. }) {
                                    self.edit_tools
                                        .insert(ScopedId::new(child, &tool_id), name.into());
                                }
                                Some(content)
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        let keep_instructions =
                            previous.is_none() && !failed && self.loaded_skills.contains(&key);
                        let patch_only = keep_instructions
                            || (previous.is_none() && recovered.is_none() && kind.is_some());
                        let recovered = recovered.map(|content| Item {
                            id: tool_id.clone(),
                            role: Role::Assistant,
                            content,
                            started_at: None,
                            at: None,
                        });
                        let mut item = recovered.or(previous).unwrap_or_else(|| {
                            let content = match kind {
                                Some(ToolKind::Command(action)) => {
                                    let command = if action == CommandAction::Read {
                                        self.tool_inputs
                                            .get(&key)
                                            .and_then(|input| {
                                                serde_json::from_str::<Value>(input).ok()
                                            })
                                            .map(|input| string(&input, "file_path").to_owned())
                                            .unwrap_or_default()
                                    } else {
                                        String::new()
                                    };
                                    command_content(String::new(), command, String::new(), action)
                                }
                                Some(ToolKind::Changes) => ItemContent::Changes {
                                    changes: Vec::new(),
                                    status: ToolStatus::Running,
                                },
                                kind => ItemContent::Tool {
                                    name: match kind {
                                        Some(ToolKind::Agent) => "Agent",
                                        Some(ToolKind::SendMessage) => "SendMessage",
                                        _ => "Tool",
                                    }
                                    .into(),
                                    input: String::new(),
                                    output: String::new(),
                                    status: ToolStatus::Running,
                                },
                            };
                            Item {
                                id: tool_id.clone(),
                                role: Role::Assistant,
                                content,
                                started_at: None,
                                at: None,
                            }
                        });
                        // A skill's instructions can arrive before the
                        // result that only says it is launching.
                        let instructions = self
                            .loaded_skills
                            .contains(&ScopedId::new(child, &tool_id))
                            .then(|| match &item.content {
                                ItemContent::Tool { output, .. } => output.clone(),
                                _ => String::new(),
                            });
                        let text = content_text(&block["content"]);
                        let proposed = matches!(
                            &item.content,
                            ItemContent::Tool { name, .. } if name == plan::TOOL
                        )
                        .then(|| text.clone());
                        // A plan already settled keeps its answer when its
                        // result is read again, after what this session
                        // asked may be forgotten.
                        let answered = proposed
                            .is_some()
                            .then(|| plan::answered(&item.content))
                            .flatten();
                        // Claude Code's permission check blocked the call,
                        // by its advisory or by its result's wording. A stop
                        // is worded as the person declining a call, never as
                        // the check blocking it.
                        let blocked = self.blocked_calls.contains(&key)
                            || self.history_blocked_calls.contains(&key)
                            || blocked_by_permissions(&text);
                        apply_result(
                            &mut item.content,
                            text,
                            failed,
                            blocked,
                            self.edit_tools
                                .get(&ScopedId::new(child, &tool_id))
                                .map(String::as_str),
                            self.tool_inputs
                                .get(&ScopedId::new(child, &tool_id))
                                .map(String::as_str),
                            structured,
                        );
                        if stopped
                            && let Some(status @ ToolStatus::Denied) = item.content.status_mut()
                        {
                            *status = ToolStatus::Stopped;
                        }
                        plan::entered(&mut item.content, structured);
                        if let Some(text) = proposed {
                            plan::settle(
                                &mut item.content,
                                &text,
                                structured,
                                self.proposals.iter().find(|known| known.call == tool_id),
                            );
                        }
                        if let Some(answered) = answered {
                            item.content = answered;
                        }
                        if let (
                            Some(instructions),
                            ItemContent::Tool {
                                output,
                                status: ToolStatus::Succeeded,
                                ..
                            },
                        ) = (instructions, &mut item.content)
                        {
                            *output = instructions;
                        }
                        // Instructions follow the result of the skill that
                        // just launched, and a skill that did not launch
                        // loads nothing.
                        let call = ScopedId::new(child, &tool_id);
                        if let Some(index) = self
                            .skill_loads
                            .iter()
                            .position(|(known, _)| *known == call)
                            && let Some(load) = self.skill_loads.remove(index)
                            && matches!(
                                item.content.status(),
                                Some(ToolStatus::Running | ToolStatus::Succeeded)
                            )
                        {
                            self.skill_loads.push_back(load);
                        }
                        let background_settled =
                            if let Some(task) = structured["backgroundTaskId"].as_str() {
                                self.foreground_tasks.retain(|known| known != task);
                                let settled =
                                    self.background_launch(&tool_id, history, &mut item.content);
                                if item.content.status() == Some(ToolStatus::Running) {
                                    self.launched(ScopedId::new(child, &tool_id));
                                    self.command_task_call(task, &tool_id);
                                }
                                settled
                            } else {
                                false
                            };
                        if matches!(&item.content, ItemContent::Tool { name, .. } if name == "Agent")
                        {
                            // A nested agent's progress never reaches this
                            // conversation, so only its launch is known.
                            let launched = child.is_none() && async_launch(frame);
                            let ended = self.ended_agent(&tool_id);
                            if launched && ended.is_none() {
                                self.background_agents.insert(tool_id.clone());
                            }
                            let background = self.background_agents.contains(&tool_id);
                            let status = if let Some(ended) =
                                ended.filter(|ended| launched || *ended == ToolStatus::Stopped)
                            {
                                ended
                            } else if background
                                && item.content.status() == Some(ToolStatus::Succeeded)
                            {
                                ToolStatus::Running
                            } else {
                                item.content.status().unwrap_or(ToolStatus::Running)
                            };
                            step.events.push(Event::Subagent {
                                model: None,
                                waiting: None,
                                detail: (status == ToolStatus::Failed).then(|| {
                                    if let ItemContent::Tool { output, .. } = &item.content {
                                        bounded_failure_detail([output.as_str()])
                                    } else {
                                        "The agent failed without reporting a reason".into()
                                    }
                                }),
                                id: tool_id.clone(),
                                kind: String::new(),
                                description: String::new(),
                                status: Some(status),
                                // Claude Code may move an agent it started in
                                // the foreground there unasked.
                                background: background.then_some(true),
                            });
                            if let ItemContent::Tool { output, .. } = &item.content
                                && let Some(address) = agent_address(structured, output)
                            {
                                if !history
                                    && child.is_none()
                                    && let Some(previous) = self.agent_call(&address, &tool_id)
                                {
                                    step.events.push(subagent_status(
                                        previous,
                                        ToolStatus::Ended,
                                        Some("Superseded by a later run of this agent"),
                                        false,
                                    ));
                                }
                                if self.addressed_agents.insert(tool_id.clone()) {
                                    step.events.push(Event::AgentAddress(AgentAddress {
                                        address,
                                        subagent: tool_id.clone(),
                                    }));
                                }
                            }
                        }
                        if let Some(content) = block["content"].as_array() {
                            // The picture a Read returned is the file it read,
                            // and is named for it.
                            let read = match &item.content {
                                ItemContent::Command {
                                    action: CommandAction::Read,
                                    command,
                                    ..
                                } => Path::new(command)
                                    .file_name()
                                    .map(|name| name.to_string_lossy().into_owned()),
                                _ => None,
                            };
                            for (index, attachment) in content
                                .iter()
                                .enumerate()
                                .filter(|(_, value)| string(value, "type") == "image")
                            {
                                let mut image = image_content(attachment);
                                if let (ItemContent::Image { description, .. }, Some(name)) =
                                    (&mut image, &read)
                                {
                                    description.clone_from(name);
                                }
                                step.events.push(Event::Item(Item {
                                    id: format!("{}:image:{index}", item.id),
                                    role: Role::Assistant,
                                    content: image,
                                    started_at: None,
                                    at: None,
                                }));
                            }
                        }
                        if track_refusals
                            && !blocked
                            && item.content.status() == Some(ToolStatus::Denied)
                        {
                            self.refused_calls.push(ScopedId::new(child, &item.id));
                        }
                        if patch_only {
                            use chat::ToolSettlementDetail as Detail;
                            let status = item.content.status().unwrap_or(ToolStatus::Succeeded);
                            let exit_code = match &item.content {
                                ItemContent::Command { exit_code, .. } => *exit_code,
                                _ => None,
                            };
                            let detail = if keep_instructions || (!history && !fresh_live_carrier) {
                                None
                            } else {
                                match item.content {
                                    ItemContent::Tool { name, output, .. }
                                        if kind == Some(ToolKind::Changes) =>
                                    {
                                        Some(Detail::EditFailed {
                                            name,
                                            input: self.tool_inputs.get(&key).cloned(),
                                            output,
                                        })
                                    }
                                    ItemContent::Changes { .. } => {
                                        let (updated, diff) =
                                            super::claude_edits::applied_detail(structured);
                                        (updated || diff.is_some())
                                            .then_some(Detail::EditApplied { updated, diff })
                                    }
                                    ItemContent::Command { output, .. } if background_settled => {
                                        // A late acknowledgement must preserve any result
                                        // already projected, even if its summary no longer
                                        // fits in this adapter's optional cache.
                                        Some(Detail::CommandSummary(output))
                                    }
                                    ItemContent::Command { output, .. }
                                    | ItemContent::Tool { output, .. } => {
                                        Some(Detail::Output(output))
                                    }
                                    _ => None,
                                }
                            };
                            if let Some(tool) = self.tools.get_mut(&key) {
                                tool.status = Some(status);
                                if matches!(
                                    detail,
                                    Some(Detail::EditFailed { .. } | Detail::EditApplied { .. })
                                ) {
                                    self.tool_bodies.remove(std::mem::replace(
                                        &mut tool.body,
                                        Body::Unavailable,
                                    ));
                                    if matches!(detail, Some(Detail::EditFailed { .. })) {
                                        tool.kind = ToolKind::Tool;
                                    }
                                }
                            }
                            step.events
                                .push(key.settlement_with(status, exit_code, detail));
                        } else {
                            self.tool(child, &item);
                            step.events.push(Event::Item(item));
                        }
                    }
                    "image" => step.events.push(Event::Item(Item {
                        id: format!("{id}:{index}"),
                        role: content_role,
                        content: match image_content(block) {
                            ItemContent::Image {
                                path, description, ..
                            } => ItemContent::Image {
                                path: if unavailable.is_some() {
                                    String::new()
                                } else {
                                    path
                                },
                                description: unavailable.cloned().unwrap_or_else(|| {
                                    reference
                                        .as_ref()
                                        .map(|reference| reference.label())
                                        .unwrap_or(description)
                                }),
                                reference,
                            },
                            content => content,
                        },
                        started_at: None,
                        at: None,
                    })),
                    // A document cagents put inline is titled with its
                    // path, so its chip opens the file like one sent by path.
                    "document" => step.events.push(Event::Item(match string(block, "title") {
                        title if title.starts_with('/') => {
                            let mut item = super::file_references::item(
                                format!("{id}:{index}"),
                                title.to_owned(),
                                None,
                            );
                            item.role = content_role;
                            item
                        }
                        title => Item {
                            id: format!("{id}:{index}"),
                            role: content_role,
                            content: ItemContent::Image {
                                reference: None,
                                path: String::new(),
                                description: format!("Claude document: {title}"),
                            },
                            started_at: None,
                            at: None,
                        },
                    })),
                    other => {
                        self.warn_unknown("content", other);
                        if !history && child.is_none() && role == Role::Assistant {
                            self.turn_unsupported_content = true;
                        }
                    }
                }
            }
        }
        if role == Role::Assistant {
            if !history
                && child.is_none()
                && step.events[event_start..]
                    .iter()
                    .any(|event| matches!(event, Event::Item(_)))
            {
                self.turn_visible_content = true;
            }
            if frame["error"].as_str().is_some() {
                for event in &mut step.events[event_start..] {
                    if let Event::Item(item) = event {
                        chat::failure::mark_provider_error(Provider::Claude, item);
                    }
                }
            }
            if child.is_none() && frame["context_usage"].is_object() {
                self.context_report(&frame["context_usage"]);
                step.events.push(Event::Usage(self.usage.clone()));
            }
            if let Some(error) = frame["error"].as_str() {
                step.events.push(Event::Error {
                    message: chat::failure::claude_error_report(
                        error,
                        &content_text(&message["content"]),
                    ),
                    fatal: false,
                });
            }
            if child.is_none() {
                if !history && let Some(model) = message["model"].as_str() {
                    self.observe_context_model(model, step);
                }
                self.update_usage(&message["usage"], step);
            }
        }
        let ids = step.events[event_start..]
            .iter()
            .filter_map(|event| match event {
                Event::Item(item) => Some(item.id.clone()),
                Event::ToolSettlement { parent, id, .. } if parent.as_deref() == child => {
                    Some(id.clone())
                }
                _ => None,
            })
            .collect();
        if let Some(parent) = child {
            step.events.push(Event::Subagent {
                model: None,
                waiting: None,
                detail: None,
                id: parent.into(),
                // The Agent call's label, once published, outranks what a
                // child's frame may carry; an empty kind leaves it in place.
                kind: if self.labelled_agents.contains(parent) {
                    String::new()
                } else {
                    agent_label(
                        "",
                        string(frame, "task_description"),
                        string(frame, "subagent_type"),
                    )
                    .into()
                },
                description: string(frame, "task_description").into(),
                status: None,
                background: None,
            });
            route_subagent_events(&mut step.events, event_start, parent);
        }
        self.track_carrier(carrier, ids, child);
        // Retracting the new call must not retract the older call whose
        // slot it took. Retire both rows outside the carrier's own items.
        for call in retired_agents {
            step.events.push(subagent_status(
                call.id.clone(),
                ToolStatus::Ended,
                None,
                false,
            ));
            step.events
                .push(call.settlement(ToolStatus::Ended, None, None));
        }
        // System task rows belong to the main transcript even if the Agent
        // tool arrives in a nested transcript. Emit their removals only after
        // routing that tool's own events to its parent agent.
        if !global_task_removals.is_empty() {
            step.events.push(Event::ItemsRemoved {
                ids: global_task_removals,
            });
        }
    }
    /// Enrich a notification with the original Bash description and command,
    /// when its unambiguous tool-use identity still names that call.
    fn command_delivery(
        &self,
        delivery: &mut ItemContent,
        tool: &str,
        status: &str,
        summary: &str,
    ) {
        let Some(key) = self.task_call(tool) else {
            return;
        };
        let Some(tool) = self
            .tools
            .get(&key)
            .or_else(|| self.evicted_launches.get(&key))
            .filter(|tool| tool.kind == ToolKind::Command(CommandAction::Run))
        else {
            return;
        };
        let Some(Item {
            content:
                ItemContent::Command {
                    label,
                    command,
                    action: CommandAction::Run,
                    ..
                },
            ..
        }) = tool.load(&self.tool_bodies)
        else {
            return;
        };
        let Some((heading, detail)) = command_notification(summary, status, &label, &command, true)
        else {
            return;
        };
        if let ItemContent::Delivery {
            kind: DeliveryKind::Notice,
            summary,
            body,
            ..
        } = delivery
        {
            *summary = heading;
            *body = detail;
        }
    }

    /// The one call, in any transcript, a task's `tool_use_id` names, unless
    /// that call starts or resumes a subagent. An Agent's task is its
    /// subagent, and a resumed agent's task names the `SendMessage` that
    /// resumed it: both report on the agent, not on work the call started.
    ///
    /// A background command the tool cache let go of while it ran is still
    /// its call.
    fn task_call(&self, tool: &str) -> Option<ScopedId> {
        let mut calls = self
            .tools
            .iter()
            .chain(&self.evicted_launches)
            .filter(|(key, _)| key.id == tool);
        let (call, tool) = calls.next()?;
        (calls.next().is_none() && !matches!(tool.kind, ToolKind::Agent | ToolKind::SendMessage))
            .then(|| call.clone())
    }

    /// A shell command Claude Code moved to the background is acknowledged
    /// at once, with the task's ID and the file its output goes to, which are
    /// the model's to use. The command has not finished: it runs until its
    /// task's notification settles it, which a replayed history may already
    /// hold.
    ///
    /// Returns whether a prior completion already settled the command.
    fn background_launch(&self, tool: &str, history: bool, content: &mut ItemContent) -> bool {
        let ItemContent::Command {
            output,
            status: status @ ToolStatus::Succeeded,
            action: CommandAction::Run,
            ..
        } = content
        else {
            return false;
        };
        output.clear();
        *status = ToolStatus::Running;
        let outcome = self
            .task_outcomes
            .iter()
            .find(|(call, _)| call == tool)
            .map(|(_, outcome)| TaskOutcome {
                status: outcome.status,
                exit_code: outcome.exit_code,
                summary: self.tool_bodies.load(&outcome.summary).unwrap_or_default(),
            });
        match outcome.as_ref().or_else(|| self.history_outcomes.get(tool)) {
            Some(outcome) => {
                outcome.settle(content);
                true
            }
            // A history that never recorded the outcome cannot be waited on:
            // the Claude Code process that ran the command ended, and its
            // background commands with it. How the command went is unknown,
            // so it is not shown as having succeeded.
            None if history => {
                *status = ToolStatus::Stopped;
                output.push_str(UNRECORDED_BACKGROUND_RESULT);
                false
            }
            None => false,
        }
    }

    /// Settle the call a background task's notification names, wherever it
    /// is shown, and keep the outcome for a launch acknowledgement still to
    /// come.
    fn settle_task_call(&mut self, tool: &str, outcome: TaskOutcome, step: &mut Step) {
        self.remember_outcome(tool, &outcome);
        let Some(key) = self.task_call(tool) else {
            return;
        };
        let item = self
            .tools
            .get(&key)
            .or_else(|| self.evicted_launches.get(&key))
            .and_then(|tool| tool.load(&self.tool_bodies));
        self.launches.retain(|known| known != &key);
        self.forget_evicted_launch(&key);
        let Some(mut item) = item else {
            if let Some(tool) = self.tools.get_mut(&key) {
                tool.status = Some(outcome.status);
            }
            step.events.push(key.settlement_with(
                outcome.status,
                outcome.exit_code,
                Some(chat::ToolSettlementDetail::CommandSummary(outcome.summary)),
            ));
            return;
        };
        let before = item.content.clone();
        outcome.settle(&mut item.content);
        if item.content == before {
            return;
        }
        self.tool(key.parent.as_deref(), &item);
        step.events.push(match key.parent {
            Some(parent) => Event::SubagentItem { id: parent, item },
            None => Event::Item(item),
        });
    }

    /// Remember which call a background shell task belongs to.
    fn command_task_call(&mut self, task: &str, tool: &str) {
        self.command_task_calls.retain(|(known, _)| known != task);
        self.command_task_calls
            .push_back((task.to_owned(), tool.to_owned()));
        if self.command_task_calls.len() > MAX_TOOLS {
            self.command_task_calls.pop_front();
        }
    }

    /// Claude Code's level signal: every live background task, replacing the
    /// last set. The edge frames that start and end a task can go missing,
    /// so a task leaving the level is what says it stopped running.
    ///
    /// An agent that leaves it while background work it started is still in
    /// it has paused on that work, even when its notification only said it
    /// completed. One that leaves with none, still shown as running, ended
    /// without a notice reaching this conversation; how it went is unknown.
    /// So is how a command went that leaves it before its notice arrives.
    /// A notice that arrives later still says.
    fn background_level(&mut self, frame: &Value, step: &mut Step) {
        let Some(tasks) = frame["tasks"].as_array() else {
            return;
        };
        let live = tasks
            .iter()
            .filter_map(|task| task["task_id"].as_str())
            .map(str::to_owned)
            .collect::<HashSet<_>>();
        // A task that is not activity, such as a watcher, keeps nothing waiting.
        let launchers = tasks
            .iter()
            .filter(|task| task["ambient"].as_bool() != Some(true))
            .filter_map(|task| task["parent_task_id"].as_str())
            .collect::<HashSet<_>>();
        let Some(previous) = self.background_level.replace(live.clone()) else {
            return;
        };
        let mut left = previous.difference(&live).cloned().collect::<Vec<_>>();
        left.sort();
        for task in left {
            match self.task_agent(&task, None, false) {
                Ok(Some(owner)) => {
                    let ended = self.ended_agent(&owner);
                    let waiting = self.waiting_agents.contains(&owner);
                    if launchers.contains(task.as_str()) {
                        if !waiting
                            && !matches!(ended, Some(ToolStatus::Stopped | ToolStatus::Failed))
                        {
                            self.update_task_agent(
                                &task,
                                Some(&owner),
                                false,
                                Some(ToolStatus::Waiting),
                                ToolStatus::Waiting,
                                Some(WAITING_ON_BACKGROUND),
                                step,
                            );
                        }
                    } else if ended.is_none() && !waiting && self.background_agents.contains(&owner)
                    {
                        self.unreported_agents.retain(|known| known != &owner);
                        self.unreported_agents.push_back(owner.clone());
                        if self.unreported_agents.len() > MAX_TOOLS {
                            self.unreported_agents.pop_front();
                        }
                        self.update_task_agent(
                            &task,
                            Some(&owner),
                            false,
                            Some(ToolStatus::Ended),
                            ToolStatus::Ended,
                            Some(ENDED_UNREPORTED),
                            step,
                        );
                    }
                }
                Ok(None) => {
                    let call = self
                        .command_task_calls
                        .iter()
                        .find(|(known, _)| known == &task)
                        .map(|(_, call)| call.clone());
                    if let Some(call) = call
                        && self.launches.iter().any(|launch| launch.id == call)
                    {
                        self.settle_task_call(&call, TaskOutcome::new(ToolStatus::Ended, ""), step);
                    }
                    self.tasks.retain(|running| running != &task);
                    self.task_ended(&task, ToolStatus::Ended);
                    self.foreground_tasks.retain(|known| known != &task);
                    let row = ScopedId::new(None, &format!("claude-task:{task}"));
                    if self.tools.get(&row).and_then(|item| item.status)
                        == Some(ToolStatus::Running)
                    {
                        self.settle_task_row(&task, ToolStatus::Ended, step);
                    }
                }
                Err(()) => {}
            }
        }
    }

    /// Keep how a task ended for a launch acknowledgement still to come.
    fn remember_outcome(&mut self, tool: &str, outcome: &TaskOutcome) {
        let previous = self.task_outcomes.iter().position(|(call, _)| call == tool);
        let summary = self.tool_bodies.save(
            &outcome.summary,
            outcome.summary.len(),
            previous.map(|index| &self.task_outcomes[index].1.summary),
        );
        let old = previous.and_then(|index| self.task_outcomes.remove(index));
        self.task_outcomes.push_back((
            tool.to_owned(),
            RememberedOutcome {
                status: outcome.status,
                exit_code: outcome.exit_code,
                summary,
            },
        ));
        if let Some((_, old)) = old.or_else(|| {
            (self.task_outcomes.len() > MAX_TOOLS)
                .then(|| self.task_outcomes.pop_front())
                .flatten()
        }) {
            self.tool_bodies.remove(old.summary);
        }
    }

    /// Remember what a frame from inside an agent, or a task's lifecycle,
    /// says runs nested, whatever depth that agent is at.
    fn observe_nested(&mut self, frame: &Value) {
        for (name, call) in spawning_calls(frame) {
            if name == "SendMessage" {
                self.nested_messages.insert(call);
            } else {
                self.nested_calls.insert(call);
            }
        }
        // An agent's task says how deep it was spawned; the lead's own
        // agents are at depth one.
        if string(frame, "subtype") == "task_started"
            && frame["spawn_depth"].as_u64().is_some_and(|depth| depth > 1)
        {
            self.nested_calls.insert(string(frame, "tool_use_id"));
        }
        // A helper resumed by message forwards its conversation under the
        // call that first started it, which this conversation may never have
        // seen: the worker started it before Claude Code restarted, or long
        // enough ago that the call has left the tool cache. Each forwarded
        // frame names the helper's task, which its resumed run's task_started
        // has already shown to be nested.
        if let Some(call) = frame["parent_tool_use_id"]
            .as_str()
            .filter(|call| !call.is_empty())
            && frame["agent_id"]
                .as_str()
                .is_some_and(|task| self.nested_tasks.contains(task))
        {
            self.nested_calls.insert(call);
        }
    }

    /// Whether a call started a conversation inside one of this
    /// conversation's agents, rather than one of its own.
    fn nested_call(&self, tool: &str) -> bool {
        !self.tools.contains_key(&ScopedId::new(None, tool))
            && (self.nested_calls.contains(tool) || self.nested_agent_tool(tool))
    }

    fn nested_agent_tool(&self, tool: &str) -> bool {
        !self.tools.contains_key(&ScopedId::new(None, tool))
            && self.tools.iter().any(|(key, item)| {
                key.id == tool && key.parent.is_some() && item.kind == ToolKind::Agent
            })
    }

    fn agent_tool(&self, tool: &str) -> bool {
        self.tools.contains_key(&ScopedId::new(None, tool))
            && self.unique_tool_kind(tool, ToolKind::Agent)
    }

    fn unique_tool_kind(&self, tool: &str, expected: ToolKind) -> bool {
        let mut candidates = self.tools.iter().filter(|(key, _)| key.id == tool);
        candidates
            .next()
            .is_some_and(|(_, item)| item.kind == expected)
            && candidates.next().is_none()
    }

    /// Notifications have no transcript scope. Resolve only one existing Agent,
    /// and never let a contradictory tool hint retarget a known task owner.
    fn task_agent(
        &self,
        task: &str,
        reported: Option<&str>,
        started: bool,
    ) -> Result<Option<String>, ()> {
        if reported.is_some_and(|tool| {
            self.nested_call(tool) && self.tools.keys().filter(|key| key.id == tool).count() <= 1
        }) {
            // An unscoped lifecycle notice for a helper of a worker cannot
            // promote that helper into a direct child of the lead. The helper
            // may have left the tool cache; a raw ID that more than one
            // transcript uses is ambiguous and resolves below.
            return Err(());
        }
        let launched = self
            .agent_calls
            .iter()
            .find(|(agent, _)| agent == task)
            .map(|(_, tool)| tool.as_str());
        let bindings = || {
            self.agent_task_calls
                .iter()
                .filter(|(_, known)| known == task)
        };
        let owner = launched
            .or_else(|| {
                bindings()
                    .find(|(tool, _)| self.agent_tool(tool))
                    .map(|(tool, _)| tool.as_str())
            })
            .or_else(|| bindings().next().map(|(tool, _)| tool.as_str()));
        if let Some(owner) = owner {
            if (self.tools.keys().any(|key| key.id == owner) && !self.agent_tool(owner))
                || bindings().any(|(tool, _)| {
                    tool != owner
                        && (self.agent_tool(tool)
                            || (launched.is_none() && !self.agent_tool(owner)))
                })
            {
                return Err(());
            }
            // SendMessage names its own call when it restarts an Agent. That
            // alias is valid on the start, on its already recorded task, or
            // when it is that SendMessage call: a resumed run's start need not
            // name it, but its receipt does.
            if reported.is_some_and(|tool| {
                tool != owner
                    && (self.agent_tool(tool)
                        || (!started
                            && !self.unique_tool_kind(tool, ToolKind::SendMessage)
                            && !bindings().any(|(known, _)| known == tool)))
            }) {
                return Err(());
            }
            // A task can arrive before its Agent tool. Retain its bounded
            // lifecycle binding without inventing that Agent's presentation.
            return Ok(Some(owner.to_owned()));
        }
        let Some(tool) = reported.filter(|tool| self.agent_tool(tool)) else {
            return Ok(None);
        };
        // A launch acknowledgement's agentId need not match the task ID that
        // later reports on it. While the reported Agent is still running in the
        // background, that acknowledgement alone does not contradict its tool.
        if !started
            && (self
                .agent_task_calls
                .iter()
                .any(|(known, bound)| known == tool && bound != task)
                || (!self.background_agents.contains(tool)
                    && self
                        .agent_calls
                        .iter()
                        .any(|(bound, known)| known == tool && bound != task)))
        {
            return Err(());
        }
        Ok(Some(tool.to_owned()))
    }

    /// Shared live-text/system lifecycle reducer. A terminal receipt preserves
    /// an earlier stop; only an actual task_started can restart that owner.
    fn update_task_agent(
        &mut self,
        task: &str,
        owner: Option<&str>,
        started: bool,
        ended: Option<ToolStatus>,
        status: ToolStatus,
        detail: Option<&str>,
        step: &mut Step,
    ) -> ToolStatus {
        let Some(tool) = owner else { return status };
        // The level ended this agent unseen; its notice now says how it went.
        let reported = (started || ended.is_some_and(|ended| ended != ToolStatus::Ended))
            && self
                .unreported_agents
                .iter()
                .position(|known| known == tool)
                .and_then(|index| self.unreported_agents.remove(index))
                .is_some();
        let background = self.background_agents.contains(tool)
            || self
                .agent_calls
                .iter()
                .any(|(agent, known)| agent == task && known == tool);
        if ended == Some(ToolStatus::Waiting) {
            if self.ended_agent(tool) == Some(ToolStatus::Stopped) {
                return ToolStatus::Stopped;
            }
            // It's alive, so it stays background work that a Stop ends and that
            // a later notice settles, whatever an earlier notice said.
            self.tasks.retain(|running| running != task);
            self.ended_agents.retain(|(known, _)| known != tool);
            self.background_agents.insert(tool.into());
            if self.agent_tool(tool) || background {
                step.events.push(subagent_status(
                    tool.into(),
                    ToolStatus::Waiting,
                    detail,
                    true,
                ));
            }
            return ToolStatus::Waiting;
        }
        let status = if started {
            self.ended_agents.retain(|(known, _)| known != tool);
            if self
                .tools
                .get(&ScopedId::new(None, tool))
                .and_then(|tool| tool.status)
                .is_some_and(|status| status != ToolStatus::Running)
                && !self.restarted_agents.iter().any(|known| known == tool)
            {
                self.restarted_agents.push_back(tool.into());
                if self.restarted_agents.len() > MAX_TOOLS {
                    self.restarted_agents.pop_front();
                }
            }
            ToolStatus::Running
        } else if ended.is_some() && self.ended_agent(tool) == Some(ToolStatus::Stopped) {
            ToolStatus::Stopped
        } else if ended.is_none()
            && let Some(prior) = self.ended_agent(tool)
        {
            // A late progress frame doesn't reopen what has ended.
            prior
        } else {
            status
        };
        if !started && ended.is_some() {
            self.tasks.retain(|running| running != task);
            self.task_ended(task, status);
            if self.ended_agent(tool) != Some(ToolStatus::Stopped) {
                self.ended_agents.retain(|(known, _)| known != tool);
                self.ended_agents.push_back((tool.into(), status));
                if self.ended_agents.len() > MAX_TOOLS {
                    self.ended_agents.pop_front();
                }
            }
        }
        // The child's own result already settled this Agent with its exact
        // diagnostic. Repeating the same terminal status would clear it.
        let settled = !started
            && !reported
            && ended.is_some()
            && !self.background_agents.contains(tool)
            && !self.restarted_agents.iter().any(|known| known == tool)
            && self
                .tools
                .get(&ScopedId::new(None, tool))
                .and_then(|tool| tool.status)
                == Some(status);
        if !settled
            && (self.agent_tool(tool) || background)
            && (background || started || ended.is_some())
        {
            step.events.push(Event::Subagent {
                model: None,
                waiting: None,
                // A new run or a sign of life replaces what the last run said.
                detail: detail.map(str::to_owned).or_else(|| {
                    (started || reported || self.waiting_agents.contains(tool)).then(String::new)
                }),
                id: tool.into(),
                kind: String::new(),
                description: String::new(),
                status: Some(status),
                background: background.then_some(true),
            });
            if background && status == ToolStatus::Running {
                self.background_agents.insert(tool.into());
            } else if status != ToolStatus::Running {
                self.background_agents.remove(tool);
                self.restarted_agents.retain(|known| known != tool);
            }
        }
        status
    }

    /// A notice naming a call its task has since moved on from describes the
    /// earlier run, not the one now going.
    fn notice_predates_restart(&self, reported: &str, task: &str) -> bool {
        let newest = self
            .agent_task_calls
            .iter()
            .rev()
            .find(|(_, known)| known == task)
            .map(|(tool, _)| tool.as_str());
        newest.is_some_and(|newest| newest != reported)
            && self
                .agent_task_calls
                .iter()
                .any(|(tool, known)| tool == reported && known == task)
    }

    /// Mark a task's own row, if it has one, as ended. A stop stays a stop.
    fn settle_task_row(&mut self, task: &str, status: ToolStatus, step: &mut Step) {
        let id = format!("claude-task:{task}");
        let visible = self.visible_task_rows.contains(&id);
        let key = ScopedId::new(None, &id);
        // A Bash task's row is a command; an agent's or workflow's is a tool.
        if let Some(tool) = self.tools.get_mut(&key)
            && let Some(current) = &mut tool.status
        {
            if *current != ToolStatus::Stopped {
                *current = status;
            }
            let status = *current;
            if visible {
                step.events.push(
                    tool.load(&self.tool_bodies)
                        .map_or_else(|| key.settlement(status, None, None), Event::Item),
                );
            }
        }
    }

    /// Claude Code can report a finished task only as a user-role notification.
    /// Settle what it names, so that a session which never receives the
    /// `system` form does not show that task running forever.
    fn settle_live_notifications(&mut self, frame: &Value, step: &mut Step) {
        let Some(content) = recorded_notification(frame) else {
            return;
        };
        for (tool, outcome) in notified_calls(&content) {
            if self.task_call(&tool).is_some() {
                self.settle_task_call(&tool, outcome, step);
            }
        }
        for (reported, task, notice) in live_notifications(&content) {
            if task.is_empty() {
                continue;
            }
            let (status, detail) = match notice {
                TaskNotice::Ended(status) => (status, None),
                TaskNotice::Elsewhere => (ToolStatus::Stopped, Some(REPORTS_ELSEWHERE)),
                TaskNotice::Waiting => (ToolStatus::Waiting, Some(WAITING_ON_BACKGROUND)),
                TaskNotice::Running => (ToolStatus::Running, None),
            };
            // Only an Agent's notice settles its Agent, and a contradictory
            // identity settles nothing. Other tasks, such as a Monitor, notify
            // while they still run, and an unmatched advisory stays a Delivery.
            let owner = match self.task_agent(
                &task,
                (!reported.is_empty()).then_some(reported.as_str()),
                false,
            ) {
                Ok(Some(owner)) => owner,
                Ok(None) => {
                    // A Bash or workflow task has no Agent to settle, only its row.
                    if status != ToolStatus::Running {
                        self.tasks.retain(|running| running != &task);
                        self.task_ended(&task, status);
                        self.settle_task_row(&task, status, step);
                    }
                    continue;
                }
                Err(()) => continue,
            };
            if self.notice_predates_restart(&reported, &task) {
                continue;
            }
            // A check-in about work already running changes nothing, unless
            // the Agent was last reported as waiting: then it has resumed.
            let running = notice == TaskNotice::Running;
            if running && !self.waiting_agents.contains(&owner) {
                continue;
            }
            let id = format!("claude-task:{task}");
            let key = ScopedId::new(None, &id);
            let failure_detail = (status == ToolStatus::Failed).then(|| {
                let element = notification_elements(&content).into_iter().find(|element| {
                    notification_tasks(element)
                        .iter()
                        .any(|known| known == &task)
                });
                element
                    .map(notification_failure_detail)
                    .unwrap_or_else(|| "The agent failed without reporting a reason".into())
            });
            let status = self.update_task_agent(
                &task,
                Some(&owner),
                false,
                (!running).then_some(status),
                status,
                failure_detail.as_deref().or(detail),
                step,
            );
            if !running {
                self.tasks.retain(|running| running != &task);
                self.task_ended(&task, status);
            }
            let represented = self.agent_tool(&owner);
            if let Some(tool) = self.tools.get_mut(&key)
                && tool.kind == ToolKind::Tool
            {
                tool.status = Some(status);
                if represented {
                    if self.visible_task_rows.remove(&id) {
                        step.events.push(Event::ItemsRemoved { ids: vec![id] });
                    }
                } else if self.visible_task_rows.contains(&id) {
                    step.events.push(
                        tool.load(&self.tool_bodies)
                            .map_or_else(|| key.settlement(status, None, None), Event::Item),
                    );
                }
            }
        }
    }

    /// Keep the waiting set in step with what this frame reported, and treat
    /// anything a waiting agent's own conversation produced as it resuming.
    fn reconcile_waiting_agents(&mut self, step: &mut Step) {
        let mut resumed = Vec::new();
        for event in &step.events {
            match event {
                Event::Subagent {
                    id,
                    status: Some(status),
                    ..
                } => {
                    resumed.retain(|known| known != id);
                    if *status == ToolStatus::Waiting {
                        self.waiting_agents.insert(id.clone());
                    } else {
                        self.waiting_agents.remove(id);
                    }
                }
                Event::SubagentItem { id, .. } | Event::SubagentTextDelta { id, .. }
                    if self.waiting_agents.contains(id) && !resumed.contains(id) =>
                {
                    resumed.push(id.clone());
                }
                _ => {}
            }
        }
        for id in resumed {
            self.waiting_agents.remove(&id);
            step.events
                .push(subagent_status(id, ToolStatus::Running, Some(""), true));
        }
    }

    fn is_superseded(&self, tool: &str) -> bool {
        self.superseded_agents.iter().any(|known| known == tool)
    }

    fn agent_call(&mut self, agent: &str, tool: &str) -> Option<String> {
        if self.is_superseded(tool) {
            return None;
        }
        let previous = self
            .agent_calls
            .iter()
            .rev()
            .find(|(known, old)| known == agent && old != tool)
            .map(|(_, old)| old.clone());
        if let Some(previous) = &previous {
            self.superseded_agents.push_back(previous.clone());
            if self.superseded_agents.len() > MAX_TOOLS {
                self.superseded_agents.pop_front();
            }
            self.background_agents.remove(previous);
            self.waiting_agents.remove(previous);
            self.restarted_agents.retain(|known| known != previous);
            self.ended_agents.retain(|(known, _)| known != previous);
            self.ended_agents
                .push_back((previous.clone(), ToolStatus::Ended));
            let prior_tasks = self
                .agent_task_calls
                .iter()
                .filter(|(known, _)| known == previous)
                .map(|(_, task)| task.clone())
                .collect::<Vec<_>>();
            self.agent_task_calls.retain(|(known, _)| known != previous);
            for task in prior_tasks {
                if !self.agent_task_calls.iter().any(|(known, _)| known == tool) {
                    self.agent_task_calls.push_back((tool.into(), task));
                }
            }
        }
        self.agent_calls.retain(|(known, _)| known != agent);
        self.agent_calls.push_back((agent.into(), tool.into()));
        if self.agent_calls.len() > MAX_TOOLS {
            self.agent_calls.pop_front();
        }
        previous
    }
    fn ended_agent(&self, tool: &str) -> Option<ToolStatus> {
        self.ended_agents
            .iter()
            .find(|(known, _)| known == tool)
            .map(|(_, status)| *status)
    }
    fn track_carrier(&mut self, carrier: &str, ids: Vec<String>, parent: Option<&str>) {
        if !self.carrier_items.contains_key(carrier) {
            self.carrier_order.push_back(carrier.into());
        }
        self.carrier_items.insert(carrier.into(), ids);
        if let Some(parent) = parent {
            self.carrier_parent.insert(carrier.into(), parent.into());
        }
        while self.carrier_order.len() > 2048 {
            if let Some(old) = self.carrier_order.pop_front() {
                self.carrier_items.remove(&old);
                self.carrier_parent.remove(&old);
                self.carrier_offsets.remove(&old);
            }
        }
    }
    /// Settles the calls a stop cut short in the conversation `parent`
    /// names: those its last results refused, which the stop's record shows
    /// were stopped rather than declined, and, in the main conversation,
    /// every call still running in the foreground, which a stopped turn
    /// leaves without a result, with the calls running inside a foreground
    /// agent it stops. A call running in the background outlives the turn
    /// and reports its own end.
    fn settle_stopped_calls(&mut self, parent: Option<&str>, step: &mut Step) {
        let scope = parent.filter(|id| !id.is_empty());
        let (mut settled, other): (Vec<ScopedId>, _) = std::mem::take(&mut self.refused_calls)
            .into_iter()
            .partition(|key| key.parent.as_deref() == scope);
        self.refused_calls = other;
        if scope.is_none() {
            let is_agent = |key: &ScopedId| {
                self.tools
                    .get(key)
                    .is_some_and(|item| item.kind == ToolKind::Agent)
            };
            let mut conversations = vec![None::<String>];
            let mut searched = HashSet::new();
            while let Some(conversation) = conversations.pop() {
                if !searched.insert(conversation.clone()) {
                    continue;
                }
                for key in self.tool_order.iter().chain(&self.agent_order) {
                    if key.parent == conversation
                        && !settled.contains(key)
                        && !self.launches.contains(key)
                        && !self.background_agents.contains(&key.id)
                        && self
                            .tools
                            .get(key)
                            .is_some_and(|item| item.status == Some(ToolStatus::Running))
                    {
                        settled.push(key.clone());
                    }
                }
                conversations.extend(
                    settled
                        .iter()
                        .filter(|key| key.parent == conversation && is_agent(key))
                        .map(|key| Some(key.id.clone())),
                );
            }
        }
        for key in settled {
            let Some(tool) = self.tools.get_mut(&key) else {
                continue;
            };
            if !matches!(tool.status, Some(ToolStatus::Denied | ToolStatus::Running)) {
                continue;
            }
            tool.status = Some(ToolStatus::Stopped);
            if tool.kind == ToolKind::Agent {
                step.events.push(subagent_status(
                    key.id.clone(),
                    ToolStatus::Stopped,
                    None,
                    false,
                ));
            }
            if let Some(item) = tool.load(&self.tool_bodies) {
                step.events.push(match key.parent {
                    Some(parent) => Event::SubagentItem { id: parent, item },
                    None => Event::Item(item),
                });
            } else {
                step.events
                    .push(key.settlement(ToolStatus::Stopped, None, None));
            }
        }
    }
    fn update_usage(&mut self, value: &Value, step: &mut Step) {
        if !value.is_object() {
            return;
        }
        if let Some(n) = value["input_tokens"].as_u64() {
            self.usage.input_tokens = n;
            self.cache_read_tokens = value["cache_read_input_tokens"].as_u64().unwrap_or(0);
            self.cache_write_tokens = value["cache_creation_input_tokens"].as_u64().unwrap_or(0);
        }
        if let Some(n) = value["output_tokens"].as_u64() {
            self.usage.output_tokens = n;
        }
        self.usage.context_tokens = self
            .usage
            .input_tokens
            .saturating_add(self.cache_read_tokens)
            .saturating_add(self.cache_write_tokens);
        step.events.push(Event::Usage(self.usage.clone()));
    }
    /// A live `message_start` of the main conversation: its request started
    /// about now, and its usage says how much of the prompt the cache served
    /// and how long what it wrote to the cache lasts.
    fn observe_request(&self, usage: &Value, step: &mut Step) {
        use chat::prompt_cache::Evidence;
        step.events.push(Event::PromptCache(Evidence::Request));
        if let Some(input) = usage["input_tokens"].as_u64() {
            step.events.push(Event::PromptCache(Evidence::Read {
                prompt: input
                    .saturating_add(self.cache_read_tokens)
                    .saturating_add(self.cache_write_tokens),
                cached: self.cache_read_tokens,
            }));
        }
        // Claude Code writes to a one-hour cache on a subscription and to a
        // five-minute one otherwise, such as in overage. A request that
        // writes to both keeps its newest context only as long as the shorter.
        let written = |key: &str| usage["cache_creation"][key].as_u64().unwrap_or(0) > 0;
        let ttl_ms = if written("ephemeral_5m_input_tokens") {
            Some(5 * 60 * 1000)
        } else if written("ephemeral_1h_input_tokens") {
            Some(60 * 60 * 1000)
        } else {
            None
        };
        if let Some(ttl_ms) = ttl_ms {
            step.events
                .push(Event::PromptCache(Evidence::Written { ttl_ms }));
        }
    }
    fn retract(&mut self, value: &Value, step: &mut Step) -> Result<(), String> {
        let Some(carriers) = value.as_array() else {
            return Ok(());
        };
        let mut ids = Vec::new();
        let mut child_ids: HashMap<String, Vec<String>> = HashMap::new();
        for carrier in carriers {
            let carrier = carrier
                .as_str()
                .ok_or("Claude supersedes contains a non-string ID")?;
            if self.retracted.contains(carrier) {
                continue;
            }
            let Some(items) = self.carrier_items.get(carrier) else {
                // A retraction is presentation fidelity, not correctness: a carrier that
                // aged out of the correlation window must never end the conversation.
                step.events.push(Event::Error {
                    message: "Claude retracted a message outside the retained correlation window; its original text stays displayed until the session is reloaded".into(),
                    fatal: false,
                });
                self.remember_retracted(carrier);
                continue;
            };
            if let Some(parent) = self.carrier_parent.get(carrier) {
                child_ids
                    .entry(parent.clone())
                    .or_default()
                    .extend(items.iter().cloned());
            } else {
                ids.extend(items.iter().cloned());
            }
            self.remember_retracted(carrier);
        }
        // A held stop notice that Claude Code took back must not be drawn
        // later.
        if self
            .held_stop_notice
            .as_ref()
            .is_some_and(|held| ids.contains(&held.marker.id))
        {
            self.held_stop_notice = None;
        }
        for (parent, removed) in std::iter::once((None, &ids)).chain(
            child_ids
                .iter()
                .map(|(parent, ids)| (Some(parent.as_str()), ids)),
        ) {
            for id in removed {
                let key = ScopedId::new(parent, id);
                self.forget_tool(&key);
            }
            self.streams.remove_items(parent.unwrap_or(""), removed);
        }
        if !ids.is_empty() {
            step.events.push(Event::ItemsRemoved { ids });
        }
        for (id, ids) in child_ids {
            step.events.push(Event::SubagentItemsRemoved { id, ids });
        }
        Ok(())
    }
    /// Claude can stream a task's ending again when it attaches the queued
    /// notification to the turn. Keep the first delivery across the two
    /// sources, while each frame still runs its own lifecycle updates.
    fn show_task_ending(
        &mut self,
        task: &str,
        status: ToolStatus,
        run: &str,
        tool: &str,
        source: TaskNotificationSource,
        fresh: bool,
    ) -> bool {
        let matches = |ending: &DeliveredTaskEnding| {
            ending.task == task && ending.status == status && ending.same_run(run, tool)
        };
        let pause = status == ToolStatus::Waiting;
        if pause {
            // A run can pause more than once. Pair the two sources for each
            // pause so the next one can arrive from either source.
            if let Some(index) = self
                .delivered_task_endings
                .iter()
                .position(|ending| matches(ending) && ending.source != source)
            {
                self.delivered_task_endings.remove(index);
                return false;
            }
        } else if let Some(index) = self.delivered_task_endings.iter().rposition(matches) {
            let first = &self.delivered_task_endings[index];
            if first.source == source {
                return true;
            }
            let run = if run.is_empty() { &first.run } else { run }.to_owned();
            let tool = if tool.is_empty() { &first.tool } else { tool }.to_owned();
            // Once both copies of the final report have arrived, retire
            // older unmatched pauses for its run. Leave newer receipts in
            // place in case the task has already resumed.
            let mut before_final = index;
            self.delivered_task_endings.retain(|ending| {
                let earlier = before_final > 0;
                before_final = before_final.saturating_sub(1);
                !(earlier
                    && ending.task == task
                    && ending.status == ToolStatus::Waiting
                    && ending.same_run(&run, &tool))
            });
            return false;
        }
        if fresh {
            let current = !self.notice_predates_restart(tool, task);
            self.delivered_task_endings.push_back(DeliveredTaskEnding {
                task: task.into(),
                status,
                run: run.into(),
                tool: tool.into(),
                source,
                current,
            });
            if self.delivered_task_endings.len() > MAX_TOOLS {
                // Keep the order for final-pair cleanup, but let a pause
                // evict only another pause and a final only another final.
                let mut same_kind = self
                    .delivered_task_endings
                    .iter()
                    .enumerate()
                    .filter(|(_, ending)| (ending.status == ToolStatus::Waiting) == pause);
                if let Some((oldest, _)) = same_kind.next()
                    && same_kind.count() >= MAX_TOOLS
                {
                    self.delivered_task_endings.remove(oldest);
                }
            }
        }
        true
    }

    /// Records a hand-back's sender, and reduces the notification of an agent
    /// that already handed its report back to a notice, so the report is
    /// shown once. A hand-back is the one report without a summary; a
    /// notification's always has one.
    fn deduplicate(&mut self, delivery: &mut ItemContent) {
        if let ItemContent::Delivery {
            kind,
            from,
            sender,
            summary,
            body,
        } = delivery
            && *kind == DeliveryKind::Report
            && !sender.is_empty()
        {
            if summary.is_empty() {
                if !self.handed_back.contains(sender) {
                    self.handed_back.push_back(sender.clone());
                }
                if self.handed_back.len() > MAX_TOOLS {
                    self.handed_back.pop_front();
                }
            } else if from.is_empty()
                && let Some(index) = self.handed_back.iter().position(|known| known == sender)
            {
                // The harness may notify of an agent again, once it is sent
                // more work; the report that work ends in is a new one.
                self.handed_back.remove(index);
                *kind = DeliveryKind::Notice;
                body.clear();
            }
        }
    }

    /// Keep a replay of a retracted carrier hidden. The oldest are forgotten
    /// first; one replayed that late reappears instead of ending the session.
    fn remember_retracted(&mut self, carrier: &str) {
        if self.retracted.insert(carrier.into()) {
            self.retracted_order.push_back(carrier.into());
        }
        while self.retracted_order.len() > 2048 {
            if let Some(old) = self.retracted_order.pop_front() {
                self.retracted.remove(&old);
            }
        }
    }
}

impl Adapter for Claude {
    fn provider_metadata(&self) -> super::ProviderMetadata {
        super::ProviderMetadata::Claude {
            prepared_identity: self.prepared_identity.clone(),
        }
    }

    fn approval_line(&self, request: &Request) -> Option<chat::ApprovalLine> {
        if request.kind != chat::RequestKind::Approval {
            return None;
        }
        let asked = &self.pending.get(&request.id)?["request"];
        if string(asked, "subtype") != "can_use_tool" {
            return None;
        }
        approval_line(string(asked, "tool_name"), &asked["input"])
    }

    fn command_for_run(
        &mut self,
        run: crate::model::RunId,
        command: Command,
    ) -> Result<Step, String> {
        if self.execution.is_some()
            || self.activity.is_busy()
            || !matches!(
                &command,
                Command::Prompt {
                    mode: PromptMode::Send,
                    ..
                }
            )
        {
            return Err("A correlated Claude prompt requires an idle conversation".into());
        }
        let mut step = self.command(command)?;
        let key = step
            .writes
            .iter()
            .find_map(|frame| {
                (frame["type"] == "user")
                    .then(|| frame["uuid"].as_str())
                    .flatten()
            })
            .ok_or("Claude did not assign an identity to the prompt")?
            .to_owned();
        self.execution = Some(run);
        step.events.insert(
            0,
            RunActivity::Started {
                key: format!("claude:{key}"),
            }
            .event(run),
        );
        Ok(step)
    }
    fn initialization_pending(&self) -> bool {
        !self.history_only && !self.ready
    }
    fn stopped_continuity(&self) -> super::StoppedContinuity {
        // A failed restart may have confirmed its session on another frame.
        // Keep the last complete overlay for a retry if only part was applied.
        let settings = if self.ready {
            &self.settings
        } else {
            let Some(prepared) = self.prepared_identity.as_ref() else {
                return super::StoppedContinuity::None;
            };
            &prepared.settings
        };
        if settings.is_empty() {
            super::StoppedContinuity::None
        } else {
            super::StoppedContinuity::Claude(settings.clone())
        }
    }
    fn outcome_pending(&self) -> bool {
        !self.deferred_attention.is_empty()
    }
    fn control_pending(&self) -> bool {
        !self.controls.is_empty()
    }
    fn outcome_deadline(&self) -> Option<Instant> {
        self.deferred_attention
            .values()
            .map(|ended| ended.deadline)
            .chain(self.idle_result_deadline())
            .min()
    }
    fn expire_outcome(&mut self, now: Instant) -> Option<Step> {
        if self.idle_result_deadline().is_some_and(|at| at <= now) {
            self.idle_result = None;
            if let Some(step) = self.expire_idle_prompt() {
                return Some(step);
            }
        }
        let (&generation, _) = self
            .deferred_attention
            .iter()
            .filter(|(_, ended)| ended.deadline <= now)
            .min_by_key(|(_, ended)| ended.deadline)?;
        let mut ended = self.deferred_attention.remove(&generation)?;
        // A reply can still settle its original peer, while the expired
        // outcome is final once its controls are retired.
        self.controls
            .retain(|_, request| interrupt_generation(request) != Some(generation));
        // A named abort can arrive in a success envelope. The turn ended
        // early, but only the matching reply can attribute that to Stop.
        ended.outcome = crate::notifications::Kind::Failed;
        let reason = "Claude ended the turn before confirming Stop";
        ended.abort_diagnostic = Some(match ended.abort_diagnostic.take() {
            Some(detail) => format!("{reason}. {detail}"),
            None => reason.into(),
        });
        let mut step = Step::default();
        self.finish_deferred(generation, ended, false, &mut step);
        Some(step)
    }

    fn recovery_queue(&self) -> Option<Vec<chat::QueuedMessage>> {
        if !self.async_input {
            return None;
        }
        let proved: Vec<_> = self
            .queued
            .iter()
            .filter_map(|message| self.submissions.get(&message.id))
            .filter(|submission| submission.admitted)
            .map(|submission| submission.input.recovery())
            .collect();
        // Optimistically shown submissions have not been reported held by
        // the provider. A later receipt must never claim they were returned.
        // The courier's are its own to deliver, never the person's.
        (!proved.is_empty()
            || (self.queued.is_empty()
                && self
                    .submissions
                    .values()
                    .all(|submission| submission.courier)))
        .then_some(proved)
    }
    fn refresh_visible_context(&mut self, observed: &dyn Fn() -> bool) -> Option<Step> {
        if !self.ready
            || self.activity.is_busy()
            || !self.context_usage_stale
            || self
                .controls
                .values()
                .any(|request| request["subtype"] == "get_context_usage")
            || !observed()
        {
            return None;
        }
        // Summary avoids per-category token-counting calls on CLI versions
        // that support it. Older CLIs only see this request when shown.
        let step = self
            .control(json!({
                "subtype": "get_context_usage", "detail": "summary", "_cagents_automatic": true,
            }))
            .ok()?;
        self.context_usage_stale = false;
        Some(step)
    }

    fn metadata_wake(&self) -> Option<super::MetadataWake<'_>> {
        // A stop held for Claude Code's answer shows within a moment, should
        // the answer be slow to come.
        if let Some(held) = &self.held_stop_notice
            && !held.shown
        {
            return Some(super::MetadataWake::retry(
                held.since + HELD_STOP_NOTICE_WAIT,
            ));
        }
        // Result frames account for ordinary writes during a turn. While
        // idle a title can change without any provider frame to wake us.
        if self.activity.is_busy() {
            return None;
        }
        let mut title = self
            .titles
            .as_ref()
            .and_then(|titles| titles.metadata_wake());
        if let Some(history) = &self.history
            && self
                .session_id
                .as_ref()
                .is_none_or(|id| id == &history.session_id)
            && let Some(tail) = &history.tail
        {
            // The path may name a new title inode while the old writer
            // still holds the incomplete transcript open.
            let wake = title.get_or_insert_with(Default::default);
            wake.watches[1] = tail.watch.as_ref().map(AsFd::as_fd);
            wake.retry_at = wake.retry_at.into_iter().chain(tail.retry_at).min();
        }
        title
    }
    fn refresh_metadata(&mut self) -> Option<Step> {
        if self
            .held_stop_notice
            .as_ref()
            .is_some_and(|held| !held.shown && held.since.elapsed() >= HELD_STOP_NOTICE_WAIT)
        {
            let mut step = Step::default();
            self.show_held_stop_notice(&mut step);
            return Some(step);
        }
        if self.activity.is_busy() {
            return None;
        }
        // Re-arm the watches before reading any bytes that could race them.
        let title = self.session_id.as_ref().and_then(|id| {
            self.titles
                .as_mut()?
                .refresh(id)
                .map(|title| (id.clone(), title))
        });
        let mut step = self.refresh_history_tail();
        if let Some((id, title)) = title {
            step.events.push(Event::Session {
                id,
                title: Some(title),
            });
        }
        (!step.events.is_empty() || step.history_append.is_some()).then_some(step)
    }

    fn initialize(&mut self) -> Result<Step, String> {
        self.initialize_for_start()
            .map_err(|error| error.to_string())
    }
    fn initialize_for_start(&mut self) -> Result<Step, super::SetupError> {
        let mut step = if self.history_only {
            Step::default()
        } else {
            self.control(
                json!({"subtype":"initialize", "forwardSubagentText":true, "supportedDialogKinds":[], "promptSuggestions":true}),
            ).map_err(super::SetupError::Invalid)?
        };
        if let Some(error) = self.history_error.take() {
            step.events.push(Event::Item(history_notice(
                "Earlier messages in this conversation could not be shown",
                format!(
                    "cagents could not read this conversation's saved transcript, so its earlier messages are not shown here. Claude Code reads the transcript itself when it resumes, so it may still have the earlier context.\n\nDetails: {error}"
                ),
            )));
        }
        if let Some(mut history) = self.history.take() {
            history.settle_stopped();
            if let Some(body) = skipped_records(
                history.damaged,
                history.oversized,
                history.marked,
                !self.history_only,
            ) {
                step.events.push(Event::Item(history_notice(
                    "Some saved messages are not shown",
                    body,
                )));
            }
            self.history_outcomes = std::mem::take(&mut history.call_outcomes);
            self.history_blocked_calls = std::mem::take(&mut history.blocked_calls);
            self.background_agents.extend(
                history
                    .background_agent_tools
                    .iter()
                    .filter(|id| history.agent_status.get(*id) == Some(&ToolStatus::Running))
                    .cloned(),
            );
            let from = history.offset;
            let frames = history.page_for_start()?;
            let mut history_step = self
                .replay_history_page(&frames)
                .map_err(super::SetupError::Invalid)?;
            let mut calls = history.agent_addresses.iter().collect::<Vec<_>>();
            calls.sort_by_key(|(tool, _)| history.agent_tools.get(*tool));
            for (tool, agent) in calls {
                self.agent_call(agent, tool);
            }
            // Replayed Agent tool uses can reinsert completed background jobs.
            // The full history index is authoritative even when a sidecar is
            // absent or fell outside the bounded child-history window.
            self.background_agents
                .retain(|id| history.agent_status.get(id) == Some(&ToolStatus::Running));
            self.waiting_agents.clear();
            // Every launch the full history recorded, including those before
            // the page shown, so a later message to one still names it.
            let mut addresses = history.agent_addresses.iter().collect::<Vec<_>>();
            addresses.sort_by_key(|(tool, _)| history.agent_tools.get(*tool));
            for (tool, agent) in addresses {
                if self.addressed_agents.insert(tool.clone()) {
                    history_step.events.push(Event::AgentAddress(AgentAddress {
                        address: agent.clone(),
                        subagent: tool.clone(),
                    }));
                }
            }
            let mut children = history.subagent_frames().unwrap_or_default();
            // An agent's own background commands are settled by the
            // notifications its sidecar recorded, which follow their launches.
            for (tool, outcome) in children
                .iter_mut()
                .flat_map(|(.., outcomes)| std::mem::take(outcomes))
            {
                if !history.agent_tools.contains_key(&tool) {
                    self.history_outcomes.insert(tool, outcome);
                }
            }
            for (parent, kind, description, frames, _) in children {
                history_step.events.push(Event::Subagent {
                    model: None,
                    waiting: None,
                    detail: None,
                    background: None,
                    id: parent.clone(),
                    kind,
                    description,
                    status: history.agent_status.get(&parent).copied(),
                });
                for mut frame in frames {
                    frame["parent_tool_use_id"] = json!(parent);
                    self.observe_nested(&frame);
                    let mut child_step = Step::default();
                    if self
                        .message_with_tools(&frame, &mut child_step, true)
                        .is_ok()
                    {
                        history_step.events.extend(child_step.events);
                    }
                }
            }
            let failure_details = history_step
                .events
                .iter()
                .filter_map(|event| {
                    if let Event::Subagent {
                        id,
                        status: Some(ToolStatus::Failed),
                        detail: Some(detail),
                        ..
                    } = event
                    {
                        Some((id.clone(), detail.clone()))
                    } else {
                        None
                    }
                })
                .collect::<HashMap<_, _>>();
            // Agents the page shown already named keep its full words.
            let named = history_step
                .events
                .iter()
                .filter_map(|event| match event {
                    Event::Subagent { id, kind, .. } if !kind.is_empty() => Some(id.clone()),
                    _ => None,
                })
                .collect::<HashSet<_>>();
            let mut statuses = history.agent_status.iter().collect::<Vec<_>>();
            statuses.sort_by_key(|(id, _)| history.agent_tools.get(*id));
            for (id, status) in statuses {
                // Its name and task as the call gave them, for an agent the
                // page shown does not reach back to: the sidecars read may
                // not reach to it either.
                let label = history
                    .agent_labels
                    .get(id)
                    .filter(|_| !named.contains(id))
                    .cloned()
                    .unwrap_or_default();
                let status = if self.is_superseded(id) {
                    &ToolStatus::Ended
                } else {
                    status
                };
                if *status == ToolStatus::Stopped {
                    self.ended_agents.push_back((id.clone(), *status));
                } else if *status == ToolStatus::Ended {
                    self.unconfirmed_agents.insert(id.clone());
                } else if *status == ToolStatus::Failed {
                    self.recent_failed_agents.push_back(id.clone());
                }
                history_step.events.push(Event::Subagent {
                    model: None,
                    waiting: None,
                    detail: if *status == ToolStatus::Ended {
                        Some(
                            "Earlier run ended; see its transcript for the recorded outcome".into(),
                        )
                    } else if *status == ToolStatus::Failed {
                        failure_details.get(id).cloned()
                    } else {
                        None
                    },
                    id: id.clone(),
                    kind: label.kind,
                    description: label.description,
                    status: Some(*status),
                    // Replayed launches say whether an agent ran in the
                    // background, but this process never started it, so its
                    // interrupt cannot stop it either.
                    background: Some(false),
                });
            }
            // The plan the conversation last published is the one it works
            // to when it opens again: each to-do list replaces the last.
            let plan = history_step
                .events
                .iter()
                .rev()
                .find_map(|event| match event {
                    Event::Plan { steps } => Some(steps.clone()),
                    _ => None,
                });
            let (rows, mut children): (Vec<_>, Vec<_>) =
                history_step.events.into_iter().partition(|event| {
                    matches!(
                        event,
                        Event::Item(_) | Event::ToolSettlement { parent: None, .. }
                    )
                });
            children.retain(|event| {
                matches!(
                    event,
                    Event::Subagent { .. }
                        | Event::AgentAddress(_)
                        | Event::SubagentItem { .. }
                        | Event::SubagentTextDelta { .. }
                        | Event::SubagentItemsRemoved { .. }
                        | Event::ToolSettlement {
                            parent: Some(_),
                            ..
                        }
                )
            });
            let mut items = settled(rows);
            self.stop_earlier_steps(&mut items);
            if let Some(tail) = &mut history.tail {
                tail.after = items.last().map(|item| item.id.clone());
                if tail.shown {
                    items.push(tail.item());
                }
            }
            step.events.push(Event::History {
                unfetched: Some(history.unfetched(from - history.offset, items.len())),
                items,
                has_earlier: history.offset > 0,
            });
            step.events.extend(children);
            step.events.extend(plan.map(|steps| Event::Plan { steps }));
            self.history = Some(history);
        }
        if self.history_only {
            self.observe_title(&mut step);
            let reason = if self.forced_history {
                "Saved conversation history is read-only; no provider was started.".to_owned()
            } else {
                format!(
                    "The saved working directory {} is unavailable. Conversation history is read-only.",
                    self.cwd.display()
                )
            };
            step.events.push(Event::ReadOnlyHistory {
                reason: reason.clone(),
            });
            step.events.push(Event::Status {
                busy: false,
                detail: reason,
            });
            step.events.push(Event::Exited { code: None });
        } else {
            self.status(false, "Initializing Claude stream-json", &mut step);
        }
        Ok(step)
    }
    fn interrupt_by_reader(&mut self) -> Result<Step, String> {
        if self.history_only {
            self.command(Command::Interrupt)
        } else {
            self.interrupt(true)
        }
    }

    fn command(&mut self, command: Command) -> Result<Step, String> {
        if self.history_only {
            match command {
                Command::LoadEarlier => {}
                Command::Refresh => return Ok(Step::default()),
                _ => {
                    return Err(
                        "This saved conversation is read-only; no provider was started".into(),
                    );
                }
            }
        }
        match command {
            Command::Prompt {
                text,
                attachments,
                mode,
            } => self.send_prompt(text, attachments, mode),
            Command::RemoveQueued { id } => {
                if !self.queued.iter().any(|message| message.id == id) {
                    return Err("This Claude message is no longer queued".into());
                }
                self.control(json!({"subtype":"cancel_async_message", "message_uuid":id}))
            }
            Command::SendQueuedNow => self.request_send_now(),
            Command::SideQuestion(question) => self.side_question(question),
            Command::RunScheduled { prompt, wakeup } => self.run_scheduled(prompt, wakeup),
            // The daemon carries out a Stop, and the runtime shows the
            // schedule.
            Command::StopScheduled(_) | Command::RunMissed(_) | Command::ShowSchedule(_) => {
                Err("cagents keeps this conversation's schedule".into())
            }
            Command::StartQueued { .. }
            | Command::SetInterruptMode { .. }
            | Command::ListBranches
            | Command::Branch { .. } => Err("This operation is not supported by Claude".into()),
            Command::Answer {
                request_id,
                action,
                answers,
            } => self.answer(request_id, action, answers),
            Command::StopSubagent { id } => {
                // Claude Code stops an agent by its task, which is the agent
                // ID. A task frame names the call that started it; an agent
                // restored from history is known only by its launch.
                let task = self
                    .agent_task_calls
                    .iter()
                    .rev()
                    .find(|(tool, _)| *tool == id)
                    .map(|(_, task)| task)
                    .or_else(|| {
                        self.agent_calls
                            .iter()
                            .rev()
                            .find(|(_, tool)| *tool == id)
                            .map(|(agent, _)| agent)
                    })
                    .cloned()
                    .ok_or("Claude has not reported a task for this subagent yet")?;
                self.control(json!({"subtype":"stop_task", "task_id":task}))
            }
            Command::Interrupt => self.interrupt(false),
            Command::SetModel { model, reasoning } => {
                if !self.ready {
                    return Err("Claude is still initializing".into());
                }
                let advertised = self
                    .models
                    .iter()
                    .find(|m| m.id == model)
                    .ok_or("Model is not advertised by this Claude session")?;
                if reasoning
                    .as_ref()
                    .is_some_and(|effort| !advertised.reasoning.contains(effort))
                {
                    return Err("Reasoning effort is not advertised for this Claude model".into());
                }
                self.control(
                    json!({"subtype":"set_model", "model":model, "_cagents_reasoning":reasoning}),
                )
            }
            Command::SetFastMode { enabled } => {
                if !self.ready || !self.capabilities().fast_mode {
                    return Err("Fast mode is unavailable for this Claude session".into());
                }
                if self
                    .controls
                    .values()
                    .any(|request| request["settings"].get("fastMode").is_some())
                {
                    return Err("Claude fast mode change is already pending".into());
                }
                self.control(
                    json!({"subtype":"apply_flag_settings", "settings":{"fastMode":enabled}}),
                )
            }
            Command::SetPermissionMode { mode } => {
                if !MODES.contains(&mode.as_str()) {
                    return Err("Unsupported Claude permission mode".into());
                }
                self.control(json!({"subtype":"set_permission_mode", "mode":mode}))
            }
            Command::DismissPermissionDenial { tool_use_id } => {
                if tool_use_id.is_empty() || tool_use_id.len() > 4096 {
                    return Err("Invalid Claude denied tool identifier".into());
                }
                if !self.dismissed_denials.contains(&tool_use_id) {
                    self.dismissed_denials.push_back(tool_use_id.clone());
                    if self.dismissed_denials.len() > chat::PermissionDenial::LIMIT {
                        self.dismissed_denials.pop_front();
                    }
                }
                Ok(Step {
                    events: vec![Event::PermissionDenialDismissed { tool_use_id }],
                    ..Step::default()
                })
            }
            Command::RefreshPermissions => {
                // A read or change already asked for reports the settings as
                // they are once it is answered, so asking again adds nothing.
                let mut step = Step::default();
                if !self.asking_permissions(&mut step) {
                    let read = self.ask_permissions(json!({"subtype":"get_settings"}))?;
                    step.writes.extend(read.writes);
                }
                Ok(step)
            }
            Command::UpdatePermissionSettings { update } => {
                let mut step = Step::default();
                let asking = self.asking_permissions(&mut step);
                let mut pending = self
                    .controls
                    .iter_mut()
                    .filter(|(_, request)| permission_control(request));
                match pending.next() {
                    // A plain read is answered with the settings the change
                    // is then made to, so it waits for that answer.
                    Some((_, read))
                        if asking
                            && string(read, "subtype") == "get_settings"
                            && read.get("_cagents_permission_update").is_none()
                            && read.get("_cagents_deferred_update").is_none() =>
                    {
                        read["_cagents_deferred_update"] = json!(update);
                        Ok(step)
                    }
                    Some(_) if asking => Err(
                        "Wait for Claude to confirm the previous permission settings change".into(),
                    ),
                    _ => {
                        let settings = self
                            .permissions
                            .as_ref()
                            .ok_or("Claude hasn't reported its permission settings yet")?
                            .update(&update)?;
                        let change = self.ask_permissions(json!({"subtype":"apply_flag_settings", "settings":settings, "_cagents_permissions":true, "_cagents_permission_update":update}))?;
                        step.writes.extend(change.writes);
                        Ok(step)
                    }
                }
            }
            Command::Compact => {
                if !self.capabilities().compact {
                    return Err("This Claude session does not advertise /compact".into());
                }
                self.send_prompt("/compact".into(), vec![], PromptMode::Send)
            }
            Command::Slash { command } => {
                let name = command
                    .trim()
                    .trim_start_matches('/')
                    .split_whitespace()
                    .next()
                    .unwrap_or("");
                if !self.commands.iter().any(|c| c.name == name) {
                    return Err("Slash command is not advertised by this Claude session".into());
                }
                self.send_prompt(
                    format!("/{}", command.trim().trim_start_matches('/')),
                    vec![],
                    PromptMode::Send,
                )
            }
            Command::ReadTextCopy { .. } => {
                Err("Text copies are served by the transcript cache".into())
            }
            Command::LoadFileChanges { .. } | Command::LoadFileChangePatches { .. } => {
                Err("File changes are served by the transcript cache".into())
            }
            Command::LoadLater => Err("Newer history is served by the transcript cache".into()),
            Command::Seek { .. } => {
                Err("History positions are served by the transcript cache".into())
            }
            Command::ResumeAfterLogin { .. } => {
                Err("Live login verification is available for Codex chats".into())
            }
            Command::Refresh => self.control(json!({"subtype":"get_context_usage"})),
            Command::LoadEarlier => {
                let Some(mut history) = self.history.take() else {
                    return Err("Claude has no earlier persisted history".into());
                };
                let from = history.offset;
                // An earlier page replays launches whose agents settled long
                // ago; which agents are still running is already known.
                let running = self.background_agents.clone();
                // Nor does it change the plan the newer history left: its
                // tasks were created before the ones the plan already has.
                let plan_tasks = std::mem::take(&mut self.plan_tasks);
                let plan_calls = std::mem::take(&mut self.plan_calls);
                let replay = history
                    .page()
                    .and_then(|frames| self.replay_history_page(&frames));
                self.plan_tasks = plan_tasks;
                self.plan_calls = plan_calls;
                let step = match replay {
                    Ok(step) => step,
                    Err(error) => {
                        // Validation refused the page. Retry reads the same records.
                        history.offset = from;
                        self.history = Some(history);
                        return Err(error);
                    }
                };
                self.background_agents = running;
                let mut items = settled(step.events);
                self.stop_earlier_steps(&mut items);
                let has_earlier = history.offset > 0;
                let unfetched = Some(history.unfetched(from - history.offset, items.len()));
                self.history = Some(history);
                Ok(Step {
                    events: vec![Event::History {
                        items,
                        has_earlier,
                        unfetched,
                    }],
                    ..Step::default()
                })
            }
        }
    }
    fn expendable_write(&self, frame: &Value) -> bool {
        frame["type"] == "control_request"
            && frame["request_id"]
                .as_str()
                .and_then(|id| self.controls.get(id))
                .is_some_and(|request| request["_cagents_automatic"] == true)
    }
    fn tracked_compaction(&mut self) -> Result<Step, String> {
        let step = self.command(Command::Compact)?;
        let prompt = step
            .writes
            .iter()
            .find(|frame| frame["type"] == "user")
            .and_then(|frame| frame["uuid"].as_str())
            .ok_or("Claude did not prepare a compaction command")?;
        self.tracked_compaction = Some(ManualCompaction {
            prompt: prompt.into(),
            boundary: false,
        });
        Ok(step)
    }

    fn compaction_pending(&self) -> bool {
        self.tracked_compaction.is_some()
    }

    /// Claude Code reports a compaction, its own or `/compact`'s, by its
    /// `compacting` status until it clears it, writes the boundary, says it
    /// failed or ends the turn.
    fn compacting(&self) -> bool {
        self.activity.is_compacting()
    }

    /// Claude Code takes a "next" message into the running turn at its next
    /// step, or starts the next turn with it if none is left, once the
    /// person's turn has started. It says so as it queues the message, which
    /// stays out of the person's queue. A turn answering a correlated run,
    /// being stopped, making way for a Send now or compacting takes none.
    fn courier_steers(&self) -> bool {
        self.ready
            && self.async_input
            && self.activity.is_busy()
            && self.turn_start.is_confirmed()
            && self.execution.is_none()
            && self.interruption.is_none()
            && self.send_now.is_none()
            && self.hand_over.is_none()
            && self.tracked_compaction.is_none()
            && self.courier_steer.is_none()
            && !self.courier_steer_pending()
            && self.courier_refused_turn != Some(self.attention_generation)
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
        if !self.courier_steers() {
            return Err("Claude is not taking messages into this turn".into());
        }
        self.submit_prompt(text, attachments, PromptMode::Steer, true, None)
    }

    /// Until Claude Code starts the message or drops it: only then has it
    /// run or not. Claude Code holds what it took for the turn's next step,
    /// or the next turn, which can be minutes away.
    fn courier_steer_pending(&self) -> bool {
        self.submissions
            .values()
            .any(|submission| submission.courier && !submission.released)
    }

    fn take_courier_steer(&mut self) -> Option<Result<(), crate::chat::runtime::Rejection>> {
        self.courier_steer.take()
    }

    fn courier_steer_unrun_at_close(&self) -> bool {
        self.courier_steer_pending()
    }

    fn busy_only_for_courier(&self) -> bool {
        // A turn Claude Code started since, of its own or for something
        // ahead of the message, is one to stop.
        self.awaiting_courier && self.pending.is_empty() && !self.turn_start.is_started()
    }

    fn receive(&mut self, frame: Value) -> Result<Step, String> {
        let mut step = self.receive_frame(frame)?;
        for event in &mut step.events {
            if let Event::Subagent {
                id,
                status,
                waiting,
                detail,
                background,
                ..
            } = event
                && self.is_superseded(id)
            {
                *status = Some(ToolStatus::Ended);
                *waiting = Some(false);
                *background = Some(false);
                *detail = Some("Superseded by a later run of this agent".into());
            }
        }
        for event in &step.events {
            if let Event::Subagent {
                id,
                status: Some(status),
                ..
            } = event
            {
                self.recent_failed_agents.retain(|known| known != id);
                if *status == ToolStatus::Failed {
                    self.recent_failed_agents.push_back(id.clone());
                    if self.recent_failed_agents.len() > MAX_TOOLS {
                        self.recent_failed_agents.pop_front();
                    }
                }
            }
        }
        self.reconcile_waiting_agents(&mut step);
        let live = self.background_tasks();
        if live != self.published_background_tasks {
            self.published_background_tasks = live;
            step.events.push(Event::BackgroundTasks(live));
        }
        // A conversation whose schedule cagents keeps shows that one.
        if let Some(schedule) = self.schedule.take_change()
            && !self.owned_schedule
        {
            step.events.push(Event::Schedule(schedule));
        }
        Ok(step)
    }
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

impl Claude {
    /// How many background tasks are live: Claude Code's level once it has
    /// reported one, which is exact. Until then, at least one while any
    /// background command, agent or other task this conversation saw start
    /// has not been seen to end, so a release that never reports the level
    /// still counts what it started. A task whose end went unseen keeps
    /// counting until a level says otherwise: an overcount only keeps a chat
    /// running.
    /// Forgets `task` for [`Self::background_tasks`] once it ended as
    /// `status`. A task waiting on its own background work is still alive,
    /// so it keeps counting.
    fn task_ended(&mut self, task: &str, status: ToolStatus) {
        if status != ToolStatus::Waiting {
            self.started_tasks.retain(|known| known != task);
        }
    }

    fn background_tasks(&self) -> usize {
        if let Some(live) = &self.background_level {
            return live.len();
        }
        let tasks = self
            .started_tasks
            .iter()
            .chain(&self.tasks)
            .filter(|task| !self.foreground_tasks.contains(task))
            .collect::<HashSet<_>>();
        self.launches.len() + tasks.len()
    }

    /// Claude Code discarded the conversation and starts a new one in the
    /// same process. Every field is named below, so one added later has to
    /// say whether it belongs to the conversation; what the old one still
    /// owes is settled before it goes.
    fn reset_conversation(&mut self, step: &mut Step) {
        // The current Stop cannot follow the reset into the next
        // conversation. Older turns with deferred results can still
        // receive their own acknowledgements.
        let generation = self.attention_generation;
        self.clear_between_turn_interrupts();
        self.stop_requests
            .retain(|stop| stop.generation != generation);
        // A local /clear can change the conversation before its own
        // result arrives. Keep that command's exact result authority.
        let prompt = self.turn_prompt.take();
        self.advance_attention_generation();
        self.turn_prompt = prompt;
        self.activity.end_turn();
        self.activity.set_compacting(false);
        if let Some(titles) = &mut self.titles {
            titles.reset();
        }
        // Where the conversation compacts is the session's setting, not the
        // cleared conversation's.
        self.usage = Usage {
            compact_limit: self.usage.compact_limit,
            ..Usage::default()
        };
        self.context_usage_stale = true;

        macro_rules! reset {
            ($this:expr, keep: [$($kept:ident),* $(,)?], forget: [$($forgotten:ident),* $(,)?] $(,)?) => {
                let Self { $($kept: _,)* $($forgotten,)* } = $this;
                $(*$forgotten = Default::default();)*
            };
        }
        reset!(
            self,
            keep: [
                // The process, its launch and the session's settings outlive
                // the conversation.
                prepared_identity,
                settings,
                restore_settings,
                reported_permission_mode,
                resumed,
                cwd,
                ready,
                async_input,
                side_questions,
                send_now_advertised,
                saved_root,
                saved_source,
                plans,
                mode_before_plan,
                history_only,
                forced_history,
                models,
                resolved,
                resolved_labels,
                selected,
                running,
                running_reasoning,
                reasoning,
                fast_mode,
                commands,
                authored,
                skills,
                aliases,
                context_model,
                context_result_window,
                unknown_frames,
                // Claude Code reconciles its schedule with its own reports, not
                // with the transcript.
                schedule,
                restore_durable_schedule,
                owned_schedule,
                // Background work belongs to the process: Claude Code keeps
                // agent tasks running across a reset, and their later reports
                // still name these.
                background_level,
                started_tasks,
                published_background_tasks,
                background_agents,
                restarted_agents,
                waiting_agents,
                agent_calls,
                unreported_agents,
                nested_calls,
                nested_messages,
                nested_tasks,
                // The command that cleared the conversation still has its own
                // turn, result and run to settle, and controls still in flight
                // are answered. State kept by generation can no longer match.
                execution,
                turn_start,
                turn_prompt,
                turn_prompt_received,
                idle_result,
                ended_interrupted,
                stop_marked,
                reported,
                retired_prompts,
                controls,
                permissions_asked,
                attention_generation,
                stop_requests,
                deferred_attention,
                suggestion_turn,
                courier_refused_turn,
                between_turn_stop_generation,
                interruption,
                // Owed to the courier, which takes it after this frame.
                courier_steer,
                // Settled above, or below once everything else is gone.
                activity,
                titles,
                usage,
                context_usage_stale,
                submissions,
                awaiting_courier,
                tracked_compaction,
            ],
            // The rest is the discarded conversation's.
            forget: [
                session_id,
                history,
                history_error,
                pending,
                retired,
                permissions,
                queued,
                send_now,
                send_now_request,
                hand_over,
                held_stop_notice,
                refused_calls,
                root_message_starts,
                root_results,
                turn_carriers,
                streams,
                stream_events,
                carrier_offsets,
                message_offsets,
                message_order,
                carrier_items,
                carrier_parent,
                carrier_order,
                retracted,
                retracted_order,
                tools,
                tool_bodies,
                labelled_agents,
                visible_task_rows,
                edit_tools,
                skill_loads,
                attached_files,
                loaded_skills,
                plan_calls,
                plan_tasks,
                tool_inputs,
                tool_input_order,
                dismissed_denials,
                blocked_calls,
                history_blocked_calls,
                proposals,
                tool_order,
                agent_order,
                tasks,
                report_tasks,
                command_tasks,
                subagent_tasks,
                foreground_tasks,
                task_outcomes,
                history_outcomes,
                launches,
                evicted_launches,
                failure_receipts,
                delivered_task_endings,
                handed_back,
                addressed_agents,
                agent_task_calls,
                ended_agents,
                superseded_agents,
                command_task_calls,
                unconfirmed_agents,
                recent_failed_agents,
                accepted_user_prompts,
                cache_read_tokens,
                cache_write_tokens,
                compaction_summary_due,
                compaction_failed,
                turn_unsupported_content,
                turn_visible_content,
            ],
        );

        for (_, submission) in std::mem::take(&mut self.submissions) {
            if submission.courier {
                self.drop_courier_steer(submission.admitted, submission.released, "cleared", step);
            }
        }
        // Nothing the courier sent is held any longer, whatever was.
        self.settle_awaiting_courier(step);
        // Whoever asked for a compaction hears that it went unconfirmed: no
        // later result can confirm it for a conversation that is gone.
        if self.tracked_compaction.take().is_some() {
            step.compaction = Some(crate::agent_execution::CompactionOutcome::Unconfirmed(
                "Claude reset the conversation before confirming compaction".into(),
            ));
        }
        step.events.push(Event::Reset {
            reason: "Claude reset the conversation".into(),
        });
        step.events.push(Event::OpeningHistoryComplete);
    }

    fn receive_frame(&mut self, frame: Value) -> Result<Step, String> {
        let mut step = Step::default();
        let kind = string(&frame, "type");
        let parent = frame["parent_tool_use_id"]
            .as_str()
            .filter(|parent| !parent.is_empty());
        if parent.is_some() || kind == "system" {
            self.observe_nested(&frame);
        }
        if parent.is_some_and(|parent| {
            self.nested_call(parent)
                || (self.nested_messages.contains(parent)
                    && !self.tools.contains_key(&ScopedId::new(None, parent)))
        }) {
            // Forwarded grandchildren have no independent transcript in the
            // lead conversation. Their launch/result tool row is retained in
            // the direct worker's transcript; their own stream and outcome
            // must neither create a peer nor settle that direct worker.
            return Ok(step);
        }
        // Reject only exact previously accepted receipts, before metadata or
        // lifecycle bookkeeping. An old child failure cannot re-block fresh
        // activity; parent result and unrelated SDK frames are untouched.
        let child = frame["parent_tool_use_id"]
            .as_str()
            .is_some_and(|id| !id.is_empty());
        let guarded = match kind {
            "result" => child,
            "stream_event" => child && string(&frame["event"], "type") == "error",
            "system" => string(&frame, "subtype") == "task_notification",
            _ => false,
        };
        let receipt = if guarded {
            scoped_failure_receipt(&frame)?
        } else {
            None
        };
        if receipt
            .as_ref()
            .is_some_and(|key| self.failure_receipts.contains(key))
        {
            return Ok(step);
        }
        // Optional predictions cannot announce or replace the conversation.
        let session = (kind != "prompt_suggestion")
            .then(|| frame["session_id"].as_str().filter(|id| !id.is_empty()))
            .flatten();
        if let Some(id) = session {
            validate_id(id)?;
            if self
                .session_id
                .as_deref()
                .is_some_and(|expected| expected != id)
            {
                return Err("Claude emitted a different session ID; refusing to join a different conversation".into());
            }
        }
        // A command can resume emitting after it went idle. Its explicitly
        // tagged activity cannot reopen the turn or take over a newer one.
        let reports_activity = match kind {
            "assistant" | "stream_event" | "command_lifecycle" | "tool_progress" | "result" => true,
            "system" => matches!(
                string(&frame, "subtype"),
                "session_state_changed" | "status" | "compact_boundary"
            ),
            _ => false,
        };
        if !child
            && reports_activity
            && frame["command_uuid"]
                .as_str()
                .is_some_and(|id| self.retired_prompts.iter().any(|retired| retired == id))
        {
            return Ok(step);
        }
        if kind == "result"
            && !child
            && (!self.matches_turn_command(&frame) || !self.new_root_result(frame["uuid"].as_str()))
        {
            return Ok(step);
        }
        if frame["parent_tool_use_id"].is_null() {
            self.fast_mode_metadata(&frame, &mut step);
        }
        if let Some(run) = self.execution
            && matches!(kind, "assistant" | "stream_event" | "result")
            && !child
            && self.matches_turn_command(&frame)
        {
            RunActivity::Scope.publish(run, &mut step.events);
        }
        if let Some(id) = session {
            if self.session_id.is_none() {
                self.session_id = Some(id.into());
            }
            // SessionStart hooks and other system frames name the session
            // before the CLI answers initialize. Only frames after it announce
            // the session: a resume is confirmed by that answer, and a fresh
            // conversation, as without hooks, by its first turn.
            if self.ready {
                step.events.push(Event::Session {
                    id: id.into(),
                    title: None,
                });
            }
        }
        match required(&frame, "type")? {
            "control_request" => return self.permission(frame),
            "control_cancel_request" => {
                self.retire(required(&frame, "request_id")?.into(), &mut step);
            }
            "conversation_reset" => self.reset_conversation(&mut step),
            "control_response" => {
                let response = &frame["response"];
                let id = required(response, "request_id")?;
                let request = self.controls.remove(id);
                if let Some(index) = self
                    .stop_requests
                    .iter()
                    .position(|stop| stop.request_id == id)
                    && let Some(stop) = self.stop_requests.remove(index)
                {
                    let generation = stop.generation;
                    // A gap Stop can settle its peer after the next turn
                    // starts, but that turn owns its own outcome and marker.
                    let pending = request.is_some()
                        && !(stop.in_courier_gap
                            && (generation != self.attention_generation
                                || self.turn_start.is_started()));
                    let owns_notice = (pending || !stop.in_courier_gap)
                        && self.held_stop_notice.as_ref().is_some_and(|notice| {
                            notice.generation == generation
                                && (stop.held_message.as_ref() == Some(&notice.peer)
                                    || pending
                                        && self
                                            .submissions
                                            .get(&notice.peer)
                                            .is_none_or(|submission| submission.released))
                        });
                    match string(response, "subtype") {
                        "success" => {
                            // What the stopped turn took in shows ahead of
                            // the notice that it stopped, whichever of the
                            // answer and the turn's end came first.
                            let shown = step.events.len();
                            let still_queued = &response["response"]["still_queued"];
                            if let Some(id) = stop.held_message.as_deref() {
                                self.release_courier_steer(id, still_queued, &mut step);
                            }
                            if owns_notice && (pending || still_queued.is_array()) {
                                let moved = step.events.len() > shown;
                                self.publish_held_stop_notice(&mut step, moved);
                            }
                            if pending && stop.in_courier_gap {
                                // This Stop answered for the held peer; the
                                // next parent start retains its own authority.
                                self.clear_between_turn_interrupts();
                            } else if pending {
                                self.controls.retain(|_, other| {
                                    interrupt_generation(other) != Some(generation)
                                });
                                self.interrupt_accepted(generation, stop.reader, &mut step);
                            }
                            self.settle_awaiting_courier(&mut step);
                            return Ok(step);
                        }
                        _ if !pending => return Ok(step),
                        "error" => {
                            // Either attempt can establish that Stop took. A
                            // refused retry cannot overrule an outstanding one.
                            if self
                                .controls
                                .values()
                                .any(|other| interrupt_generation(other) == Some(generation))
                            {
                                return Ok(step);
                            }
                            // Every Stop was refused, which says nothing of the
                            // message: the stop Claude Code recorded is drawn
                            // where it is.
                            if owns_notice {
                                self.publish_held_stop_notice(&mut step, false);
                            }
                            if let Some(ended) = self.deferred_attention.remove(&generation) {
                                self.finish_deferred(generation, ended, false, &mut step);
                                if step.suppress_current_notification {
                                    return Ok(step);
                                }
                            } else if generation == self.attention_generation {
                                // The turn goes on, as Claude Code last said,
                                // which a note of a compaction that failed
                                // before the Stop no longer is.
                                let stopping = self.stopping();
                                // A refusal leaves any earlier idle available
                                // for a later Stop that succeeds.
                                self.interruption = None;
                                if stopping {
                                    self.compaction_failed = false;
                                    step.events.push(self.turn_status());
                                }
                            }
                        }
                        _ => return Err("Unsupported Claude control response subtype".into()),
                    }
                }
                let Some(request) = request else {
                    return Ok(step);
                };
                let restoring_settings = request["_cagents_restore_setting"] == true;
                let send_now = self
                    .send_now_request
                    .as_ref()
                    .is_some_and(|request| request.id == id);
                if string(response, "subtype") == "error" {
                    if restoring_settings {
                        let control = string(&request, "subtype");
                        let setting = match control {
                            "set_model" => "model",
                            "set_permission_mode" => "permission mode",
                            _ => "runtime settings",
                        };
                        tracing::warn!(
                            control,
                            error = %string(response, "error"),
                            "Claude refused a saved setting during resume"
                        );
                        step.events.push(Event::Item(notice_item(
                            format!("restore-setting:{id}"),
                            &format!("Claude could not restore the previous {setting}"),
                            "The conversation continues with the launch defaults for the settings Claude could not restore.".into(),
                        )));
                        self.restore_next_setting(&mut step)?;
                        return Ok(step);
                    }
                    if send_now {
                        self.send_now_request = None;
                        self.set_send_now(None, &mut step);
                    }
                    if string(&request, "subtype") == "cancel_async_message"
                        && let Some(id) = request["message_uuid"].as_str()
                    {
                        // Claude kept the message. That answers the reader's
                        // take-back or removal, which says so where it was
                        // asked; the conversation itself did nothing wrong.
                        step.events.push(Event::QueueRemoval(chat::QueueRemoval {
                            id: id.into(),
                            removed: false,
                        }));
                        return Ok(step);
                    }
                    if string(&request, "subtype") == "initialize"
                        && request.get("promptSuggestions").is_some()
                    {
                        // Older CLIs may reject the optional SDK field. Retry
                        // the identical handshake once without suggestions.
                        let mut request = request.clone();
                        request.as_object_mut().unwrap().remove("promptSuggestions");
                        let retry = self.control(request)?;
                        step.writes.extend(retry.writes);
                        return Ok(step);
                    }
                    // A context figure asked for unprompted is display data a
                    // CLI may not offer; its absence leaves the figure the
                    // turns report, which is nothing the reader has to act
                    // on. A refresh the reader asked for still says why not.
                    if let Some(side) = request["_cagents_side"].as_str() {
                        step.events.push(Event::SideAnswer(chat::SideAnswer::failed(
                            side,
                            side_failure(response),
                        )));
                    } else if permission_control(&request) {
                        // The panel keeps the settings last reported, which
                        // the next read replaces.
                        self.permissions_asked = None;
                        let what = if request.get("_cagents_permission_update").is_some()
                            || request.get("_cagents_deferred_update").is_some()
                        {
                            "Claude couldn't change its permission settings"
                        } else {
                            "Claude couldn't report its permission settings"
                        };
                        step.events.push(Event::Error {
                            message: format!("{what}: {}", string(response, "error")),
                            fatal: false,
                        });
                    } else if request["_cagents_automatic"] != true {
                        let what = if request["send_now"] == true {
                            "send now"
                        } else {
                            string(&request, "subtype")
                        };
                        step.events.push(Event::Error {
                            message: format!("Claude {what}: {}", string(response, "error")),
                            fatal: string(&request, "subtype") == "initialize",
                        });
                    }
                } else if string(response, "subtype") != "success" {
                    return Err("Unsupported Claude control response subtype".into());
                } else {
                    match string(&request, "subtype") {
                        "side_question" => {
                            let id = string(&request, "_cagents_side");
                            step.events
                                .push(Event::SideAnswer(side_answer(id, &response["response"])));
                        }
                        "initialize" => {
                            if std::mem::take(&mut self.restore_durable_schedule)
                                && let Some(session) = &self.session_id
                            {
                                self.schedule.restore_durable(&self.cwd, session);
                            }
                            self.restore_next_setting(&mut step)?;
                            self.metadata(&response["response"], &mut step);
                            self.fast_mode_metadata(&response["response"], &mut step);
                            if let Some(mode) =
                                response["response"]["current_permission_mode"].as_str()
                            {
                                self.permission_mode(mode, false, &mut step);
                            }
                            self.status(self.activity.is_busy(), "Claude connected", &mut step);
                            self.context_usage_stale = true;
                            for key in [
                                "pending_permission_requests",
                                "pending_user_dialog_requests",
                            ] {
                                if let Some(requests) = response[key].as_array() {
                                    for pending in requests {
                                        let replay = self.permission(pending.clone())?;
                                        step.writes.extend(replay.writes);
                                        step.events.extend(replay.events);
                                    }
                                }
                            }
                        }
                        "set_model" => {
                            self.selected = request["model"].as_str().map(str::to_owned);
                            self.settings.model.clone_from(&self.selected);
                            if !self.activity.is_busy() {
                                if let Some(model) = request["model"].as_str() {
                                    self.observe_context_model(model, &mut step);
                                }
                                self.running = self
                                    .selected
                                    .as_ref()
                                    .map(|id| self.resolved.get(id).unwrap_or(id).clone());
                            }
                            self.metadata(&Value::Null, &mut step);
                            if !restoring_settings {
                                let next = self.control(json!({"subtype":"apply_flag_settings", "settings":{"effortLevel":request["_cagents_reasoning"]}}))?;
                                step.writes.extend(next.writes);
                            }
                            self.context_usage_stale = true;
                        }
                        "get_settings" => {
                            let snapshot =
                                super::claude_permissions::Snapshot::parse(&response["response"])?;
                            step.events
                                .push(Event::PermissionSettings(snapshot.settings.clone()));
                            if let Some(update) = request.get("_cagents_permission_update") {
                                let update =
                                    serde_json::from_value::<chat::PermissionSettingsUpdate>(
                                        update.clone(),
                                    )
                                    .map_err(
                                        |_| "Malformed pending Claude permission settings update",
                                    )?;
                                if let Err(message) = snapshot.confirm(&update) {
                                    step.events.push(Event::Error {
                                        message,
                                        fatal: false,
                                    });
                                } else {
                                    let (key, value) = snapshot.flag_setting(&update);
                                    self.settings.flags.insert(key.into(), value);
                                }
                            }
                            let deferred = request.get("_cagents_deferred_update").map(|update| {
                                serde_json::from_value::<chat::PermissionSettingsUpdate>(
                                    update.clone(),
                                )
                                .map_err(|_| "Malformed deferred Claude permission settings update")
                            });
                            let change = deferred.transpose()?.map(|update| {
                                snapshot.update(&update).map(|settings| (settings, update))
                            });
                            self.permissions = Some(snapshot);
                            self.permissions_asked = None;
                            match change {
                                Some(Ok((settings, update))) => {
                                    let next = self.ask_permissions(json!({"subtype":"apply_flag_settings", "settings":settings, "_cagents_permissions":true, "_cagents_permission_update":update}))?;
                                    step.writes.extend(next.writes);
                                }
                                Some(Err(message)) => step.events.push(Event::Error {
                                    message,
                                    fatal: false,
                                }),
                                None => {}
                            }
                        }
                        "apply_flag_settings"
                            if request["_cagents_permissions"].as_bool() == Some(true) =>
                        {
                            self.permissions = None;
                            let next = self.ask_permissions(json!({"subtype":"get_settings", "_cagents_permission_update":request["_cagents_permission_update"]}))?;
                            step.writes.extend(next.writes);
                        }
                        "apply_flag_settings" => {
                            let flags = request["settings"]
                                .as_object()
                                .ok_or("Malformed Claude flag settings request")?;
                            self.settings.flags.extend(flags.clone());
                            if let Some(enabled) = flags.get("fastMode").and_then(Value::as_bool) {
                                let mode = chat::FastMode {
                                    state: if enabled {
                                        chat::FastModeState::On
                                    } else {
                                        chat::FastModeState::Off
                                    },
                                    disabled_reason: None,
                                };
                                self.fast_mode = Some(mode.clone());
                                step.events.push(Event::FastMode(mode));
                                step.events.push(Event::Capabilities(self.capabilities()));
                                self.fast_mode_metadata(&response["response"], &mut step);
                            }
                            if let Some(effort) = flags.get("effortLevel") {
                                self.reasoning = effort.as_str().map(str::to_owned);
                                if !self.activity.is_busy() {
                                    self.running_reasoning = self.reasoning.clone();
                                }
                                self.metadata(&Value::Null, &mut step);
                            }
                        }
                        "set_permission_mode" => {
                            let mode = string(&request, "mode");
                            self.permission_mode(mode, true, &mut step);
                            if !restoring_settings {
                                let event =
                                    self.progress(format!("Claude permission mode: {mode}"));
                                step.events.push(event);
                            }
                        }
                        "interrupt" if request["send_now"] == true => {
                            // The turn's result or the messages starting say
                            // how it ended, and may have outrun this answer:
                            // only the request still in hand is updated.
                            if send_now {
                                match response["response"]["send_now"].as_str() {
                                    Some("delivering") => self
                                        .set_send_now(Some(chat::SendNow::Delivering), &mut step),
                                    Some("stopped") => {
                                        self.set_send_now(Some(chat::SendNow::Stopped), &mut step)
                                    }
                                    Some("nothing_waiting") => {
                                        self.set_send_now(Some(chat::SendNow::Declined), &mut step)
                                    }
                                    // A CLI that does not say what it did gives
                                    // nothing to show; the person may ask again.
                                    _ => {
                                        self.send_now_request = None;
                                        self.set_send_now(None, &mut step);
                                    }
                                }
                            }
                        }
                        "get_context_usage" => {
                            // A model change, reset or compaction after an
                            // automatic request makes its answer stale.
                            if request["_cagents_automatic"] != true || !self.context_usage_stale {
                                self.context_report(&response["response"]);
                                step.events.push(Event::Usage(self.usage.clone()));
                            }
                        }
                        _ => {}
                    }
                    if restoring_settings {
                        self.restore_next_setting(&mut step)?;
                    }
                }
            }
            "assistant" | "user" => {
                // The replay acknowledgement can precede consumption. Its
                // stable IDs will upsert the deferred items after delivery.
                let awaiting_delivery = string(&frame, "type") == "user"
                    && frame["uuid"].as_str().is_some_and(|id| {
                        self.submissions
                            .get(id)
                            .is_some_and(|submission| submission.deferred.is_some())
                    });
                if !awaiting_delivery {
                    if actual_user_prompt(&frame)
                        && frame["parent_tool_use_id"]
                            .as_str()
                            .is_none_or(str::is_empty)
                        && let Some(id) = frame["uuid"].as_str()
                    {
                        self.turn_prompt_received |= self.is_turn_prompt(Some(id));
                        if !self.submissions.contains_key(id) {
                            self.accept_user_prompt(id, &mut step);
                        }
                    }
                    self.message(&frame, &mut step)?;
                    if string(&frame, "parent_tool_use_id").is_empty()
                        && frame["isReplay"] != true
                        && frame["isSidechain"] != true
                        && string(&frame, "teamName").is_empty()
                        && !model_only(&frame)
                        && !(frame["type"] == "user" && stop_record(&frame["message"]))
                        && let Some(id) = frame["uuid"].as_str()
                        && !self.retracted.contains(id)
                    {
                        self.turn_carriers.observe(id);
                    }
                }
            }
            "stream_event" => {
                if !guarded
                    && let Some(id) = frame["uuid"].as_str()
                    && !self.stream_events.record(id)
                {
                    return Ok(step);
                }
                if !child && frame["isReplay"] != true && self.matches_turn_command(&frame) {
                    self.idle_result = None;
                }
                let event_start = step.events.len();
                self.stream(&frame, &mut step)?;
                if let Some(parent) = frame["parent_tool_use_id"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                {
                    route_subagent_events(&mut step.events, event_start, parent);
                }
            }
            "result" => {
                // A delegated result still carries scoped permission evidence,
                // even though it must never settle the parent turn.
                for denial in frame["permission_denials"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .take(chat::PermissionDenial::LIMIT)
                {
                    self.permission_denied(
                        frame["parent_tool_use_id"].as_str(),
                        denial,
                        &mut step,
                    )?;
                }
                if let Some(parent) = frame["parent_tool_use_id"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                {
                    // A child result settles this exact delegated turn, not the
                    // parent's prompt, usage, interrupt or accepted execution.
                    let errors = content_text(&frame["errors"]);
                    let detail = if !errors.is_empty() {
                        errors
                    } else {
                        string(&frame, "result").to_owned()
                    };
                    let status = if self.ended_agent(parent) == Some(ToolStatus::Stopped) {
                        ToolStatus::Stopped
                    } else if frame["is_error"].as_bool() == Some(true) {
                        ToolStatus::Failed
                    } else if self.waiting_agents.contains(parent) {
                        // Its turn ending is what put it in this state, and
                        // only a notice can say it has finished its work.
                        ToolStatus::Waiting
                    } else {
                        ToolStatus::Succeeded
                    };
                    if status != ToolStatus::Waiting {
                        self.background_agents.remove(parent);
                    }
                    if let Some(tool) = self.tools.get_mut(&ScopedId::new(None, parent))
                        && !matches!(tool.kind, ToolKind::Command(_) | ToolKind::Changes)
                    {
                        tool.status = Some(status);
                    }
                    let settled = |task: &String| {
                        self.agent_task_calls
                            .iter()
                            .any(|(tool, known)| tool == parent && known == task)
                            || self
                                .agent_calls
                                .iter()
                                .any(|(known, tool)| tool == parent && known == task)
                    };
                    let settled = self
                        .tasks
                        .iter()
                        .chain(&self.started_tasks)
                        .filter(|task| settled(task))
                        .cloned()
                        .collect::<Vec<_>>();
                    for task in settled {
                        self.tasks.retain(|running| running != &task);
                        self.task_ended(&task, status);
                    }
                    self.end_stream(parent, &mut step);
                    if frame["is_error"].as_bool() == Some(true) && !detail.is_empty() {
                        step.events.push(Event::SubagentItem {
                            id: parent.into(),
                            item: child_failure_item(&frame, "result-error", detail.clone()),
                        });
                    }
                    step.events.push(Event::Subagent {
                        id: parent.into(),
                        kind: String::new(),
                        description: String::new(),
                        status: Some(status),
                        background: None,
                        model: None,
                        waiting: Some(false),
                        detail: Some(if status == ToolStatus::Waiting {
                            WAITING_ON_BACKGROUND.to_owned()
                        } else {
                            detail
                        }),
                    });
                    self.remember_failure_receipt(receipt);
                    return Ok(step);
                }
                if frame["parent_tool_use_id"].is_null() {
                    self.observe_title(&mut step);
                }
                // A successful reply must not look empty when its only content
                // could not be shown. The private content itself stays omitted.
                if std::mem::take(&mut self.turn_unsupported_content)
                    && !std::mem::take(&mut self.turn_visible_content)
                    && frame["is_error"] != true
                {
                    step.events.push(Event::Item(unsupported_content_item(
                        frame["uuid"]
                            .as_str()
                            .map(str::to_owned)
                            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
                    )));
                }
                self.turn_visible_content = false;
                self.retire_turn_submission(&mut step);
                // The turn made way for messages the person asked to send now.
                // How it ended is that request's doing, not a failure or a
                // stop of theirs, and the turn it made way for carries on
                // the work, and so the run that asked for it: that turn's
                // own result settles both.
                let made_way = self.result_made_way(&frame);
                // Until the messages it made way for start, the conversation
                // is still at work on them.
                let handing_over = made_way && !self.queued.is_empty();
                self.send_now_request = None;
                // The control request is over, but the queue is still on its
                // way. Its next turn can compact before starting any message.
                self.set_send_now(handing_over.then_some(chat::SendNow::Stopped), &mut step);
                if made_way {
                    // Its stop record has already been drawn where it was.
                    self.stop_marked = false;
                }
                let can_suggest = !made_way
                    && frame["parent_tool_use_id"].is_null()
                    && frame["is_error"] != true
                    && frame["subtype"] == "success"
                    && self.interruption.is_none()
                    && !self.stop_marked
                    && self.turn_start.is_started();
                let had_turn = self.activity.is_busy();
                let interruption = self.interruption.take();
                let native_stop = std::mem::take(&mut self.stop_marked);
                // An acknowledgement can race natural completion. Older
                // providers leave the terminal reason out, so keep using the
                // acknowledgement when the result gives no explicit verdict.
                let stopped = !made_way
                    && (native_stop
                        || (matches!(interruption, Some(StopProgress::Accepted { .. }))
                            && frame["terminal_reason"] != "completed"));
                let result_id = frame["uuid"]
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
                let carriers = std::mem::take(&mut self.turn_carriers);
                let stop = carriers.finish(
                    format!("{result_id}:stopped"),
                    frame["command_uuid"].as_str(),
                );
                let mut result_error =
                    (frame["is_error"] == true && !stopped && !made_way).then(|| {
                        let errors = content_text(&frame["errors"]);
                        if !errors.is_empty() {
                            errors
                        } else if !string(&frame, "result").is_empty() {
                            string(&frame, "result").into()
                        } else {
                            format!("Claude result: {}", string(&frame, "subtype"))
                        }
                    });
                if self.tracked_compaction.as_ref().is_some_and(|compaction| {
                    frame["command_uuid"]
                        .as_str()
                        .is_none_or(|id| id == compaction.prompt)
                }) && let Some(compaction) = self.tracked_compaction.take()
                {
                    use crate::agent_execution::CompactionOutcome::{
                        Completed, Failed, Unconfirmed,
                    };
                    step.compaction = Some(if stopped || made_way {
                        Failed("Claude compaction was interrupted".into())
                    } else if frame["is_error"] == true {
                        let errors = content_text(&frame["errors"]);
                        let detail = if !errors.is_empty() {
                            errors
                        } else {
                            frame["result"]
                                .as_str()
                                .filter(|text| !text.is_empty())
                                .unwrap_or("Claude compaction failed")
                                .into()
                        };
                        Failed(detail)
                    } else if compaction.boundary && frame["subtype"] == "success" {
                        Completed
                    } else {
                        Unconfirmed("Claude did not report a manual compaction boundary".into())
                    });
                }
                if stopped {
                    self.settle_stopped_calls(None, &mut step);
                    if native_stop {
                        let generation = self.attention_generation;
                        self.controls
                            .retain(|_, request| interrupt_generation(request) != Some(generation));
                    } else {
                        self.save_stop(self.session_id.as_deref(), &stop);
                        step.events
                            .push(Event::Item(chat::stopped_notice(stop.id.clone())));
                    }
                }
                if had_turn || frame["uuid"].as_str().is_some() {
                    TurnBoundary::Settled.publish(&mut step.events);
                }
                self.hand_over = handing_over.then(|| format!("claude:{result_id}"));
                if !handing_over && (had_turn || frame["uuid"].as_str().is_some()) {
                    use crate::notifications::Kind;
                    let key = Some(format!("claude:{result_id}"));
                    let outcome = if stopped {
                        Kind::Cancelled
                    } else if frame["is_error"].as_bool() == Some(true) && !made_way {
                        Kind::Failed
                    } else {
                        Kind::Succeeded
                    };
                    let execution = self.execution.take();
                    if let Some(run) = execution {
                        RunActivity::Settled.publish(run, &mut step.events);
                    }
                    // A late acknowledgement can only change the outcome
                    // of an abort-shaped error or a named abort.
                    let awaiting_stop = interruption == Some(StopProgress::Pending) && !stopped;
                    if awaiting_stop
                        && cut_short(&frame)
                        && (frame["is_error"] == true || frame["terminal_reason"].is_string())
                    {
                        self.deferred_attention.insert(
                            self.attention_generation,
                            DeferredAttention {
                                deadline: Instant::now() + STOP_REPLY_GRACE,
                                key,
                                outcome,
                                execution,
                                session: self.session_id.clone(),
                                stop,
                                abort_diagnostic: result_error.take(),
                            },
                        );
                    } else {
                        if awaiting_stop {
                            let generation = self.attention_generation;
                            self.controls.retain(|_, request| {
                                interrupt_generation(request) != Some(generation)
                            });
                        }
                        publish_turn_outcome(key, outcome, execution, &mut step);
                    }
                }
                self.advance_attention_generation();
                self.activity.end_turn();
                self.suggestion_turn = (can_suggest && self.pending.is_empty()).then(|| {
                    (
                        self.attention_generation,
                        format!("claude:{}", self.attention_generation),
                    )
                });
                // Background agents have their own status. They must not
                // prevent new input once the main turn has ended. A message
                // the courier steered in that the turn ended before taking
                // starts the next: until then the conversation is not free
                // for a run, a compaction or closing.
                let courier_held = self.courier_held();
                let busy = !self.pending.is_empty() || handing_over || courier_held;
                self.awaiting_courier = courier_held && !handing_over;
                self.ended_interrupted = stopped;
                // A compaction is over with its turn, even one that hands
                // over to the queued messages.
                self.activity.set_compacting(false);
                // The turn is over: its stop shows now, whatever the answer
                // to the Stop says later.
                self.show_held_stop_notice(&mut step);
                self.status(
                    busy,
                    if handing_over {
                        "Claude is starting the queued messages"
                    } else if courier_held && self.pending.is_empty() {
                        "Claude is starting a message from another session"
                    } else if busy {
                        "Claude turn ended; decisions remain"
                    } else if stopped {
                        chat::TURN_INTERRUPTED
                    } else {
                        "Claude turn complete"
                    },
                    &mut step,
                );
                self.end_stream("", &mut step);
                // Result input totals span multiple API calls; they are not the
                // context occupancy of the last individual model call.
                if let Some(tokens) = frame["usage"]["input_tokens"].as_u64() {
                    self.usage.input_tokens = tokens;
                }
                if let Some(tokens) = frame["usage"]["output_tokens"].as_u64() {
                    self.usage.output_tokens = tokens;
                }
                if let Some(cost) = frame["total_cost_usd"]
                    .as_f64()
                    .filter(|v| v.is_finite() && *v >= 0.0)
                {
                    self.usage.cost_microusd = Some((cost * 1_000_000.0).round() as u64);
                }
                if let Some(models) = frame["modelUsage"].as_object() {
                    let model = self.context_model.as_deref().or(self.running.as_deref());
                    let data = match model {
                        Some(model) => models.get(model).or_else(|| {
                            // Model usage can be keyed by a provider-specific
                            // request ID. A unique canonical match still
                            // identifies the model the assistant reported.
                            let mut matches = models
                                .values()
                                .filter(|entry| entry["canonicalModel"].as_str() == Some(model));
                            let entry = matches.next()?;
                            matches.next().is_none().then_some(entry)
                        }),
                        // Local turns can repeat cumulative usage for a prior
                        // model, so a sole row only helps without a model ID.
                        None if models.len() == 1 => models.values().next(),
                        None => None,
                    };
                    if let Some(window) = data
                        .and_then(|data| data["contextWindow"].as_u64())
                        .filter(|window| *window > 0)
                    {
                        let previous = self.context_result_window.replace(window);
                        if previous != Some(window) || self.usage.context_limit == 0 {
                            self.usage.context_limit = window;
                        }
                        if previous.is_some_and(|previous| previous != window) {
                            self.usage.compact_limit = None;
                            self.context_usage_stale = true;
                        }
                    }
                }
                step.events.push(Event::Usage(self.usage.clone()));
                if let Some(message) = result_error {
                    step.events.push(Event::Error {
                        message,
                        fatal: false,
                    });
                }
            }
            "system" => self.system(&frame, &mut step)?,
            "auth_status" => {
                let output = content_text(&frame["output"]);
                let event = self.progress(format!("Claude authentication: {output}"));
                step.events.push(event);
                if let Some(error) = frame["error"].as_str() {
                    step.events.push(Event::Error {
                        message: error.into(),
                        fatal: false,
                    });
                }
                for token in output.split_whitespace() {
                    if token.starts_with("https://") {
                        step.events.push(Event::OpenUrl { url:token.into(), instructions:"Complete Claude authentication in your browser; never share authentication codes in chat".into() });
                    }
                }
            }
            "command_lifecycle" => {
                // UUID-tagged user messages receive these transport lifecycle
                // notifications. A submitted command can be refused here.
                let state = required(&frame, "state")?;
                // A turn Claude Code starts on schedule has no message of its
                // own on the wire; a notice stands for its prompt.
                if !child && let Some(notice) = self.schedule.fired(&frame, self.schedule.now()) {
                    step.events.push(Event::Item(notice));
                }
                if let Some(id) = frame["command_uuid"].as_str() {
                    // Claude Code 2.1.325 also refuses a command outright.
                    let dropped = matches!(state, "cancelled" | "discarded" | "refused");
                    if !child && self.turn_prompt.as_deref() == Some(id) {
                        if matches!(state, "queued" | "started" | "completed") {
                            self.turn_prompt_received = true;
                        }
                        if matches!(state, "queued" | "started") {
                            self.idle_result = None;
                        }
                    }
                    if dropped
                        && self
                            .tracked_compaction
                            .as_ref()
                            .is_some_and(|compact| compact.prompt == id)
                    {
                        self.tracked_compaction = None;
                        step.compaction = Some(crate::agent_execution::CompactionOutcome::Failed(
                            "Claude discarded the compaction command".into(),
                        ));
                    }
                    if !dropped
                        && let Some(message) = self.submissions.get_mut(id)
                        && message.courier
                    {
                        // Claude Code holds the courier's message from here
                        // on: it runs in this turn, or after it if none is
                        // left. The courier hears as it starts.
                        message.admitted = true;
                    }
                    if state == "queued" {
                        if let Some(message) = self.submissions.get_mut(id) {
                            message.admitted = true;
                            if !message.courier && !self.queued.iter().any(|queued| queued.id == id)
                            {
                                self.queued.push(message.input.preview.clone());
                            }
                        }
                    } else if matches!(state, "started" | "completed") || dropped {
                        if matches!(state, "started" | "completed")
                            && self.submissions.contains_key(id)
                        {
                            self.accept_user_prompt(id, &mut step);
                        }
                        // A courier message is delivered as it starts; one
                        // dropped is answered below, and one let go of at a
                        // Stop was answered then.
                        if matches!(state, "started" | "completed")
                            && self.submissions.get(id).is_some_and(|submission| {
                                submission.courier && !submission.released
                            })
                        {
                            self.courier_steer = Some(Ok(()));
                        }
                        if state == "started"
                            && (self.submissions.contains_key(id)
                                || self.turn_prompt.as_deref() == Some(id))
                        {
                            self.awaiting_courier = false;
                            // Claude Code starts what it holds in order, so
                            // one it let go of before this is not coming.
                            self.submissions
                                .retain(|other, submission| other == id || !submission.released);
                            if self.turn_prompt.is_none()
                                && (!self.turn_start.is_confirmed() || self.hand_over.is_some())
                            {
                                self.turn_prompt = Some(id.into());
                            }
                            if self.hand_over.take().is_some() {
                                self.set_send_now(None, &mut step);
                            }
                            if self
                                .turn_prompt
                                .as_deref()
                                .is_none_or(|prompt| prompt == id)
                            {
                                self.confirm_turn_start(&mut step);
                            }
                            self.turn_carriers.observe(id);
                            self.status(true, WORKING, &mut step);
                        }
                        self.queued.retain(|message| message.id != id);
                        if self.queued.is_empty() {
                            self.finish_hand_over(&mut step);
                        }
                        if dropped && self.turn_start.is_submitted(id) {
                            self.finish_rejected_prompt(id, state, &frame, &mut step);
                        }
                        if let Some(submission) = self.submissions.remove(id)
                            && let Some(items) = submission.deferred
                        {
                            if matches!(state, "started" | "completed") {
                                step.events.extend(items.into_iter().map(Event::Item));
                            } else if submission.courier {
                                // Never shown, so nothing is taken back; the
                                // courier delivers it later.
                                self.remember_retracted(id);
                                self.drop_courier_steer(
                                    submission.admitted,
                                    submission.released,
                                    state,
                                    &mut step,
                                );
                            } else {
                                // A delayed replay acknowledgement must not
                                // resurrect a message the provider discarded.
                                self.remember_retracted(id);
                                step.events.push(Event::QueueRemoval(chat::QueueRemoval {
                                    id: id.into(),
                                    removed: true,
                                }));
                            }
                        }
                    }
                    step.events.push(Event::QueueChanged(self.queued.clone()));
                    self.settle_send_now(&mut step);
                }
                step.events
                    .push(self.progress(format!("Claude command {}", required(&frame, "state")?)));
            }
            "tool_progress" => {
                if !child && self.matches_turn_command(&frame) {
                    self.idle_result = None;
                }
                step.events.push(self.progress(format!(
                    "{} running ({} seconds)",
                    string(&frame, "tool_name"),
                    frame["elapsed_time_seconds"]
                )));
            }
            "tool_use_summary" => {
                step.events.push(Event::Item(text_item(
                    required(&frame, "uuid")?.into(),
                    Role::System,
                    string(&frame, "summary").into(),
                    false,
                )));
            }
            "rate_limit_event" => {
                let info = &frame["rate_limit_info"];
                if let Some(update) = account::claude::parse_rate_limit_event(info) {
                    step.events
                        .push(Event::AccountUsage(LiveReport::Claude(update)));
                }
                let detail = rate_limit_detail(info);
                if !detail.is_empty() {
                    let event = self.progress(detail);
                    step.events.push(event);
                }
            }
            "prompt_suggestion" => {
                // Claude's SDK emits at most one suggestion after each result,
                // with session identity but no turn ID. Accept only the current
                // result-delimited idle generation; new input invalidates it.
                if !self.activity.is_busy()
                    && frame["session_id"].as_str() == self.session_id.as_deref()
                    && self.session_id.is_some()
                    && let Some((generation, source)) = self.suggestion_turn.take()
                    && generation == self.attention_generation
                    && let Some(text) = frame["suggestion"].as_str()
                    && chat::PromptSuggestion::valid_text(text)
                {
                    step.events.push(Event::PromptSuggestion {
                        session_id: self.session_id.clone().unwrap(),
                        source,
                        text: text.into(),
                    });
                }
            }
            "keep_alive" => {}
            other => self.warn_unknown("frame", other),
        }
        self.remember_failure_receipt(receipt);
        Ok(step)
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

impl History {
    /// About how many items the links not handed over hold, once a page of
    /// `links` of them held `items`: exact when none are left. Links hold
    /// items at different rates, as a tool's result joins its call, so this
    /// is at the rate of every page handed over so far.
    fn unfetched(&mut self, links: usize, items: usize) -> u64 {
        self.handed.0 += links;
        self.handed.1 += items;
        let (links, items) = self.handed;
        if self.offset == 0 {
            0
        } else if links == 0 {
            self.offset as u64
        } else {
            // A link left is history that exists, however few items it is
            // estimated to hold.
            ((self.offset as f64 * items as f64 / links as f64).round() as u64).max(1)
        }
    }
    /// The account configuration and resolved directory whose transcript a
    /// launch resumes. Only a launch that names neither exactly fails here.
    fn locate(launch: &Launch, id: &str) -> Result<(PathBuf, PathBuf), super::SetupError> {
        validate_id(id).map_err(super::SetupError::Invalid)?;
        let saved_cwd = &launch.recipe.working_directory;
        let cwd = match saved_cwd.canonicalize() {
            Ok(cwd) => cwd,
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    && saved_cwd.is_absolute()
                    && saved_cwd.components().all(|part| {
                        matches!(
                            part,
                            std::path::Component::RootDir | std::path::Component::Normal(_)
                        )
                    }) =>
            {
                saved_cwd.clone()
            }
            Err(error) => {
                return Err(super::SetupError::Unavailable(format!(
                    "Cannot resolve Claude session directory: {error}"
                )));
            }
        };
        let config = config_dir(launch, &cwd).ok_or("Cannot locate Claude config without HOME")?;
        Ok((config, cwd))
    }

    fn open(
        config: &Path,
        cwd: &Path,
        id: &str,
        saved_root: Option<&Path>,
    ) -> Result<Self, HistoryUnavailable> {
        let path = crate::agent::claude_transcript_for_start(config, cwd, id).map_err(|error| {
            let error = match error {
                crate::agent::ClaudeTranscriptError::Missing(diagnostic) => {
                    return HistoryUnavailable::Missing(diagnostic);
                }
                crate::agent::ClaudeTranscriptError::Invalid(message) => {
                    super::SetupError::Invalid(message)
                }
                crate::agent::ClaudeTranscriptError::Unavailable(message) => {
                    super::SetupError::Unavailable(message)
                }
            };
            if crate::agent::claude_transcript_exists(config, cwd, id) {
                HistoryUnavailable::Unreadable(error)
            } else {
                HistoryUnavailable::Unconfirmed(error)
            }
        })?;
        let mut options = std::fs::OpenOptions::new();
        use std::os::unix::fs::OpenOptionsExt as _;
        options
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        let file = options.open(&path).map_err(|error| {
            let diagnostic = format!(
                "Cannot open exact Claude transcript at {}: {error}",
                path.display()
            );
            if error.kind() == std::io::ErrorKind::NotFound {
                HistoryUnavailable::Missing(diagnostic)
            } else {
                HistoryUnavailable::Unreadable(super::SetupError::Unavailable(diagnostic))
            }
        })?;
        let stops = saved_root
            .map(|root| stop_markers::load(root, id))
            .transpose()
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "Cannot read saved Claude stop markers");
                None
            })
            .unwrap_or_default();
        let mut history = Self::index_for_start(file, id, 32 * 1024 * 1024, 200_000, stops)
            .map_err(HistoryUnavailable::Unreadable)?;
        history.subagent_dir = Some(path.with_extension("").join("subagents"));
        history.blocked_calls = saved_root
            .map(|root| blocked_calls::load(root, id))
            .transpose()
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "Cannot read saved Claude blocked calls");
                None
            })
            .into_iter()
            .flatten()
            .collect();
        if let Some(root) = saved_root {
            saved::remember_claude(
                root,
                id,
                &saved::Source::claude(config.to_owned(), cwd.to_owned()),
            );
        }
        Ok(history)
    }
    #[cfg(test)]
    fn index(file: File, id: &str) -> Result<Self, String> {
        Self::index_with_tool_budget(file, id, 32 * 1024 * 1024, 200_000)
    }
    #[cfg(test)]
    fn index_with_tool_budget(
        file: File,
        id: &str,
        tool_bytes_limit: usize,
        tool_count_limit: usize,
    ) -> Result<Self, String> {
        Self::index_for_start(file, id, tool_bytes_limit, tool_count_limit, Vec::new())
            .map_err(|error| error.to_string())
    }
    fn index_for_start(
        file: File,
        id: &str,
        tool_bytes_limit: usize,
        tool_count_limit: usize,
        stops: Vec<StopReceipt>,
    ) -> Result<Self, super::SetupError> {
        Self::index_through(file, id, tool_bytes_limit, tool_count_limit, stops, None)
    }

    fn index_through(
        mut file: File,
        id: &str,
        tool_bytes_limit: usize,
        tool_count_limit: usize,
        stops: Vec<StopReceipt>,
        through: Option<u64>,
    ) -> Result<Self, super::SetupError> {
        use std::io::BufRead as _;
        let read_started = SystemTime::now();
        let metadata = file
            .metadata()
            .map_err(|e| super::SetupError::Unavailable(e.to_string()))?;
        if !metadata.is_file() || metadata.len() > 256 * 1024 * 1024 {
            return Err("Claude transcript must be a regular file smaller than 256 MiB".into());
        }
        if through.is_some_and(|end| end > metadata.len()) {
            return Err(super::SetupError::Unavailable(
                "Claude transcript changed while rereading its final record".into(),
            ));
        }
        let end = through.unwrap_or(metadata.len());
        let mut reader = std::io::BufReader::new((&mut file).take(end));
        let mut nodes = HashMap::<String, HistoryNode>::new();
        let mut parents = std::collections::HashSet::new();
        let mut message_offsets = HashMap::<String, usize>::new();
        let mut retracted = std::collections::HashSet::<String>::new();
        let mut task_notices = Vec::new();
        let mut user_prompts = HashSet::new();
        let mut provider_stops = HashMap::new();
        let mut refused_results = HashSet::new();
        let mut main_message: Option<String> = None;
        let mut position = 0;
        let mut line = Vec::new();
        let mut tool_ref_bytes = 0_usize;
        let mut tool_ref_count = 0_usize;
        let mut skipped = Vec::<Skipped>::new();
        let mut tail = None;
        while position < end {
            line.clear();
            let count = std::io::Read::by_ref(&mut reader)
                .take(MAX_PAYLOAD as u64 + 1)
                .read_until(b'\n', &mut line)
                .map_err(|e| super::SetupError::Unavailable(e.to_string()))?;
            if count == 0 {
                break;
            }
            if count > MAX_PAYLOAD {
                // An oversized record is a tool's output or an attachment;
                // skip the rest of it and keep the conversation readable.
                let mut record = skipped_record(&line, position as usize, true);
                let mut length = count as u64;
                if record.kind.as_deref() == Some("user")
                    && record.shown()
                    && record.parent.as_ref().and_then(Option::as_ref).is_some()
                    && oversized_result::has_header(&line)
                {
                    let (result, remaining) = oversized_result::read(&line, &mut reader, id)
                        .map_err(|e| super::SetupError::Unavailable(e.to_string()))?;
                    if let Some(result) = result {
                        record.uuid = Some(result.carrier);
                        record.parent = Some(Some(result.parent));
                        record.oversized_tool_result = Some(result.tool);
                    }
                    length += remaining;
                } else {
                    while line.last() != Some(&b'\n') {
                        line.clear();
                        let more = std::io::Read::by_ref(&mut reader)
                            .take(MAX_PAYLOAD as u64)
                            .read_until(b'\n', &mut line)
                            .map_err(|e| super::SetupError::Unavailable(e.to_string()))?;
                        if more == 0 {
                            break;
                        }
                        length += more as u64;
                    }
                }
                skipped.push(record);
                position += length;
                continue;
            }
            let mut record_offset = position;
            position += count as u64;
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            let (value, count) = match serde_json::from_slice::<Value>(&line) {
                Ok(value) => (value, count),
                Err(_) => {
                    if line.last() != Some(&b'\n') && through.is_none() {
                        tail = Some((
                            skipped_record(&line, record_offset as usize, false),
                            position,
                        ));
                        break;
                    }
                    // A record a crash cut short holds nothing that can be
                    // shown. Claude Code appends its next record to the same
                    // line, and that one is whole.
                    let trailing = trailing_record(&line);
                    let end = trailing.as_ref().map_or(line.len(), |(start, _)| *start);
                    skipped.push(skipped_record(&line[..end], record_offset as usize, false));
                    let Some((start, value)) = trailing else {
                        continue;
                    };
                    record_offset += start as u64;
                    (value, count - start)
                }
            };
            if value["sessionId"].as_str().is_some_and(|value| value != id) {
                return Err("Claude transcript contains another session identity".into());
            }
            let main = value["isSidechain"].as_bool() != Some(true)
                && value["teamName"].as_str().is_none_or(str::is_empty);
            let top_level = main && string(&value, "parent_tool_use_id").is_empty();
            let recorded_notice = recorded_notification(&value).is_some();
            let task_notice = recorded_notice
                || (string(&value, "type") == "system"
                    && matches!(
                        string(&value, "subtype"),
                        "task_started" | "task_progress" | "task_notification" | "task_updated"
                    ));
            let user_prompt = main && !task_notice && actual_user_prompt(&value);
            if user_prompt {
                user_prompts.insert(record_offset);
            }
            if main && task_notice {
                if task_notices.len() >= 200_000 {
                    return Err(
                        "Claude transcript exceeds the task notification index limit".into(),
                    );
                }
                task_notices.push((record_offset, count as u64, 0));
            }
            for field in ["supersedes", "retracted_message_uuids"] {
                if let Some(ids) = value[field].as_array() {
                    retracted.extend(ids.iter().filter_map(Value::as_str).map(str::to_owned));
                }
            }
            if !matches!(
                string(&value, "type"),
                "user" | "assistant" | "progress" | "system" | "attachment"
            ) {
                continue;
            }
            let Some(uuid) = value["uuid"].as_str() else {
                continue;
            };
            let mut tool_result_carrier = false;
            let mut turn_boundary = top_level && user_prompt;
            if top_level && value["type"] == "user" {
                let content = &value["message"]["content"];
                let results = content.as_array().filter(|blocks| {
                    !blocks.is_empty() && blocks.iter().all(|block| block["type"] == "tool_result")
                });
                tool_result_carrier = results.is_some();
                if stop_record(&value["message"]) {
                    provider_stops.insert(record_offset, uuid.to_owned());
                    turn_boundary = true;
                } else if !stops.is_empty()
                    && results
                        .is_some_and(|blocks| blocks.iter().all(|block| block["is_error"] == true))
                {
                    refused_results.insert(record_offset);
                }
                turn_boundary |= value["turnOrigin"] == "scheduled";
            }
            if nodes.len() >= 200_000 {
                return Err("Claude transcript exceeds the history index limit".into());
            }
            let message = matches!(string(&value, "type"), "user" | "assistant");
            // Legacy messages omitted parentUuid and followed file order.
            // An explicit null is a branch root, never an omitted link. A
            // rewritten legacy carrier keeps its already established parent.
            let parent = match value.get("parentUuid") {
                Some(parent) => parent.as_str().map(str::to_owned),
                None if main && message => nodes.get(uuid).map_or_else(
                    || main_message.clone().filter(|parent| parent != uuid),
                    |node| node.parent.clone(),
                ),
                None => None,
            };
            if let Some(parent) = &parent {
                parents.insert(parent.clone());
            }
            // A manual compaction's output repeats the summary shown above it.
            let queued_notice = top_level && recorded_notice && value["type"] == "attachment";
            let visible = queued_notice
                || (message
                    && (!model_only(&value)
                        || saved_context_shown(&value)
                        || schedule::recorded_run(&value))
                    && main
                    && value["repeatsCompactSummary"].as_bool() != Some(true));
            // A rewritten record keeps what it first said: where it was, the
            // parent it had, and the boundary it was.
            let previous = nodes.get_mut(uuid);
            let first_order = previous
                .as_ref()
                .map_or(record_offset as usize, |node| node.first_order);
            let first_parent = previous.as_ref().and_then(|node| {
                node.first_parent
                    .clone()
                    .or_else(|| (node.parent != parent).then(|| node.parent.clone()))
            });
            let compaction = previous
                .and_then(|node| node.compaction.take())
                .or_else(|| {
                    (parent.is_none()
                        && string(&value, "type") == "system"
                        && string(&value, "subtype") == "compact_boundary")
                        .then(|| Compaction {
                            logical_parent: value["logicalParentUuid"].as_str().map(str::to_owned),
                            preceding: main_message.clone(),
                        })
                });
            if message && main {
                main_message = Some(uuid.to_owned());
            }
            let compact_record = if !visible {
                None
            } else if value["isCompactSummary"].as_bool() == Some(true) {
                Some(CompactRecord::Summary)
            } else {
                value["message"]["content"]
                    .as_str()
                    .and_then(slash_command_prompt)
                    .is_some_and(|command| {
                        command
                            .split_once(' ')
                            .map_or(command.as_str(), |(name, _)| name)
                            == "/compact"
                    })
                    .then_some(CompactRecord::Command)
            };
            let message_id = value["message"]["id"].as_str().unwrap_or(uuid);
            let base = nodes
                .get(uuid)
                .map(|node| node.range.2)
                .unwrap_or_else(|| *message_offsets.get(message_id).unwrap_or(&0));
            message_offsets.insert(
                message_id.into(),
                base + value["message"]["content"].as_array().map_or(1, Vec::len),
            );
            let range = (record_offset, count as u64, base);
            let order = record_offset as usize;
            // Rewritten UUID carriers replace their index entry. Charge the
            // references actually retained, not all prior serialized carriers.
            if let Some(previous) = nodes.get(uuid) {
                tool_ref_count -= previous.tool_refs.len();
                tool_ref_bytes -=
                    history_branches::details_bytes(&previous.agents, &previous.result);
                tool_ref_bytes -= previous
                    .tool_refs
                    .iter()
                    .map(|(id, _, _)| id.len() + 64)
                    .sum::<usize>();
            }
            let mut tool_refs = Vec::new();
            if message
                && main
                && let Some(blocks) = value["message"]["content"].as_array()
            {
                for (index, block) in blocks.iter().enumerate() {
                    let result = string(block, "type") == "tool_result";
                    let tool = if result {
                        block["tool_use_id"].as_str()
                    } else if visible
                        && matches!(string(block, "type"), "tool_use" | "server_tool_use")
                    {
                        block["id"].as_str()
                    } else {
                        None
                    };
                    if let Some(tool) = tool {
                        tool_ref_bytes = tool_ref_bytes.saturating_add(tool.len() + 64);
                        tool_ref_count += 1;
                        if tool_ref_bytes > tool_bytes_limit || tool_ref_count > tool_count_limit {
                            return Err(
                                "Claude transcript exceeds the tool correlation index limit".into(),
                            );
                        }
                        tool_refs.push((tool.to_owned(), index, result));
                    }
                }
            }
            // A skill's instructions need their call, as a result does.
            if visible
                && main
                && model_only(&value)
                && let Some(call) = value["sourceToolUseID"].as_str()
                && matches!(
                    injected(&value["message"]["content"]),
                    Injected::Skill { .. }
                )
            {
                tool_ref_bytes = tool_ref_bytes.saturating_add(call.len() + 64);
                tool_ref_count += 1;
                if tool_ref_bytes > tool_bytes_limit || tool_ref_count > tool_count_limit {
                    return Err("Claude transcript exceeds the tool correlation index limit".into());
                }
                tool_refs.push((call.to_owned(), SKILL_INSTRUCTIONS, true));
            }

            let (mut agents, result) = if message && main {
                history_branches::details(&value)
            } else {
                Default::default()
            };
            if !visible {
                agents.clear();
            }
            tool_ref_bytes =
                tool_ref_bytes.saturating_add(history_branches::details_bytes(&agents, &result));
            if tool_ref_bytes > tool_bytes_limit {
                return Err("Claude transcript exceeds the tool correlation index limit".into());
            }
            nodes.insert(
                uuid.into(),
                HistoryNode {
                    parent,
                    main,
                    first_parent,
                    first_order,
                    compaction,
                    compact_record,
                    visible,
                    message,
                    task_notice,
                    top_level,
                    turn_boundary,
                    tool_result_carrier,
                    range,
                    order,
                    tool_refs,
                    agents,
                    result,
                },
            );
        }
        for id in &retracted {
            if let Some(node) = nodes.get_mut(id) {
                node.visible = false;
                node.tool_refs.clear();
                node.agents.clear();
                node.result = Default::default();
            }
        }
        let mut leaf: Option<&str> = None;
        let mut fallback: Option<&str> = None;
        for terminal in nodes.keys().filter(|key| !parents.contains(*key)) {
            let mut current = Some(terminal.as_str());
            let mut seen = std::collections::HashSet::new();
            while let Some(id) = current {
                if !seen.insert(id) {
                    break;
                }
                let Some(node) = nodes.get(id) else {
                    break;
                };
                if node.message {
                    if fallback.is_none_or(|leaf| nodes[leaf].order < node.order) {
                        fallback = Some(id);
                    }
                    if node.visible && leaf.is_none_or(|leaf| nodes[leaf].order < node.order) {
                        leaf = Some(id);
                    }
                    break;
                }
                current = node.parent.as_deref();
            }
        }
        leaf = leaf.or(fallback);
        // A skipped record whose later copy was read lost nothing.
        skipped.retain_mut(|record| {
            let Some(uuid) = &record.uuid else {
                return true;
            };
            if retracted.contains(uuid) {
                record.oversized_tool_result = None;
            }
            !nodes.contains_key(uuid)
        });
        // The main conversation's messages in file order, to find the one a
        // skipped record followed when its parent could not be read.
        let written = if skipped.is_empty() {
            Vec::new()
        } else {
            let mut written = nodes
                .iter()
                .filter(|(_, node)| node.message && node.main)
                .map(|(id, node)| (node.first_order, id.as_str()))
                .collect::<Vec<_>>();
            written.sort_unstable();
            written
        };
        let preceding = |at: usize, seen: &HashSet<&str>| {
            written[..written.partition_point(|(order, _)| *order < at)]
                .iter()
                .rev()
                .map(|(_, id)| *id)
                .find(|id| !seen.contains(id))
        };
        let mut crossed = vec![false; skipped.len()];
        let mut chain = Vec::new();

        let mut seen = std::collections::HashSet::new();
        let mut compacted = false;
        let mut newer_record = None;
        while let Some(id) = leaf {
            if !seen.insert(id) {
                // Turns already found before a compaction boundary that led
                // back into them stay readable; only the current chain
                // looping on itself is malformed.
                if compacted {
                    break;
                }
                return Err("Claude transcript contains a cyclic parent chain".into());
            }
            let Some(node) = nodes.get(id) else {
                break;
            };
            if node.visible {
                // The chain is built newest first: put a summary after the
                // `/compact` recorded just after it, where the user saw it.
                let position = if node.compact_record == Some(CompactRecord::Summary)
                    && newer_record == Some(CompactRecord::Command)
                {
                    chain.len() - 1
                } else {
                    chain.len()
                };
                let (offset, len, base) = node.range;
                // Gaps hold no tools, so the tools list counts from its end.
                chain.insert(position, Link::Record(offset, len, base));
                newer_record = node.compact_record;
            }
            leaf = match node.parent.as_deref() {
                // The parent was skipped. The conversation goes on across it,
                // and any skipped records it followed, from where they did,
                // rather than ending there and hiding everything earlier.
                Some(parent) if !nodes.contains_key(parent) && !skipped.is_empty() => {
                    let mut gap = Gap::default();
                    let mut missing = parent;
                    let mut before = node.first_order;
                    let next = loop {
                        let Some(index) =
                            skipped_parent(&skipped, &crossed, &written, missing, before)
                        else {
                            break None;
                        };
                        crossed[index] = true;
                        let record = &skipped[index];
                        if record.shown() {
                            gap.add(record);
                            gap.at = record.at as u64;
                        }
                        if record.compaction() {
                            compacted = true;
                            break record
                                .logical_parent
                                .as_deref()
                                .filter(|previous| {
                                    nodes
                                        .get(*previous)
                                        .is_some_and(|previous| previous.first_order < record.at)
                                })
                                .or_else(|| preceding(record.at, &seen));
                        }
                        match &record.parent {
                            Some(Some(parent)) if nodes.contains_key(parent) => {
                                break Some(parent.as_str());
                            }
                            Some(Some(parent)) => {
                                missing = parent;
                                before = record.at;
                            }
                            Some(None) => break None,
                            // Cut before it named its parent: it followed the
                            // message written before it.
                            None => break preceding(record.at, &seen),
                        }
                    };
                    if !gap.is_empty() {
                        chain.push(Link::Gap(gap));
                        newer_record = None;
                    }
                    next
                }
                Some(parent) => Some(parent),
                // A compaction boundary has no parent: the turns it summarised
                // continue through its logical parent, when that was recorded
                // before it, and otherwise from the message that preceded it.
                // Messages the compaction kept may already have been read after
                // the summary; the summarised turns continue before them.
                None => node.compaction.as_ref().and_then(|compaction| {
                    compacted = true;
                    let mut previous = compaction
                        .logical_parent
                        .as_deref()
                        .filter(|previous| {
                            nodes
                                .get(*previous)
                                .is_some_and(|previous| previous.first_order < node.first_order)
                        })
                        .or(compaction.preceding.as_deref())?;
                    let mut kept = HashSet::new();
                    while seen.contains(previous) {
                        if !kept.insert(previous) {
                            return None;
                        }
                        let node = nodes.get(previous)?;
                        previous = node.original_parent()?;
                    }
                    Some(previous)
                }),
            };
        }
        chain.reverse();

        // Keep each admitted skipped message at its own file position. Branch
        // records may fall between skipped ancestors from the active chain.
        let mut marked = true;
        let mut unplaced = Gap::default();
        let mut gaps = Vec::new();
        let mut parents = history_branches::Parents::new(&nodes, &skipped, &written);
        let tail = tail.as_ref().map(|(record, end)| {
            let end = *end;
            let visible = record.shown()
                && record
                    .parent
                    .as_ref()
                    .and_then(Option::as_ref)
                    .is_none_or(|parent| parents.resolve(parent, record.at).is_some());
            let mut tail = PendingTail {
                at: record.at as u64,
                end,
                after: None,
                message: record
                    .message_id
                    .as_ref()
                    .and_then(|id| Some((id.clone(), *message_offsets.get(id)?))),
                visible,
                shown: false,
                retry_at: None,
                retry_delay: TRANSCRIPT_WRITE_GRACE,
                watch: None,
            };
            // Watch before sampling the end, so an append after the sample
            // can wake the adapter even if it happens before its first poll.
            tail.arm(&file);
            let now = Instant::now();
            if file.metadata().is_ok_and(|metadata| metadata.len() != end) {
                tail.retry_at = Some(now);
            } else if old_unterminated_tail(&file, end, read_started) {
                tail.shown = visible;
                if tail.watch.is_none() {
                    tail.retry_with_backoff();
                }
            } else {
                tail.retry_at = Some(now + TRANSCRIPT_WRITE_GRACE);
            }
            tail
        });
        for (record, crossed) in skipped
            .iter()
            .zip(&crossed)
            .filter(|(record, _)| record.shown())
        {
            if !crossed {
                match &record.parent {
                    Some(Some(parent)) if parents.resolve(parent, record.at).is_none() => continue,
                    Some(_) => {}
                    None => {
                        marked = false;
                        unplaced.add(record);
                        continue;
                    }
                }
            }
            let mut gap = Gap {
                at: record.at as u64,
                ..Gap::default()
            };
            gap.add(record);
            gaps.push(gap);
        }
        let history_branches::Index {
            chain: records,
            result_calls,
            unavailable_results,
            tool_identities,
            ambiguous,
        } = history_branches::index(&nodes, &seen, &mut parents)
            .map_err(super::SetupError::Invalid)?;
        gaps.sort_unstable_by_key(|gap| gap.at);
        let mut gaps = gaps.into_iter().peekable();
        let mut chain = Vec::with_capacity(records.len() + gaps.len());
        let append_gap = |chain: &mut Vec<Link>, gap: Gap| {
            if let Some(Link::Gap(previous)) = chain.last_mut() {
                previous.damaged += gap.damaged;
                previous.oversized += gap.oversized;
            } else {
                chain.push(Link::Gap(gap));
            }
        };
        for (offset, len, base) in records {
            while gaps.peek().is_some_and(|gap| gap.at < offset) {
                append_gap(&mut chain, gaps.next().unwrap());
            }
            chain.push(Link::Record(offset, len, base));
        }
        for gap in gaps {
            append_gap(&mut chain, gap);
        }
        let (damaged, oversized) = chain
            .iter()
            .filter_map(|link| match link {
                Link::Gap(gap) => Some(gap),
                Link::Record(..) => None,
            })
            .chain([&unplaced])
            .fold((0, 0), |(damaged, oversized), gap| {
                (damaged + gap.damaged, oversized + gap.oversized)
            });
        let latest_prompt = chain
            .iter()
            .filter_map(Link::offset)
            .filter(|offset| user_prompts.contains(offset))
            .max();
        let stop_markers =
            index_stop_markers(stops, &nodes, &chain, &provider_stops, &refused_results);
        let stopped_tools =
            index_stopped_tools(&nodes, &stop_markers, &provider_stops, &result_calls);
        let offset = chain.len();
        let mut history = Self {
            file,
            tail,
            recovered_tail: None,
            chain,
            offset,
            session_id: id.into(),
            subagent_dir: None,
            blocked_calls: HashSet::new(),
            agent_tools: HashMap::new(),
            agent_raw_tools: HashMap::new(),
            agent_ids: HashMap::new(),
            agent_addresses: HashMap::new(),
            agent_labels: HashMap::new(),
            agent_status: HashMap::new(),
            latest_prompt,
            opening_title: None,
            background_agent_tools: HashSet::new(),
            call_outcomes: HashMap::new(),
            result_calls,
            stop_markers,
            stopped_tools,
            unavailable_results,
            tool_identities,
            damaged,
            oversized,
            marked,
            handed: (0, 0),
        };
        history.opening_title = history.find_opening_title(&user_prompts);
        history_branches::index_activity(&mut history, &nodes, &ambiguous, &task_notices)?;
        Ok(history)
    }

    /// The earliest readable prompt on this conversation's displayed branch,
    /// including prompts older than the page loaded at startup.
    fn find_opening_title(&mut self, prompts: &HashSet<u64>) -> Option<crate::chat::OpeningTitle> {
        let mut fallback = None;
        for index in 0..self.chain.len() {
            let Link::Record(offset, len, base) = self.chain[index] else {
                continue;
            };
            if !prompts.contains(&offset) {
                continue;
            }
            let Ok(frame) = self.read_record_for_start(offset, len, base) else {
                continue;
            };
            if let Some(title) = opening_title(&frame) {
                if !title.provisional() {
                    return Some(title);
                }
                fallback.get_or_insert(title);
            }
        }
        fallback
    }
    /// A transcript records what ran, not proof of a process still running.
    /// Keep confirmed terminal outcomes; unresolved runs have ended for the
    /// newly attached process until live frames say
    /// otherwise. Explicit cancellation remains distinct.
    fn settle_stopped(&mut self) {
        for tool in self.agent_tools.keys() {
            let status = self
                .agent_status
                .entry(tool.clone())
                .or_insert(ToolStatus::Ended);
            if !status.is_live() {
                continue;
            }
            let stopped = self
                .subagent_dir
                .as_ref()
                .and_then(|dir| {
                    self.agent_ids
                        .get(tool)
                        .filter(|agent| {
                            !agent.is_empty()
                                && agent.bytes().all(|byte| byte.is_ascii_alphanumeric())
                        })
                        .and_then(|agent| {
                            sidecar_meta(&dir.join(format!("agent-{agent}.meta.json")))
                        })
                })
                .is_some_and(|meta| meta["stoppedByUser"].as_bool() == Some(true));
            *status = if stopped {
                ToolStatus::Stopped
            } else {
                ToolStatus::Ended
            };
        }
    }
    /// Load only children linked by a tool-use ID in this exact parent session.
    /// A bounded tail keeps reopening a long-running session cheap.
    ///
    /// Each child also carries how the background tasks it started ended, by
    /// the call that launched them, from every notification its tail
    /// recorded, in any of the forms Claude Code records one.
    #[allow(clippy::type_complexity)]
    fn subagent_frames(
        &self,
    ) -> Result<
        Vec<(
            String,
            String,
            String,
            Vec<Value>,
            Vec<(String, TaskOutcome)>,
        )>,
        String,
    > {
        use std::io::BufRead as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        let Some(dir) = &self.subagent_dir else {
            return Ok(Vec::new());
        };
        match std::fs::symlink_metadata(dir) {
            Ok(metadata) if metadata.file_type().is_dir() => {}
            Ok(_) => return Ok(Vec::new()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(format!("Cannot inspect Claude subagents: {error}")),
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Ok(Vec::new());
        };
        let mut paths = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("agent-") && name.ends_with(".meta.json"))
            })
            .collect::<Vec<_>>();
        paths.sort_by_key(|path| {
            std::cmp::Reverse(
                std::fs::symlink_metadata(path)
                    .ok()
                    .and_then(|meta| meta.modified().ok()),
            )
        });
        let mut children = Vec::new();
        for meta_path in paths.into_iter().take(32) {
            let Some(stem) = meta_path
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.strip_suffix(".meta.json"))
            else {
                continue;
            };
            let agent_id = stem.strip_prefix("agent-").unwrap_or("");
            if agent_id.is_empty() || !agent_id.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
                continue;
            }
            let Some(meta) = sidecar_meta(&meta_path) else {
                continue;
            };
            let Some(raw_parent) = meta["toolUseId"].as_str() else {
                continue;
            };
            let parent = if !self.agent_raw_tools.contains_key(raw_parent) {
                self.agent_tools
                    .get_key_value(raw_parent)
                    .map(|(tool, _)| tool.as_str())
            } else {
                let mut scoped = self
                    .agent_ids
                    .iter()
                    .filter(|(tool, agent)| {
                        agent.as_str() == agent_id
                            && self
                                .agent_raw_tools
                                .get(*tool)
                                .map_or(tool.as_str(), String::as_str)
                                == raw_parent
                    })
                    .map(|(tool, _)| tool.as_str());
                let first = scoped.next();
                if scoped.next().is_none() { first } else { None }
            };
            let Some(parent) = parent else {
                continue;
            };
            let path = dir.join(format!("{stem}.jsonl"));
            let Ok(mut file) = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(path)
            else {
                continue;
            };
            let Ok(info) = file.metadata() else { continue };
            if !info.is_file() || info.len() > 256 * 1024 * 1024 {
                continue;
            }
            let offset = info.len().saturating_sub(256 * 1024);
            if file.seek(SeekFrom::Start(offset)).is_err() {
                continue;
            }
            let mut reader = std::io::BufReader::new(file);
            let mut line = Vec::new();
            if offset > 0 && reader.read_until(b'\n', &mut line).is_err() {
                continue;
            }
            let mut frames = VecDeque::new();
            let mut outcomes = Vec::new();
            let mut retained_bytes = 0;
            loop {
                line.clear();
                let Ok(count) = reader
                    .by_ref()
                    .take(MAX_PAYLOAD as u64 + 1)
                    .read_until(b'\n', &mut line)
                else {
                    break;
                };
                if count == 0 {
                    break;
                }
                if count > MAX_PAYLOAD {
                    break;
                }
                let large = count > 48 * 1024;
                if large
                    && !line
                        .windows(NOTIFICATION_OPEN.len())
                        .any(|window| window == NOTIFICATION_OPEN.as_bytes())
                {
                    continue;
                }
                let Ok(frame) = serde_json::from_slice::<Value>(&line) else {
                    continue;
                };
                if frame["sessionId"].as_str() != Some(&self.session_id)
                    || frame["agentId"].as_str().is_some_and(|id| id != agent_id)
                {
                    continue;
                }
                if let Some(content) = recorded_notification(&frame) {
                    outcomes.extend(
                        notified_calls(&content)
                            .into_iter()
                            .map(|(tool, outcome)| (tool, outcome.recorded())),
                    );
                }
                if large
                    || frame["agentId"].as_str() != Some(agent_id)
                    || frame["isSidechain"].as_bool() != Some(true)
                    || !matches!(string(&frame, "type"), "user" | "assistant")
                {
                    continue;
                }
                retained_bytes += count;
                frames.push_back((frame, count));
                while frames.len() > 64 || retained_bytes > 48 * 1024 {
                    if let Some((_, bytes)) = frames.pop_front() {
                        retained_bytes -= bytes;
                    }
                }
            }
            let indexed = self.agent_labels.get(parent);
            let description = Some(string(&meta, "description"))
                .filter(|description| !description.trim().is_empty())
                .or(indexed.map(|label| label.description.as_str()))
                .unwrap_or_default();
            children.push((
                parent.to_owned(),
                agent_label(
                    indexed.map_or("", |label| label.kind.as_str()),
                    description,
                    string(&meta, "agentType"),
                )
                .into(),
                description.into(),
                frames.into_iter().map(|(frame, _)| frame).collect(),
                outcomes,
            ));
        }
        Ok(children)
    }
    fn read_record_for_start(
        &mut self,
        offset: u64,
        len: u64,
        base: usize,
    ) -> Result<Value, super::SetupError> {
        self.file
            .seek(SeekFrom::Start(offset))
            .map_err(|e| super::SetupError::Unavailable(e.to_string()))?;
        let mut bytes = vec![0; len as usize];
        self.file
            .read_exact(&mut bytes)
            .map_err(|e| super::SetupError::Unavailable(e.to_string()))?;
        let mut frame: Value = serde_json::from_slice(&bytes).map_err(|e| {
            super::SetupError::Unavailable(format!("Claude history changed while reading: {e}"))
        })?;
        // The provider can rewrite this inode after indexing. Revalidate the
        // record being published, including off-page tool-call dependencies.
        // A mismatch here invalidates this read, not the immutable launch:
        // another attempt can reindex the repaired or newly settled file.
        if frame["sessionId"]
            .as_str()
            .is_some_and(|id| id != self.session_id)
        {
            return Err(super::SetupError::Unavailable(
                "Claude history changed session identity while reading".into(),
            ));
        }
        let object = frame.as_object_mut().ok_or_else(|| {
            super::SetupError::Unavailable("Claude history message is not an object".into())
        })?;
        object.insert("_cagents_block_base".into(), json!(base));
        object.remove("supersedes");
        Ok(frame)
    }

    fn refresh_tail(
        &mut self,
        saved_root: Option<&Path>,
        step: &mut Step,
        append: &mut super::HistoryAppend,
    ) -> Result<Option<HistoryRecord>, super::SetupError> {
        use super::SetupError;
        use std::io::BufRead as _;

        let Some(tail) = &mut self.tail else {
            return Ok(None);
        };
        let unavailable = |error: std::io::Error| SetupError::Unavailable(error.to_string());
        // Re-arm before reading so a write racing this check wakes us again.
        tail.arm(&self.file);
        let retry_at = tail.retry_at.take();
        let read_started = SystemTime::now();
        let len = self.file.metadata().map_err(unavailable)?.len();
        let mut line = Vec::new();
        if len != tail.end && len > tail.at {
            self.file
                .seek(SeekFrom::Start(tail.at))
                .map_err(unavailable)?;
            std::io::BufReader::new(&mut self.file)
                .take(MAX_PAYLOAD as u64 + 1)
                .read_until(b'\n', &mut line)
                .map_err(unavailable)?;
        }
        let recovered_at = if line.is_empty() || line.len() > MAX_PAYLOAD {
            None
        } else if serde_json::from_slice::<Value>(&line).is_ok_and(|value| value.is_object()) {
            Some(tail.at)
        } else if line.last() == Some(&b'\n') {
            trailing_record(&line).map(|(at, _)| tail.at + at as u64)
        } else {
            None
        };
        if recovered_at.is_none() && len > tail.at {
            if !line.is_empty() {
                tail.end = tail.at + line.len() as u64;
                tail.retry_delay = TRANSCRIPT_WRITE_GRACE;
            }
            let damaged = line.len() > MAX_PAYLOAD || line.last() == Some(&b'\n');
            if tail.visible
                && !tail.shown
                && (damaged || old_unterminated_tail(&self.file, tail.end, read_started))
            {
                append.items.push(tail.item());
                tail.shown = true;
            }
            if damaged {
                self.tail = None;
            } else if tail.visible && !tail.shown {
                let now = Instant::now();
                tail.retry_at = Some(
                    retry_at
                        .filter(|at| line.is_empty() && *at > now)
                        .unwrap_or(now + TRANSCRIPT_WRITE_GRACE),
                );
            } else if tail.watch.is_none() {
                if let Some(at) = retry_at.filter(|at| *at > Instant::now()) {
                    tail.retry_at = Some(at);
                } else {
                    tail.retry_with_backoff();
                }
            }
            return Ok(None);
        }

        let record = if let Some(recovered_at) = recovered_at {
            // Use the normal index for this record's block identities and
            // tool dependencies. Stop at this line and leave earlier pages
            // on their original index.
            let mut file = self.file.try_clone().map_err(unavailable)?;
            file.rewind().map_err(unavailable)?;
            let stops = saved_root
                .and_then(|root| stop_markers::load(root, &self.session_id).ok())
                .unwrap_or_default();
            let mut indexed = Self::index_through(
                file,
                &self.session_id,
                32 * 1024 * 1024,
                200_000,
                stops,
                Some(tail.at + line.len() as u64),
            )?;
            if let Some(at) = indexed
                .chain
                .iter()
                .position(|link| link.offset() == Some(recovered_at))
            {
                indexed.offset = at + 1;
                indexed.page_for_start()?.pop()
            } else {
                None
            }
        } else {
            None
        };
        if recovered_at.is_some_and(|at| at != tail.at) {
            // Claude can recover after a crash by appending a new record to
            // the broken line. The earlier record is still unreadable.
            if !tail.shown && tail.visible {
                append.items.push(tail.item());
            }
        } else if tail.shown {
            step.events.push(Event::ItemsRemoved {
                ids: vec![tail.item().id],
            });
        }
        self.tail = None;
        Ok(record)
    }

    fn page(&mut self) -> Result<Vec<HistoryRecord>, String> {
        self.page_for_start().map_err(|error| error.to_string())
    }
    fn page_for_start(&mut self) -> Result<Vec<HistoryRecord>, super::SetupError> {
        let mut start = self.offset;
        let mut total = 0;
        let mut charged = HashSet::new();
        // A marker for messages that could not be shown takes no space, so
        // the first record a page holds is counted, not its first link.
        let mut holds_record = false;
        while start > 0 && self.offset - start < 100 {
            let Link::Record(offset, len, _) = self.chain[start - 1] else {
                start -= 1;
                continue;
            };
            let mut records = HashMap::new();
            if !charged.contains(&offset) {
                records.insert(offset, len);
            }
            if let Some(calls) = self.result_calls.get(&offset) {
                for &(_, (call, len, _, _)) in calls {
                    if !charged.contains(&call) {
                        records.entry(call).or_insert(len);
                    }
                }
            }
            let bytes: u64 = records.values().sum();
            // A normal oversized call/result pair remains readable, but a
            // pathological multi-result group cannot hydrate the entire log.
            if bytes > (MAX_PAYLOAD as u64) * 2 {
                return Err(
                    "Claude history tool dependency group exceeds the bounded page limit".into(),
                );
            }
            // Original records and required call dependencies share the page
            // byte budget. One oversized record/dependency group remains
            // loadable under the existing individual MAX_PAYLOAD limit.
            if total + bytes > HISTORY_PAGE && holds_record {
                break;
            }
            total += bytes;
            charged.extend(records.into_keys());
            holds_record = true;
            start -= 1;
        }
        let mut result = Vec::new();
        let mut positions = HashMap::new();
        for index in start..self.offset {
            let record = match self.chain[index] {
                Link::Record(offset, len, base) => {
                    positions.insert(offset, result.len());
                    let mut frame = self.read_record_for_start(offset, len, base)?;
                    if frame["type"] == "attachment"
                        && let Some(prompt) = recorded_notification(&frame)
                    {
                        // An attached queued command reached the model as a
                        // user-role notice. Enqueues never enter this page.
                        frame["type"] = json!("user");
                        frame["isMeta"] = Value::Null;
                        frame["origin"] = json!({"kind":"task-notification"});
                        frame["message"] = json!({"role":"user","content":prompt});
                    }
                    HistoryRecord {
                        frame,
                        stop_markers: self.stop_markers.get(&offset).cloned().unwrap_or_default(),
                        stopped_tools: self
                            .stopped_tools
                            .get(&offset)
                            .map_or_else(HashSet::new, |blocks| blocks.keys().copied().collect()),
                        unavailable_results: self
                            .unavailable_results
                            .get(&offset)
                            .cloned()
                            .unwrap_or_default(),
                        tool_calls: HashMap::new(),
                        gap: None,
                    }
                }
                Link::Gap(gap) => HistoryRecord {
                    frame: Value::Null,
                    stop_markers: Vec::new(),
                    stopped_tools: HashSet::new(),
                    unavailable_results: HashSet::new(),
                    tool_calls: HashMap::new(),
                    gap: Some(gap),
                },
            };
            result.push(record);
        }
        let mut dependencies = std::collections::BTreeMap::<
            u64,
            (u64, usize, std::collections::BTreeSet<usize>),
        >::new();
        for offset in self.chain[start..self.offset]
            .iter()
            .filter_map(Link::offset)
        {
            if let Some(calls) = self.result_calls.get(&offset) {
                for &(_, (call, len, base, index)) in calls {
                    dependencies
                        .entry(call)
                        .or_insert_with(|| (len, base, Default::default()))
                        .2
                        .insert(index);
                }
            }
        }
        let mut call_blocks = HashMap::new();
        for (offset, (len, base, indices)) in dependencies {
            let mut original = if positions.contains_key(&offset) {
                None
            } else {
                Some(self.read_record_for_start(offset, len, base)?)
            };
            for index in indices {
                let block = if let Some(position) = positions.get(&offset) {
                    result[*position].frame["message"]["content"]
                        .as_array()
                        .and_then(|blocks| blocks.get(index))
                        .cloned()
                        .ok_or_else(|| {
                            super::SetupError::Unavailable(
                                "Claude indexed tool block changed while reading".into(),
                            )
                        })?
                } else {
                    let blocks = original.as_mut().unwrap()["message"]["content"]
                        .as_array_mut()
                        .ok_or_else(|| {
                            super::SetupError::Unavailable(
                                "Claude indexed tool call changed while reading".into(),
                            )
                        })?;
                    std::mem::take(blocks.get_mut(index).ok_or_else(|| {
                        super::SetupError::Unavailable(
                            "Claude indexed tool block changed while reading".into(),
                        )
                    })?)
                };
                if !matches!(string(&block, "type"), "tool_use" | "server_tool_use") {
                    return Err(super::SetupError::Unavailable(
                        "Claude indexed tool call changed while reading".into(),
                    ));
                }
                required(&block, "name").map_err(super::SetupError::Unavailable)?;
                call_blocks.insert((offset, index), std::sync::Arc::new(block));
            }
        }
        let mut aliased_calls = HashMap::new();
        for offset in self.chain[start..self.offset]
            .iter()
            .filter_map(Link::offset)
        {
            if let Some(calls) = self.result_calls.get(&offset) {
                let record = &mut result[positions[&offset]];
                for &(result_index, (call, _, _, call_index)) in calls {
                    if result_index == SKILL_INSTRUCTIONS {
                        let mut context = (*call_blocks[&(call, call_index)]).clone();
                        if record.frame["sourceToolUseID"] != context["id"] {
                            return Err(super::SetupError::Unavailable(
                                "Claude indexed skill instructions changed while reading".into(),
                            ));
                        }
                        if let Some(identity) = self.tool_identities.get(&(call, call_index)) {
                            context["id"] = json!(identity);
                            record.frame["sourceToolUseID"] = json!(identity);
                        }
                        record.frame[SKILL_CALL] = context;
                        continue;
                    }
                    let block = record.frame["message"]["content"]
                        .as_array()
                        .and_then(|blocks| blocks.get(result_index))
                        .ok_or_else(|| {
                            super::SetupError::Unavailable(
                                "Claude indexed tool result changed while reading".into(),
                            )
                        })?;
                    let context = call_blocks[&(call, call_index)].clone();
                    if string(block, "type") != "tool_result"
                        || required(block, "tool_use_id").map_err(super::SetupError::Unavailable)?
                            != required(&context, "id").map_err(super::SetupError::Unavailable)?
                    {
                        return Err(super::SetupError::Unavailable(
                            "Claude indexed tool result identity changed while reading".into(),
                        ));
                    }
                    let context =
                        if let Some(identity) = self.tool_identities.get(&(call, call_index)) {
                            aliased_calls
                                .entry((call, call_index))
                                .or_insert_with(|| {
                                    let mut block = (*context).clone();
                                    block["id"] = json!(identity);
                                    std::sync::Arc::new(block)
                                })
                                .clone()
                        } else {
                            context
                        };
                    record.tool_calls.insert(result_index, context);
                }
            }
        }
        for (&offset, &position) in &positions {
            if let Some(blocks) = result[position].frame["message"]["content"].as_array_mut() {
                for (index, block) in blocks.iter_mut().enumerate() {
                    if let Some(identity) = self.tool_identities.get(&(offset, index)) {
                        let field = if string(block, "type") == "tool_result" {
                            "tool_use_id"
                        } else {
                            "id"
                        };
                        block[field] = json!(identity);
                    }
                }
            }
        }
        self.offset = start;
        Ok(result)
    }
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

mod blocked_calls;
mod history_branches;
#[cfg(test)]
mod history_tests;
mod narration;
mod oversized_result;
mod plan;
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
