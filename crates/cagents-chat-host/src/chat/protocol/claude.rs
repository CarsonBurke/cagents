//! Claude Code's bidirectional stream-json protocol (not terminal output).
//! Wire reference: anthropics/claude-agent-sdk-python, _internal/query.py,
//! _internal/transport/subprocess_cli.py and types.py; matched SDK 0.3.236.
//! https://unpkg.com/@anthropic-ai/claude-agent-sdk@0.3.236/sdk.d.ts
use super::change_description;
use super::saved_plan::SavedPlan;
use super::session_core::{CompactionGate, RunSlot, execution as run_execution};
use super::{Adapter, EmbeddedFrame, ProcessSpec, PromptAcknowledgement, QueuedInput, Step};
use crate::account::{self, LiveReport};
use crate::agent::Provider;
use crate::agent::background::{Task, Tasks};
use crate::agent::claude::attribution::{
    launch_attribution_argument, managed_attribution, write_attribution_file,
};
use crate::agent::claude::{element, model_only_note, stop_record, without_preface};
use crate::chat;
use crate::chat::activity::{ParentActivity, TurnBoundary, TurnStart};
use crate::chat::{
    AgentAddress, Answer, Attachment, Capabilities, Choice, Command, CommandAction, DeliveryKind,
    Event, Field, Item, ItemContent, Launch, Model, Phase, PromptMode, Request, Role, Skill,
    SkillReach, SlashCommand, ToolStatus, Usage, clock_label,
};
use base64::Engine as _;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs::File,
    io::{Read, Seek, SeekFrom},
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

/// The first Claude Code release seen to read `spare_background_tasks` on an
/// interrupt: the turn ends and background agents and workflows run on. No
/// capability says so, and an older release ends them with the turn.
const SPARES_BACKGROUND_SINCE: semver::Version = semver::Version::new(2, 1, 323);

fn spares_background(version: &str) -> bool {
    semver::Version::parse(version).is_ok_and(|version| version >= SPARES_BACKGROUND_SINCE)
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
/// How long an unanswered `set_permission_mode` at rest blocks idle closing
/// before cagents assumes Claude will not answer and lets the chat be closed.
/// Strictly shorter than `kept_chat`'s confirmation wait so a timed-out
/// attempt can immediately park and reopen the process.
const MODE_REPLY_GRACE: Duration = Duration::from_secs(4);
/// How long a permission settings read may go unanswered before asking for
/// the settings again sends a fresh read rather than waiting on it.
const PERMISSION_READ_GRACE: Duration = Duration::from_secs(30);
const IDLE_RESULT_GRACE: Duration = Duration::from_secs(5);
/// How long Claude Code may leave a Send now unanswered before the person can
/// ask again. It answers within a moment, unless it hangs.
const SEND_NOW_ANSWER_GRACE: Duration = Duration::from_secs(30);
/// How long an agent waiting on its own background work may go without any
/// of that work left in Claude Code's level before it counts as ended. Claude
/// Code resumes an agent within a level or two of its last task ending; one it
/// doesn't resume by then won't report again.
const STRANDED_AGENT_GRACE: Duration = Duration::from_secs(120);
/// How long a conversation whose background work just ended stays with its
/// process before it moves to another: Claude Code starts a turn of its own on
/// the work's report, which would be lost with the process.
const BACKGROUND_REPORT_GRACE: Duration = Duration::from_secs(2);
const TRANSCRIPT_WRITE_GRACE: Duration = Duration::from_secs(5);
const TRANSCRIPT_RETRY_MAX: Duration = Duration::from_secs(300);
/// Delays between bounded retries of an automatic `get_context_usage` request
/// when Claude returns a transient error or omits a positive `maxTokens`.
const CONTEXT_USAGE_RETRY_DELAYS: [Duration; 2] =
    [Duration::from_secs(10), Duration::from_secs(30)];
/// How much of each recorded background task's summary a restored history
/// keeps; a summary quotes a command that has no description.
const RECORDED_SUMMARY_BYTES: usize = 4 * 1024;
const MAX_TEXT: usize = 1024 * 1024;
const MODES: &[&str] = &["manual", "acceptEdits", "auto", "plan", "dontAsk", BYPASS];
/// The mode in which nothing asks. Claude Code goes over to it only in a
/// process launched for it; see [`restart`].
const BYPASS: &str = "bypassPermissions";

pub fn create(launch: &Launch) -> Result<(ProcessSpec, Box<dyn Adapter>), String> {
    create_for_start(launch).map_err(|error| error.to_string())
}

pub(crate) fn create_for_start(
    launch: &Launch,
) -> Result<(ProcessSpec, Box<dyn Adapter>), super::SetupError> {
    create_inner(launch, None, false, Reading::Whole)
}

/// The launch and prepared identity of a conversation another process will
/// serve, which reads its history itself. The transcript is found and opened
/// here, so that a missing one refuses the start, but not read: that takes
/// seconds for a long conversation.
pub fn create_unread(
    launch: &Launch,
    settings: Option<ResumeSettings>,
) -> Result<(ProcessSpec, Box<dyn Adapter>), super::SetupError> {
    let prepared = settings
        .map(|settings| PreparedIdentity::resuming(launch, settings))
        .transpose()?;
    create_inner(launch, prepared, false, Reading::None)
}

/// Whether [nothing is saved](crate::agent::claude_transcript_is_gone) any more
/// of the conversation that `launch` resumes.
pub fn history_is_gone(launch: &Launch) -> bool {
    launch.session_id.as_deref().is_some_and(|id| {
        History::locate(launch, id)
            .is_ok_and(|(config, _)| crate::agent::claude_transcript_is_gone(&config, id))
    })
}

/// The launch of a conversation whose [history is gone](history_is_gone),
/// which begins anew under the ID it had, so that whatever names it still
/// does. Claude Code takes an ID again once it has nothing saved under it.
pub fn create_anew(
    launch: &Launch,
    settings: Option<ResumeSettings>,
) -> Result<(ProcessSpec, Box<dyn Adapter>), super::SetupError> {
    let prepared = PreparedIdentity {
        resumed: false,
        ..PreparedIdentity::resuming(launch, settings.unwrap_or_default())?
    };
    create_inner(launch, Some(prepared), false, Reading::None)
}

pub(super) fn create_history_for_start(
    launch: &Launch,
) -> Result<(ProcessSpec, Box<dyn Adapter>), super::SetupError> {
    create_inner(launch, None, true, Reading::Whole)
}

/// A reader of only the pages of a saved conversation, from about its last
/// `ending` bytes or from all of it.
pub(super) fn create_history_pages(
    launch: &Launch,
    ending: Option<u64>,
) -> Result<(ProcessSpec, Box<dyn Adapter>), super::SetupError> {
    create_inner(launch, None, true, Reading::Pages(ending))
}

pub(super) fn saved_transcript(
    launch: &Launch,
) -> Result<super::SavedTranscript, super::SetupError> {
    let id = launch.session_id.as_deref().unwrap_or_default();
    let (config, cwd) = History::locate(launch, id)?;
    match History::transcript(&config, &cwd, id) {
        Ok((path, _)) => Ok(super::SavedTranscript::At(path)),
        Err(HistoryUnavailable::Missing(_)) => Ok(super::SavedTranscript::Missing),
        Err(HistoryUnavailable::Unconfirmed(error) | HistoryUnavailable::Unreadable(error)) => {
            Err(error)
        }
    }
}

pub(super) fn transcript_length(launch: &Launch) -> u64 {
    let id = launch.session_id.as_deref().unwrap_or_default();
    History::locate(launch, id)
        .ok()
        .and_then(|(config, cwd)| History::length(&config, &cwd, id))
        .unwrap_or_default()
}

/// A reader of about the last `bytes` of a saved conversation, which reads the
/// rest once it is asked for a page before that end.
pub(super) fn create_history_page(
    launch: &Launch,
    bytes: u64,
) -> Result<(ProcessSpec, Box<dyn Adapter>), super::SetupError> {
    create_inner(launch, None, true, Reading::EndingFirst(bytes))
}

/// How much of a resumed conversation's transcript to read.
#[derive(Clone, Copy)]
enum Reading {
    Whole,
    /// Only for its pages: about this many of its last bytes, or all of it.
    /// Its saved title is not looked for, as that reads the whole transcript.
    Pages(Option<u64>),
    /// About this many of its last bytes, and the rest once it is asked for.
    EndingFirst(u64),
    /// None of it, once it is known to be there, when a provider resumes it.
    None,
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
    /// What the original adapter was [restricted](super::Adapter::restrict) to.
    /// The helper builds its own adapter, which knows of it from here only.
    #[serde(default, skip_serializing_if = "serde_json::Map::is_empty")]
    limits: serde_json::Map<String, Value>,
    /// The chat [has a name](super::Adapter::already_named), told likewise.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    named: bool,
}
impl PreparedIdentity {
    fn resuming(launch: &Launch, settings: ResumeSettings) -> Result<Self, super::SetupError> {
        let session_id = launch
            .session_id
            .clone()
            .ok_or("Claude settings require an exact conversation to resume")?;
        Ok(Self {
            session_id,
            resumed: true,
            settings,
            limits: serde_json::Map::new(),
            named: false,
        })
    }
    fn validate(&self, launch: &Launch) -> Result<(), String> {
        validate_id(&self.session_id)?;
        if (self.resumed && launch.session_id.is_none())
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

    pub fn permission_mode(&self) -> Option<&str> {
        self.permission_mode.as_deref()
    }

    pub fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }

    /// The reasoning effort that was set since the launch, `Some(None)` where
    /// that was the model's default.
    pub fn effort(&self) -> Option<Option<&str>> {
        self.flags.get("effortLevel").map(Value::as_str)
    }

    /// These with `mode` as the permission mode the next process opens in.
    pub fn in_permission_mode(mut self, mode: String) -> Self {
        self.permission_mode = Some(mode);
        self
    }

    /// These with `limits` added to the lists they replace, which would
    /// otherwise go without them.
    fn restricted(&self, limits: &serde_json::Map<String, Value>) -> Self {
        let mut settings = self.clone();
        for (group, limits) in limits {
            let (Some(Value::Object(own)), Value::Object(limits)) =
                (settings.flags.get_mut(group), limits)
            else {
                continue;
            };
            for (name, limit) in limits {
                match (own.get_mut(name), limit) {
                    (Some(Value::Array(own)), Value::Array(limit)) => {
                        let missing: Vec<_> = limit
                            .iter()
                            .filter(|rule| !own.contains(rule))
                            .cloned()
                            .collect();
                        own.extend(missing);
                    }
                    (Some(_), _) => {}
                    (None, limit) => {
                        own.insert(name.clone(), limit.clone());
                    }
                }
            }
        }
        settings
    }

    /// These without the `limits` a project that is off added, but for those
    /// the chat was `saved` with itself and the rules someone `added` to it.
    /// The project may be on when it is resumed.
    fn without(
        &self,
        limits: &serde_json::Map<String, Value>,
        saved: Option<&Self>,
        added: &[(chat::PermissionBehavior, String)],
    ) -> Self {
        let mut settings = self.clone();
        for (group, limits) in limits {
            let (Some(Value::Object(own)), Value::Object(limits)) =
                (settings.flags.get_mut(group), limits)
            else {
                continue;
            };
            for (name, limit) in limits {
                let saved = saved.and_then(|saved| saved.flags.get(group)?.get(name));
                let handed = match (own.get_mut(name), limit) {
                    (Some(Value::Array(own)), Value::Array(limit)) => {
                        let saved = saved.and_then(Value::as_array);
                        own.retain(|rule| {
                            !limit.contains(rule)
                                || saved.is_some_and(|saved| saved.contains(rule))
                                || group == "permissions"
                                    && added.iter().any(|(behavior, added)| {
                                        behavior.as_str() == name && rule == added.as_str()
                                    })
                        });
                        own.is_empty()
                    }
                    (Some(own), limit) => own == limit && saved != Some(limit),
                    (None, _) => false,
                };
                if handed {
                    own.remove(name);
                }
            }
            if own.is_empty() {
                settings.flags.remove(group);
            }
        }
        settings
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
    let prepared = PreparedIdentity::resuming(launch, settings)?;
    create_inner(launch, Some(prepared), false, Reading::Whole)
}

pub(crate) fn create_prepared(
    launch: &Launch,
    mut identity: PreparedIdentity,
) -> Result<(ProcessSpec, Box<dyn Adapter>), String> {
    identity.validate(launch)?;
    let limits = std::mem::take(&mut identity.limits);
    let named = std::mem::take(&mut identity.named);
    let (spec, mut adapter) = create_inner(launch, Some(identity), false, Reading::Whole)
        .map_err(|error| error.to_string())?;
    adapter.restrict(&limits);
    if named {
        adapter.already_named();
    }
    Ok((spec, adapter))
}

fn create_inner(
    launch: &Launch,
    prepared: Option<PreparedIdentity>,
    forced_history: bool,
    reading: Reading,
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
    let resumed = prepared
        .as_ref()
        .map_or(launch.session_id.is_some(), |identity| identity.resumed);
    let begins_anew = !resumed && launch.session_id.is_some();
    // A conversation whose saved history cannot be shown still resumes: the
    // provider keeps its own copy. Only a reader with no provider needs it.
    // An unresolvable launch fails here; only reading the transcript it
    // names may fall short.
    let transcript = launch
        .session_id
        .as_deref()
        .filter(|_| resumed)
        .map(|id| History::locate(launch, id).map(|place| (place, id)))
        .transpose()?;
    let saved_root = saved::root();
    let identity = prepared.unwrap_or_else(|| PreparedIdentity {
        session_id: launch
            .session_id
            .clone()
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
        resumed,
        settings: ResumeSettings::default(),
        limits: serde_json::Map::new(),
        named: false,
    });
    let session_id = identity.session_id.clone();
    let transcripts = match &transcript {
        Some((place, _)) => Some(place.clone()),
        None => History::locate(launch, &session_id).ok(),
    };
    let saved_source = saved_root
        .as_ref()
        .and(transcripts.clone())
        .map(|(config, cwd)| saved::Source::claude(config, cwd));
    let (history, history_missing) = match transcript
        .map(|((config, cwd), id)| {
            let saved_root = saved_root.as_deref();
            let ending = match reading {
                Reading::None if !history_only => {
                    return History::confirm(&config, &cwd, id).map(|()| None);
                }
                // A reader with no provider is all that will show it.
                Reading::Whole | Reading::None => None,
                Reading::Pages(ending) => ending,
                Reading::EndingFirst(bytes) => Some(bytes),
            };
            let mut history = History::open(&config, &cwd, id, saved_root, ending)?;
            if let (Reading::EndingFirst(_), Some(ending)) = (reading, &mut history.ending) {
                ending.goes_on = true;
            }
            Ok(Some(history))
        })
        .transpose()
    {
        Ok(history) => (
            history.flatten(),
            begins_anew.then(|| {
                history_notice(
                    "Earlier messages in this conversation were lost",
                    "Claude Code had nothing saved of this conversation when the computer started again, so it begins anew here.".into(),
                )
            }),
        ),
        Err(HistoryUnavailable::Unreadable(error)) if !history_only => {
            tracing::warn!(%error, "Resuming a Claude conversation without its saved history");
            let notice = history_notice(
                "Earlier messages in this conversation could not be shown",
                format!(
                    "cagents could not read this conversation's saved transcript, so its earlier messages are not shown here. Claude Code reads the transcript itself when it resumes, so it may still have the earlier context.\n\nDetails: {error}"
                ),
            );
            (None, Some(notice))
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
    // A process takes this mode only from its launch, so a conversation left
    // in it opens in it. The recipe stays as issued, and the request that
    // follows says why where Claude Code won't have it.
    if !history_only
        && identity.settings.permission_mode.as_deref() == Some(BYPASS)
        && !restart::refused_as_root(&launch.recipe)
    {
        spec.arguments.extend(restart::bypass_arguments());
    }
    if !resumed {
        let resumes = restart::session_argument(true, &session_id);
        spec.arguments.retain(|argument| *argument != resumes);
        spec.arguments
            .push(restart::session_argument(false, &session_id));
    }
    // Until a turn reports what runs, what the launch asked for is what the
    // conversation is on.
    let launch_option = |flag| {
        cagents::chat::fresh::claude_option(&launch.recipe.arguments, flag).map(str::to_owned)
    };
    let config = config_dir(launch, &launch.recipe.working_directory);
    Ok((
        spec,
        Box::new(Claude {
            restore_settings: identity.settings.controls(),
            prepared_identity: Some(identity),
            session_id: Some(session_id),
            resumed,
            begins_anew,
            restore_durable_schedule: resumed
                && !owned_schedule
                && identity_resumes_schedule(launch, history_only),
            own_schedule_allowed: !history_only && schedule_allowed(launch),
            owned_schedule,
            transcripts,
            bypass_refused_as_root: restart::refused_as_root(&launch.recipe),
            launch_mode: launch_option("--permission-mode"),
            history_only,
            forced_history,
            turn_unsupported_content: false,
            turn_visible_content: false,
            login: login::Login::new(&launch.recipe),
            cwd: launch.recipe.working_directory.clone(),
            history,
            history_missing,
            saved_root,
            saved_source,
            titles: match reading {
                Reading::Pages(_) => None,
                _ => super::claude_titles::ClaudeTitles::new(launch),
            },
            selected: launch_option("--model"),
            reasoning: launch_option("--effort"),
            plans: config.as_deref().map(plan::directory),
            saved_outputs: saved_output::SavedOutputs::new(config),
            ..Claude::default()
        }),
    ))
}

/// Launches Claude Code with cagents' scheduling tools in place of its own,
/// served by the CLI paired with the daemon that serves the chat, and says
/// whether it did: without that CLI, Claude Code schedules by itself. A launch
/// that leaves Claude Code without its own, as a read-only one does, gets none.
fn schedule_tools(arguments: &mut Vec<String>) -> bool {
    if !offers_own_schedule(arguments) {
        return false;
    }
    let Some(cli) = cagents::agent_execution::bundled::serving_cli() else {
        return false;
    };
    arguments.extend(schedule_tool_arguments(&cli));
    true
}

/// Whether `arguments` leave Claude Code any of its scheduling tools: those
/// that name its built-in tools with `--tools` may list none of them. Every
/// such list counts, so a tool any of them names counts as offered.
fn offers_own_schedule(arguments: &[String]) -> bool {
    use cagents::agent_execution::schedule::TOOLS;
    use cagents::chat::fresh::{ArgumentArity, claude_arity};

    let mut named = None::<Vec<&str>>;
    let mut args = arguments.iter().peekable();
    while let Some(argument) = args.next() {
        let (flag, inline) = argument
            .split_once('=')
            .map_or((argument.as_str(), None), |(flag, value)| {
                (flag, Some(value))
            });
        match claude_arity(flag) {
            Some(ArgumentArity::Value) if inline.is_none() => {
                args.next();
            }
            Some(ArgumentArity::Values) => {
                let mut values: Vec<&str> = inline.into_iter().collect();
                if inline.is_none() {
                    while let Some(value) = args.next_if(|value| !value.starts_with('-')) {
                        values.push(value);
                    }
                }
                if flag == "--tools" {
                    named.get_or_insert_default().extend(
                        values
                            .into_iter()
                            .flat_map(|value| value.split([',', ' ']))
                            .map(str::trim),
                    );
                }
            }
            _ => {}
        }
    }
    named.is_none_or(|tools| {
        tools
            .iter()
            .any(|tool| *tool == "default" || TOOLS.contains(tool))
    })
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
    !history_only && launch.session_id.is_some() && schedule_allowed(launch)
}

/// Whether the launch leaves Claude Code's own schedule on.
fn schedule_allowed(launch: &Launch) -> bool {
    launch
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
            })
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

/// Ask for cagents' default subagent cache lifetime where nothing `spec` runs
/// with decides it. `recipe` is the saved launch, which still names what the
/// person withheld from it. `inherited` reads the daemon's own environment.
pub(crate) fn apply_subagent_cache(
    spec: &mut ProcessSpec,
    recipe: &crate::model::LaunchRecipe,
    inherited: impl Fn(&str) -> Option<std::ffi::OsString>,
) {
    use cagents_daemon_process::subagent_cache;
    let launch = crate::model::LaunchRecipe {
        arguments: spec.arguments.clone(),
        working_directory: spec.working_directory.clone(),
        ..recipe.clone()
    };
    let variables = subagent_cache::variables(&launch, |name| {
        spec.environment.get(name).cloned().or_else(|| {
            subagent_cache::NOT_PASSED_TO_CHATS
                .contains(&name)
                .then(|| inherited(name))
                .flatten()
                .map(|value| value.to_string_lossy().into_owned())
        })
    });
    for (name, value) in variables.into_iter().flatten() {
        spec.environment.insert(name.to_owned(), value.to_owned());
    }
}

pub(crate) fn apply_spawn_attribution(spec: &mut ProcessSpec, store: &Path) {
    let recipe = spawned_launch(spec);
    apply_spawn_attribution_with(
        &mut spec.arguments,
        &recipe,
        || Ok(store.to_path_buf()),
        managed_attribution,
    );
}

/// The launch `spec` starts, for finding the settings its process goes by.
fn spawned_launch(spec: &ProcessSpec) -> crate::model::LaunchRecipe {
    // The provider's spawn clears the inherited environment. A missing
    // key belongs to this exact execution, never the helper's own account.
    let mut unset_environment = spec.unset_environment.clone();
    for name in [
        "HOME",
        "CLAUDE_CONFIG_DIR",
        "CLAUDE_CODE_MANAGED_SETTINGS_PATH",
    ] {
        if !spec.environment.contains_key(name) {
            unset_environment.insert(name.to_owned());
        }
    }
    crate::model::LaunchRecipe {
        program: spec.program.clone(),
        arguments: spec.arguments.clone(),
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
    let (settings, sources) = settings_options(arguments);
    // Claude Code goes by the last.
    let settings = settings.last().copied();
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

/// Hands the settings over in a private file in the conversation's own
/// `directory`. Other programs can read a process's options, and one of them
/// can't be as long as settings may get.
pub(crate) fn hide_settings(
    spec: &mut ProcessSpec,
    directory: impl FnOnce() -> Result<PathBuf, String>,
) -> Result<(), String> {
    let mut settings = settings_options(&spec.arguments).0;
    settings.retain(|index| spec.arguments[*index].trim_start().starts_with('{'));
    if settings.is_empty() {
        return Ok(());
    }
    let directory = directory()?;
    for index in settings {
        spec.arguments[index] = write_attribution_file(&directory, &spec.arguments[index])
            .map_err(|error| {
                format!("Cannot keep the chat's settings in a private file: {error}")
            })?;
    }
    Ok(())
}

/// Where in `arguments` settings are handed over, and which files of settings
/// Claude Code reads.
fn settings_options(arguments: &[String]) -> (Vec<usize>, &str) {
    use crate::chat::fresh::{ArgumentArity, claude_arity};

    let mut settings = Vec::new();
    let mut sources = "user,project,local";
    let mut args = arguments.iter().enumerate().peekable();
    while let Some((_, flag)) = args.next() {
        match claude_arity(flag) {
            Some(ArgumentArity::Value) => {
                let Some((index, value)) = args.next() else {
                    break;
                };
                match flag.as_str() {
                    "--settings" => settings.push(index),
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
    (settings, sources)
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
        result.push(restart::session_argument(true, id));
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
    /// When it did.
    admitted_at: Option<Instant>,
    /// The courier steered it in from another session. It is not the
    /// person's to edit or remove, so it never joins the visible queue.
    courier: bool,
    /// A courier message Claude Code left out of what it still holds when
    /// it answered a Stop: it had taken it off its queue for the turn being
    /// stopped. The courier has its answer, and the message no longer keeps
    /// the conversation busy, though it is still shown should Claude Code
    /// say it started.
    released: bool,
    /// A Stop, or a restart that waits, is taking this message out of Claude
    /// Code's queue, which would otherwise start it once the turn ends. It is
    /// then [held](Held) here.
    hold: Option<Hold>,
    /// Claude Code answered that this message isn't in its queue, without
    /// having said that it started. It may have run, so it never goes again
    /// by itself.
    missing: bool,
}

impl Submission {
    fn admit(&mut self) {
        self.admitted = true;
        self.admitted_at.get_or_insert_with(Instant::now);
    }
}

/// What becomes of a message being taken out of Claude Code's queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hold {
    /// It waits for the reader. Strictly outranks `ForUsageLimit` and
    /// `ForSignIn`.
    ForReader,
    /// It waits for a usage-limit move or the reader. Outranks `ForSignIn`
    /// and is strictly outranked by `ForReader`.
    ForUsageLimit,
    /// It waits for sign-in recovery or the reader.
    ForSignIn,
    /// The reader has written since, so it goes again.
    Released,
    /// It goes to the process this one makes way for.
    ForRestart,
}

impl Hold {
    fn is_held_for_reader(self) -> bool {
        matches!(
            self,
            Self::ForReader | Self::ForUsageLimit | Self::ForSignIn
        )
    }
}

/// Why locally buffered messages in `held` are waiting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum BufferedState {
    /// Queued for the next turn: auto-advances via `prepare_queued_turn`
    /// once the current turn finishes without a reader/owner stop or a
    /// blocking failure.
    #[default]
    NextTurn,
    /// Held for the reader after a reader/owner Stop or send failure. Stays
    /// idle until the reader sends a new message, chooses Send now, or removes
    /// it. Strictly outranks `ForUsageLimit` and `ForSignIn`.
    ForReader,
    /// Held after a usage limit (`AccountLimit` or `NoAllowance`). Stays idle
    /// on this account until carried onto another account, or until the reader
    /// sends a new message, chooses Send now, or removes it. Outranks
    /// `ForSignIn` and is strictly outranked by `ForReader`.
    ForUsageLimit,
    /// Held after a sign-in failure. Stays idle until either a user turn ends
    /// without a sign-in failure, or sign-in recovery is confirmed while idle.
    /// The prompt that failed is in the conversation and is never sent again.
    ForSignIn,
    /// Waiting for a bypassPermissions process restart; auto-starts once the
    /// restarted process is ready.
    ForRestart,
}

impl BufferedState {
    fn is_held_for_reader(self) -> bool {
        matches!(
            self,
            Self::ForReader | Self::ForUsageLimit | Self::ForSignIn
        )
    }
}

/// A message held locally in the adapter rather than in Claude Code's queue:
/// either a `PromptMode::Queue` prompt buffered before the next turn, or an
/// in-flight message Claude Code let go of after a Stop, blocking failure, or
/// restart.
struct Held {
    input: QueuedInput,
    bytes: usize,
    /// Whether Claude Code has already seen (and dropped) `input.preview.id`.
    /// Locally buffered messages were never sent to stdin and keep their ID
    /// when flushed or started; cancelled wire messages get a fresh UUID.
    seen_by_provider: bool,
}

/// A turn that made way for a Send now, until a message it made way for
/// starts.
struct HandOver {
    /// The turn's notification key.
    key: String,
    /// How the work ends should nothing carry it on.
    outcome: crate::notifications::Kind,
}

impl HandOver {
    fn new(key: String) -> Self {
        Self {
            key,
            outcome: crate::notifications::Kind::Succeeded,
        }
    }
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

/// Whether the summary of a command that ended as `status` tells how it did.
/// That of a stopped one can be its description alone.
fn tells_ending(status: ToolStatus, summary: &str) -> bool {
    status != ToolStatus::Stopped || background_command_outcome(summary.trim()).is_some()
}

impl TaskOutcome {
    fn new(status: ToolStatus, summary: &str) -> Self {
        let summary = summary.trim();
        Self {
            status,
            exit_code: summary_exit_code(summary),
            summary: if tells_ending(status, summary) {
                summary.to_owned()
            } else {
                String::new()
            },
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
        if role == Role::User
            && string(&frame["origin"], "kind") != "peer"
            && stop_record(&frame["message"])
        {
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
                .any(|key| frame[*key].as_bool() == Some(true))
                || from_another(frame));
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
    /// What a project that is off forbids, which is among `settings` once the
    /// chat runs and isn't the chat's own.
    limits: serde_json::Map<String, Value>,
    /// The rules among those that someone added to the chat as well.
    added_rules: Vec<(chat::PermissionBehavior, String)>,
    restore_settings: VecDeque<Value>,
    reported_permission_mode: Option<String>,
    titles: Option<super::claude_titles::ClaudeTitles>,
    naming: naming::Naming,
    /// Whether this process was launched to resume `session_id`, as opposed
    /// to being handed a new one that names nothing until its first prompt.
    resumed: bool,
    /// Whether this process was handed the ID of a conversation that is
    /// [gone](history_is_gone), which goes on under that name.
    begins_anew: bool,
    cwd: PathBuf,
    /// What this process's calls did to the folder its Bash runs in.
    shell_place: shell_place::ShellPlace,
    ready: bool,
    activity: ParentActivity,
    /// Only advertised for a CLI whose async input contract we have verified.
    async_input: bool,
    /// The CLI answers `side_question`; see [`SIDE_QUESTIONS_SINCE`].
    side_questions: bool,
    /// See [`SPARES_BACKGROUND_SINCE`].
    spares_background: bool,
    /// See [`waiting_command`].
    moves_commands: bool,
    /// The CLI's `system/init` advertises `interrupt_send_now_v1`. Any other
    /// CLI reads the same request as a plain interrupt, which would stop the
    /// turn and its background agents.
    send_now_advertised: bool,
    send_now: Option<chat::SendNow>,
    /// What was written for the current request. Until every queued message
    /// has been admitted the request is held back, and this stays empty.
    ///
    /// It outlives its state when Claude Code is slow to answer, so that a
    /// late answer still says what became of the messages.
    send_now_request: Option<SendNowRequest>,
    /// When a Send now still only asked for can be asked for again.
    send_now_ask_again: Option<Instant>,
    /// A turn that made way for a Send now, while the messages it made way
    /// for have yet to start. Their turn carries on its run and settles it;
    /// should none start, this one settles then.
    hand_over: Option<HandOver>,
    submissions: HashMap<String, Submission>,
    /// The `missing` submissions the conversation shows as ones that may not
    /// have gone, oldest first. An ended chat gives them back for the reader
    /// to decide on.
    shown_missing: Vec<String>,
    queued: Vec<chat::QueuedMessage>,
    /// Locally buffered `PromptMode::Queue` messages, plus any in-flight wire
    /// messages a Stop, blocking failure, or restart took out of `queued`.
    held: Vec<Held>,
    /// Why `held` is waiting (`NextTurn`, `ForReader`, `ForSignIn`, or `ForRestart`).
    held_state: BufferedState,
    /// The latest settled frame reserved the next `NextTurn` buffered message
    /// for the actor to start through `prepare_queued_turn`.
    queued_turn_reserved: bool,
    /// Monotonic request ID for `HeldPrompt::Turn` custody receipts.
    next_held_turn: u64,
    /// A locally buffered prompt popped by `start_next_buffered` whose stdin
    /// frame has not yet finished writing. Kept recoverable until
    /// `queued_turn_written` confirms the final byte reached Claude's stdin.
    staged_queue: Option<(u64, Held)>,
    /// Whether the current turn was started by a non-slash user prompt
    /// (composer prompt, Send now, or buffered next-turn auto-advance).
    turn_is_user_prompt: bool,
    /// Whether the current turn reported an `assistant` authentication failure
    /// so its closing `result` cannot undo `ForSignIn` even if untagged or
    /// non-error.
    turn_sign_in_failed: bool,
    /// Whether `Capabilities` changed outside a `Step` (for example in
    /// `login_recovered`) and still needs to be published on the next step.
    capabilities_dirty: bool,
    /// Whether Claude Code started an autonomous turn (for example on a
    /// `<task-notification>` delivery) while a queued prompt was reserved or
    /// still unreceived.
    autonomous_turn: bool,
    /// Bodies of main-conversation `mark_provider_error` items already emitted
    /// during the current turn, so a `result`-only failure emits a persistent
    /// item without duplicating an `assistant` error item.
    turn_error_items: Vec<String>,
    /// The person chose [`BYPASS`] and this process, launched in another mode,
    /// refused it: the conversation goes on in a new one once it is at rest.
    /// Only their own choice sets it; what the session reports never does.
    bypass_awaited: bool,
    /// The person allowed something for the session, which this process alone
    /// remembers.
    allowed_for_session: bool,
    /// They gave it a folder with `/add-dir`, which it remembers likewise.
    folder_added: bool,
    /// The notice that says the restart waits for background work.
    restart_notice: Option<String>,
    /// When the restart may go ahead after background work ended; see
    /// [`BACKGROUND_REPORT_GRACE`].
    background_reported: Option<Instant>,
    /// Claude Code won't start in [`BYPASS`] as the user this runs as.
    bypass_refused_as_root: bool,
    /// The mode the launch recipe names.
    launch_mode: Option<String>,
    /// Single-flight courier steer tracking: in-flight state, outcome waiting
    /// for the actor, refused turn generation, and unrun-at-close behavior.
    courier: super::session_core::CourierSteerSlot<u64, true>,
    /// The turn ended before taking a message the courier steered in, which
    /// starts the next; the conversation stays busy until it does.
    awaiting_courier: bool,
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
    /// The marker this turn drew where Claude Code recorded a stop, and that
    /// record's ID. The record is the same whether the person pressed Stop or
    /// the turn made way for their Send now, which only the result settles.
    stop_drawn: Option<(Item, String)>,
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
    /// Claude reported `command_lifecycle: queued` for `turn_prompt` while
    /// another turn was still running ahead of it.
    turn_prompt_queued: bool,
    /// An idle report may arrive before the person presses Stop, before its
    /// acknowledgement, or before the turn's result.
    idle_result: Option<IdleResult>,
    retired_prompts: VecDeque<String>,
    root_message_starts: VecDeque<[u8; 32]>,
    root_results: VecDeque<[u8; 32]>,
    deferred_attention: HashMap<u64, DeferredAttention>,
    saved_root: Option<PathBuf>,
    saved_source: Option<saved::Source>,
    /// Who stopped the conversation's turns, as cagents kept it, cached per
    /// conversation ID; see [`Claude::stop_causes`].
    stop_causes: super::session_core::StopCauseCache,
    /// The configuration and working directories the conversation's
    /// transcript is found by.
    transcripts: Option<(PathBuf, PathBuf)>,
    turn_carriers: stop_markers::Carriers,
    execution: RunSlot<()>,
    pending: HashMap<String, Value>,
    retired: VecDeque<String>,
    controls: HashMap<String, Value>,
    /// The permission mode currently awaited from Claude and when it was first
    /// asked, so retries of the same mode don't extend the wait forever.
    mode_asked: Option<(String, Instant)>,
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
    /// Queue entry UUIDs (`attachment.source_uuid`) of peer `queued_command`
    /// attachments already delivered in this conversation, mapped to their
    /// attachment carrier UUID and bounded like `retracted`, so matching
    /// `user` frames cannot duplicate them and retractions resolve cleanly.
    delivered_peer_sources: HashMap<String, String>,
    delivered_peer_source_order: VecDeque<String>,
    tools: HashMap<ScopedId, Tool>,
    tool_bodies: Bodies,
    /// Agent calls that published what their agent goes by. A child's own
    /// frames carry its type and task, which must not rename it. Bounded by
    /// `tools` (and surviving background agents across conversation reset).
    labelled_agents: HashSet<String>,
    /// Name, description, and model for direct Agent calls, bounded by
    /// `MAX_TOOLS`, so surviving or restarted agents keep their labels across
    /// a conversation reset.
    agent_profiles: AgentProfiles,
    /// Direct agents represented by a `Subagent` row in the current
    /// conversation without a `self.tools` entry (surviving live background
    /// agents after a reset, earlier-page history agents, or restarted pre-
    /// clear agents), with their latest status.
    represented_agents: RepresentedAgents,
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
    /// The settings were asked for while the chat was starting. They are read
    /// once its saved settings are back.
    permissions_wanted: bool,
    /// Changes to the permission settings that Claude may have made without
    /// confirming them. The next read tells, and only then are they kept for
    /// when the chat comes back.
    unconfirmed_permissions: Vec<chat::PermissionSettingsUpdate>,
    /// The account's plans directory, the only place a proposed plan's file
    /// is read from; unknown when the launch names no configuration.
    plans: Option<PathBuf>,
    /// The outputs Claude Code saved to a file rather than give whole.
    saved_outputs: saved_output::SavedOutputs,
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
    foreground_tasks: VecDeque<ForegroundCommand>,
    /// The tasks of the commands cagents asked to move during this turn. A
    /// Stop still ends them with it; once the turn is over they are background
    /// commands like any other.
    moved_commands: Vec<String>,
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
    /// Agent tool calls Claude Code refused, so that no agent of theirs ever
    /// ran and none is listed. Those the transcript records are kept whole.
    refused_agents: HashSet<String>,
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
    /// Those that are not agents, whose rows already say how they go, with
    /// what Claude Code calls each.
    level_tasks: Vec<(String, Task)>,
    /// Whether [`Self::level_tasks`] or the calls they came from may have
    /// changed since they were last published.
    level_tasks_due: bool,
    published_tasks: Tasks,
    /// Every command among them, by what it does, as last published: what
    /// an exit would lose.
    published_commands: Vec<String>,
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
    /// Whether the launch leaves Claude Code's own schedule on.
    own_schedule_allowed: bool,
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
    context_usage_retry_at: Option<Instant>,
    context_usage_retries: u8,
    history: Option<History>,
    history_rest: history_rest::HistoryRest,
    /// What the transcript says of a conversation whose saved history could
    /// not be read, which the provider still resumes, or was lost.
    history_missing: Option<Item>,
    /// A saved directory is gone; only its exact persisted history is readable.
    history_only: bool,
    forced_history: bool,
    /// A compaction boundary arrived, so the provider context that follows
    /// is the summary standing in for the turns before it.
    compaction_summary_due: bool,
    compaction: CompactionGate<ManualCompaction>,
    /// The compaction Claude Code last reported failed, which the status
    /// says until the turn reports something else.
    compaction_failed: bool,
    /// Why Claude Code makes its request again, until that is answered.
    trying_again: Option<String>,
    /// How much of the running compaction's summary is written, as Claude Code
    /// last said.
    compacted: Option<u64>,
    /// The running main turn received content this version cannot show.
    turn_unsupported_content: bool,
    /// The running main turn produced something the transcript can show.
    turn_visible_content: bool,
    login: login::Login,
    /// A copy of the conversation asked for and not begun.
    branch: Option<branch::Branch>,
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

/// Appends `sentence` (trimmed) to `lines` when it is non-empty and not
/// already present, keeping the first-seen order.
fn push_unique_sentence<'a>(lines: &mut Vec<&'a str>, sentence: &'a str) {
    let sentence = sentence.trim();
    if !sentence.is_empty() && !lines.contains(&sentence) {
        lines.push(sentence);
    }
}

/// Non-empty trimmed sentences from `sentences`, without repeats and in
/// first-seen order.
fn unique_sentences<'a>(sentences: &[&'a str]) -> Vec<&'a str> {
    let mut lines = Vec::new();
    for &sentence in sentences {
        push_unique_sentence(&mut lines, sentence);
    }
    lines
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
/// else as its input with one argument to a line. `place` says what isn't
/// known of where a command runs.
fn permission_description(
    name: &str,
    input: &Value,
    sentences: &[&str],
    place: Option<&str>,
) -> String {
    let mut question = unique_sentences(sentences);
    let changes = super::claude_edits::changes(name, input);
    let notes = if changes.is_some() {
        let mut notes = edit_notes(name, input);
        let others = edit_others(name, input);
        if !others.is_empty() {
            notes.push(format!("Also asks for:\n{others}"));
        }
        notes
    } else if name == "Bash" {
        let mut notes = bash_notes(input);
        notes.extend(place.map(str::to_owned));
        notes
    } else {
        Vec::new()
    };
    let (language, payload) = match (&changes, name) {
        (Some(changes), _) => {
            question.extend(notes.iter().map(String::as_str));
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
            push_unique_sentence(&mut question, string(input, "description"));
            question.extend(notes.iter().map(String::as_str));
            question.retain(|sentence| !sentence.is_empty());
            ("sh", string(input, "command").to_owned())
        }
        // Any other tool's arguments read one to a line, as its step shows
        // them.
        _ => ("text", crate::chat::readable::value(input)),
    };
    let question = question.join("\n");
    // A call without arguments has nothing to show beneath the question.
    if payload.trim().is_empty() {
        return question;
    }
    // No fence ahead of the block may open it early, whether Claude's own
    // words hold one or an argument does.
    let question = question.replace("```", "'''");
    // The surface reads the block as running from the first fence to the
    // last, so a fence inside the payload is part of it and needs no longer
    // fence around it.
    format!(
        "{question}\n\n```{language}\n{}\n```",
        payload.trim_end_matches('\n')
    )
}

/// What a permission request asks, in the parts its card lays out: the same
/// as [`permission_description`] says in one text.
fn permission_subject(
    name: &str,
    request: &Value,
    sentences: &[&str],
    place: Option<&str>,
) -> chat::Subject {
    let input = &request["input"];
    let agent = if string(request, "agent_id").is_empty() {
        "Claude"
    } else {
        "A Claude subagent"
    };
    let mut reason = unique_sentences(sentences);
    let mut subject = chat::Subject {
        allows: Some("allow".into()),
        refuses: Some(chat::DENY.into()),
        ..chat::Subject::default()
    };
    if let Some(changes) = super::claude_edits::changes(name, input) {
        subject.heading = chat::Subject::wants_changes(agent, &changes);
        subject.changes = changes;
        if name == "Write" {
            subject.heading = format!("{agent} wants to write a file");
        }
        subject.notes = edit_notes(name, input);
        subject.detail("Also asks for", edit_others(name, input));
    } else if name == "Bash" && !string(input, "command").trim().is_empty() {
        subject.heading = format!("{agent} wants to run a command");
        subject.literal = string(input, "command").to_owned();
        subject.notes = bash_notes(input);
        subject.notes.extend(place.map(str::to_owned));
        push_unique_sentence(&mut reason, string(input, "description"));
    } else {
        subject.heading = format!("{agent} wants to use {name}");
        if !crate::chat::readable::is_empty(&input.to_string()) {
            subject.literal = crate::chat::readable::value(input);
        }
        if name == "Bash" {
            subject.unshown = "Claude didn\u{2019}t say which command it wants to run.".into();
        }
    }
    subject.reason = reason.join("\n");
    subject.detail("Needs access to", unnamed_path(request).unwrap_or_default());
    if let Some(unknown) = unknown_fields(request) {
        subject.also_sent("Claude", unknown);
    }
    subject
}

/// Said of a request that carries something [`unknown_fields`] found, as
/// [`chat::Subject::also_sent`] says it.
const UNKNOWN_FIELDS: &str =
    "Claude also sent something this version of cagents doesn\u{2019}t know.";

/// What Claude Code's permission request carries beside the tool's input that
/// this version doesn't know, one field to a line. It may widen what allowing
/// the request does, so a card that holds any recommends no answer.
fn unknown_fields(request: &Value) -> Option<String> {
    const KNOWN: [&str; 14] = [
        "subtype",
        "tool_name",
        "display_name",
        "tool_use_id",
        "input",
        "description",
        "permission_suggestions",
        "blocked_path",
        "decision_reason",
        "decision_reason_type",
        "decision_reason_code",
        "agent_id",
        "requires_user_interaction",
        // It only narrows: no answer that lasts is offered then.
        "suppress_always_allow_rule",
    ];
    let unknown: serde_json::Map<String, Value> = request
        .as_object()?
        .iter()
        .filter(|(key, value)| !KNOWN.contains(&key.as_str()) && !value.is_null())
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    (!unknown.is_empty()).then(|| crate::chat::readable::value(&Value::Object(unknown)))
}

/// The path outside the project that Claude Code asks about, when the call
/// itself doesn't name it: a command can reach a file through a link or a
/// variable, and only Claude Code says where that leads.
fn unnamed_path(request: &Value) -> Option<&str> {
    fn names(value: &Value, path: &str) -> bool {
        match value {
            Value::String(text) => {
                text == path
                    || text
                        .split(|character: char| {
                            character.is_whitespace() || "'\"=;|&<>()".contains(character)
                        })
                        .any(|word| word == path)
            }
            Value::Array(values) => values.iter().any(|value| names(value, path)),
            Value::Object(values) => values
                .iter()
                // Claude's own account of a call is not what it would do.
                .any(|(key, value)| key != "description" && names(value, path)),
            _ => false,
        }
    }
    let path = string(request, "blocked_path");
    (!path.trim().is_empty() && !names(&request["input"], path)).then_some(path)
}

/// Each edit of a call that makes changes: the call itself, or every entry
/// of its `edits`.
fn each_edit<'a>(name: &str, input: &'a Value) -> impl Iterator<Item = &'a Value> {
    let listed = (name == "MultiEdit").then(|| input["edits"].as_array().into_iter().flatten());
    let alone = (name == "Edit").then_some(input);
    listed.into_iter().flatten().chain(alone)
}

/// What a call that changes a file does beyond what its patch shows, a
/// sentence each. The patch is made from the call alone, which doesn't say
/// what the file holds now.
fn edit_notes(name: &str, input: &Value) -> Vec<String> {
    let mut notes = Vec::new();
    if name == "Write" {
        notes.push("If the file already exists, this replaces all of it.".to_owned());
    }
    if each_edit(name, input).any(|edit| edit["replace_all"].as_bool() == Some(true)) {
        notes.push(
            "A change marked \u{201c}every occurrence\u{201d} is made everywhere its text \
             appears in the file."
                .into(),
        );
    }
    if each_edit(name, input).any(|edit| {
        change_description::unseen_line_breaks(
            string(edit, "old_string"),
            string(edit, "new_string"),
        )
    }) {
        notes.push(change_description::LINE_BREAKS_UNSEEN.into());
    }
    notes
}

/// The arguments of a call that changes a file which neither its patch nor
/// [`edit_notes`] states, one to a line: any this version doesn't know.
fn edit_others(name: &str, input: &Value) -> String {
    let left = |value: &Value, stated: &[&str]| -> serde_json::Map<String, Value> {
        value
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(key, value)| {
                let stated =
                    stated.contains(&key.as_str()) && (*key != "replace_all" || value.is_boolean());
                !stated && !value.is_null()
            })
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect()
    };
    const EDIT: [&str; 3] = ["old_string", "new_string", "replace_all"];
    let mut others = match name {
        "Edit" => left(input, &[&EDIT[..], &["file_path"]].concat()),
        "MultiEdit" => left(input, &["file_path", "edits"]),
        _ => left(input, &["file_path", "content"]),
    };
    if name == "MultiEdit" {
        let edits: Vec<Value> = each_edit(name, input)
            .map(|edit| left(edit, &EDIT))
            .filter(|others| !others.is_empty())
            .map(Value::Object)
            .collect();
        if !edits.is_empty() {
            others.insert("edits".into(), Value::Array(edits));
        }
    }
    if others.is_empty() {
        String::new()
    } else {
        crate::chat::readable::value(&Value::Object(others))
    }
}

/// What a rule Claude Code would add allows, in words where its form is one
/// this knows and otherwise as Claude Code writes it in settings.
fn rule_words(rule: &Value, command: &str) -> String {
    let (tool, content) = (string(rule, "toolName"), string(rule, "ruleContent").trim());
    match content.strip_suffix(":*") {
        Some(start) if tool == "Bash" && !start.is_empty() && !start.contains('*') => {
            format!("every command that starts with {start}")
        }
        None if tool == "Bash" && content == command.trim() && !content.contains('*') => {
            "this exact command".into()
        }
        _ => format!("{tool}({content})"),
    }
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
    ("dangerouslyDisableSandbox", "Runs outside the sandbox."),
    ("run_in_background", "Keeps running in the background."),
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
        notes.push(format!("Time limit: {}.", duration_words(limit)));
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

    fn bounded(kind: &str, description: &str) -> Self {
        let clamp = |text: &str| text.chars().take(Self::LIMIT).collect::<String>();
        Self {
            kind: clamp(kind),
            description: clamp(description.trim()),
        }
    }

    fn len(&self) -> usize {
        self.kind.len() + self.description.len()
    }

    fn is_empty(&self) -> bool {
        self.kind.is_empty() && self.description.is_empty()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct AgentProfile {
    label: AgentLabel,
    model: Option<String>,
    /// True when populated from an authoritative `Agent` call or history index
    /// rather than a child frame or `task_started` fallback.
    authoritative: bool,
}

/// Bounded name/description/model registry for direct agents so surviving or
/// restarted background agents keep their identity after `conversation_reset`.
#[derive(Default)]
struct AgentProfiles {
    entries: HashMap<String, AgentProfile>,
    order: VecDeque<String>,
}

impl AgentProfiles {
    fn insert_entry(
        &mut self,
        id: &str,
        label: AgentLabel,
        model: Option<String>,
        authoritative: bool,
        is_live: impl Fn(&str) -> bool,
    ) {
        self.entries.insert(
            id.to_owned(),
            AgentProfile {
                label,
                model,
                authoritative,
            },
        );
        self.order.push_back(id.to_owned());
        if self.order.len() > MAX_TOOLS {
            let evict = self
                .order
                .iter()
                .position(|known| !is_live(known))
                .unwrap_or(0);
            if let Some(oldest) = self.order.remove(evict) {
                self.entries.remove(&oldest);
            }
        }
    }

    fn record(
        &mut self,
        id: &str,
        label: AgentLabel,
        model: Option<String>,
        is_live: impl Fn(&str) -> bool,
    ) {
        if id.is_empty() {
            return;
        }
        if let Some(existing) = self.entries.get_mut(id) {
            if !label.kind.is_empty() {
                existing.label.kind = label.kind;
            }
            if !label.description.is_empty() {
                existing.label.description = label.description;
            }
            if model.is_some() {
                existing.model = model;
            }
            existing.authoritative = true;
            return;
        }
        self.insert_entry(id, label, model, true, is_live);
    }

    fn record_fallback(
        &mut self,
        id: &str,
        kind: &str,
        description: &str,
        is_live: impl Fn(&str) -> bool,
    ) {
        if id.is_empty() || (kind.is_empty() && description.trim().is_empty()) {
            return;
        }
        let fallback = AgentLabel::bounded(kind, description);
        if let Some(existing) = self.entries.get_mut(id) {
            if existing.label.kind.is_empty() && !fallback.kind.is_empty() {
                existing.label.kind = fallback.kind;
            }
            if existing.label.description.is_empty() && !fallback.description.is_empty() {
                existing.label.description = fallback.description;
            }
            return;
        }
        self.insert_entry(id, fallback, None, false, is_live);
    }

    fn get(&self, id: &str) -> Option<&AgentProfile> {
        self.entries.get(id)
    }

    fn position(&self, id: &str) -> Option<usize> {
        self.order.iter().position(|known| known == id)
    }
}

/// Direct agents represented in the current conversation's `Snapshot::subagents`
/// without an entry in `self.tools` (surviving background agents after reset,
/// earlier-page history agents, or pre-clear agents restarted via SendMessage).
#[derive(Default)]
struct RepresentedAgents {
    statuses: HashMap<String, ToolStatus>,
    order: VecDeque<String>,
}

impl RepresentedAgents {
    fn contains(&self, id: &str) -> bool {
        self.statuses.contains_key(id)
    }

    fn status(&self, id: &str) -> Option<ToolStatus> {
        self.statuses.get(id).copied()
    }

    fn set(&mut self, id: &str, status: ToolStatus) {
        if id.is_empty() {
            return;
        }
        if let Some(existing) = self.statuses.get_mut(id) {
            *existing = status;
            return;
        }
        self.statuses.insert(id.to_owned(), status);
        self.order.push_back(id.to_owned());
        if self.order.len() > MAX_TOOLS {
            let evict = self
                .order
                .iter()
                .position(|known| {
                    !self
                        .statuses
                        .get(known)
                        .is_some_and(|s| matches!(s, ToolStatus::Running | ToolStatus::Waiting))
                })
                .unwrap_or(0);
            if let Some(oldest) = self.order.remove(evict) {
                self.statuses.remove(&oldest);
            }
        }
    }

    fn clear(&mut self) {
        self.statuses.clear();
        self.order.clear();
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

/// How `prompt` reads in the conversation it was sent to, where that isn't as
/// it was sent: a record of a command is shown as what one types to run it, and
/// Claude Code's own record of one has a single space after its name.
pub fn shown_prompt(prompt: &str) -> Option<String> {
    if let Some((command, ..)) = terminal_record(prompt) {
        return command;
    }
    slash_command_prompt(prompt).or_else(|| {
        let prompt = prompt.trim();
        let (name, arguments) = prompt.split_once(char::is_whitespace)?;
        name.starts_with('/')
            .then(|| format!("{name} {}", arguments.trim_start()))
    })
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

/// Whether a user record says that someone other than the reader wrote it.
/// Where that is one [`delivery`] can't read, the record is still not theirs.
fn from_another(frame: &Value) -> bool {
    let origin = &frame["origin"];
    !origin.is_null() && origin["kind"] != "human"
}

/// Only a person's new prompt advances the scope of recent failures.
fn actual_user_prompt(frame: &Value) -> bool {
    if string(frame, "type") != "user" || model_only(frame) || from_another(frame) {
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

/// Whether a record on the main conversation starts a turn: a prompt of the
/// person's, or what Claude Code woke the agent with once it was idle, as a
/// background task's notification, a peer's message or a schedule. What
/// reached a turn under way is an attachment instead, and neither the record
/// of a stop nor a compaction's summary starts anything.
fn opens_turn(frame: &Value) -> bool {
    string(frame, "type") == "user"
        && string(frame, "parent_tool_use_id").is_empty()
        && frame["isCompactSummary"] != true
        && !stop_record(&frame["message"])
        && !frame["message"]["content"]
            .as_array()
            .is_some_and(|blocks| {
                blocks
                    .iter()
                    .any(|block| string(block, "type") == "tool_result")
            })
        && (!string(frame, "promptSource").is_empty()
            || string(frame, "turnOrigin") == "scheduled"
            || actual_user_prompt(frame)
            || !delivery(frame).is_empty())
}

/// Whether a saved prompt opens as a message cagents delivers from another
/// session. Its seal is checked once the conversation is read.
fn delivered_by_cagents(content: &Value) -> bool {
    content
        .as_str()
        .or_else(|| content.as_array()?.first()?["text"].as_str())
        .is_some_and(crate::agent_execution::mailbox::opens_as_frame)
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
            || text.starts_with("<bash-")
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
        "peer" => peer_delivery(origin, content.as_deref())
            .into_iter()
            .collect(),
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
/// reply to answer with another model, `used` where the frame names it. The
/// frame is the harness's record of the switch, not words for a reader.
fn model_refusal_fallback(used: Option<&str>) -> String {
    format!(
        "The model declined this request, so Claude Code withdrew its reply and is answering with {}.",
        used.filter(|used| !used.is_empty())
            .unwrap_or("a fallback model")
    )
}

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

/// What the reader ran with `!` in Claude Code's own terminal, when `text`,
/// whose sender `origin` names, is wholly a record of it: the command as their
/// message, and what it printed as a note. Whatever else opens so stays as it
/// was sent, since words of the reader's may stand in it.
fn terminal_command(id: String, origin: &Value, text: &str) -> Option<Vec<Item>> {
    if string(origin, "kind") == "human" {
        return None;
    }
    let (command, output, errors) = terminal_record(text)?;
    let printed = format!("{output}\n{errors}");
    let printed = clean_permission_text(&printed).trim().to_owned();
    let mut items = Vec::new();
    if !printed.is_empty() {
        let id = if command.is_none() {
            id.clone()
        } else {
            format!("{id}:output")
        };
        items.push(text_item(id, Role::System, printed, false));
    }
    if let Some(command) = command {
        items.insert(0, text_item(id, Role::User, command, false));
    }
    Some(items)
}

/// The command, as one types it, and what it printed and reported as errors,
/// when `text` is wholly a record of one run with `!`.
fn terminal_record(text: &str) -> Option<(Option<String>, &str, &str)> {
    let mut rest = text.trim();
    let mut taken = false;
    let mut element = |tag: &str| {
        let (held, after) = rest
            .strip_prefix(&format!("<bash-{tag}>"))?
            .split_once(&format!("</bash-{tag}>"))?;
        rest = after.trim_start();
        taken = true;
        Some(held)
    };
    let command = element("input").unwrap_or_default().trim();
    let output = element("stdout").unwrap_or_default().trim_end();
    let errors = element("stderr").unwrap_or_default().trim_end();
    if !taken || !rest.is_empty() {
        return None;
    }
    let command = (!command.is_empty()).then(|| format!("! {command}"));
    Some((command, output, errors))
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
    notice_item(id, crate::chat::COMPACTED_NOTICE, body)
}

/// The status while Claude Code compacts the conversation, by itself or
/// for `/compact`.
const COMPACTING: &str = "Claude is compacting the conversation";
/// The status once Claude Code says a compaction failed, until the turn
/// goes on to something else.
const COMPACTION_FAILED: &str = "Claude couldn't compact the conversation";
/// The notice under a message Claude Code lost without saying it started.
const MAY_NOT_HAVE_GONE: &str = "This message may not have gone";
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

/// Says of a loss in a chat that Claude Code resumes that it can go on.
const RESUMES: &str = "Claude Code continues the conversation as usual.";

/// What a transcript's skipped messages with no marker of their own were, or
/// `None` when each has one, which explains it. `whole` says that everything
/// else in the conversation is shown.
fn unplaced_records(unplaced: Gap, whole: bool, resumes: bool) -> Option<String> {
    let mut lines = skipped_reasons(unplaced.damaged, unplaced.oversized);
    if lines.is_empty() {
        return None;
    }
    let rest = match (whole, resumes) {
        (true, true) => {
            "Everything else in the conversation is shown, and Claude Code continues it as usual."
        }
        (true, false) => "Everything else in the conversation is shown.",
        (false, true) => RESUMES,
        (false, false) => "",
    };
    if !rest.is_empty() {
        lines.push(rest.into());
    }
    Some(lines.join(" "))
}

/// Marks where messages that could not be shown were in a conversation, and
/// says why. `resumes` says that Claude Code goes on with the conversation.
fn gap_item(gap: Gap, resumes: bool) -> Item {
    let Gap {
        at,
        damaged,
        oversized,
        earlier,
    } = gap;
    if earlier {
        return history_notice(
            "Earlier messages are not shown",
            "This conversation is too long to show from its start. Its transcript still holds everything before this point.".into(),
        );
    }
    let total = damaged + oversized;
    let summary = match (damaged, oversized) {
        (1, 0) => "A message here could not be read".to_owned(),
        (_, 0) => format!("{damaged} messages here could not be read"),
        (0, 1) => "A message here is too large to show".to_owned(),
        (0, _) => format!("{oversized} messages here are too large to show"),
        _ => format!("{total} messages here are not shown"),
    };
    let mut lines = skipped_reasons(damaged, oversized);
    if resumes {
        lines.push(RESUMES.into());
    }
    notice_item(format!("history-gap:{at}"), &summary, lines.join(" "))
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
                    self.login.keyed_by(string(frame, "apiKeySource"));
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
                    model_refusal_fallback(frame["fallback_model"].as_str()),
                    false,
                )));
            }
            "session_state_changed" => {
                let state = string(frame, "state");
                if frame["parent_tool_use_id"]
                    .as_str()
                    .is_some_and(|parent| !parent.is_empty())
                {
                    return Ok(());
                }
                if state == "idle" && self.hand_over.is_some() {
                    // It can trail the turn that made way, whichever command
                    // it names. Should nothing follow, Claude Code is asked
                    // what it still holds. A compaction is the next turn at
                    // work, whatever trails in meanwhile.
                    if !self.activity.is_compacting() {
                        self.arm_idle_result_grace();
                    }
                    return Ok(());
                }
                if !self.matches_turn_command(frame) {
                    return Ok(());
                }
                let exact_command = self.is_turn_prompt(frame["command_uuid"].as_str());
                if state != "idle" && exact_command {
                    self.turn_prompt_received = true;
                    self.turn_prompt_queued = false;
                    self.autonomous_turn = false;
                    if let Some(id) = frame["command_uuid"].as_str() {
                        self.confirm_staged_prompt(id);
                    }
                }
                if state == "idle"
                    && (self.turn_start.needs_result()
                        || self.turn_prompt.is_some()
                        || self.queued_turn_reserved
                        || self.execution.is_active()
                        || self.awaiting_courier
                        || !self.pending.is_empty())
                {
                    // An untagged idle can trail the previous result while
                    // this prompt is still crossing the transport.
                    if self.can_recover_idle_prompt() {
                        if exact_command
                            || self.turn_start.is_confirmed()
                            || self.interruption == Some(StopProgress::Accepted)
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
                        self.autonomous_turn = false;
                        self.turn_sign_in_failed = false;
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
                    self.left_foreground(task);
                    if string(frame, "task_type") == "local_bash"
                        && frame["is_backgrounded"].as_bool() == Some(false)
                    {
                        self.foreground_tasks
                            .push_back(ForegroundCommand::new(task, frame["tool_use_id"].as_str()));
                        if self.foreground_tasks.len() > MAX_TOOLS {
                            self.foreground_tasks.pop_front();
                        }
                    }
                }
                let command = self.command_tasks.iter().any(|known| known == task);
                // A subagent's task is work in that subagent's transcript,
                // which shows the call that started it; its notification is
                // delivered to that subagent rather than to this conversation.
                let subagent = self.subagent_tasks.iter().any(|known| known == task);
                // The call that started a task other than an agent, such as a
                // background command or a Monitor, is already its row. A
                // `task_updated`, as for a command moved to the background,
                // names only the task.
                let shown_by_call = known_tool.is_none()
                    && frame["tool_use_id"]
                        .as_str()
                        .or_else(|| self.level_task_call(task))
                        .is_some_and(|tool| self.task_call(tool).is_some());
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
                    self.left_foreground(task);
                }
                let foreground = self.in_foreground(task);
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
                    self.left_foreground(task);
                }
                let resumed = ended.is_none() && waiting;
                // A foreground command's summary repeats the command.
                let of_command = matches!(item.content, ItemContent::Command { .. });
                let summary = patch["summary"].as_str().filter(|summary| {
                    !foreground
                        && (!of_command || ended.is_none_or(|status| tells_ending(status, summary)))
                });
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
                    if let Some(summary) = summary {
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
                // A restart under a call that isn't the Agent's own, or after it
                // ended, or an explicit background promotion runs apart from any
                // turn: no tool result will settle it.
                if let Some(tool) = &known_tool
                    && !self.is_superseded(tool)
                    && ((started
                        && (frame["tool_use_id"].as_str() != Some(tool.as_str())
                            || (patch["is_backgrounded"].as_bool() == Some(true)
                                && self.known_direct_agent(tool))
                            || self.ended_agent(tool).is_some()
                            // Its foreground result has already been delivered.
                            || self
                                .agent_row_status(tool)
                                .is_some_and(|status| status != ToolStatus::Running)))
                        || (!started
                            && ended.is_none()
                            && patch["is_backgrounded"].as_bool() == Some(true)
                            && self.known_direct_agent(tool)
                            && self.ended_agent(tool).is_none()))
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
                // Lifecycle bookkeeping and notification summaries still need
                // the synthetic tool. Only its duplicate presentation is hidden.
                // Computed after `update_task_agent` so a pre-clear agent that
                // just re-entered `represented_agents` never also emits a
                // duplicate synthetic `claude-task:` row.
                let represented = shown_by_call
                    || known_tool
                        .as_deref()
                        .or_else(|| frame["tool_use_id"].as_str())
                        .is_some_and(|tool| {
                            self.represented_agent(tool)
                                || (!self.visible_task_rows.contains(&item.id)
                                    && (self.ended_agent(tool).is_some()
                                        || self.is_superseded(tool)))
                        });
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
                        let output = summary.map(str::to_owned);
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
                        if let Some(tool) = &known_tool
                            && !name.is_empty()
                        {
                            let kind = agent_label("", &name, "");
                            self.record_agent_profile_fallback(tool, kind, &name);
                        }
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
                    self.mark_context_usage_stale();
                    // Only the active, root manual command owns this
                    // ordered boundary, never an automatic compaction.
                    if frame["compact_metadata"]["trigger"] == "manual"
                        && let Some(compaction) = self.compaction.requested_mut()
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
            // the frame, so a session with hooks or a background task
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
            // A side question's progress; its answer is the control response.
            | "control_request_progress"
            | "vcs_state_changed"
            | "elicitation_complete" => {}
            "api_retry" => self.try_again(frame, step),
            "thinking_tokens" => step.thinking_progress = true,
            other => self.warn_unknown("system", other),
        }
        Ok(())
    }
}

/// Clears the fields named to `forget`. Both lists together name every field,
/// so one added later has to say which it belongs to.
macro_rules! reset {
    ($this:expr, keep: [$($kept:ident),* $(,)?], forget: [$($forgotten:ident),* $(,)?] $(,)?) => {
        let Claude { $($kept: _,)* $($forgotten,)* } = $this;
        $(*$forgotten = Default::default();)*
    };
}

mod history_index;
mod notifications;
mod tools;
use history_index::*;
use notifications::*;
use tools::*;
mod adapter;
mod blocked_calls;
pub(in crate::chat) mod branch;
mod events;
mod history;
mod history_branches;
mod history_rest;
mod history_scan;
#[cfg(test)]
mod history_tests;
mod login;
mod naming;
#[cfg(test)]
mod naming_tests;
mod narration;
mod oversized_result;
mod plan;
mod restart;
mod saved_output;
mod session;
use session::blocking_turn_failure;
mod session_messages;
mod session_prompts;
mod session_tasks;
mod shell_place;
use super::saved;
mod schedule;
mod stop_markers;
mod streamed_input;
mod streaming;
mod tool_bodies;
mod waiting_command;
use waiting_command::ForegroundCommand;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod held_tests;
#[cfg(test)]
mod restart_tests;
#[cfg(test)]
mod send_now_tests;

#[cfg(test)]
mod side_question_tests;
#[cfg(test)]
mod waiting_command_tests;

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

#[cfg(test)]
mod read_only_launch_tests {
    use super::*;
    use cagents::agent::claude::{READ_ONLY_OPTIONS, READ_ONLY_TOOLS};

    fn strings(arguments: &[&str]) -> Vec<String> {
        arguments
            .iter()
            .map(|argument| (*argument).to_owned())
            .collect()
    }

    /// A launch that names its built-in tools may leave out the scheduling
    /// ones, which cagents then doesn't replace: a read-only agent gets no
    /// tool that starts turns of its own.
    #[test]
    fn only_a_launch_with_its_own_schedule_gets_cagents_one() {
        assert!(!offers_own_schedule(&strings(&READ_ONLY_OPTIONS)));
        for leaves in [
            &[][..],
            &["--model", "--tools"],
            &["--tools", "default"],
            &["--tools", "Read,CronCreate"],
            &["--tools=Read", "--tools", "Bash", "ScheduleWakeup"],
        ] {
            assert!(offers_own_schedule(&strings(leaves)), "{leaves:?}");
        }
        for leaves_out in [
            &["--tools", ""][..],
            &["--tools=Read,Grep"],
            &["--tools", "Read", "Grep", "--permission-mode", "dontAsk"],
        ] {
            assert!(!offers_own_schedule(&strings(leaves_out)), "{leaves_out:?}");
        }
    }

    /// The process a read-only recipe starts keeps every option that confines
    /// it, after whatever the native transport adds.
    #[test]
    fn a_read_only_launch_keeps_what_confines_it() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let cwd = root.path().join("project");
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        let mut arguments = strings(&["--permission-mode", "bypassPermissions"]);
        arguments.extend(strings(&READ_ONLY_OPTIONS));
        let launch = Launch {
            provider: Provider::Claude,
            session_id: None,
            recipe: crate::model::LaunchRecipe {
                program: root.path().join("claude").to_string_lossy().into_owned(),
                arguments,
                working_directory: cwd,
                environment: [("HOME".into(), home.to_string_lossy().into_owned())].into(),
                unset_environment: Default::default(),
            },
            draft_model: None,
        };
        let (spec, _) = create_for_start(&launch).unwrap();
        let arguments = &spec.arguments;
        let option = |flag| cagents::chat::fresh::claude_option(arguments, flag);
        assert_eq!(
            option("--permission-mode"),
            Some("dontAsk"),
            "{arguments:?}"
        );
        assert_eq!(option("--setting-sources"), Some("user"), "{arguments:?}");
        assert!(
            arguments
                .windows(2)
                .any(|pair| pair == ["--tools", READ_ONLY_TOOLS]),
            "{arguments:?}"
        );
        assert!(
            arguments
                .windows(2)
                .any(|pair| pair == ["--disallowedTools", "mcp__*"]),
            "{arguments:?}"
        );
        for switch in ["--strict-mcp-config", "--no-chrome"] {
            assert!(
                arguments.iter().any(|argument| argument == switch),
                "{arguments:?}"
            );
        }
        assert!(
            !arguments.iter().any(|argument| argument == "--mcp-config"),
            "{arguments:?}"
        );
    }
}
