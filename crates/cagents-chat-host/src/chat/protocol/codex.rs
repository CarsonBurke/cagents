//! Codex app-server JSON-RPC, verified against installed 0.159.3 schemas.
//! Wire contracts: `codex app-server generate-json-schema --experimental`,
//! https://github.com/openai/codex/tree/rust-v0.153.4/codex-rs/app-server-protocol
//! Pending requests are replayed to joining connections with the original ID;
//! the first answer wins (app-server/src/outgoing_message.rs). Never auto-answer.
use super::change_description::{file_change_description, may_replace};
use super::session_core::{CompactionGate, RunSlot, execution as run_execution};
use super::{
    Adapter, EmbeddedFrame, HeldStop, ProcessSpec, PromptAcknowledgement, ServerIdentity, Step,
    StopReach, TransportSpec,
};
use crate::account::{self, LiveReport};
use crate::chat::activity::{NamedTurnBoundary, ParentActivity, TurnBoundary};
use crate::chat::draft_permission::{PermissionPreview, recipe_permission_mode};
use crate::chat::json_size::encoded_len;
use crate::chat::{
    self, Answer, Attachment, Capabilities, ChangeKind, Choice, Command, CommandAction, Event,
    Field, FileChange, Item, ItemContent, Launch, Model, Phase, PlanState, PlanStep, PromptMode,
    Request, Role, SearchResult, Skill, SkillReach, ToolStatus, Usage,
};
use serde_json::{Value, json};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet, VecDeque},
    ffi::OsString,
    path::{Path, PathBuf},
};

mod adapter;
mod auto_review;
mod branch_before;
mod confirmed;
mod errors;
mod events;
mod fork;
mod goal;
mod hooks;
mod images;
mod left_to_do;
mod mode_ahead;
mod mode_in_force;
mod mode_switch;
mod on_failure;
mod outage;
mod paused_goal;
mod recorded_agents;
mod reports;
mod reroute;
mod resume_settings;
pub mod rollout;
mod session;
mod stopped_commands;
mod terminals;
mod terms;

pub use confirmed::ThreadPolicy;
#[cfg(test)]
pub(crate) use resume_settings::answer_until_resume;
pub use resume_settings::may_lose_denied_paths;
pub(super) use resume_settings::{recorded_mode, unrecorded_since};

/// The Codex configuration key for a thread's reasoning effort. A launch
/// recipe names it as `--config model_reasoning_effort=<effort>`, the way the
/// Codex CLI takes it, and a new thread receives it as a `thread/start`
/// configuration override.
pub const REASONING_EFFORT_KEY: &str = crate::chat::fresh::CODEX_REASONING_EFFORT_KEY;

/// The field that gives a thread its standing instructions as it is started or
/// resumed; see [`crate::chat::instructions`].
const INSTRUCTIONS: &str = "developerInstructions";

/// The shortest directory suffix that distinguishes one same-name skill from
/// its peers. A skill can declare a name different from its directory name.
fn skill_source<'a>(path: &str, others: impl Iterator<Item = &'a str>) -> String {
    fn directory_components(path: &str) -> Vec<String> {
        std::path::Path::new(path)
            .parent()
            .unwrap_or_else(|| std::path::Path::new(path))
            .components()
            .filter_map(|component| match component {
                std::path::Component::Normal(value) => Some(value.to_string_lossy().into_owned()),
                _ => None,
            })
            .collect()
    }
    let directory = directory_components(path);
    let peers = others.map(directory_components).collect::<Vec<_>>();
    let length = (1..=directory.len())
        .find(|length| {
            peers.iter().all(|peer| {
                peer.len() < *length
                    || peer[peer.len() - length..] != directory[directory.len() - length..]
            })
        })
        .unwrap_or(directory.len());
    let suffix = &directory[directory.len().saturating_sub(length)..];
    // When all skill directory names match each other, the distinguishing
    // ancestor is enough for the visible label.
    let common_leaf = peers.iter().all(|peer| peer.last() == directory.last());
    if common_leaf && suffix.len() > 1 {
        suffix[..suffix.len() - 1].join("/")
    } else {
        suffix.join("/")
    }
}

/// What a command approval carries that its command and working directory
/// convey, or that never widens what accepting it alone allows: the IDs,
/// when it was asked, the reason given, the command's parsed reading, the
/// decisions it offers and the lasting rules only a lasting decision adds.
const COMMAND_APPROVAL_CONVEYED: [&str; 12] = [
    "threadId",
    "turnId",
    "itemId",
    "approvalId",
    "startedAtMs",
    "reason",
    "command",
    "cwd",
    "commandActions",
    "availableDecisions",
    "proposedExecpolicyAmendment",
    "proposedNetworkPolicyAmendments",
];

/// What a command approval carries beyond what its command and working
/// directory convey; see [`COMMAND_APPROVAL_CONVEYED`]. `kind: "command"`
/// is what running the command already says.
fn command_approval_details(params: &Value) -> serde_json::Map<String, Value> {
    let mut details = details_beyond(&COMMAND_APPROVAL_CONVEYED, params);
    details.retain(|key, value| !(key == "kind" && value == "command"));
    details
}

/// What a file change approval says of itself, or shows as the changes and
/// the folder it asks for.
const FILE_APPROVAL_CONVEYED: [&str; 7] = [
    "threadId",
    "turnId",
    "itemId",
    "approvalId",
    "startedAtMs",
    "reason",
    "grantRoot",
];

/// As [`FILE_APPROVAL_CONVEYED`], for a request for more access.
const ACCESS_APPROVAL_CONVEYED: [&str; 7] = [
    "threadId",
    "turnId",
    "itemId",
    "approvalId",
    "startedAtMs",
    "reason",
    "permissions",
];

/// What an approval carries that `conveyed` doesn't name, including anything
/// a later Codex adds.
fn details_beyond(conveyed: &[&str], params: &Value) -> serde_json::Map<String, Value> {
    params
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(key, value)| !value.is_null() && !conveyed.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

const MAX_PENDING: usize = 128;
const MAX_EARLY_TURNS: usize = 8;
const MAX_MODELS: usize = 512;
const MAX_ACTIVE_ITEMS: usize = 128;
const MAX_CHILD_HYDRATION_FRAMES: usize = 128;
const MAX_CHILD_HYDRATION_BYTES: usize = 512 * 1024;
const MAX_ITEM_BYTES: usize = 512 * 1024;
/// The most of a command, or of what a search found, that is kept.
const MAX_NAMED_BYTES: usize = 32 * 1024;
// Reserve for every possible byte count, leaving the rest for real output.
const OUTPUT_MARKER_BYTES: usize =
    "\n[...  bytes omitted ...]\n".len() + usize::MAX.ilog10() as usize + 1;
/// Output keeps its first quarter and a rolling tail, with accounting kept
/// separately from provider text so marker-like output cannot forge omission.
#[derive(Default)]
struct OutputWindow {
    omitted: usize,
    head: usize,
}

/// What a delta did to the displayed output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutputChange {
    Unchanged,
    /// The delta was appended in place, so the prefix is unchanged.
    Appended,
    /// The output was clipped, so it must be republished whole.
    Rewritten,
}

/// The share of the tail budget a streamed window leaves free when it clips.
///
/// Clipping rewrites the whole window, and the store rewrites every cached
/// chunk of it. With no headroom, each delta after the first clip triggers
/// another clip, so a command that keeps writing past the limit pays for the
/// whole window on every delta. Leaving a quarter of the tail free means a
/// clip happens once per quarter of the tail, and the deltas in between are
/// appended in place.
const OUTPUT_TAIL_HEADROOM: usize = 4;

/// Appends a streamed delta, leaving headroom whenever it has to clip.
fn append_display_output(
    output: &mut String,
    delta: &str,
    limit: usize,
    window: &mut OutputWindow,
) -> OutputChange {
    window_display_output(output, delta, limit, window, OUTPUT_TAIL_HEADROOM)
}

/// Clips complete output, keeping as much of its tail as fits.
fn clip_display_output(output: &mut String, full: &str, limit: usize, window: &mut OutputWindow) {
    window_display_output(output, full, limit, window, 0);
}

fn window_display_output(
    output: &mut String,
    delta: &str,
    limit: usize,
    window: &mut OutputWindow,
    headroom: usize,
) -> OutputChange {
    if delta.is_empty() {
        return OutputChange::Unchanged;
    }
    // Text after the marker is the tail, so a delta that fits extends it
    // without changing the head, the marker or how much was omitted.
    if output.len().saturating_add(delta.len()) <= limit {
        output.push_str(delta);
        return OutputChange::Appended;
    }
    if limit < OUTPUT_MARKER_BYTES + 4 {
        // Large command identity fields can leave very little output budget.
        // Preserve the newest UTF-8-safe suffix even when no marker fits.
        if delta.len() >= limit {
            *output = delta[delta.ceil_char_boundary(delta.len().saturating_sub(limit))..].into();
        } else {
            let keep = limit - delta.len();
            let start = output.ceil_char_boundary(output.len().saturating_sub(keep));
            output.drain(..start);
            output.push_str(delta);
        }
        window.omitted = 0;
        window.head = 0;
        return OutputChange::Rewritten;
    }
    // Reserve enough space for the largest usize count and marker punctuation.
    let budget = limit.saturating_sub(OUTPUT_MARKER_BYTES);
    let (head, tail) = if window.omitted == 0 {
        let mut whole = std::mem::take(output);
        whole.push_str(delta);
        let mut head = whole.floor_char_boundary((budget / 4).min(whole.len()));
        if let Some(line) = whole[..head].rfind('\n') {
            head = line + 1;
        }
        (whole[..head].to_owned(), whole[head..].to_owned())
    } else {
        let marker = format!("\n[... {} bytes omitted ...]\n", window.omitted);
        let mut tail = output[window.head + marker.len()..].to_owned();
        tail.push_str(delta);
        (output[..window.head].to_owned(), tail)
    };
    let tail_budget = budget.saturating_sub(head.len());
    let tail_budget = tail_budget - tail_budget.checked_div(headroom).unwrap_or(0);
    let mut start = tail.ceil_char_boundary(tail.len().saturating_sub(tail_budget));
    // A rolling tail begins on a complete line where possible. For long
    // single-line output preserve a UTF-8-safe suffix instead.
    if start > 0
        && let Some(line) = tail[start..].find('\n')
        && start + line + 1 < tail.len()
    {
        start += line + 1;
    }
    window.omitted = window.omitted.saturating_add(start);
    window.head = head.len();
    *output = head;
    let marker = format!("\n[... {} bytes omitted ...]\n", window.omitted);
    if marker.len() <= limit.saturating_sub(output.len()) {
        output.push_str(&marker);
        output.push_str(&tail[start..]);
    } else {
        output.truncate(output.floor_char_boundary(limit));
    }
    OutputChange::Rewritten
}
/// How many skills one conversation will carry into the composer's completion
/// list. A directory tree with a pathological number of skill files must not
/// grow the snapshot without bound.
const MAX_SKILLS: usize = 256;
/// How much of a skill's name is carried. A name is the skill file's own, so
/// it is provider-controlled text of no guaranteed length, and a completion
/// row has no use for more than this.
const MAX_SKILL_NAME: usize = 64;

fn remote_socket(address: &str) -> Result<Option<PathBuf>, String> {
    let path = address.strip_prefix("unix://").ok_or(
        "Native Codex chat can verify only a local unix:// shared daemon; ws:// and wss:// remote endpoints are unsupported and will not be replaced by a local daemon",
    )?;
    Ok((!path.is_empty()).then(|| PathBuf::from(path)))
}

/// Record a provider-confirmed rotation in the recipe: rewrites the `resume`
/// thread ID `create()` validates so a checkpointed launch stays
/// self-consistent. Only call with the live provider's own identity.
pub fn align_resume_identity(arguments: &mut [String], id: &str) -> Result<(), String> {
    let mut index = 0;
    while index < arguments.len() {
        if arguments[index] == "resume" {
            index += 1;
            *arguments
                .get_mut(index)
                .ok_or("Codex resume requires an exact thread ID")? = id.to_string();
        }
        index += 1;
    }
    Ok(())
}

/// Where an account's shared Codex daemon listens, relative to its home.
const SHARED_CONTROL_SOCKET: &str = "app-server-control/app-server-control.sock";

/// Why a new chat can't start on an account Codex has never run with. Worded
/// so [`crate::chat::requires_sign_in`] offers the sign-in for it.
const NEVER_SIGNED_IN: &str = "Codex is not logged in. Sign in, then send your message again.";

/// The account home a Codex process launched from `spec` keeps its state in.
fn account_home(spec: &ProcessSpec) -> Result<PathBuf, &'static str> {
    let home = spec
        .environment
        .get("CODEX_HOME")
        .cloned()
        .map(PathBuf::from)
        .or_else(|| {
            spec.environment
                .get("HOME")
                .cloned()
                .map(|home| PathBuf::from(home).join(".codex"))
        })
        .ok_or("Cannot locate the existing Codex daemon: CODEX_HOME/HOME are unavailable")?;
    Ok(if home.is_absolute() {
        home
    } else {
        spec.working_directory.join(home)
    })
}

/// Whether `home` is the one Codex uses when nobody chose another.
fn is_default_home(spec: &ProcessSpec, home: &Path) -> bool {
    spec.environment
        .get("HOME")
        .map(OsString::from)
        .or_else(|| std::env::var_os("HOME"))
        .is_some_and(|user| home == Path::new(&user).join(".codex"))
}

/// The account's shared daemon endpoint, when `launch` would join it.
///
/// A bare `unix://` remote, without a socket named after it, selects the
/// shared daemon of the account home the launch runs under. So does a begun
/// thread that names no remote, as one run by hand in a terminal. Any named
/// endpoint is a request for that exact server, so none is reported.
pub fn shared_daemon_socket(launch: &Launch) -> Option<PathBuf> {
    let mut shared = launch.session_id.is_some();
    let mut named = false;
    let mut args = launch.recipe.arguments.iter();
    while let Some(arg) = args.next() {
        let remote = match arg.as_str() {
            "--sock" => {
                args.next();
                named = true;
                continue;
            }
            "--remote" => args.next()?,
            _ if arg.starts_with("--remote=") => &arg["--remote=".len()..],
            _ if arg == "resume"
                || crate::agent::Provider::Codex.is_value_option(arg)
                || crate::agent::Provider::Codex.is_cwd_option(arg) =>
            {
                args.next();
                continue;
            }
            _ => continue,
        };
        shared = true;
        named = remote != "unix://";
    }
    let spec = ProcessSpec::from(&launch.recipe);
    (shared && !named)
        .then(|| account_home(&spec).ok())
        .flatten()
        .map(|home| home.join(SHARED_CONTROL_SOCKET))
}

/// The lock file whose holder Codex makes the one writer of `thread` in the
/// account home `launch` runs under. Codex holds it while the thread is loaded.
pub fn thread_writer_lock(launch: &Launch, thread: &str) -> Option<PathBuf> {
    let home = account_home(&ProcessSpec::from(&launch.recipe)).ok()?;
    Some(
        home.join("thread-writer-locks")
            .join(format!("{thread}.lock")),
    )
}

fn saved_rollout(launch: &Launch, id: &str) -> Result<PathBuf, super::SetupError> {
    let home = launch
        .provider
        .session_root(&launch.recipe)
        .ok_or("Cannot locate the Codex conversation's saved history")?;
    crate::agent::codex_rollout(&home, id)
        .or_else(|error| crate::agent::codex_archived_rollout(&home, id).map_err(|_| error))
        .map_err(super::SetupError::Unavailable)
}

pub(super) fn saved_transcript(
    launch: &Launch,
) -> Result<super::SavedTranscript, super::SetupError> {
    let id = launch
        .session_id
        .as_deref()
        .ok_or("The Codex conversation has no confirmed thread ID")?;
    match saved_rollout(launch, id) {
        Ok(path) => Ok(super::SavedTranscript::At(path)),
        Err(error) if error.to_string() == crate::agent::CODEX_ROLLOUT_MISSING => {
            Ok(super::SavedTranscript::Missing)
        }
        Err(error) => Err(error),
    }
}

/// Reads the conversation's rollout, without starting or connecting to an
/// app-server. `reason` says why it is read-only.
pub(super) fn create_history_for_start(
    launch: &Launch,
    reason: &str,
) -> Result<(ProcessSpec, Box<dyn Adapter>), super::SetupError> {
    struct SavedHistory {
        pages: rollout::Pages,
        initial: Step,
    }
    impl SavedHistory {
        fn page(&mut self) -> Result<Event, super::SetupError> {
            let items = self
                .pages
                .earlier()
                .map_err(|error| super::SetupError::Unavailable(error.to_string()))?;
            Ok(Event::History {
                items,
                has_earlier: self.pages.has_earlier(),
                unfetched: None,
            })
        }
    }
    impl Adapter for SavedHistory {
        fn initialize(&mut self) -> Result<Step, String> {
            self.initialize_for_start()
                .map_err(|error| error.to_string())
        }

        fn initialize_for_start(&mut self) -> Result<Step, super::SetupError> {
            let page = self.page()?;
            let mut step = std::mem::take(&mut self.initial);
            step.events.insert(0, page);
            Ok(step)
        }

        fn command(&mut self, command: Command) -> Result<Step, String> {
            match command {
                Command::LoadEarlier if self.pages.has_earlier() => Ok(Step {
                    events: vec![self.page().map_err(|error| error.to_string())?],
                    ..Step::default()
                }),
                Command::LoadEarlier => Err("Codex has no earlier saved history".into()),
                Command::Refresh => Ok(Step::default()),
                _ => Err("The saved Codex conversation is read-only".into()),
            }
        }

        fn receive(&mut self, _: Value) -> Result<Step, String> {
            Err("The saved Codex conversation has no provider connection".into())
        }
    }

    let id = launch
        .session_id
        .as_deref()
        .ok_or("The Codex conversation has no confirmed thread ID")?;
    let path = saved_rollout(launch, id)?;
    let pages = rollout::Pages::open(&path).map_err(super::SetupError::Unavailable)?;
    let mut events = Vec::new();
    // The first page need not reach the prompt that names the conversation.
    if pages.are_several()
        && let Some(title) = rollout::opening_title_at(&path, id)
    {
        events.push(Event::OpeningTitle(title));
    }
    if let Some(steps) = rollout::last_turn_plan_at(&path, Some(id)) {
        events.push(Event::Plan { steps });
    }
    events.push(Event::ReadOnlyHistory {
        reason: reason.into(),
    });
    events.push(Event::Exited { code: None });
    let initial = Step {
        events,
        ..Step::default()
    };
    let mut spec = ProcessSpec::from(&launch.recipe);
    spec.transport = TransportSpec::History;
    Ok((spec, Box::new(SavedHistory { pages, initial })))
}

pub fn create(launch: &Launch) -> Result<(ProcessSpec, Box<dyn Adapter>), String> {
    create_for_start(launch).map_err(|error| error.to_string())
}

pub fn create_for_start(
    launch: &Launch,
) -> Result<(ProcessSpec, Box<dyn Adapter>), super::SetupError> {
    create_inner(launch, None, None, None)
}

#[cfg(test)]
pub(crate) fn create_with_listener(
    launch: &Launch,
    socket: PathBuf,
) -> Result<(ProcessSpec, Box<dyn Adapter>), String> {
    create_with_listener_for_start(launch, socket).map_err(|error| error.to_string())
}

// All sockaddr_un fields are integers, so its all-zero value is valid.
pub const OWNED_LISTENER_PATH_CAPACITY: usize = unsafe { std::mem::zeroed::<libc::sockaddr_un>() }
    .sun_path
    .len();

/// Whether Codex can pass this listener path as a Unix socket address.
pub fn owned_listener_path_fits(socket: &std::path::Path) -> bool {
    let bytes = socket.as_os_str().as_encoded_bytes();
    socket.to_str().is_some()
        && !bytes.is_empty()
        && !bytes.contains(&0)
        && bytes.len() < OWNED_LISTENER_PATH_CAPACITY
}

pub fn create_with_listener_for_start(
    launch: &Launch,
    socket: PathBuf,
) -> Result<(ProcessSpec, Box<dyn Adapter>), super::SetupError> {
    require_owned_listener_path(&socket)?;
    create_inner(launch, Some(socket), None, None)
}

/// Take up the thread of a server that crashed, with the policy and model it
/// last had. If the server gives another policy, nothing starts in the thread
/// until the person chooses a mode, and at another speed it closes again.
/// `held` names the queued messages the stopped chat still holds.
pub fn create_with_listener_after_crash(
    launch: &Launch,
    socket: PathBuf,
    policy: ThreadPolicy,
    model: Option<String>,
    reasoning: Option<String>,
    held: BTreeSet<String>,
) -> Result<(ProcessSpec, Box<dyn Adapter>), super::SetupError> {
    require_owned_listener_path(&socket)?;
    if launch.session_id.is_none() {
        return Err("Reopening a Codex conversation requires its exact thread ID".into());
    }
    let restore = confirmed::Restore::new(policy, model, reasoning, held)
        .ok_or("The permissions this Codex conversation had cannot be restored")?;
    create_inner(launch, Some(socket), None, Some(restore))
}

fn require_owned_listener_path(socket: &std::path::Path) -> Result<(), super::SetupError> {
    if owned_listener_path_fits(socket) {
        return Ok(());
    }
    Err(super::SetupError::Invalid(format!(
        "Owned Codex listener requires a nonempty, UTF-8, NUL-free Unix socket path shorter than {OWNED_LISTENER_PATH_CAPACITY} bytes; use a shorter UTF-8 temporary directory"
    )))
}

/// Only authenticated holder recovery supplies this identity. The runtime
/// additionally verifies the exact retained app-server peer before initialize.
/// `project` is what the conversation's project holds it to, if to anything.
pub fn create_restored_for_start(
    recovery: &crate::chat::native_holder::Recovery,
    project: Option<crate::project_trust::CodexTrust>,
) -> Result<(ProcessSpec, Box<dyn Adapter>), super::SetupError> {
    let confirmed = recovery
        .server_identity
        .clone()
        .ok_or("Missing retained server identity")?;
    if recovery.server_process.is_none() {
        return Err("Missing retained app-server process identity".into());
    }
    let (spec, mut adapter) = create_inner(&recovery.source.launch, None, Some(confirmed), None)?;
    if let Some(project) = project {
        adapter.trust_project(project);
    }
    Ok((spec, adapter))
}

fn create_inner(
    launch: &Launch,
    owned_socket: Option<PathBuf>,
    retained_identity: Option<ServerIdentity>,
    restore: Option<confirmed::Restore>,
) -> Result<(ProcessSpec, Box<dyn Adapter>), super::SetupError> {
    if launch
        .session_id
        .as_ref()
        .is_some_and(|id| id.is_empty() || id == "latest")
    {
        return Err("Codex requires an exact thread ID, never a latest-session selector".into());
    }
    let mut spec = ProcessSpec::from(&launch.recipe);
    let mut start = json!({"cwd": spec.working_directory, "experimentalRawEvents": false});
    let mut explicit_socket = None;
    let mut shared = false;
    let mut args = launch.recipe.arguments.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "app-server" | "proxy" | "--no-alt-screen" => {}
            "--sock" => {
                explicit_socket = Some(PathBuf::from(
                    args.next().ok_or("Missing Codex --sock path")?,
                ))
            }
            "--remote" => {
                shared = true;
                explicit_socket =
                    remote_socket(args.next().ok_or("Missing Codex --remote address")?)
                        .map_err(super::SetupError::Invalid)?;
            }
            _ if arg.starts_with("--remote=") => {
                shared = true;
                explicit_socket =
                    remote_socket(&arg["--remote=".len()..]).map_err(super::SetupError::Invalid)?;
            }
            "resume" => {
                let id = args
                    .next()
                    .ok_or("Codex resume requires an exact thread ID")?;
                if launch.session_id.as_ref() != Some(id) {
                    return Err("Codex recipe resume ID does not match the selected thread".into());
                }
            }
            "-m" | "--model" | "-s" | "--sandbox" | "-a" | "--ask-for-approval" => {
                let value = args.next().ok_or_else(|| {
                    super::SetupError::Invalid(format!("Missing value for Codex {arg}"))
                })?;
                // Attaching must not mutate a running thread's configuration.
                if launch.session_id.is_none() {
                    let key = match arg.as_str() {
                        "-m" | "--model" => "model",
                        "-s" | "--sandbox" => "sandbox",
                        _ => "approvalPolicy",
                    };
                    start[key] = json!(value);
                }
            }
            "--config" | "-c" => {
                let value = args.next().ok_or_else(|| {
                    super::SetupError::Invalid(format!("Missing value for Codex {arg}"))
                })?;
                // Codex keeps these with the thread it runs, not with the
                // saved one, so they are said at every start of it. One that
                // is already running keeps its own.
                if let Some(text) = crate::chat::instructions::codex_config(value) {
                    start[INSTRUCTIONS] = json!(text);
                    continue;
                }
                // The exact thread is already configured, as with the options
                // below.
                if launch.session_id.is_some() {
                    continue;
                }
                // Only an override with a typed `thread/start` equivalent is
                // translated; any other key would silently change meaning.
                let effort = crate::chat::fresh::codex_config_effort(value)
                    .ok_or_else(|| {
                        super::SetupError::Invalid(format!(
                            "Codex launch option {arg} {value:?} cannot safely be translated to native app-server mode"
                        ))
                    })?;
                start["config"][REASONING_EFFORT_KEY] = json!(effort);
            }
            "--profile" | "-p" | "--add-dir" | "--remote-auth-token-env"
                if launch.session_id.is_some() =>
            {
                // The exact thread is already configured on the shared
                // server. Keep its live permissions/model, not TUI defaults.
                args.next().ok_or_else(|| {
                    super::SetupError::Invalid(format!("Missing value for Codex {arg}"))
                })?;
            }
            "--search" if launch.session_id.is_some() => {}
            "--dangerously-bypass-approvals-and-sandbox" | "--yolo" => {
                // A new thread has no live configuration to protect, so the
                // terminal's own bypass carries over as this thread's
                // equivalent settings. Refusing it stranded a terminal started
                // in that mode with no way into a native conversation.
                if launch.session_id.is_none() {
                    start["sandbox"] = json!("danger-full-access");
                    start["approvalPolicy"] = json!("never");
                }
            }
            _ => {
                return Err(super::SetupError::Invalid(format!(
                    "Codex launch option {arg:?} cannot safely be translated to native app-server mode"
                )));
            }
        }
    }
    let launch_mode = match recipe_permission_mode(&launch.recipe, crate::agent::Provider::Codex) {
        PermissionPreview::Known(mode) if launch.session_id.is_some() => mode,
        _ => None,
    };
    let home = account_home(&spec)?;
    let expected_home = if let Some(identity) = &retained_identity {
        identity.canonical_home.clone()
    } else {
        std::fs::canonicalize(&home).map_err(|e| {
            // Without the default folder Codex has never run here, so a new
            // chat needs a sign-in first. A saved chat had a folder, and a
            // linked account names one: those are missing, not unmade.
            super::SetupError::Unavailable(
                if e.kind() == std::io::ErrorKind::NotFound
                    && launch.session_id.is_none()
                    && is_default_home(&spec, &home)
                    // A link whose target is gone isn't a first sign-in.
                    && std::fs::symlink_metadata(&home).is_err()
                {
                    NEVER_SIGNED_IN.into()
                } else {
                    format!(
                        "Cannot verify Codex account directory {}: {e}",
                        home.display()
                    )
                },
            )
        })?
    };
    // Joining a thread that already exists means joining whichever process
    // owns it, so it needs the shared control socket. A brand-new
    // conversation owns nothing, so it runs as this application's own `codex
    // app-server` child over stdio: demanding the shared daemon there made a
    // fresh native chat impossible on installs that cannot host that daemon,
    // and bought no safety, because there is no existing thread to collide
    // with. An explicitly named socket is still honoured for a fresh thread,
    // because naming one is a request to use that server.
    let mut alias = None;
    if let Some(socket) = owned_socket {
        spec.arguments = vec![
            "app-server".into(),
            "--listen".into(),
            format!("unix://{}", socket.display()),
        ];
        spec.transport = TransportSpec::OwnedUnixWebSocket { socket };
    } else if shared || launch.session_id.is_some() || explicit_socket.is_some() {
        let socket = explicit_socket.unwrap_or_else(|| home.join(SHARED_CONTROL_SOCKET));
        let socket = if socket.is_absolute() {
            socket
        } else {
            spec.working_directory.join(socket)
        };
        let metadata = std::fs::metadata(&socket).map_err(|error| super::SetupError::Unavailable(format!("Cannot join existing Codex daemon at {}: {error}. Start the Codex shared daemon first; no private fallback is launched.", socket.display())))?;
        if !metadata.file_type().is_socket() {
            return Err(super::SetupError::Unavailable(format!(
                "Codex endpoint {} is not a Unix socket",
                socket.display()
            )));
        }
        // Unix `sockaddr_un::sun_path` holds `OWNED_LISTENER_PATH_CAPACITY`
        // bytes including the trailing NUL (108 on Linux, 104 on macOS). The
        // symlink resolves to this exact verified socket, not a
        // discovered/newest daemon or a different CODEX_HOME.
        let connect_socket = if socket.as_os_str().as_encoded_bytes().len()
            >= OWNED_LISTENER_PATH_CAPACITY
        {
            let directory = PathBuf::from("/tmp")
                .join(format!("cagents-codex-{}", uuid::Uuid::new_v4().simple()));
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&directory)
                .map_err(|e| {
                    super::SetupError::Unavailable(format!(
                        "Creating private Codex socket alias: {e}"
                    ))
                })?;
            let link = directory.join("s");
            if let Err(error) = std::os::unix::fs::symlink(&socket, &link) {
                let _ = std::fs::remove_dir(&directory);
                return Err(super::SetupError::Unavailable(format!(
                    "Creating exact Codex socket alias: {error}"
                )));
            }
            let verified = std::fs::metadata(&link)
                .is_ok_and(|m| m.dev() == metadata.dev() && m.ino() == metadata.ino());
            if !verified {
                let _ = std::fs::remove_file(&link);
                let _ = std::fs::remove_dir(&directory);
                return Err(super::SetupError::Unavailable(
                    "Codex socket changed during alias verification; reconnect explicitly".into(),
                ));
            }
            alias = Some(directory);
            link
        } else {
            socket
        };
        spec.arguments.clear();
        spec.transport = TransportSpec::UnixWebSocket {
            socket: connect_socket,
            device: metadata.dev(),
            inode: metadata.ino(),
        };
    } else {
        spec.arguments.clear();
        spec.arguments.push("app-server".into());
        spec.stdout_noise = Some(embedded_protocol_frame);
    }
    let joined_server = matches!(spec.transport, TransportSpec::UnixWebSocket { .. });
    Ok((
        spec,
        Box::new(Codex {
            permission_mode: None,
            confirmed_policy: confirmed::ConfirmedPolicy::default(),
            switch: None,
            settling: None,
            ahead: None,
            given: Vec::new(),
            next_mode_told: None,
            access_told: None,
            left_told: String::new(),
            unarchives: false,
            awaited_mode: None,
            awaited_is_most: false,
            recorded: None,
            mode_left: None,
            forks: Vec::new(),
            restore,
            mode_unreported: None,
            opening: None,
            unconfirmed: None,
            unloaded: false,
            launch_mode,
            launch_counts: None,
            by_agent: false,
            cache_reading_total: 0,
            context_config: ContextConfig::default(),
            usage: None,
            server_identity: None,
            retained_identity,
            thread: launch.session_id.clone(),
            name_revision: 0,
            start,
            trust: None,
            without_project: None,
            chose_permissions: false,
            project_notices: Vec::new(),
            alias,
            cwd: launch.recipe.working_directory.clone(),
            expected_home,
            stopped_by_updates: super::turns_stopped_by_updates(),
            stop_causes: Default::default(),
            noted_deprecations: HashSet::new(),
            opening_warnings: false,
            next_id: 0,
            pending: BTreeMap::new(),
            requests: BTreeMap::new(),
            request_limit_notified: false,
            terminals: terminals::Terminals::new(
                joined_server,
                super::saved::root(),
                launch.session_id.as_deref(),
            ),
            active_items: BTreeMap::new(),
            unknown_kinds: BTreeMap::new(),
            output_streams: BTreeMap::new(),
            output_windows: BTreeMap::new(),
            models: Vec::new(),
            listing: Vec::new(),
            modalities: BTreeMap::new(),
            selected: None,
            reasoning: None,
            selection_dirty: false,
            service_tier: None,
            service_tier_revision: 0,
            fast_models: Default::default(),
            effective_model: None,
            effective_reasoning: None,
            running_model: None,
            running_reasoning: None,
            model_turn: None,
            model_turn_settled: false,
            recent_model_turns: Default::default(),
            default_reasoning: Default::default(),
            pricing: Default::default(),
            turn_pricing: Default::default(),
            history_turn: None,
            held_stop: HeldStop::None,
            held_stop_target: None,
            interrupted: InterruptedTurn::None,
            stopped: None,
            turn_boundary: NamedTurnBoundary::default(),
            notification_revision: 0,
            activity: ParentActivity::default(),
            compaction: CompactionGate::default(),
            queue_starting: false,
            disconnected: false,
            tracked_compaction: None,
            compaction_attribution_lost: false,
            lifecycle_revision: 0,
            suggestion_turn: None,
            submissions: Default::default(),
            queue_inputs: Vec::new(),
            prediction_turn: None,
            predictions_unsupported: false,
            latest_turn: None,
            latest_turn_evidence: 0,
            samples_unsupported: false,
            subagent_status: None,
            subagent_waiting: false,
            subagent_detail: String::new(),
            unloaded_notice_pending: false,
            initializing: false,
            ready: false,
            attached: false,
            direct_input: false,
            courier: Default::default(),
            interrupted_turn: None,
            closing: false,
            cursor: None,
            history_initialized: false,
            renumbers_items: false,
            live_turns: HashSet::new(),
            received_live_plan: false,
            history_loading: false,
            history_refresh: false,
            queue_available: true,
            queue_delete_unsupported: false,
            queue_stale: false,
            queue_empty: false,
            queue_listing: Vec::new(),
            queue_cursors: std::collections::BTreeSet::new(),
            skills_stale: false,
            skill_paths: Vec::new(),
            materialized: launch.session_id.is_some(),
            execution: RunSlot::default(),
            children: BTreeMap::new(),
            deleted_children: VecDeque::new(),
            unconfirmed_child_deletions: VecDeque::new(),
            child_lineage: BTreeMap::new(),
            child_names: BTreeMap::new(),
            branch_points: Vec::new(),
            edit_deadline: None,
            is_child: false,
            began_here: false,
            child_failure: None,
            outage: None,
            reroute: None,
            child_buffer: BTreeMap::new(),
            reports: reports::Reports::default(),
            waiting_child_resumes: BTreeMap::new(),
            listing_generation: 0,
            parent_child: None,
            listed_unloaded: BTreeMap::new(),
            idle_retirement: IdleRetirement::default(),
            goals: goal::Goals::default(),
            named_turn: None,
            retired_children: VecDeque::new(),
            spawn_calls: std::collections::BTreeSet::new(),
            turn_diffs: BTreeMap::new(),
            repo_root: None,
        }),
    ))
}

/// A side question named a turn that is no longer the thread's newest.
const SIDE_TURN_MOVED: &str = "The conversation moved on before Codex could answer. Ask again.";

const CODEX_SAMPLES_UNSUPPORTED: &str =
    "This version of Codex can't answer side questions. Update Codex to ask one.";

/// Why a side question failed, from a `thread/sample` error. Codex reports an
/// upstream refusal as `sample failed: http 400 Bad Request: Some("{...}")`,
/// so this prefers that payload's own message and otherwise keeps the text
/// before it, never the escaped payload itself.
fn side_failure(message: &str) -> String {
    let message = message.trim();
    // Codex's own refusals of a sample, said for the person who asked.
    for (refusal, said) in [
        ("sample source turn must be the latest", SIDE_TURN_MOVED),
        ("sample source changed", SIDE_TURN_MOVED),
        ("sample canceled", "The side question was canceled."),
        (
            "sample turn stopped",
            "Codex stopped before it answered. Try again.",
        ),
        (
            "sample turn requires client interaction",
            "Codex wanted to use a tool or ask for approval instead of answering. Try asking another way.",
        ),
        (
            "sample turn was not admitted",
            "Codex couldn't start answering. Try again in a moment.",
        ),
    ] {
        if message.contains(refusal) {
            tracing::debug!(message, "Codex refused a side question");
            return said.to_owned();
        }
    }
    let message = message
        .strip_prefix("sample failed:")
        .map_or(message, str::trim_start);
    let Some(start) = message.find('{') else {
        return chat::SideQuestion::refused(crate::agent::Provider::Codex, message);
    };
    let payload = message[start..].trim_end_matches([')', '"', ' ']);
    let reason = [payload.to_owned(), unescape_debug(payload)]
        .iter()
        .filter_map(|candidate| serde_json::from_str::<Value>(candidate).ok())
        .find_map(|value| {
            [&value["error"]["message"], &value["message"]]
                .into_iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .find(|reason| !reason.is_empty())
                .map(str::to_owned)
        });
    match reason {
        Some(reason) => chat::SideQuestion::refused(crate::agent::Provider::Codex, &reason),
        None => {
            let before = message[..start].trim_end_matches(['"', '(', ':', ' ']);
            let before = before.strip_suffix("Some").unwrap_or(before);
            chat::SideQuestion::refused(
                crate::agent::Provider::Codex,
                before.trim_end_matches([':', ' ']),
            )
        }
    }
}

/// Undo Rust's `Debug` quoting of a string, which is how Codex embeds an
/// upstream response body in its error text.
fn unescape_debug(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some(other) => out.push(other),
            None => {}
        }
    }
    out
}

/// What Codex samples for a side question. A sample that reaches for a tool
/// answers nothing, so the prompt asks for an answer from what the thread
/// already holds.
fn side_prompt(question: &chat::SideQuestion) -> String {
    let mut prompt = String::from(
        "<side_question>\nThe person asks this on the side, while the conversation continues. \
         Answer directly and briefly from what this conversation already contains. \
         Do not use tools. Your answer will not become part of the conversation.\n",
    );
    for exchange in &question.history {
        prompt.push_str("\nEarlier side question: ");
        prompt.push_str(&exchange.question);
        prompt.push_str("\nYour answer: ");
        prompt.push_str(&exchange.answer);
        prompt.push('\n');
    }
    prompt.push_str("\nQuestion: ");
    prompt.push_str(&question.question);
    prompt.push_str("\n</side_question>");
    prompt
}

/// The JSON-RPC error code of an app-server too busy to take a request now,
/// which asks to be retried later.
const SERVER_OVERLOADED: i64 = -32001;

/// What a `HeldStop::Waiting` is waiting on, so a Stop pressed before Codex
/// names a turn interrupts only the work the person saw and drops if that work
/// ends or fails first.
#[derive(Debug, Clone, PartialEq, Eq)]
enum HeldStopTarget {
    /// Pressed while `!self.ready` before attachment/setup established whether
    /// a turn is running.
    Startup,
    /// Pressed while the thread is active without a named turn and a current
    /// history read is finding the in-progress turn ID.
    History,
    /// Pressed while our own `turn/start` request (`Pending::Turn`) is
    /// unanswered.
    Turn,
    /// Pressed while a requested compaction has not yet named its turn.
    Compact { previous_turn: Option<String> },
    /// Pressed while a queued start (`Pending::QueueStart`) is unanswered, or
    /// after an empty `{}` reply while waiting for that queued turn to start.
    QueueStart { request: Option<String> },
}

/// The turn an interrupt was for, by the ID Codex gave it.
#[derive(Default, PartialEq, Eq)]
enum InterruptedTurn {
    /// No interrupt was sent, or its turn has no name yet.
    #[default]
    None,
    Named(String),
    Ended,
}

/// A stop, which leaves the queue for the reader. Codex starts nothing from it
/// after an interrupted turn, not even a message added since, until asked for
/// one by name; a message written since asks for all of it.
struct Stopped {
    /// The last request sent before it. One since that starts a turn ends it.
    after: u64,
    /// The `clientUserMessageId`s of the messages queued since.
    written: Vec<String>,
}

#[derive(Clone)]
enum Pending {
    LoginRecovery {
        failure: String,
        expected: Option<crate::account::Identity>,
        revision: u64,
    },
    Initialize,
    /// What a crashed server left queued, read before a new one resumes the
    /// thread.
    LeftQueue,
    LeftQueueDelete,
    /// The goal it left, read and paused before the thread resumes, and set
    /// going again once the thread is as it was. Neither is waited for longer
    /// than `until`.
    LeftGoal {
        until: std::time::Instant,
    },
    LeftGoalPause {
        until: std::time::Instant,
    },
    GoalOn,
    /// The pause of a goal that rests while the permission mode changes.
    GoalRest,
    /// A permission mode that Codex reported without ever answering for it.
    ReportedMode,
    IdleGoal {
        revision: u64,
    },
    /// A typed `/goal`, whose answer settles what the composer sent.
    Goal(goal::Request),
    /// The model chosen while a goal goes on, for the turns Codex starts.
    GoalModel,
    /// The pause that goes with an interrupt, or Codex would start the goal's
    /// next turn.
    GoalStop {
        /// The turn that interrupt named.
        turn: Option<String>,
        /// What becomes of a turn that begins before the answer.
        next_turn: goal::NextTurn,
        /// When it stops holding anything up. `None` once it has: the entry
        /// stays for an answer that comes after all.
        until: Option<std::time::Instant>,
    },
    Attach {
        /// A verified connection may set or clear the name before resume answers.
        renamed: Option<Option<String>>,
        source_order: u64,
    },
    ReadThread {
        name_revision: u64,
        activity_revision: (u64, u64),
    },
    Models,
    Skills,
    History {
        earlier: bool,
        source_order: u64,
        initial_notification_binding: Option<(u64, u64)>,
        adoption_binding: Option<(u64, u64)>,
    },
    Turn {
        revision: u64,
        notification_revision: u64,
        model: Option<String>,
        reasoning: Option<String>,
        tier: Option<String>,
        /// Completion can precede this exact request's acknowledgement.
        /// Only the reply's turn ID may promote one of these bounded frames.
        early: BTreeMap<String, EarlyNotification>,
        terminal_ids_overflowed: bool,
    },
    /// Acknowledges the asynchronous start and triggers the existing
    /// history/context refresh. The provider reports the turn separately.
    Compact,
    Other,
    /// A `thread/settings/update` for the permission `mode`, until Codex
    /// answers.
    PermissionMode {
        mode: String,
        /// Whether the mode does more than the project's limits.
        beyond_limits: bool,
    },
    /// The permission profile named on the way to a mode.
    Profile,
    /// A saved thread, read to show it without loading it.
    Unloaded,
    /// The model and effort asked for the rest of `turn`, whose answer says
    /// whether Codex took them into it.
    TurnModel {
        turn: String,
        model: String,
        reasoning: Option<String>,
    },
    /// The interrupt of this turn.
    Interrupt(String),
    /// The person's steer of the turn, whose answer says whether Codex took
    /// the message.
    Steer,
    /// The courier's steer of the turn, whose answer says whether Codex took
    /// it into that turn.
    CourierSteer {
        turn: String,
    },
    SideQuestion {
        id: String,
        turn: String,
    },
    /// Whether a goal or, with `queue`, a waiting message sets this thread
    /// going as soon as it is resumed, asked before that.
    BeforeResume {
        queue: bool,
        renamed: Option<Option<String>>,
    },
    /// A `thread/settings/update` that holds a resumed thread to a project's
    /// limits. Nothing is sent to it before Codex answers, and a refusal ends
    /// the start.
    Limits,
    /// A metadata-only lookup for a later side question after a stale sample.
    SideSource {
        source_order: u64,
        stale_evidence: u64,
    },
    FastMode {
        enabled: bool,
        revision: u64,
        model: Option<String>,
        reasoning: Option<String>,
    },
    /// The person's message for Codex's queue, whose answer says whether the
    /// queue took it.
    QueueAdd(std::time::Instant),
    /// Starting the turn of a message the queue already holds.
    /// With `auto_id` where cagents goes on with the queue by itself, and not
    /// the reader.
    QueueStart {
        since: std::time::Instant,
        auto_id: Option<String>,
        /// Turns that completed while this request was unanswered, so a late
        /// reply naming one never stops a later turn.
        early_completed: BTreeSet<String>,
        terminal_ids_overflowed: bool,
        saw_start: bool,
        saw_completion: bool,
    },
    /// The effective configuration, for where the conversation compacts.
    Config,
    /// Removing the named entry, whose answer says whether it left the queue
    /// undelivered.
    QueueDelete {
        id: String,
        since: std::time::Instant,
    },
    QueueList(std::time::Instant),
    /// The commands still running past their turns.
    Terminals,
    /// Ending one of them, by Codex's own ID for its item, whose answer says
    /// whether it ended.
    StopTerminal {
        item: String,
        asked: std::time::Instant,
    },
    ChildResume(String),
    ChildUnsubscribe(String),
    ChildRpc {
        child: String,
        original_id: Value,
    },
    /// Consume the reply to an RPC already sent for a deleted child.
    RetiredChild,
    /// A page of the conversation's subagent threads: how many earlier
    /// pages listed, and the nested children they listed before the parent
    /// child that a later page may list. A page of a listing an attachment
    /// since has restarted, by its `generation`, is ignored.
    ChildList {
        listed: usize,
        deferred: Vec<Value>,
        generation: u64,
    },
    /// Interrupting one child's turn, which leaves the parent and the other
    /// children running.
    StopChild(String),
    /// A page of a child's turn summaries, for the reports it sent back:
    /// the child's thread, and how many pages this read has taken.
    Reports {
        child: String,
        pages: usize,
    },
    Prediction,
    Fork,
    /// This chat's permission mode for the fork `id`, which opens once Codex has
    /// answered.
    ForkMode {
        id: String,
    },
    /// The pause of that fork's goal.
    ForkGoal {
        id: String,
    },
    /// What frees that fork for the server it opens on.
    ForkFrees {
        id: String,
        frees: fork::Frees,
    },
    /// Bringing back this thread, a fork left archived, before what Codex
    /// refused for that is asked again.
    Unarchive(Box<Pending>),
    /// A step towards a thread that ends before one of the reader's messages.
    BranchBefore(branch_before::BranchBefore),
}

/// How long an unanswered queue request holds update readiness. Local queue
/// RPCs answer in milliseconds; a silent server must not keep updates or idle
/// closes unready forever.
const QUEUE_PENDING_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

impl Pending {
    fn queue_since(&self) -> Option<std::time::Instant> {
        match self {
            Self::QueueAdd(since)
            | Self::QueueStart { since, .. }
            | Self::QueueDelete { since, .. }
            | Self::QueueList(since) => Some(*since),
            _ => None,
        }
    }
}

/// The permission modes a thread offers by name: the draft's, each an
/// approval policy and sandbox Codex names in its app server.
const NAMED_MODES: [(&str, &str, &str); 3] = [
    ("readOnly", "on-request", "readOnly"),
    ("workspaceWrite", "on-request", "workspaceWrite"),
    ("yolo", "never", "dangerFullAccess"),
];

/// Codex's sandboxes, as a launch spells them and as its app server does.
const SANDBOXES: [(&str, &str); 3] = [
    ("read-only", "readOnly"),
    ("workspace-write", "workspaceWrite"),
    ("danger-full-access", "dangerFullAccess"),
];

const APPROVALS: [&str; 4] = ["untrusted", "on-request", "on-failure", "never"];

/// The place of `mode` among `modes`, the strictest first.
fn rank(modes: &[&str], mode: &str) -> Option<usize> {
    modes.iter().position(|known| *known == mode)
}

/// Whether `current` lets a thread do more than `limit`, by `modes`, the
/// strictest first. One Codex doesn't name may, and one cagents doesn't know,
/// such as a granular policy, is left as it is.
fn looser(modes: &[&str], limit: &str, current: &Value) -> bool {
    if current.is_null() {
        return true;
    }
    current
        .as_str()
        .and_then(|current| rank(modes, current))
        .is_some_and(|current| rank(modes, limit).is_some_and(|limit| limit < current))
}

/// Codex's setting for what the workspace-write sandbox gives beyond its name.
const WORKSPACE_WRITE: &str = "sandbox_workspace_write";

/// Whether a thread with `approval` and `sandbox` does more than `limit`, its
/// sandbox or approval policy by the names of `thread/start`.
fn allows_more(setting: &str, limit: &str, approval: &Value, sandbox: &Value) -> bool {
    if setting == "sandbox" {
        let mut kinds = SANDBOXES.iter();
        return kinds
            .find(|(spelled, _)| *spelled == limit)
            .is_some_and(|(_, kind)| looser(&SANDBOXES.map(|(_, kind)| kind), kind, sandbox));
    }
    // An agent that may not ask can't leave its sandbox either.
    let kept = approval == "never" && sandbox != "dangerFullAccess";
    !kept && looser(&APPROVALS, limit, approval)
}

/// The limits of `trust`, those of a project that is off, that a thread with
/// `approval` and `sandbox` does more than, as Codex's settings.
fn beyond_limits(
    trust: &crate::project_trust::CodexTrust,
    approval: &Value,
    sandbox: &Value,
) -> serde_json::Map<String, Value> {
    let limits = trust.limits.iter().filter_map(|(setting, limit)| {
        if *setting == "sandbox" {
            let (_, wanted) = SANDBOXES.iter().find(|(spelled, _)| spelled == limit)?;
            let looser = allows_more(setting, limit, approval, sandbox);
            return looser.then(|| ("sandboxPolicy".into(), json!({"type":wanted})));
        }
        let looser = if trust.resumed.contains_key(setting) {
            // Nothing else says what the project forbids.
            approval != limit
        } else {
            allows_more(setting, limit, approval, sandbox)
        };
        looser.then(|| ((*setting).into(), json!(limit)))
    });
    limits.collect()
}

/// The sandbox a resumed thread may have at most by `trust`, as Codex's app
/// server names it.
fn sandbox_limit(trust: &crate::project_trust::CodexTrust) -> Option<&'static str> {
    let named = trust.saved.as_ref().and_then(|saved| saved.mode);
    let limit = trust.limits.get("sandbox").copied().or(named)?;
    let mut kinds = SANDBOXES.iter();
    kinds
        .find(|(spelled, _)| *spelled == limit)
        .map(|(_, kind)| *kind)
}

/// Whether a thread with the sandbox of the kind `sandbox` may do more than a
/// resumed one by `trust`.
fn beyond_sandbox(trust: &crate::project_trust::CodexTrust, sandbox: &Value) -> bool {
    sandbox_limit(trust)
        .is_some_and(|limit| looser(&SANDBOXES.map(|(_, kind)| kind), limit, sandbox))
}

/// The permission profile of the configuration that a resumed thread goes by,
/// by `reply`. Codex takes its rules from today's configuration, never from the
/// saved sandbox. Its own profiles, whose names begin with a colon, are
/// ordinary sandboxes, and an older Codex names none.
fn configured_profile(reply: &Value) -> Option<&str> {
    let profile = reply["activePermissionProfile"]["id"].as_str()?;
    (!profile.starts_with(':')).then_some(profile)
}

/// What `trust` leaves a resumed thread of its sandbox, by `reply`, `None`
/// where that is all of it.
fn held_sandbox(trust: &crate::project_trust::CodexTrust, reply: &Value) -> Option<Value> {
    let sandbox = &reply["sandbox"];
    let mut held = match sandbox_limit(trust) {
        Some(limit) if beyond_sandbox(trust, &sandbox["type"]) => json!({"type": limit}),
        // A sandbox in its place would lose what else the profile forbids.
        _ if configured_profile(reply).is_some() => return None,
        _ => sandbox.clone(),
    };
    if held["type"] == "workspaceWrite"
        && let Some(saved) = &trust.saved
    {
        for (setting, on) in &saved.workspace {
            // One that isn't named is off.
            if (held[*setting] == true) != *on {
                held[*setting] = json!(on);
            }
        }
    }
    (held != *sandbox).then_some(held)
}

/// The row for what a resumed thread keeps by `reply`, once `limits` hold, that
/// can have come from the project of `trust` while that was on.
fn kept_from_project(
    trust: &crate::project_trust::CodexTrust,
    reply: &Value,
    limits: &serde_json::Map<String, Value>,
) -> Option<Item> {
    let saved = trust.saved.as_ref()?;
    let held = limits.get("sandboxPolicy");
    let profile = configured_profile(reply)
        .filter(|profile| held.is_none() && !saved.profiles.contains(*profile));
    let sandbox = &held.unwrap_or(&reply["sandbox"])["type"];
    let approval = limits
        .get("approvalPolicy")
        .unwrap_or(&reply["approvalPolicy"]);
    // What nobody is known to have picked. A profile says more than its mode.
    let mode = profile.is_none()
        && sandbox.is_string()
        && approval.is_string()
        && saved
            .known
            .iter()
            .any(|(setting, known)| allows_more(setting, known, approval, sandbox));
    let own = reply["cwd"].as_str().map(std::path::Path::new);
    let roots = reply["runtimeWorkspaceRoots"].as_array();
    // They stay with the thread in every mode, also one that only reads now.
    let folders: Vec<_> = roots
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|folder| {
            let folder = std::path::Path::new(folder);
            let real = std::fs::canonicalize(folder);
            let real = real.as_deref().unwrap_or(folder);
            !own.is_some_and(|own| folder.starts_with(own))
                && !saved
                    .folders
                    .iter()
                    .any(|allowed| real.starts_with(allowed))
        })
        .collect();
    crate::project_trust::kept_from_project(mode, profile, &folders)
}

/// `mode` with the limits of `trust` in place of what does more than those, or
/// as it is where cagents doesn't know it.
pub fn mode_within(trust: &crate::project_trust::CodexTrust, mode: String) -> String {
    let Some((approval, sandbox)) = permission_settings(&mode) else {
        return mode;
    };
    let (mut approval, mut sandbox) = (json!(approval), json!({"type":sandbox}));
    let mut limits = beyond_limits(trust, &approval, &sandbox["type"]);
    if limits.is_empty() {
        return mode;
    }
    if let Some(limit) = limits.remove("approvalPolicy") {
        approval = limit;
    }
    if let Some(limit) = limits.remove("sandboxPolicy") {
        sandbox = limit;
    }
    permission_mode(&approval, &sandbox).unwrap_or(mode)
}

/// How long a permission mode Codex took is still expected in its report.
const MODE_REPORT_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// The permission mode a thread's approval policy and sandbox make: a named
/// mode for its pair, and otherwise the pair as a launch spells it, such as
/// `never/workspace-write`. `None` for a policy or sandbox cagents doesn't
/// know, such as a granular policy or an external sandbox.
fn permission_mode(approval: &Value, sandbox: &Value) -> Option<String> {
    let approval = approval.as_str()?;
    let sandbox = sandbox["type"].as_str()?;
    if let Some((name, _, _)) = NAMED_MODES
        .iter()
        .find(|(_, policy, kind)| *policy == approval && *kind == sandbox)
    {
        return Some((*name).into());
    }
    let (spelled, _) = SANDBOXES.iter().find(|(_, kind)| *kind == sandbox)?;
    APPROVALS
        .contains(&approval)
        .then(|| format!("{approval}/{spelled}"))
}

/// The approval policy and app-server sandbox `mode` names, a named mode or
/// an approval and sandbox pair.
fn permission_settings(mode: &str) -> Option<(&str, &'static str)> {
    if let Some((_, approval, sandbox)) = NAMED_MODES.iter().find(|(name, _, _)| *name == mode) {
        return Some((approval, sandbox));
    }
    let (approval, sandbox) = mode.split_once('/')?;
    let (_, sandbox) = SANDBOXES.iter().find(|(spelled, _)| *spelled == sandbox)?;
    APPROVALS
        .contains(&approval)
        .then_some((approval, *sandbox))
}

/// Whether a thread's approval policy and sandbox are known to allow no more
/// than `mode`.
fn policy_within(approval: &Value, sandbox: &Value, mode: &str) -> bool {
    if let Some(has) = permission_mode(approval, sandbox) {
        return crate::agent_execution::permission::allows_no_more(
            crate::agent::Provider::Codex,
            mode,
            &has,
        );
    }
    let Some((most_approval, most_sandbox)) = permission_settings(mode) else {
        return false;
    };
    let rank = |kind: &str| SANDBOXES.iter().position(|(_, known)| *known == kind);
    // A granular policy asks or refuses where `on-request` asks.
    approval["granular"].is_object()
        && most_approval != "untrusted"
        && sandbox["type"]
            .as_str()
            .and_then(rank)
            .is_some_and(|sandbox| Some(sandbox) <= rank(most_sandbox))
}

struct PendingRequest {
    frame: Value,
    actions: BTreeMap<String, Value>,
    kind: RequestKind,
    /// See [`chat::Subject::is_for_a_person`].
    for_a_person: bool,
}
fn execution_end(run: crate::model::RunId, outcome: crate::notifications::Kind, step: &mut Step) {
    run_execution::publish_end(run, outcome, &mut step.events);
}

enum RequestKind {
    Decision,
    Permissions,
    Questions,
    Elicitation,
}
/// The settings that move where Codex compacts a conversation.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct ContextConfig {
    /// `model_auto_compact_token_limit`.
    auto_compact: Option<u64>,
    /// `model_context_window`, which replaces the model's own window.
    window: Option<u64>,
    /// `model_post_turn_compact_threshold_percent`, of the usable window.
    post_turn_percent: Option<u8>,
}

impl ContextConfig {
    /// The share of a model's window Codex reports as usable, by default:
    /// the rest is headroom it keeps for the reply.
    const USABLE_PERCENT: u64 = 95;
    /// Codex compacts at nine tenths of the model's window, or at the
    /// configured limit where that comes first.
    const COMPACT_NUMERATOR: u64 = 9;
    const COMPACT_DENOMINATOR: u64 = 10;

    /// Where Codex compacts a conversation whose usage reading reports
    /// `usable` tokens of window: the reading gives the model's window less
    /// Codex's headroom, so the whole window is worked back from it, unless
    /// the configuration names the window itself.
    fn compact_limit(self, usable: u64) -> Option<u64> {
        let window = self.window.or_else(|| {
            (usable > 0).then(|| usable.saturating_mul(100).div_ceil(Self::USABLE_PERCENT))
        })?;
        let default = window.saturating_mul(Self::COMPACT_NUMERATOR) / Self::COMPACT_DENOMINATOR;
        let in_turn = self
            .auto_compact
            .map_or(default, |limit| limit.min(default));
        // Codex compares used * 100 >= usable * percent after the final
        // response. Round up to the first whole token satisfying that check.
        let post_turn = self.post_turn_percent.and_then(|percent| {
            (usable > 0).then(|| (u128::from(usable) * u128::from(percent)).div_ceil(100) as u64)
        });
        Some(post_turn.map_or(in_turn, |limit| limit.min(in_turn)))
    }
}

#[derive(Default)]
struct TrackedCompaction {
    /// Even without a waiter, this request holds the attribution fence until
    /// Codex names and settles its compaction turn or refuses its start.
    report: bool,
    /// The candidate ended without identifying itself as our compaction.
    /// If the caller retries now, the two starts can no longer be separated.
    uncertain: bool,
    acknowledged: bool,
    turn: Option<String>,
    started: bool,
    compacted: bool,
    user_input: bool,
    outcome: Option<crate::agent_execution::CompactionOutcome>,
}

#[derive(Default)]
struct IdleRetirement {
    goal_revision: u64,
    goal_finished: bool,
    goal_api_unavailable: bool,
    // Keep session-only approvals and changed execution settings with this
    // actor until a resume can restore them exactly.
    changed_settings: bool,
    launch_approval: Value,
    launch_sandbox: Value,
    launch_tier: Value,
}

#[derive(Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct IdleResumePolicy {
    approval: Value,
    sandbox: Value,
    service_tier: Value,
}

/// Said where a parked conversation would come back with more than it may do, or
/// with another model.
pub const OPENS_DIFFERENTLY: &str = "Codex would open this chat with other settings than it had. Copy your draft, close the chat and open it again from Resume.";

impl IdleResumePolicy {
    /// Whether a thread that opens with this is known to allow no more than
    /// `mode`, also where no mode stands for what it allows.
    pub fn allows_no_more_than(&self, mode: &str) -> bool {
        policy_within(&self.approval, &self.sandbox, mode)
    }
    /// Whether a conversation opened again as `reopened` may do no more than
    /// before. It may do less: its project can have been turned off while it
    /// was parked. The service tier isn't a permission, and can have come from
    /// the project too.
    pub fn is_kept_by(&self, reopened: &Self) -> bool {
        approval_within(&self.approval, &reopened.approval)
            && sandbox_within(&self.sandbox, &reopened.sandbox)
    }
}

/// Whether `reopened` is the approval policy `kept`, or a stricter one. None
/// is stricter than "untrusted". What "on-failure" and granular policies allow
/// can't be ranked among the others.
fn approval_within(kept: &Value, reopened: &Value) -> bool {
    let rank = |policy: &Value| {
        let policy = policy.as_str().filter(|policy| *policy != "on-failure")?;
        rank(&APPROVALS, policy)
    };
    kept == reopened
        || reopened == APPROVALS[0]
        || rank(kept)
            .zip(rank(reopened))
            .is_some_and(|(kept, reopened)| reopened < kept)
}

/// Whether `reopened` is the sandbox `kept`, or one that allows no more in any
/// of its settings. A kind cagents doesn't know can't be ranked.
fn sandbox_within(kept: &Value, reopened: &Value) -> bool {
    const NETWORK: &str = "networkAccess";
    const ROOTS: &str = "writableRoots";
    /// Folders that a sandbox can write to unless these are on.
    const EXCLUDES: [&str; 2] = ["excludeTmpdirEnvVar", "excludeSlashTmp"];
    if kept == reopened {
        return true;
    }
    let kinds = SANDBOXES.map(|(_, kind)| kind);
    let kind = |sandbox: &Value| rank(&kinds, sandbox["type"].as_str()?);
    let (Some(from), Some(to)) = (kind(kept), kind(reopened)) else {
        return false;
    };
    if to < from && kept["type"] == "dangerFullAccess" {
        return true;
    }
    let on = |sandbox: &Value, setting: &str| sandbox[setting] == true;
    if to > from || on(reopened, NETWORK) && !on(kept, NETWORK) {
        return false;
    }
    if to < from {
        return true;
    }
    let roots = |sandbox: &Value| sandbox[ROOTS].as_array().cloned().unwrap_or_default();
    let writable = roots(kept);
    let others = |sandbox: &Value| {
        let mut others = sandbox.clone();
        if let Some(settings) = others.as_object_mut() {
            settings.retain(|name, _| {
                let name = name.as_str();
                name != NETWORK && name != ROOTS && !EXCLUDES.contains(&name)
            });
        }
        others
    };
    roots(reopened).iter().all(|root| writable.contains(root))
        && EXCLUDES
            .iter()
            .all(|setting| on(reopened, setting) || !on(kept, setting))
        && others(kept) == others(reopened)
}

impl IdleRetirement {
    fn policy_confirmed(&self) -> bool {
        !self.launch_approval.is_null() && self.launch_sandbox.is_object()
    }

    fn refresh_goal(&mut self) {
        self.goal_finished = false;
        self.goal_revision = self.goal_revision.wrapping_add(1);
    }

    fn observe_settings(&mut self, settings: &Value) {
        for (key, expected) in [
            ("approvalPolicy", &self.launch_approval),
            ("sandboxPolicy", &self.launch_sandbox),
            ("serviceTier", &self.launch_tier),
        ] {
            self.changed_settings |= settings.get(key).is_some_and(|current| current != expected);
        }
    }
}

#[derive(Default)]
struct Codex {
    idle_retirement: IdleRetirement,
    goals: goal::Goals,
    /// The turn Codex named for a message, until it starts. Another can run
    /// before it. With since when it could have started.
    named_turn: Option<(String, std::time::Instant)>,
    /// The thread's permission mode, as [`permission_mode`] names it.
    permission_mode: Option<String>,
    confirmed_policy: confirmed::ConfirmedPolicy,
    /// The change of permission mode under way, where one update isn't enough.
    switch: Option<mode_switch::Switch>,
    /// The narrower mode Codex took last, until no turn can have the one before.
    settling: Option<mode_in_force::Settling>,
    /// The turn under way, where the person chose a mode during it that allows
    /// more.
    ahead: Option<mode_ahead::Ahead>,
    /// The turns that were given access beyond their mode.
    given: Vec<mode_ahead::Given>,
    /// What [`Event::NextPermissionMode`] last said.
    next_mode_told: Option<String>,
    /// What the reader was last told about work still holding a grant.
    access_told: Option<chat::permission_mode::GrantedAccess>,
    /// What [`Event::LeftToDo`] last said, here or in the process before.
    left_told: String,
    /// Whether this is a fork that the process which made it can have left
    /// archived, until it is loaded.
    unarchives: bool,
    /// The mode this thread is still to be given before its goal goes on.
    awaited_mode: Option<String>,
    /// Whether a thread that opened with less than that has what it waits for.
    awaited_is_most: bool,
    /// That one, where nobody is known to have chosen it.
    recorded: Option<mode_switch::Recorded>,
    /// The mode this thread had under the account it left, until the person is
    /// told that it has another now.
    mode_left: Option<String>,
    /// Forks Codex made that are yet to open.
    forks: Vec<fork::NewFork>,
    /// What to take the thread up with after a crash, until it is.
    restore: Option<confirmed::Restore>,
    /// The mode Codex last took without reporting it yet, and when. Its
    /// answer comes before the report, which may never come when the choice
    /// changed nothing, so this counts only for [`MODE_REPORT_WAIT`].
    mode_unreported: Option<(String, std::time::Instant)>,
    /// What the thread is resumed with, until Codex answers that. For a
    /// subagent it is set only where its server has yet to load it.
    opening: Option<resume_settings::ResumeSettings>,
    /// Why the thread's permission mode isn't confirmed. The chat can be read,
    /// and nothing starts in it until Codex takes a mode.
    unconfirmed: Option<String>,
    /// The chat shows what is saved of the thread, which isn't loaded.
    unloaded: bool,
    /// The mode the launch of a saved thread names, for one never used. For
    /// one started `by_agent`, no more than the mode it was started in.
    launch_mode: Option<String>,
    /// That mode, or read-only where it names none, where the chat opens in it as
    /// what Codex recorded can't be read, until the person is told.
    launch_counts: Option<String>,
    /// An agent or an automation started the chat, so nobody may be there to
    /// choose a mode.
    by_agent: bool,
    /// The total input of the latest usage reading, which tells a new
    /// request's reading from a repeated one.
    cache_reading_total: u64,
    /// What the conversation's effective configuration says of its context,
    /// read once it connects.
    context_config: ContextConfig,
    /// The latest usage reading, given again with its compaction point
    /// should the configuration be read after it, as on a resume.
    usage: Option<Usage>,
    server_identity: Option<ServerIdentity>,
    retained_identity: Option<ServerIdentity>,
    thread: Option<String>,
    /// A rename notification can arrive while a metadata request is in flight.
    name_revision: u64,
    start: Value,
    /// Whether the project is trusted, as the thread's own configuration says
    /// it. Only for a server this conversation starts itself.
    trust: Option<crate::project_trust::CodexTrust>,
    /// How the thread starts if Codex refuses the project's configuration.
    /// Taken by the first refusal, so a second one ends the start.
    without_project: Option<crate::project_trust::CodexFallback>,
    /// Whether this chat was given a permission mode since it started that
    /// does more than the project's limits. Subagents opened again are then no
    /// longer held to those either. The mode itself is the chat's alone.
    chose_permissions: bool,
    /// What to say of the project once the thread started without it.
    project_notices: Vec<Item>,
    alias: Option<PathBuf>,
    cwd: PathBuf,
    expected_home: PathBuf,
    /// The turns updates interrupted, in any conversation.
    stopped_by_updates: HashSet<String>,
    /// Who stopped the thread's turns, as cagents kept it, cached per thread
    /// ID; see [`Codex::stop_causes`].
    stop_causes: super::session_core::StopCauseCache,
    /// The deprecation notices already logged, which Codex repeats at every
    /// thread it starts or resumes.
    noted_deprecations: HashSet<String>,
    /// Whether a plain `warning` is one of those Codex gives as it opens a
    /// thread, about the person's settings. It gives them before the thread's
    /// first turn, and nothing in them says so. This holds from the request
    /// that opens the thread until Codex announces a turn: its answer to a
    /// prompt sent right away can come before them.
    opening_warnings: bool,
    next_id: u64,
    pending: BTreeMap<String, Pending>,
    requests: BTreeMap<String, PendingRequest>,
    request_limit_notified: bool,
    terminals: terminals::Terminals,
    active_items: BTreeMap<String, Item>,
    /// For each running file change, the entries whose kind this version
    /// doesn't know, by their place in its changes, with the kind as Codex
    /// gave it. The transcript draws those as updates; an approval must not.
    unknown_kinds: BTreeMap<String, Vec<(usize, String)>>,
    /// What is held of each running command's output between deltas: the
    /// start of an escape sequence the next delta finishes. An entry exists
    /// only for an item in `active_items`, and goes when the item does.
    output_streams: BTreeMap<String, super::terminal_output::Stream>,
    output_windows: BTreeMap<String, OutputWindow>,
    models: Vec<Model>,
    /// The pages of a model listing still under way. The listing is
    /// reported whole, since a model missing from part of it reads as one
    /// Codex does not offer.
    listing: Vec<Model>,
    modalities: BTreeMap<String, Vec<String>>,
    selected: Option<String>,
    reasoning: Option<String>,
    selection_dirty: bool,
    service_tier: Option<String>,
    service_tier_revision: u64,
    fast_models: std::collections::BTreeSet<String>,
    effective_model: Option<String>,
    effective_reasoning: Option<String>,
    running_model: Option<String>,
    running_reasoning: Option<String>,
    /// Exact turn owning the displayed model, independent of the pricing
    /// estimator's provisional request matching.
    model_turn: Option<String>,
    model_turn_settled: bool,
    recent_model_turns: std::collections::VecDeque<String>,
    default_reasoning: BTreeMap<String, String>,
    pricing: chat::pricing::CostTracker,
    turn_pricing: std::collections::VecDeque<(String, Option<String>, Option<String>)>,
    /// A fenced history read can name a control target without proving a live
    /// boundary. Once a live start establishes an ID, only the boundary owns it.
    history_turn: Option<String>,
    /// A stop asked for while a turn ID is not yet known, sent as
    /// `turn/interrupt` once that work's turn ID is known or dropped if it
    /// ends first.
    held_stop: HeldStop,
    held_stop_target: Option<HeldStopTarget>,
    /// The turn the last interrupt was for.
    interrupted: InterruptedTurn,
    /// The stop of the running turn, or of the last, until another starts.
    stopped: Option<Stopped>,
    /// Exact live notice authority. Scalar status and paged history must not
    /// replace it; they can arrive after a newer turn's start.
    turn_boundary: NamedTurnBoundary,
    notification_revision: u64,
    activity: ParentActivity,
    /// Tracks manual compaction start admission (`Requested`) and the active
    /// `contextCompaction` turn/item (`Running((turn, item))`).
    /// The request keeps its place among the others, so that history asked
    /// for before it says nothing of it.
    compaction: CompactionGate<u64, (String, String)>,
    /// `thread/queue/start` succeeded without naming a turn ID yet and no turn
    /// has started or completed since.
    queue_starting: bool,
    /// The thread closed or was deleted by Codex (`thread/closed`/`deleted`).
    disconnected: bool,
    tracked_compaction: Option<TrackedCompaction>,
    /// Separate starts with empty RPC replies cannot be re-associated after
    /// an ambiguous retry. The thread remains writable without attribution.
    compaction_attribution_lost: bool,
    lifecycle_revision: u64,
    suggestion_turn: Option<String>,
    submissions: hooks::Submissions,
    queue_inputs: Vec<hooks::Queued>,
    prediction_turn: Option<String>,
    predictions_unsupported: bool,
    /// The thread's newest turn, finished or not, which `thread/sample`
    /// requires its caller to name.
    latest_turn: Option<String>,
    /// Request order of the last accepted page, or the latest request already
    /// sent when live start evidence arrived. Older replies cannot replace it.
    latest_turn_evidence: u64,
    /// The server answered `thread/sample` as an unknown method.
    samples_unsupported: bool,
    subagent_status: Option<ToolStatus>,
    subagent_waiting: bool,
    subagent_detail: String,
    /// A catalog notice is still in the projection after promoting this child.
    unloaded_notice_pending: bool,
    /// This connection's first attachment and skills catalog are pending.
    initializing: bool,
    ready: bool,
    attached: bool,
    direct_input: bool,
    /// Single-flight courier steer tracking: in-flight state, outcome waiting
    /// for the actor, and the turn that last refused steering.
    courier: super::session_core::CourierSteerSlot<String>,
    /// The turn last sent a `turn/interrupt`, answered or not.
    interrupted_turn: Option<String>,
    /// The chat is closing, which interrupts every turn that still starts.
    closing: bool,
    cursor: Option<String>,
    history_initialized: bool,
    /// The thread keeps Codex's older history, which numbers messages and
    /// reasoning anew when they are read back: the copies carry other IDs
    /// than the rows their live items made. Turns keep their IDs.
    renumbers_items: bool,
    /// The turns whose rows come from their live items: those Codex accepted
    /// from here or announced, and those read while they ran, whose rest
    /// arrived live.
    live_turns: HashSet<String>,
    received_live_plan: bool,
    history_loading: bool,
    history_refresh: bool,
    queue_available: bool,
    /// The app-server has a queue but no way to take a message out of it.
    queue_delete_unsupported: bool,
    queue_stale: bool,
    /// Whether the queue was last listed to its end and held nothing.
    queue_empty: bool,
    queue_listing: Vec<chat::QueuedMessage>,
    queue_cursors: std::collections::BTreeSet<String>,
    /// Whether the catalog was invalidated again while a request for it was
    /// still outstanding, so exactly one refetch follows that answer.
    skills_stale: bool,
    /// Each skill in the catalog by name and the path to its `SKILL.md`,
    /// which is how a message's input names one exactly.
    skill_paths: Vec<(String, String)>,
    materialized: bool,
    execution: RunSlot<Execution>,
    children: BTreeMap<String, Box<Codex>>,
    /// Recently deleted child IDs, oldest first. Their transcripts remain
    /// in the roster, while this connection refuses late requests by ID.
    deleted_children: VecDeque<String>,
    /// A deletion can precede the listing that establishes ownership. Keep
    /// these IDs separately so foreign deletions cannot displace known ones.
    unconfirmed_child_deletions: VecDeque<String>,
    /// Owned child IDs and their first known parent, including children
    /// without a live parser or a nickname.
    child_lineage: BTreeMap<String, ChildLineage>,
    /// Where the nickname shown for each child was learned, by child ID. It
    /// outlives a child's parser, which a crowded conversation can evict and
    /// readmit.
    child_names: BTreeMap<String, (ChildName, String)>,
    branch_points: Vec<chat::BranchPoint>,
    /// When the thread being made for an edited message is given up on. It
    /// counts only while a step towards that thread is pending.
    edit_deadline: Option<std::time::Instant>,
    is_child: bool,
    /// This subagent was first heard of as it went on, not in a listing or the
    /// history, and was followed since.
    began_here: bool,
    /// The turn and message of the last final error a child reported, which
    /// Codex repeats in that turn's failed completion: one failure, one item.
    child_failure: Option<(String, String)>,
    /// The latest outage told of, whose row its next attempt updates.
    outage: Option<outage::Outage>,
    /// The latest reroute told of, until the warning that explains it comes.
    reroute: Option<reroute::Reroute>,
    child_buffer: BTreeMap<String, ChildFrameBuffer>,
    /// What this conversation's subagents reported back, for its report rows.
    reports: reports::Reports,
    /// Children whose thread read waits for their parent child's, by parent.
    waiting_child_resumes: BTreeMap<String, Vec<String>>,
    /// Children with rows but no subscribed transcript. A live observation
    /// can hold work even while a child waits for a place in `children`.
    listed_unloaded: BTreeMap<String, UnloadedChild>,
    /// A listing or an old call must not present these as unread again.
    retired_children: VecDeque<String>,
    /// Which subagent listing is current: each attachment starts another.
    listing_generation: u64,
    /// For a child, the thread that started it, as its discovery reported.
    parent_child: Option<String>,
    /// The subagents a first-version spawnAgent call named, by turn and
    /// child, so an activity item reporting the same start adds no row.
    spawn_calls: std::collections::BTreeSet<(String, String)>,
    /// Each running turn's latest cumulative diff and the files its own
    /// file-change items edited. The part of the diff no item shows, such as
    /// a file a shell command rewrote, is shown as the turn's own change.
    turn_diffs: BTreeMap<String, TurnDiff>,
    /// The repository the session's directory is in, which a turn diff's
    /// paths are relative to, once looked up.
    repo_root: Option<Option<PathBuf>>,
}

/// Live frames awaiting a child's initial history. The byte budget measures
/// compact JSON, including syntax and escaping.
#[derive(Default)]
struct ChildFrameBuffer {
    frames: Vec<Value>,
    encoded_bytes: usize,
}

#[derive(Default)]
struct ChildLineage {
    parent: Option<String>,
    deleted: bool,
}

impl ChildFrameBuffer {
    fn encoded_bytes_after(&self, frame: &Value) -> Option<usize> {
        if self.frames.len() >= MAX_CHILD_HYDRATION_FRAMES {
            return None;
        }

        let available = MAX_CHILD_HYDRATION_BYTES - self.encoded_bytes;
        let bytes = encoded_len(frame, available).ok()?;
        Some(self.encoded_bytes + bytes)
    }
}

/// Where the nickname shown for a child was learned, from oldest to newest.
/// Codex reports a child's nickname live, in its thread listing and in the
/// records of earlier calls, and the replies to listing and history requests
/// can arrive after a newer live notification.
#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum ChildName {
    /// From a call a history page records, as the child was then.
    Recorded,
    /// From the thread listing, as the child was when it was requested.
    Listed,
    /// From a live notification or the child's own thread read.
    Current,
}

struct UnloadedChild {
    parent: Option<String>,
    status: ToolStatus,
    /// Catalog observations cannot replace live evidence.
    observed: bool,
    turn: Option<String>,
}

impl UnloadedChild {
    fn listed(parent: Option<&str>, status: ToolStatus) -> Self {
        Self {
            parent: parent.map(str::to_owned),
            status,
            observed: false,
            turn: None,
        }
    }

    fn active(&self) -> bool {
        self.observed && self.status == ToolStatus::Running
    }

    fn detail(&self) -> &'static str {
        if self.status == ToolStatus::Running && !self.observed {
            chat::UNLOADED_CHILD_RUNNING
        } else {
            chat::UNLOADED_CHILD
        }
    }
}

/// The most children a conversation keeps live: subscribed, read and routed.
const MAX_LIVE_CHILDREN: usize = 32;

const MAX_CHILD_ID_BYTES: usize = 256;
const MAX_DELETED_CHILDREN: usize = 256;
const MAX_CHILD_LINEAGE: usize = 1024;

/// How many subagent threads one listing publishes, across its pages. The
/// listing is newest first, so the newest children are the ones read and
/// kept live; the rest are published by name and status alone.
const MAX_LISTED_CHILDREN: usize = 256;

/// The most children whose nickname origin is remembered; beyond it, a new
/// child's historical name is published as if nothing were known of it.
const MAX_CHILD_NAMES: usize = 1024;

#[derive(Default)]
struct TurnDiff {
    diff: String,
    /// Each completed file-change item of the turn, by its ID, with the
    /// lines it changed in each file, by absolute path, as `+line` or
    /// `-line`. An item reported again replaces itself.
    edited: BTreeMap<String, Vec<(String, Vec<String>)>>,
    shown: bool,
}

#[derive(Clone)]
struct EarlyCompletion {
    turn: Value,
    encoded_bytes: usize,
}

#[derive(Clone, Default)]
struct EarlyNotification {
    completed: Option<EarlyCompletion>,
    /// Later activity cannot be undone by an old RPC reply after scalar idle.
    superseded: bool,
    preview: crate::chat::notification::Preview,
    preview_transferred: bool,
    /// A terminal notice was seen before this request's exact ACK.
    terminal_observed: bool,
}

struct Execution {
    request: String,
    turn: Option<String>,
    /// A shared server may deliver completion before its turn/start response.
    /// Do not guess which observed turn belongs to this accepted request.
    early: BTreeMap<String, EarlyCompletion>,
}
impl Drop for Codex {
    fn drop(&mut self) {
        if let Some(directory) = &self.alias {
            let _ = std::fs::remove_file(directory.join("s"));
            let _ = std::fs::remove_dir(directory);
        }
    }
}

/// The ID of the notice a child published without its transcript shows in
/// its place: one per child, however often a listing names it.
fn unloaded_notice_id(child: &str) -> String {
    format!("codex-notice:unloaded:{child}")
}

/// Advisory provider messages belong to the transcript, at their arrival
/// position. Each occurrence has its own identity so later work cannot move an
/// old notice to the end or overwrite a previous one.
fn session_notice(text: String) -> Event {
    Event::Item(Item {
        id: format!("codex-notice:{}", uuid::Uuid::new_v4()),
        role: Role::System,
        content: ItemContent::Text {
            text,
            thinking: false,
            phase: Phase::Commentary,
        },
        started_at: None,
        at: None,
    })
}

/// A notice about the person's Codex settings rather than this conversation.
/// Its words name it, so one Codex repeats, at each thread it starts or
/// resumes, takes the place of the first rather than adding another.
fn settings_notice(text: String) -> Event {
    let id = format!("codex-settings:{}", crate::digest::sha256_hex(&text));
    let mut notice = session_notice(text);
    if let Event::Item(item) = &mut notice {
        item.id = id;
    }
    notice
}

/// Whether a deprecation notice is about a setting Codex no longer honours,
/// which Codex words as "`[features].transcript_v2` is deprecated and
/// ignored." Its other notices name a setting that still works under its
/// old name, or an API cagents is to move off.
fn ignores_setting(notice: &str) -> bool {
    notice.contains("is deprecated and ignored")
}

/// Only the provider's explicit error notification/turn field grants this
/// provenance. Client-generated disconnect or RPC diagnostics remain notices.
fn provider_error_notice(text: String) -> Event {
    let mut notice = session_notice(text);
    if let Event::Item(item) = &mut notice {
        chat::failure::mark_provider_error(crate::agent::Provider::Codex, item);
    }
    notice
}

/// What failed `turn`, where the conversation shows it: after the message it
/// was answering and the work it had done. Its history names the same item, so
/// reading that again adds no second one.
fn turn_failure(turn: &str, text: String) -> Event {
    Event::Item(failed_marker(turn, text))
}

impl Codex {
    /// The item for a failure this child reported in `turn`. Codex gives a
    /// repeated error no ID of its own, so only the turn's first can be known
    /// again in its history.
    fn child_failed(&mut self, turn: &str, message: String) -> Event {
        let first = self
            .child_failure
            .as_ref()
            .is_none_or(|(failed, _)| failed != turn);
        self.child_failure = Some((turn.to_owned(), message.clone()));
        if first {
            Event::Item(failed_marker(turn, message))
        } else {
            provider_error_notice(message)
        }
    }
    fn observe_thread_status(&mut self, status: &Value, step: &mut Step) -> bool {
        let kind = status["type"].as_str();
        if self.subagent_detail == chat::UNLOADED_CHILD_RUNNING
            && !matches!(kind, Some("active" | "idle" | "notLoaded" | "systemError"))
        {
            return false;
        }
        // Scalar status has no turn identity and cannot retire a live start.
        let adopted = self.adopted_parent_turn();
        if !self.is_child
            && matches!(self.turn_boundary, NamedTurnBoundary::Started(_))
            && kind == Some("idle")
        {
            return false;
        }
        let lost_parent = !self.is_child && matches!(kind, Some("notLoaded" | "systemError"));
        if lost_parent || kind == Some("active") {
            for pending in self.pending.values_mut() {
                if let Pending::Turn { early, .. } = pending {
                    for entry in early.values_mut().filter(|entry| entry.completed.is_some()) {
                        entry.superseded = true;
                    }
                }
            }
        }
        self.lifecycle_revision = self.lifecycle_revision.saturating_add(1);
        let active = kind == Some("active");
        if active && adopted && !self.activity.turn_is_busy() {
            // Work observed after idle can belong to a different turn.
            self.turn_boundary.retire();
        }
        if matches!(kind, Some("active" | "notLoaded")) && self.turn_boundary.errored().is_some() {
            // Other work has begun, or nothing is left to complete the turn.
            self.turn_boundary.retire();
        }
        if lost_parent {
            self.notification_revision = self.notification_revision.wrapping_add(1);
            if let Some(turn) = self.turn_boundary.current() {
                if self.model_turn.as_deref() == Some(turn) {
                    self.model_turn_settled = true;
                }
                self.named_turn.take_if(|(named, _)| named == turn);
                self.submissions.take_awaited_start(turn);
                self.turn_diffs.remove(turn);
                if kind == Some("systemError") {
                    // Codex says this before it completes the turn as failed.
                    self.turn_boundary.end_on_error();
                } else {
                    self.turn_boundary.retire();
                }
                if !adopted || self.activity.turn_is_busy() {
                    TurnBoundary::Settled.publish(&mut step.events);
                }
                self.stop_active_items(step);
            }
            self.terminals_lost(step);
            // Thread loss ends activity. An unanswered local start and an
            // exact managed outcome retain their own receipt lifetimes.
            self.activity.end_turn();
            self.suggestion_turn = None;
            self.prediction_turn = None;
        } else if adopted && kind == Some("idle") {
            if self.activity.turn_is_busy() {
                // Release admission while retaining the attached turn's ID
                // for its exact completion, until newer work takes over.
                self.activity.end_turn();
                self.model_turn_settled = true;
                TurnBoundary::Settled.publish(&mut step.events);
                self.end_turn_items(true, step);
            }
        } else {
            self.observe_scalar_busy(active);
        }
        if !active {
            // One read from history has no boundary of its own to end it.
            let read = self.history_turn.take();
            if lost_parent
                || (!self.activity.is_busy()
                    && self
                        .turn_boundary
                        .current()
                        .or(read.as_deref())
                        .is_some_and(|turn| self.interrupted_turn.as_deref() == Some(turn)))
            {
                self.interrupted_turn = None;
            }
            if matches!(self.held_stop_target, Some(HeldStopTarget::History)) {
                self.held_stop = HeldStop::Dropped;
                self.held_stop_target = None;
                self.interrupted = InterruptedTurn::Ended;
            }
            if lost_parent {
                self.compaction.clear_requested();
                self.queue_starting = false;
                if matches!(
                    self.held_stop_target,
                    Some(
                        HeldStopTarget::Startup
                            | HeldStopTarget::Compact { .. }
                            | HeldStopTarget::QueueStart { .. }
                    )
                ) {
                    self.held_stop = HeldStop::Dropped;
                    self.held_stop_target = None;
                    self.interrupted = InterruptedTurn::Ended;
                }
            }
        }
        self.subagent_waiting = waiting_on_user(status);
        self.subagent_detail = status_detail(status);
        match kind {
            Some("active") => self.subagent_status = Some(ToolStatus::Running),
            Some("systemError") => self.subagent_status = Some(ToolStatus::Failed),
            Some("notLoaded")
                if lost_parent && self.subagent_status == Some(ToolStatus::Running) =>
            {
                self.subagent_status = Some(ToolStatus::Stopped);
            }
            Some("idle" | "notLoaded")
                if self
                    .subagent_status
                    .is_none_or(|value| value == ToolStatus::Running) =>
            {
                self.subagent_status = Some(ToolStatus::Succeeded);
            }
            _ => {}
        }
        active || lost_parent || !self.activity.is_busy()
    }
    fn thread_state(
        &mut self,
        thread: &Value,
        read_name: bool,
        read_activity: bool,
        step: &mut Step,
    ) -> Result<(), String> {
        let id = string(thread, "id")?;
        if self.thread.as_deref() != Some(id) {
            return Err("Codex metadata belongs to a different thread".into());
        }
        self.direct_input = thread["canAcceptDirectInput"].as_bool() == Some(true);
        if !self.selection_dirty
            && let Some(model) = thread["model"].as_str().filter(|model| !model.is_empty())
        {
            self.selected = Some(model.to_owned());
        }
        let observe_activity = read_activity && self.observe_thread_status(&thread["status"], step);
        if observe_activity {
            step.events.push(Event::Waiting(self.subagent_waiting));
        }
        step.events.push(Event::Session {
            id: id.into(),
            title: read_name.then(|| thread_name(&thread["name"])).flatten(),
        });
        if observe_activity {
            step.events
                .push(self.status_event(self.activity.is_busy(), self.subagent_detail.clone()));
        }
        step.events.push(Event::Capabilities(self.capabilities()));
        Ok(())
    }
}

fn thread_name(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|name| !name.trim().is_empty())
        .map(str::to_owned)
}
/// The service tier Codex names. It takes `fast`, but gives it back as
/// `priority`, and lists a model's by that ID too.
fn service_tier(value: &Value) -> Option<String> {
    value.as_str().map(|tier| match tier {
        "priority" => "fast".into(),
        tier => tier.into(),
    })
}
/// The thread that spawned a subagent's thread, as its metadata names it.
fn parent_thread(metadata: &Value) -> Option<&str> {
    metadata["parentThreadId"]
        .as_str()
        .or_else(|| metadata["source"]["subAgent"]["thread_spawn"]["parent_thread_id"].as_str())
}

fn valid_child_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= MAX_CHILD_ID_BYTES
}

/// The task a child was given, as its agent path names it.
fn agent_task(metadata: &Value) -> Option<String> {
    metadata["agentPath"]
        .as_str()
        .or_else(|| metadata["source"]["subAgent"]["thread_spawn"]["agent_path"].as_str())
        .and_then(crate::chat::codex_agent_task)
}

/// The nickname Codex reported for a child, if it reported a real one.
fn agent_nickname(metadata: &Value) -> Option<&str> {
    metadata["agentNickname"]
        .as_str()
        .or_else(|| metadata["source"]["subAgent"]["thread_spawn"]["agent_nickname"].as_str())
        .map(str::trim)
        .filter(|name| !name.is_empty())
}

fn agent_status(status: &Value) -> Option<ToolStatus> {
    match status.as_str().or_else(|| status["type"].as_str()) {
        // A thread the server hasn't loaded runs nothing: it is as finished
        // as an idle one, whose last turn its own read then reports.
        Some("completed" | "idle" | "notLoaded" | "shutdown") => Some(ToolStatus::Succeeded),
        Some("errored" | "failed" | "notFound" | "systemError") => Some(ToolStatus::Failed),
        Some("interrupted") => Some(ToolStatus::Stopped),
        Some("running" | "pendingInit" | "active" | "inProgress") => Some(ToolStatus::Running),
        _ => None,
    }
}

fn waiting_on_user(status: &Value) -> bool {
    status["type"] == "active"
        && status["activeFlags"].as_array().is_some_and(|flags| {
            flags.iter().any(|flag| {
                matches!(
                    flag.as_str(),
                    Some("waitingOnApproval" | "waitingOnUserInput")
                )
            })
        })
}

/// A thread status as a line a reader can act on, or nothing where the state
/// speaks for itself.
///
/// The protocol's status is a tagged object, and handing it to the status line
/// unrendered put `{"type":"idle"}` on screen and into the transcript as a
/// notice. Idle produces no text at all, because a resting session has nothing
/// to report and the status line already says as much by being quiet.
fn status_detail(status: &Value) -> String {
    let flag = |name: &str| {
        status["activeFlags"]
            .as_array()
            .is_some_and(|flags| flags.iter().any(|flag| flag.as_str() == Some(name)))
    };
    match status["type"].as_str() {
        Some("active") if flag("waitingOnApproval") => "Waiting for your permission".into(),
        Some("active") if flag("waitingOnUserInput") => "Waiting for your answer".into(),
        Some("active") => String::new(),
        Some("notLoaded") => "Thread not loaded".into(),
        Some("systemError") => "Codex reported a system error".into(),
        _ => String::new(),
    }
}

/// Where turn `turn` was stopped: one marker, whether the turn is seen
/// ending or read back from history.
fn stopped_marker(turn: &str) -> Item {
    crate::chat::stopped_notice(stopped_id(turn))
}

impl Codex {
    /// Who stopped the turns of the thread, as cagents kept it.
    fn stop_causes(&mut self) -> &super::stop_causes::Causes {
        let root = self.terminals.saved_root.as_deref();
        self.stop_causes
            .get_or_load(self.thread.as_deref(), |thread| {
                super::stop_causes::load_codex(root, Some(thread))
            })
    }

    /// See [`super::Adapter::remember_stop`].
    fn keep_stop_cause(&mut self, marker: &str, by: &crate::chat::StopCause) {
        let root = self.terminals.saved_root.as_deref();
        let home = &self.expected_home;
        self.stop_causes
            .remember(self.thread.as_deref(), marker, by, "Codex", |thread| {
                if let Some(root) = root {
                    super::stop_causes::save_codex(root, thread, marker, by, home)?;
                }
                Ok(())
            });
    }
}

/// The ID of the marker [`stopped_marker`] leaves for turn `turn`.
pub(super) fn stopped_id(turn: &str) -> String {
    format!("codex-stopped:{turn}")
}

/// Gives the items of a `turn` read back from history the two times Codex
/// keeps of it: its opening message came as it started, and what it closed on
/// as it completed. When anything between came isn't recorded.
fn date_turn(items: &mut [Item], turn: &Value) {
    let time = |field: &str| turn[field].as_u64().and_then(|at| at.checked_mul(1000));
    if let Some(opening) = items.first_mut()
        && opening.role == Role::User
    {
        opening.at = time("startedAt");
    }
    let Some(completed) = time("completedAt") else {
        return;
    };
    // A marker of how the turn ended follows what it closed on.
    let last = items
        .iter()
        .rposition(|item| item.role != Role::System)
        .unwrap_or(0);
    for item in &mut items[last..] {
        item.at = Some(completed);
    }
}

/// What turn `turn` failed on: one item, whether the turn is seen failing or
/// read back from history.
fn failed_marker(turn: &str, text: String) -> Item {
    let mut failure = Item {
        id: failed_id(turn),
        role: Role::System,
        content: ItemContent::Text {
            text,
            thinking: false,
            phase: Phase::Commentary,
        },
        started_at: None,
        at: None,
    };
    chat::failure::mark_provider_error(crate::agent::Provider::Codex, &mut failure);
    failure
}

fn failed_id(turn: &str) -> String {
    format!("codex-notice:failed:{turn}")
}

/// A turn status as a line a reader can act on.
///
/// The successful states are silent: an in-progress turn is already drawn as
/// activity and a completed one is drawn by its answer, so naming either one
/// only spends a row of the status line on a word the reader can see.
fn turn_detail(status: &Value) -> String {
    match status.as_str() {
        Some("interrupted") => chat::TURN_INTERRUPTED.into(),
        Some("failed") => chat::TURN_FAILED.into(),
        _ => String::new(),
    }
}

/// A published plan as its steps.
///
/// The payload is accepted both as the bare array of steps and as the object
/// that wraps one, because Codex's plan tool carries an explanation beside the
/// steps and the notification has changed which of the two it sends. A step
/// with no recognizable text is dropped rather than pinned as a blank row.
fn plan_steps(value: &Value) -> Vec<PlanStep> {
    let steps = value
        .as_array()
        .or_else(|| value["plan"].as_array())
        .or_else(|| value["steps"].as_array());
    steps
        .into_iter()
        .flatten()
        .filter_map(|step| {
            let text = step
                .as_str()
                .or_else(|| step["step"].as_str())
                .or_else(|| step["text"].as_str())
                .or_else(|| step["description"].as_str())?
                .trim();
            if text.is_empty() {
                return None;
            }
            Some(PlanStep {
                text: text.to_owned(),
                status: match step["status"].as_str() {
                    Some("completed" | "complete" | "done") => PlanState::Done,
                    Some("in_progress" | "inProgress" | "active") => PlanState::Active,
                    _ => PlanState::Pending,
                },
            })
        })
        .collect()
}
/// The ID of the request for `method` that `step` sends.
fn sent_request(step: &Step, method: &str) -> Result<String, String> {
    step.writes
        .iter()
        .find(|frame| frame["method"] == method)
        .and_then(|frame| frame["id"].as_str())
        .map(str::to_owned)
        .ok_or_else(|| format!("Codex did not create the {method} request"))
}
/// Makes a refusal one a person can read. Codex's releases answer a method they
/// don't know as an invalid request, naming every method they do; it becomes
/// JSON-RPC's own error for that.
fn plain_refusal(error: &mut Value) {
    const LONGEST: usize = 1_000;
    let Some(message) = error["message"].as_str() else {
        return;
    };
    // A setting's value may have a slash too, and the start needs to know that
    // the configuration was refused.
    if crate::project_trust::CodexFallback::applies_to(message) {
        return;
    }
    // A method has a slash; a parameter's value that Codex doesn't know hasn't.
    let method = message
        .split_once("unknown variant `")
        .and_then(|(_, rest)| rest.split_once('`'))
        .map(|(name, _)| name)
        .filter(|name| name.contains('/'));
    if let Some(method) = method {
        let message =
            format!("This version of Codex doesn't know {method}. Update Codex to use it.");
        *error = json!({"code":-32601,"message":message});
    } else if let Some((end, _)) = message.char_indices().nth(LONGEST) {
        let message = format!("{}…", &message[..end]);
        error["message"] = json!(message);
    }
}
fn string<'a>(value: &'a Value, key: &str) -> Result<&'a str, String> {
    value[key]
        .as_str()
        .ok_or_else(|| format!("Unsupported Codex frame: missing string {key}"))
}
fn array<'a>(value: &'a Value, key: &str) -> Result<&'a Vec<Value>, String> {
    value[key]
        .as_array()
        .ok_or_else(|| format!("Unsupported Codex frame: missing array {key}"))
}
fn embedded_protocol_frame(line: &[u8]) -> EmbeddedFrame {
    // Codex app-server JSON-RPC omits the version member used by ACP.
    super::embedded_frame(line, |frame| {
        let has_id = frame.get("id").is_some();
        (frame["method"].is_string() && (has_id || frame.get("params").is_some()))
            || (has_id && (frame.get("result").is_some() || frame.get("error").is_some()))
    })
}

fn rpc_id(value: &Value) -> Result<String, String> {
    match value {
        Value::String(_) => Ok(value.to_string()),
        Value::Number(id) if id.is_i64() || id.is_u64() => Ok(value.to_string()),
        _ => Err("Invalid Codex RPC request ID".into()),
    }
}
fn unique_answer<'a>(answers: &'a [Answer], field: &str) -> Result<&'a Answer, String> {
    let mut matches = answers.iter().filter(|answer| answer.field == field);
    let answer = matches
        .next()
        .ok_or_else(|| format!("Missing answer for {field}"))?;
    if matches.next().is_some() {
        return Err(format!("Duplicate answer for {field}"));
    }
    Ok(answer)
}
/// Whether `thread` gives its items other IDs when they are read back. Codex
/// takes a thread that doesn't name its history for one of the older kind.
fn renumbers_items(thread: &Value) -> bool {
    thread["historyMode"] != "paginated"
}
/// Whether Codex numbered `item` as it read it back. File changes, tool
/// calls and other work keep the IDs they had live.
fn is_numbered(item: &Value) -> bool {
    item["id"]
        .as_str()
        .and_then(|id| id.strip_prefix("item-"))
        .is_some_and(|number| {
            !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
        })
}
fn item_key(turn: &str, item: &str) -> String {
    format!("{turn}/{item}")
}
/// Running items the app-server can still write into. A live turn's history
/// also contains settled tools; retaining those exhausts the concurrency
/// bound when a long conversation is resumed or refreshed.
///
/// Only the item types Codex has a delta notification for qualify. The rest
/// are never written into, and the ones that carry no status of their own,
/// `sleep` and `subAgentActivity` among them, read as running for as long as
/// their turn does, so a turn that orchestrates agents holds hundreds.
fn streams_updates(value: &Value, content: &ItemContent) -> bool {
    matches!(
        value["type"].as_str(),
        Some("commandExecution" | "fileChange" | "mcpToolCall")
    ) && content.status() == Some(ToolStatus::Running)
}
/// Codex leaves `phase` null for models that do not classify their messages,
/// and an unclassified message has to be treated as the turn's answer or the
/// answer would be hidden for those models.
fn message_phase(value: &Value) -> Phase {
    match value["phase"].as_str() {
        Some("commentary") => Phase::Commentary,
        _ => Phase::Final,
    }
}
/// Codex's own best-effort parse of a shell command, which decomposes a
/// compound command into an action for each part it kept. A command is a
/// read, a search or a listing only when that is all of it: every part the
/// same kind of action on the same target. `cat a.md; cat b.md`, `ls; rg x`
/// and anything with an `unknown` part run several things, which a label for
/// one of them would misreport, so they are commands the view names by what
/// ran. The label is what the action was applied to; the view supplies the
/// verb, from the action.
fn command_intent(actions: &Value) -> (CommandAction, String) {
    let unclassified = (CommandAction::Run, String::new());
    let Some(actions) = actions.as_array() else {
        return unclassified;
    };
    let mut intents = actions.iter().map(|action| {
        let path = action["path"].as_str();
        match action["type"].as_str() {
            Some("read") => Some((
                CommandAction::Read,
                path.map(str::to_owned).unwrap_or_default(),
            )),
            Some("search") => Some((
                CommandAction::Search,
                match (action["query"].as_str(), path) {
                    (Some(query), Some(path)) => format!("{query} in {path}"),
                    (Some(query), None) => query.to_owned(),
                    (None, Some(path)) => path.to_owned(),
                    (None, None) => String::new(),
                },
            )),
            Some("listFiles") => Some((
                CommandAction::List,
                path.map(str::to_owned).unwrap_or_default(),
            )),
            _ => None,
        }
    });
    let Some(Some(first)) = intents.next() else {
        return unclassified;
    };
    if intents.all(|intent| intent.as_ref() == Some(&first)) {
        first
    } else {
        unclassified
    }
}
/// Takes the changes `kinds` names out of `changes`, so that none is drawn as
/// a kind it isn't: the kind and path of each, a line each, and then the text
/// Codex sent for them.
fn take_unknown(changes: &mut Vec<FileChange>, kinds: &[(usize, String)]) -> (String, String) {
    const MAX_SHOWN: usize = 32 * 1024;
    let (mut named, mut patches) = (Vec::new(), String::new());
    // From the last, so that the places before it stay as they were.
    for (at, kind) in kinds.iter().rev() {
        if *at >= changes.len() {
            continue;
        }
        let change = changes.remove(*at);
        // Each is one line, whatever Codex put in it.
        let line = format!("{kind}: {}", change.path).replace(char::is_control, "\u{fffd}");
        let patch = if change.patch_too_large || patches.len() + change.diff.len() > MAX_SHOWN {
            "Its patch is too large to show here."
        } else {
            change.diff.trim_end()
        };
        if !patch.is_empty() {
            patches = format!("{line}\n{patch}\n{patches}");
        }
        named.push(line);
    }
    named.reverse();
    (named.join("\n"), patches.trim_end().to_owned())
}
/// Whether `uri` names the file `path` does, in the environment Codex runs in,
/// and so says nothing that `path` doesn't. Codex 0.181 gives one beside each
/// path, to tell apart files of other environments.
fn is_local_file(uri: &Value, path: &Value) -> bool {
    uri.as_str()
        .and_then(|uri| uri.strip_prefix("env://local"))
        .zip(path.as_str())
        .is_some_and(|(file, path)| {
            path.starts_with('/') && percent_encoding::percent_decode_str(file).eq(path.bytes())
        })
}
/// The entries of a file change that would do something [`file_changes`]
/// doesn't read, by their place in it, each with its kind as Codex gave it: a
/// kind this version doesn't know, or one that comes with more than it knows.
fn unknown_kinds(value: &Value) -> Vec<(usize, String)> {
    value["changes"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .filter_map(|(at, change)| {
            let kind = &change["kind"];
            let moves: &[&str] = match kind["type"].as_str() {
                Some("update") => &["type", "move_path"],
                _ => &["type"],
            };
            let mut beyond = details_beyond(&["path", "kind", "diff"], change);
            if is_local_file(&change["pathUri"], &change["path"]) {
                beyond.remove("pathUri");
            }
            let mut beyond_kind = details_beyond(moves, kind);
            if is_local_file(&kind["movePathUri"], &kind["move_path"]) {
                beyond_kind.remove("movePathUri");
            }
            beyond.extend(beyond_kind);
            match kind["type"].as_str() {
                Some("add" | "delete" | "update") if beyond.is_empty() => None,
                Some(known @ ("add" | "delete" | "update")) => {
                    Some((at, format!("{known}, with {}", Value::Object(beyond))))
                }
                Some(other) => Some((at, other.to_owned())),
                None if kind.is_null() => Some((at, "not stated".to_owned())),
                None => Some((at, kind.to_string())),
            }
        })
        .collect()
}
/// Codex keys a patch by the file it read, so an update's `move_path` is where
/// the file ended up while the entry's own `path` is where it came from.
fn file_changes(value: &Value) -> Result<Vec<FileChange>, String> {
    let entries = array(value, "changes")?;
    let mut parsed = Vec::with_capacity(entries.len());
    let mut overhead: usize = 0;
    for change in entries {
        let original = string(change, "path")?;
        let descriptor = &change["kind"];
        let (path, kind) = match descriptor["type"].as_str().unwrap_or_default() {
            "add" => (original.to_owned(), ChangeKind::Added),
            "delete" => (original.to_owned(), ChangeKind::Deleted),
            "update" => match descriptor["move_path"].as_str() {
                Some(moved) => (
                    moved.to_owned(),
                    ChangeKind::Renamed {
                        from: original.into(),
                    },
                ),
                None => (original.to_owned(), ChangeKind::Updated),
            },
            // A kind this build does not know, and a kind an entry never
            // stated, is still a file change, and rendering it as an update
            // keeps the transcript alive where rejecting the patch would end
            // the session.
            _ => (original.to_owned(), ChangeKind::Updated),
        };
        // Reporting an absent patch as an empty one would render a real
        // edit as a change that touched nothing.
        let diff = string(change, "diff")?;
        overhead = overhead
            .saturating_add(path.len())
            .saturating_add(match &kind {
                ChangeKind::Renamed { from } => from.len(),
                _ => 0,
            });
        parsed.push((path, kind, diff));
    }
    let mut budget = MAX_ITEM_BYTES.saturating_sub(overhead);
    let mut changes = Vec::with_capacity(parsed.len());
    for (path, kind, raw_diff) in parsed {
        let (diff, patch_too_large) = if raw_diff.is_empty() {
            (String::new(), false)
        } else if raw_diff.len() > budget {
            // Skip allocating a formatted unified patch for an added/deleted
            // file that already exceeds the remaining item budget.
            (String::new(), true)
        } else {
            let formatted = match kind {
                ChangeKind::Added => content_patch("", raw_diff),
                ChangeKind::Deleted => content_patch(raw_diff, ""),
                _ => raw_diff.into(),
            };
            match budget.checked_sub(formatted.len()) {
                Some(left) => {
                    budget = left;
                    (formatted, false)
                }
                None => (String::new(), true),
            }
        };
        changes.push(FileChange {
            lines: crate::chat::LineOrigin::File,
            path,
            kind,
            diff,
            patch_too_large,
        });
    }
    Ok(changes)
}

/// Drops patches that exceed `max_bytes` across an edit while keeping each
/// file's path and kind and marking the omitted patch as `patch_too_large`.
fn bound_edit_patches(changes: &mut [FileChange], max_bytes: usize) {
    let overhead: usize = changes
        .iter()
        .map(|change| {
            change.path.len()
                + match &change.kind {
                    ChangeKind::Renamed { from } => from.len(),
                    _ => 0,
                }
        })
        .sum();
    let mut budget = max_bytes.saturating_sub(overhead);
    for change in changes {
        if change.diff.is_empty() {
            continue;
        }
        match budget.checked_sub(change.diff.len()) {
            Some(left) => budget = left,
            None => {
                change.diff.clear();
                change.patch_too_large = true;
            }
        }
    }
}
/// The patch a file added or deleted with `before` or `after` as its content.
///
/// Codex gives an added or deleted file's content where an update gives its
/// patch, and a patch is what every reader of a change expects, so content
/// becomes the one hunk that adds or removes all of it. It is always content,
/// even when it reads as a patch, as a `.patch` file someone adds does.
fn content_patch(before: &str, after: &str) -> String {
    // Listed whole rather than compared, as only one side has lines.
    crate::unified_diff::unified(before, after, "", 0)
}
/// The lines a file change added and removed, as `+line` and `-line`. A
/// patch is read from its hunks; a file Codex added or deleted is given as
/// its content, every line of which it added or removed, however it reads.
fn changed_lines(diff: &str, kind: Option<&str>) -> Vec<String> {
    let sign = match kind {
        Some("add") => '+',
        Some("delete") => '-',
        _ => {
            let start = if diff.starts_with("@@") {
                0
            } else {
                match diff.find("\n@@") {
                    Some(at) => at + 1,
                    None => return Vec::new(),
                }
            };
            return diff[start..]
                .lines()
                .filter(|line| line.starts_with('+') || line.starts_with('-'))
                .map(str::to_owned)
                .collect();
        }
    };
    diff.lines().map(|line| format!("{sign}{line}")).collect()
}

/// The files a turn's cumulative diff changed, one per `diff --git` section,
/// each with its own hunks.
fn turn_diff_changes(diff: &str) -> Vec<FileChange> {
    let mut sections = Vec::new();
    let mut start = None;
    let mut offset = 0;
    for line in diff.split_inclusive('\n') {
        if line.starts_with("diff --git ") {
            if let Some(start) = start {
                sections.push(&diff[start..offset]);
            }
            start = Some(offset);
        }
        offset += line.len();
    }
    if let Some(start) = start {
        sections.push(&diff[start..]);
    }
    sections
        .into_iter()
        .filter_map(|section| {
            let header_end = section.find("\n@@").map_or(section.len(), |at| at + 1);
            let header = &section[..header_end];
            let field = |prefix: &str| {
                header
                    .lines()
                    .find_map(|line| line.strip_prefix(prefix))
                    .map(str::trim_end)
            };
            let side = |prefix: &str, marker: &str| {
                field(prefix)
                    .filter(|path| *path != "/dev/null")
                    .map(|path| path.strip_prefix(marker).unwrap_or(path).to_owned())
            };
            let old = side("--- ", "a/");
            let new = side("+++ ", "b/");
            // A change with no hunks, such as an empty or binary file or a
            // mode change, names its path only on its first line.
            let named = || {
                let first = header.lines().next()?.strip_prefix("diff --git a/")?;
                first.split_once(" b/").map(|(_, path)| path.to_owned())
            };
            let (path, kind) =
                if let (Some(from), Some(to)) = (field("rename from "), field("rename to ")) {
                    (to.to_owned(), ChangeKind::Renamed { from: from.into() })
                } else if header.contains("\nnew file mode") {
                    (new.or(old).or_else(named)?, ChangeKind::Added)
                } else if header.contains("\ndeleted file mode") {
                    (old.or(new).or_else(named)?, ChangeKind::Deleted)
                } else {
                    (new.or(old).or_else(named)?, ChangeKind::Updated)
                };
            let body = &section[header_end..];
            Some(FileChange {
                lines: crate::chat::LineOrigin::File,
                path,
                kind,
                // A change with no hunks keeps what its header says of it,
                // and one with hunks any change of mode it also made.
                diff: if body.is_empty() {
                    header
                        .lines()
                        .skip(1)
                        .filter(|line| !line.starts_with("index "))
                        .map(|line| format!("{line}\n"))
                        .collect()
                } else {
                    header
                        .lines()
                        .filter(|line| {
                            line.starts_with("old mode ") || line.starts_with("new mode ")
                        })
                        .map(|line| format!("{line}\n"))
                        .chain(std::iter::once(body.to_owned()))
                        .collect()
                },
                patch_too_large: false,
            })
        })
        .collect()
}

/// The agents a collaboration call addressed, each with its state when Codex
/// reported one. A call in progress, or one its turn cut short, names its
/// receivers before it has their states, and the row still says whom it was
/// for.
fn agent_states(value: &Value) -> Value {
    let mut states = value["agentsStates"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    for receiver in value["receiverThreadIds"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .take(32)
    {
        states
            .entry(receiver)
            .or_insert_with(|| Value::Object(Default::default()));
    }
    Value::Object(states)
}

/// A tool call's arguments as its detail shows them: nothing when it was
/// called with none.
fn arguments(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::Object(object) if object.is_empty() => String::new(),
        Value::String(text) => text.clone(),
        value => value.to_string(),
    }
}
fn image_file_name(path: &str) -> Option<&str> {
    std::path::Path::new(path)
        .file_name()?
        .to_str()
        .filter(|name| !name.trim().is_empty())
}

/// Where an input part's file is: a local image's path, an image's URL, or
/// the path a text part hands the agent.
fn input_source(input: &Value) -> Option<String> {
    match input["type"].as_str()? {
        "localImage" => input["path"].as_str().map(str::to_owned),
        "image" => input["url"].as_str().map(str::to_owned),
        "text" => super::file_references::path(input["text"].as_str()?),
        _ => None,
    }
}
fn image_url_file_name(url: &str) -> Option<String> {
    // Inline images can carry megabytes and have no file name.
    if url
        .get(..5)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("data:"))
    {
        return None;
    }
    let url = url::Url::parse(url).ok()?;
    let segment = url.path_segments()?.next_back()?;
    // Escapes for control bytes, separators and non-UTF-8 names keep
    // their wire spelling so the label stays a single readable segment.
    match percent_encoding::percent_decode_str(segment).decode_utf8() {
        Ok(name) if name.trim().is_empty() => None,
        Ok(name)
            if !name.contains(|ch: char| {
                ch.is_control()
                    || crate::names::is_bidi_control(ch)
                    || matches!(ch, '/' | '\\' | '\u{2028}' | '\u{2029}')
            }) =>
        {
            Some(name.into_owned())
        }
        _ => Some(segment.to_owned()),
    }
}

/// What a step's own `status` says of it, in the app-server's spelling or a
/// rollout's.
fn step_status(status: Option<&str>, done: bool) -> ToolStatus {
    match status {
        Some("failed") => ToolStatus::Failed,
        Some("declined") => ToolStatus::Denied,
        // A collaboration call cut short with its turn.
        Some("interrupted") => ToolStatus::Stopped,
        // Still in progress when its item or turn ended: the turn ended it
        // unfinished, as a stop does, and nothing will finish it later.
        Some("inProgress" | "in_progress") if done => ToolStatus::Stopped,
        Some("inProgress" | "in_progress") => ToolStatus::Running,
        Some("completed") => ToolStatus::Succeeded,
        _ if done => ToolStatus::Succeeded,
        _ => ToolStatus::Running,
    }
}

fn parse_item(value: &Value, done: bool, turn: &str) -> Result<Vec<Item>, String> {
    parse_item_with_windows(value, done, turn, |_, _| {})
}
fn parse_item_with_windows(
    value: &Value,
    done: bool,
    turn: &str,
    mut parsed_window: impl FnMut(&str, OutputWindow),
) -> Result<Vec<Item>, String> {
    let scoped_id = item_key(turn, string(value, "id")?);
    let id = scoped_id.as_str();
    let kind = string(value, "type")?;
    // Only an assistant message has a phase: user input, reasoning and system
    // notices are never the answer a turn was asked for.
    let text = |id: String, text: String, thinking: bool, role: Role| Item {
        id,
        role,
        content: ItemContent::Text {
            text,
            thinking,
            phase: Phase::Final,
        },
        started_at: None,
        at: None,
    };
    // A non-zero exit code is deliberately not a failure here. `grep` with no
    // matches exits 1, `git diff --quiet` exits 1 when there is a diff, and a
    // test runner exits non-zero to report the result it was asked for: all of
    // them are the step doing its job. The code itself reaches the step's
    // detail line, which is where a reader who needs it looks, and only what
    // Codex itself reports as an error - a failed status, an error payload, an
    // explicit `success: false` - marks the step failed.
    let status = if value["success"] == false || value["error"].is_object() {
        ToolStatus::Failed
    } else {
        step_status(value["status"].as_str(), done)
    };
    let tool_call = |name: String, input: String, output: String| {
        vec![Item {
            id: id.into(),
            role: Role::Assistant,
            content: ItemContent::Tool {
                name,
                input,
                output,
                status,
            },
            started_at: None,
            at: None,
        }]
    };
    let mut items = match kind {
        "agentMessage" | "plan" => vec![Item {
            id: id.into(),
            role: Role::Assistant,
            content: ItemContent::Text {
                text: string(value, "text")?.into(),
                thinking: false,
                phase: message_phase(value),
            },
            started_at: None,
            at: None,
        }],
        "userMessage" => {
            let mut items = Vec::new();
            let contents = array(value, "content")?;
            let mut synthetic = HashSet::new();
            let mut references = std::collections::HashMap::new();
            let mut unverified = std::collections::HashMap::new();
            for (index, pair) in contents.windows(2).enumerate() {
                if pair[0]["type"] == "text"
                    && let (Some(marker), Some(source)) =
                        (pair[0]["text"].as_str(), input_source(&pair[1]))
                    && super::image_references::claims(marker, &source)
                {
                    let source = source.as_str();
                    if let Some(reference) = super::image_references::restore(marker, source) {
                        synthetic.insert(index);
                        references.insert(index + 1, reference);
                    } else if !source.starts_with("data:image/") {
                        // Keep the literal marker visible, but do not read a
                        // possibly foreign device's coincident absolute path.
                        unverified.insert(index + 1, format!("{} is unavailable on this device: its owned image receipt could not be verified. Use the originating device or attach the image again.", super::image_references::claimed_label(marker, source)));
                    }
                }
            }
            for (index, content) in contents.iter().enumerate() {
                if synthetic.contains(&index) {
                    continue;
                }
                let part_id = format!("{id}/input/{index}");
                match content["type"].as_str().unwrap_or_default() {
                    "text" => match super::file_references::path(string(content, "text")?) {
                        Some(path) => {
                            let reference = references.remove(&index);
                            let mut item = super::file_references::item(part_id, path, reference);
                            if let Some(reason) = unverified.remove(&index)
                                && let ItemContent::Image {
                                    path, description, ..
                                } = &mut item.content
                            {
                                path.clear();
                                *description = reason;
                            }
                            items.push(item);
                        }
                        None => items.push(text(
                            part_id,
                            string(content, "text")?.into(),
                            false,
                            Role::User,
                        )),
                    },
                    "localImage" | "image" => {
                        let local = content["path"].as_str();
                        let remote = content["url"].as_str();
                        let source = local.or(remote).ok_or("Missing image path")?;
                        let reference = references.remove(&index);
                        let (path, description) = if let Some(reason) = unverified.remove(&index) {
                            (String::new(), reason)
                        } else {
                            let description = if let Some(reference) = &reference {
                                reference.label()
                            } else if let Some(path) = local {
                                image_file_name(path).unwrap_or_default().into()
                            } else {
                                image_url_file_name(source).unwrap_or_default()
                            };
                            (source.into(), description)
                        };
                        items.push(Item {
                            id: part_id,
                            role: Role::User,
                            content: ItemContent::Image {
                                reference,
                                path,
                                description,
                                steered: false,
                            },
                            started_at: None,
                            at: None,
                        });
                    }
                    // A skill or a mention part names what the text beside it
                    // already names, so it adds nothing to show.
                    "skill" | "mention" => {}
                    // An audio part has no rendering of its own, and neither
                    // has a part type this build cannot name,
                    // whether because a later Codex introduced it or because
                    // the part never stated one. Showing the payload keeps the
                    // user's own input in the transcript, where rejecting it
                    // would end the session that received it. It is marked as
                    // quoted, since what it holds may not be their words.
                    _ => {
                        let shown = chat::quotation::words(&content.to_string());
                        items.push(text(part_id, shown.unwrap_or_default(), false, Role::User));
                    }
                }
            }
            items
        }
        "reasoning" => {
            let mut items = Vec::new();
            for field in ["summary", "content"] {
                if let Some(parts) = value[field].as_array() {
                    for (index, part) in parts.iter().enumerate() {
                        items.push(text(
                            format!("{id}/{field}/{index}"),
                            part.as_str().ok_or("Invalid reasoning text")?.into(),
                            true,
                            Role::Assistant,
                        ));
                    }
                }
            }
            items
        }
        "commandExecution" => {
            let (action, label) = command_intent(&value["commandActions"]);
            vec![Item {
                id: id.into(),
                role: Role::Assistant,
                content: ItemContent::Command {
                    label,
                    command: string(value, "command")?.into(),
                    working_directory: string(value, "cwd")?.into(),
                    action,
                    status,
                    exit_code: value["exitCode"]
                        .as_i64()
                        .and_then(|code| i32::try_from(code).ok()),
                    duration_ms: value["durationMs"].as_u64(),
                    // The whole output, so a line the command redrew while
                    // it ran is kept only as it was last drawn.
                    output: super::terminal_output::display(
                        value["aggregatedOutput"].as_str().unwrap_or("").into(),
                    ),
                },
                started_at: None,
                at: None,
            }]
        }
        "fileChange" => vec![Item {
            id: id.into(),
            role: Role::Assistant,
            content: ItemContent::Changes {
                changes: file_changes(value)?,
                status,
            },
            started_at: None,
            at: None,
        }],
        // Named by the app the call went through when Codex knows it, as the
        // person connected it, and otherwise by its server; the reader's
        // `server / tool` form is the one the transcript titles.
        "mcpToolCall" => {
            let app = &value["appContext"];
            let server = app["appName"]
                .as_str()
                .filter(|name| !name.trim().is_empty())
                .map_or_else(|| string(value, "server"), Ok)?;
            let tool = app["actionName"]
                .as_str()
                .filter(|name| !name.trim().is_empty())
                .map_or_else(|| string(value, "tool"), Ok)?;
            match value["error"]["message"].as_str() {
                // What went wrong, as the server said it, rather than the
                // error object it was carried in.
                Some(message) => tool_call(
                    format!("{server} / {tool}"),
                    arguments(&value["arguments"]),
                    message.into(),
                ),
                None => images::tool_result(
                    id,
                    status,
                    format!("{server} / {tool}"),
                    arguments(&value["arguments"]),
                    if !value["error"].is_null() {
                        &value["error"]
                    } else {
                        &value["result"]
                    },
                ),
            }
        }
        "dynamicToolCall" => images::tool_result(
            id,
            status,
            string(value, "tool")?.into(),
            arguments(&value["arguments"]),
            &value["contentItems"],
        ),
        "collabAgentToolCall" => tool_call(
            string(value, "tool")?.into(),
            value["prompt"].as_str().unwrap_or("").into(),
            agent_states(value).to_string(),
        ),
        "webSearch" => vec![Item {
            id: id.into(),
            role: Role::Assistant,
            content: ItemContent::WebSearch {
                query: string(value, "query")?.into(),
                // Results cross the app-server boundary as opaque JSON, so a
                // result type without the fields the model names still
                // contributes whatever it does carry.
                results: value["results"]
                    .as_array()
                    .map(|results| {
                        results
                            .iter()
                            .map(|result| SearchResult {
                                title: result["title"].as_str().unwrap_or("").into(),
                                url: result["url"].as_str().unwrap_or("").into(),
                                snippet: result["snippet"].as_str().unwrap_or("").into(),
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
            },
            started_at: None,
            at: None,
        }],
        "functionCallOutput" => tool_call(
            string(value, "name")?.into(),
            String::new(),
            images::readable(&value["output"]),
        ),
        "imageView" => {
            let path = string(value, "path")?;
            vec![Item {
                id: id.into(),
                role: Role::Assistant,
                content: ItemContent::Image {
                    reference: None,
                    path: path.into(),
                    description: image_file_name(path).unwrap_or_default().into(),
                    steered: false,
                },
                started_at: None,
                at: None,
            }]
        }
        "imageGeneration" => {
            let path = value["savedPath"]
                .as_str()
                .filter(|path| !path.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    value["result"]
                        .as_str()
                        .filter(|data| !data.is_empty())
                        .map(|data| {
                            if data.starts_with("data:") {
                                data.to_owned()
                            } else {
                                format!("data:image/png;base64,{data}")
                            }
                        })
                });
            match path {
                Some(path)
                    if status == ToolStatus::Succeeded
                        && path.len() <= chat::MAX_INLINE_IMAGE_URL_BYTES =>
                {
                    vec![Item {
                        id: id.into(),
                        role: Role::Assistant,
                        started_at: None,
                        at: None,
                        content: ItemContent::Image {
                            reference: None,
                            path,
                            description: "Generated image".into(),
                            steered: false,
                        },
                    }]
                }
                _ => tool_call(
                    "Image generation".into(),
                    value["revisedPrompt"].as_str().unwrap_or("").into(),
                    match value["failure"]["type"].as_str() {
                        Some("usageLimitExceeded") => {
                            "Image generation has reached its usage limit.".into()
                        }
                        Some(other) => format!("Image generation failed ({other})."),
                        // Still generating: there is nothing to say yet.
                        None if status == ToolStatus::Running => String::new(),
                        None => "No displayable image was returned.".into(),
                    },
                ),
            }
        }
        "enteredReviewMode" | "exitedReviewMode" => vec![text(
            id.into(),
            string(value, "review")?.into(),
            false,
            Role::System,
        )],
        // Codex starts the item when it begins compacting and completes it
        // when the context has been replaced. The name stays the same either
        // way and the status says how far it got, so an item a turn left
        // unfinished, or one replayed from a turn still running, never reads
        // as still compacting once it is not.
        "contextCompaction" => {
            tool_call(super::COMPACT_CONTEXT.into(), String::new(), String::new())
        }
        // Context the hooks added for the model, in their own words, as a
        // step among the turn's work rather than as the agent's prose or a
        // notice; the run IDs the fragments are keyed by are Codex's
        // bookkeeping. Hooks that added nothing leave no row.
        "hookPrompt" => {
            let added = value["fragments"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|fragment| fragment["text"].as_str())
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n");
            if added.is_empty() {
                Vec::new()
            } else {
                tool_call(super::HOOK_CONTEXT.into(), String::new(), added)
            }
        }
        // The agent pausing, named as a pause. As with compaction, the status
        // and not the wording says whether the pause is over.
        "sleep" => {
            let seconds = value["durationMs"].as_u64().unwrap_or(0).div_ceil(1000);
            let duration = match seconds {
                0..60 => format!("{seconds}s"),
                _ => format!("{}m {}s", seconds / 60, seconds % 60),
            };
            tool_call(format!("Wait {duration}"), String::new(), String::new())
        }
        // Codex's second multi-agent version records its coordination only
        // as these items. A start is a spawn call addressed to the agent's
        // thread, as the first version's collaboration call reads. What the
        // conversation then sent the agent, and what it got back, Codex
        // passes between them in messages it keeps encrypted, and records
        // here only that they happened: a message to the agent is a message
        // step without its text, and its report is the report row its own
        // final answer fills in ([`reports`]). Each is done once reported,
        // whatever the turn is still doing: a history page of a running turn
        // must not show it as still under way.
        "subAgentActivity" => match (value["kind"].as_str(), value["agentThreadId"].as_str()) {
            (Some("completed"), Some(_)) => reports::row(id, value).into_iter().collect(),
            (Some(kind @ ("interacted" | "interrupted")), Some(child)) if !child.is_empty() => {
                vec![Item {
                    id: id.into(),
                    role: Role::Assistant,
                    content: ItemContent::Tool {
                        name: if kind == "interacted" {
                            "sendMessage"
                        } else {
                            "interruptAgent"
                        }
                        .into(),
                        input: String::new(),
                        output: json!({child: {"agentPath": value["agentPath"]}}).to_string(),
                        status: ToolStatus::Succeeded,
                    },
                    started_at: None,
                    at: None,
                }]
            }
            (Some("started"), Some(child)) if !child.is_empty() => vec![Item {
                id: id.into(),
                role: Role::Assistant,
                content: ItemContent::Tool {
                    name: "spawnAgent".into(),
                    input: String::new(),
                    output: json!({child: {
                        "agentPath": value["agentPath"],
                        "model": value["model"],
                        "reasoningEffort": value["reasoningEffort"],
                    }})
                    .to_string(),
                    status: ToolStatus::Succeeded,
                },
                started_at: None,
                at: None,
            }],
            _ => Vec::new(),
        },
        // Any other auxiliary item, and any item type a later Codex
        // introduces, still belongs to the
        // turn. The tool disclosure exists to keep an unrecognized item
        // renderable rather than ending the session over it.
        other => tool_call(other.into(), String::new(), value.to_string()),
    };
    for item in &mut items {
        let mut window = OutputWindow::default();
        fit_item(&mut item.content, kind, status, done, &mut window);
        if matches!(
            &item.content,
            ItemContent::Tool { .. } | ItemContent::Command { .. }
        ) {
            parsed_window(&item.id, window);
        }
    }
    Ok(items)
}

/// Shortens a step too large to hold, saying where: a file handed to a tool
/// whole is one item among the turn's others, and refusing it would end the
/// conversation it is part of and keep it from opening again.
fn fit_item(
    content: &mut ItemContent,
    kind: &str,
    status: ToolStatus,
    done: bool,
    window: &mut OutputWindow,
) {
    fn shorten(text: &mut String, limit: usize) {
        if text.len() <= limit {
            return;
        }
        let keep = limit - OUTPUT_MARKER_BYTES;
        let head = text.floor_char_boundary(keep / 4);
        let tail = text.ceil_char_boundary(text.len() - (keep - head));
        *text = format!(
            "{}\n[... {} bytes omitted ...]\n{}",
            &text[..head],
            tail - head,
            &text[tail..]
        );
    }
    match content {
        // The store pages a message of any length, and part of one would be
        // sent again, or compared with what was sent, as if it were all of it.
        // Of a change it keeps the files that fit.
        ItemContent::Text { .. } | ItemContent::Changes { .. } => return,
        // What was asked for leaves room for what came of it.
        ItemContent::Tool { input, output, .. }
            if input.len().saturating_add(output.len()) > MAX_ITEM_BYTES =>
        {
            shorten(input, MAX_ITEM_BYTES / 2);
        }
        // The store keeps these whole with the item or cuts them short
        // without a word, so they stay well within its 64 KiB for that.
        ItemContent::Command { label, command, .. } => {
            shorten(label, MAX_NAMED_BYTES / 4);
            shorten(command, MAX_NAMED_BYTES);
        }
        ItemContent::WebSearch { query, results } => {
            shorten(query, MAX_NAMED_BYTES / 4);
            let mut room = MAX_NAMED_BYTES;
            results.retain(|result| {
                let size = result.title.len() + result.url.len() + result.snippet.len();
                let fits = size <= room;
                if fits {
                    room -= size;
                }
                fits
            });
        }
        _ => {}
    }
    let bytes = content.byte_len();
    if bytes > MAX_ITEM_BYTES
        && let ItemContent::Tool { output, .. } | ItemContent::Command { output, .. } = content
    {
        let limit = MAX_ITEM_BYTES.saturating_sub(bytes.saturating_sub(output.len()));
        // Completed items replace streamed items, so apply the same bound.
        let full = std::mem::take(output);
        if done {
            clip_display_output(output, &full, limit, window);
        } else {
            // A running item keeps streaming, so it leaves room to append.
            append_display_output(output, &full, limit, window);
        }
    }
    let bytes = content.byte_len();
    // An image carried in its own address may be larger than text.
    if matches!(content, ItemContent::Image { path, .. } if path.starts_with("data:image/")) {
        if bytes > chat::MAX_INLINE_IMAGE_URL_BYTES + 1024 {
            *content = ItemContent::Image {
                reference: None,
                path: String::new(),
                description: "This image is too large to show.".into(),
                steered: false,
            };
        }
    } else if bytes > MAX_ITEM_BYTES {
        *window = OutputWindow::default();
        *content = ItemContent::Tool {
            name: kind.into(),
            input: String::new(),
            output: "This step is too large to show.".into(),
            status,
        };
    }
}

/// A skill a message names, as Codex finds it in the text.
#[derive(Debug, PartialEq, Eq)]
enum Mention<'a> {
    /// `[$name](path)`, naming the skill at `path`.
    Linked(&'a str),
    /// `$name`.
    Named(&'a str),
}

/// The skills `text` names, in the order it names them, read as Codex's own
/// `extract_tool_mentions` reads them: anywhere in the text, a name being
/// the characters Codex allows in one and never a common environment
/// variable.
fn skill_mentions(text: &str) -> Vec<Mention<'_>> {
    fn name_end(text: &str, start: usize) -> Option<usize> {
        let length = text[start..]
            .bytes()
            .take_while(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b':'))
            .count();
        (length > 0).then_some(start + length)
    }
    fn environment(name: &str) -> bool {
        [
            "PATH",
            "HOME",
            "USER",
            "SHELL",
            "PWD",
            "TMPDIR",
            "TEMP",
            "TMP",
            "LANG",
            "TERM",
            "XDG_CONFIG_HOME",
        ]
        .iter()
        .any(|variable| variable.eq_ignore_ascii_case(name))
    }
    let bytes = text.as_bytes();
    let mut mentions = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'['
            && bytes.get(index + 1) == Some(&b'$')
            && let Some(end) = name_end(text, index + 2)
            && bytes.get(end) == Some(&b']')
        {
            let open = end
                + 1
                + text[end + 1..]
                    .bytes()
                    .take_while(u8::is_ascii_whitespace)
                    .count();
            // A link without a path is read as the bare name inside it.
            if bytes.get(open) == Some(&b'(')
                && let Some(close) = text[open..].find(')')
                && let path = text[open + 1..open + close].trim()
                && !path.is_empty()
            {
                if !environment(&text[index + 2..end]) {
                    mentions.push(Mention::Linked(path));
                }
                index = open + close + 1;
                continue;
            }
        }
        if bytes[index] == b'$'
            && let Some(end) = name_end(text, index + 1)
        {
            let name = &text[index + 1..end];
            if !environment(name) {
                mentions.push(Mention::Named(name));
            }
            index = end;
            continue;
        }
        index += 1;
    }
    mentions
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod fresh_recipe_constructor_tests {
    use super::*;

    const SAVED: &str = "00000000-0000-4000-8000-000000000001";
    const FOREIGN: &str = "00000000-0000-4000-8000-000000000002";

    fn source(root: &std::path::Path, arguments: Vec<String>) -> chat::Session {
        let home = root.join("home");
        let config = home.join(".codex");
        let cwd = root.join("project");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        chat::Session {
            id: crate::model::TerminalId::new(),
            launch: Launch {
                provider: crate::agent::Provider::Codex,
                session_id: Some(SAVED.into()),
                recipe: crate::model::LaunchRecipe {
                    program: root.join("codex").to_string_lossy().into_owned(),
                    arguments,
                    working_directory: cwd,
                    environment: BTreeMap::from([
                        ("HOME".into(), home.to_string_lossy().into_owned()),
                        ("CODEX_HOME".into(), config.to_string_lossy().into_owned()),
                    ]),
                    unset_environment: ["OPENAI_API_KEY".into()].into(),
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
            native_continuity: chat::NativeContinuity::Durable {
                provider_version: "0.167.0".into(),
            },
        }
    }

    #[test]
    fn fresh_recipe_constructor_admits_codex_resume_selectors_as_a_new_thread_without_reusing_authority()
     {
        let root = tempfile::tempdir().unwrap();
        for model in ["resume", "--resume"] {
            for selector in [
                vec!["resume".into(), SAVED.into()],
                vec!["resume".into(), SAVED.into(), "resume".into(), SAVED.into()],
            ] {
                let payload = vec!["--model".to_owned(), model.to_owned()];
                let saved = source(root.path(), [payload.clone(), selector.clone()].concat());
                let original = saved.clone();
                let fresh = saved
                    .fresh_start()
                    .expect("an exact thread selector can be removed for Fresh");
                assert_eq!(saved, original);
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
                let socket = root.path().join("fresh.sock");
                let (spec, mut adapter) =
                    create_with_listener_for_start(&fresh.launch, socket.clone()).unwrap();
                assert!(
                    matches!(spec.transport, TransportSpec::OwnedUnixWebSocket { socket: ref actual } if actual == &socket)
                );
                let initialize = adapter.initialize_for_start().unwrap();
                let start = adapter.receive(json!({"id":initialize.writes[0]["id"],"result":{"userAgent":"codex","codexHome":root.path().join("home/.codex")}})).unwrap();
                let thread = start
                    .writes
                    .iter()
                    .find(|frame| frame["method"] == "thread/start")
                    .expect("Fresh must issue thread/start, never resume the saved thread");
                assert_eq!(thread["params"]["model"], model);
                assert!(
                    !start
                        .writes
                        .iter()
                        .any(|frame| frame["method"] == "thread/resume")
                );
                assert!(
                    !serde_json::to_string(&start.writes)
                        .unwrap()
                        .contains(SAVED)
                );
                assert_eq!(saved, original);
                assert!(
                    !root.path().join("codex").exists(),
                    "constructors must not execute a provider"
                );
            }
        }
    }

    #[test]
    fn fresh_recipe_constructor_rejects_foreign_or_malformed_codex_selectors_without_mutating_source()
     {
        let root = tempfile::tempdir().unwrap();
        for arguments in [
            vec!["resume".into()],
            vec!["resume".into(), "".into()],
            vec!["resume".into(), "latest".into()],
            vec!["resume".into(), FOREIGN.into()],
            vec![
                "resume".into(),
                SAVED.into(),
                "resume".into(),
                FOREIGN.into(),
            ],
            vec![
                "--model".into(),
                "resume".into(),
                "resume".into(),
                FOREIGN.into(),
            ],
        ] {
            let saved = source(root.path(), arguments.clone());
            let original = saved.clone();
            assert!(saved.fresh_start().is_none(), "{arguments:?}");
            assert_eq!(saved, original);
        }
    }

    #[test]
    fn fresh_config_admission_refuses_overrides_that_only_resume_can_ignore() {
        let root = tempfile::tempdir().unwrap();
        for flag in ["-c", "--config"] {
            for value in [
                "model=\"o3\"",
                "model_reasoning_effort=invalid token",
                "model_reasoning_effort=\"high",
            ] {
                let saved = source(root.path(), vec![flag.into(), value.into()]);
                let original = saved.clone();
                assert!(
                    create_with_listener_for_start(&saved.launch, root.path().join("saved.sock"))
                        .is_ok(),
                    "the existing thread is admitted without changing its live configuration"
                );
                assert!(saved.fresh_start().is_none(), "{flag} {value}");
                assert_eq!(saved, original);
            }
        }
        assert!(!root.path().join("codex").exists());
    }

    #[test]
    fn fresh_config_admission_preserves_quoted_and_unquoted_reasoning_effort() {
        let root = tempfile::tempdir().unwrap();
        for flag in ["-c", "--config"] {
            for (value, effort) in [
                ("model_reasoning_effort=high", "high"),
                ("model_reasoning_effort=\"low\"", "low"),
            ] {
                let saved = source(root.path(), vec![flag.into(), value.into()]);
                let original = saved.clone();
                let fresh = saved.fresh_start().unwrap();
                assert_eq!(fresh.launch.recipe.arguments, [flag, value]);
                let (_, mut adapter) =
                    create_with_listener_for_start(&fresh.launch, root.path().join("fresh.sock"))
                        .unwrap();
                let initialize = adapter.initialize_for_start().unwrap();
                let start = adapter.receive(json!({"id":initialize.writes[0]["id"],"result":{"userAgent":"codex","codexHome":root.path().join("home/.codex")}})).unwrap();
                let thread = start
                    .writes
                    .iter()
                    .find(|frame| frame["method"] == "thread/start")
                    .unwrap();
                assert_eq!(thread["params"]["config"][REASONING_EFFORT_KEY], effort);
                assert!(
                    !start
                        .writes
                        .iter()
                        .any(|frame| frame["method"] == "thread/resume")
                );
                assert_eq!(saved, original);
            }
        }
    }

    /// Codex has the instructions a launch gives in its own field for them, at
    /// the start of a thread as at each resume of it, and never as a message.
    #[test]
    fn a_thread_is_started_and_resumed_with_the_instructions_of_its_launch() {
        let root = tempfile::tempdir().unwrap();
        let text = "Refuse \"pushes\".\n--yolo";
        let mut arguments: Vec<String> =
            ["-a", "never", "-s", "read-only"].map(str::to_owned).into();
        arguments.extend(
            crate::chat::instructions::launch_arguments(crate::agent::Provider::Codex, text)
                .unwrap(),
        );
        let saved = source(root.path(), arguments);
        let fresh = saved.fresh_start().unwrap();
        assert_eq!(fresh.launch.recipe.arguments, saved.launch.recipe.arguments);
        for (launch, method) in [
            (&fresh.launch, "thread/start"),
            (&saved.launch, "thread/resume"),
        ] {
            let (_, mut adapter) =
                create_with_listener_for_start(launch, root.path().join("own.sock")).unwrap();
            let initialize = adapter.initialize_for_start().unwrap();
            let opened = adapter.receive(json!({"id":initialize.writes[0]["id"],"result":{"userAgent":"codex","codexHome":root.path().join("home/.codex")}})).unwrap();
            let opened = answer_until_resume(
                adapter.as_mut(),
                opened,
                &json!({"result":{"config":{},"origins":{}}}),
            )
            .unwrap();
            let thread = opened
                .writes
                .iter()
                .find(|frame| frame["method"] == method)
                .unwrap_or_else(|| panic!("{method}: {:?}", opened.writes));
            assert_eq!(thread["params"]["developerInstructions"], text);
            assert_eq!(
                serde_json::to_string(&opened.writes)
                    .unwrap()
                    .matches("Refuse")
                    .count(),
                1
            );
        }
    }
}
