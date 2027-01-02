//! Provider JSON protocols used by daemon-owned pipe and Unix WebSocket transports.
pub(crate) use super::{COMPACT_CONTEXT, HOOK_CONTEXT};
use super::{Command, Event, Launch};
use crate::agent_execution::ProviderEvent;
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashSet},
    path::PathBuf,
    time::Instant,
};

pub mod acp;
mod change_description;
pub mod claude;
mod claude_edits;
mod claude_permissions;
mod claude_titles;
pub mod codex;
mod elicitation;
mod file_references;
mod image_references;
pub mod omp;
mod protobuf;
mod recorded_mode;
mod saved;
pub(super) mod saved_database;
#[cfg(test)]
pub(super) use acp::saved_history::fixture as saved_antigravity;
mod saved_plan;
pub(crate) mod session_core;
mod spill;
pub(crate) mod stop_causes;
mod terminal_output;

pub use acp::AntigravityTranscriptHome;
pub use claude::branch::Branch;
pub(in crate::chat) use claude::branch::FAILED as BRANCH_FAILED;
pub use recorded_mode::{RecordedMode, recorded_mode};

#[derive(Default)]
pub struct HostedTranscriptSessions {
    pub claude: HashSet<String>,
    pub codex: HashSet<String>,
    pub antigravity: HashSet<uuid::Uuid>,
    antigravity_scope_unknown: bool,
    antigravity_legacy_scopes: HashSet<String>,
}

impl HostedTranscriptSessions {
    pub fn include(&mut self, provider: crate::agent::Provider, id: Option<&str>) {
        match provider {
            crate::agent::Provider::Claude => self.claude.extend(id.map(str::to_owned)),
            crate::agent::Provider::Codex => self.codex.extend(id.map(str::to_owned)),
            crate::agent::Provider::Antigravity => self.include_antigravity(id, None, None),
            _ => {}
        }
    }

    pub fn include_antigravity(
        &mut self,
        launch: Option<&str>,
        current: Option<&str>,
        home: Option<&AntigravityTranscriptHome>,
    ) {
        // A new chat may have pinned its home before publishing a session ID.
        self.antigravity_scope_unknown |= launch.is_none() && current.is_none();
        for id in launch
            .into_iter()
            .chain(current.filter(|_| current != launch))
        {
            self.antigravity.extend(uuid::Uuid::try_parse(id).ok());
            match home.and_then(|home| home.scope(id)) {
                Some(scope) => {
                    self.antigravity_legacy_scopes.insert(scope);
                }
                None => self.antigravity_scope_unknown = true,
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TranscriptPrune {
    Complete,
    Deferred,
}

/// Collect instance-local facts. Each call to `hosted` returns the roster and
/// the guard that fences new registrations until the current batch is unlinked.
pub fn prune_saved_transcripts<G>(
    hosted: impl Fn() -> Option<(HostedTranscriptSessions, G)>,
) -> std::io::Result<TranscriptPrune> {
    let transcripts = saved::retention::collect(hosted);
    let outcomes = omp::saved_outcome::prune();
    transcripts.and_then(|status| outcomes.map(|()| status))
}

/// Has this test binary keep what it saves beside a conversation where the
/// product does, and so where a helper it starts does. For a test that runs
/// alone in its process, with a data directory of its own.
#[cfg(any(test, feature = "test-support"))]
pub fn save_facts_in_this_test() {
    saved::IN_THIS_TEST.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// Whether a server that answered a request with `error` answers it the same
/// however often it is asked. Any other error can hold only for now.
fn refuses_for_good(error: &Value) -> bool {
    matches!(error["code"].as_i64(), Some(-32602..=-32600))
}

/// When a provider's written record was made, in Unix milliseconds, from its
/// `timestamp`.
fn recorded_at(record: &Value) -> Option<u64> {
    let written = record["timestamp"].as_str()?;
    let at = written.parse::<jiff::Timestamp>().ok()?;
    u64::try_from(at.as_millisecond()).ok()
}

/// The stops updates made, which their providers record as they would the
/// person's own.
fn turns_stopped_by_updates() -> HashSet<String> {
    saved::root().map_or_else(HashSet::new, |root| crate::stopped_turns::load(&root))
}

/// Why a follow-up doesn't stop a turn: the stop could reach the message
/// instead, which starts by itself.
pub const PERSON_QUEUED: &str =
    "a message the person queued goes next, and stopping now could stop that instead";

/// What a failed call says when the model named a tool its harness doesn't
/// have, in place of the harness's reply to the model. Nothing ran, and the
/// harness's wording ("No such tool available", "unsupported call") reads as
/// though cagents or the tool were broken.
pub(crate) fn unknown_tool(provider: &str, tool: &str) -> String {
    format!("{provider} called a tool that doesn't exist: {tool}")
}

/// Startup recovery for the same card and exact conversation. Unavailable
/// means another attempt may succeed after an external condition changes;
/// it promises neither immediate success nor automatic replay of uncertain
/// writes. Existing ownership and idempotency reconciliation still run first.
/// Invalid is reserved for known immutable identity/recipe or structural
/// failures. An opaque operational String is not evidence of permanence:
/// preserve retry conservatively at legacy boundaries, and classify explicit
/// decisions here rather than inferring authority from diagnostic wording.
#[derive(Debug)]
pub enum SetupError {
    Invalid(String),
    Unavailable(String),
    /// A recovery decision with a specific daemon refusal code.
    Refused(crate::terminal_ipc::ProtocolError),
}
impl std::fmt::Display for SetupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(message) | Self::Unavailable(message) => message.fmt(f),
            Self::Refused(error) => error.message.fmt(f),
        }
    }
}
impl From<crate::account::scope::ScopeError> for SetupError {
    fn from(error: crate::account::scope::ScopeError) -> Self {
        match error {
            crate::account::scope::ScopeError::Invalid(message) => Self::Invalid(message),
            crate::account::scope::ScopeError::Unavailable(message) => Self::Unavailable(message),
        }
    }
}
impl From<&str> for SetupError {
    fn from(message: &str) -> Self {
        Self::Invalid(message.into())
    }
}

#[derive(Debug, Clone)]
pub enum TransportSpec {
    /// Page an exact provider transcript without starting a provider process.
    History,
    JsonLines,
    /// A supervised provider server that both native and CLI views can join.
    OwnedUnixWebSocket {
        socket: PathBuf,
    },
    /// Join only the exact socket checked by the provider adapter.
    UnixWebSocket {
        socket: PathBuf,
        device: u64,
        inode: u64,
    },
}

#[derive(Clone)]
pub struct ProcessSpec {
    /// Private spawn evidence and an optional caller-validated directory. Never
    /// serialized into launch recipes or provider configuration.
    pub execution: Option<std::sync::Arc<ExecutionContext>>,
    /// Recognizes the messages the daemon delivered among the prompts the
    /// transcript records, so they are shown as messages rather than as the
    /// user's own words.
    pub messages: Option<std::sync::Arc<crate::agent_execution::mailbox::Recognizer>>,
    /// Opt-in tolerance for non-JSON lines on JSON-lines stdout. `None` keeps
    /// such output immediately fatal. Only lines clear of protocol frames
    /// may be discarded.
    pub stdout_noise: Option<fn(&[u8]) -> EmbeddedFrame>,
    /// The Work tracker reads this conversation from cagents' own record,
    /// so the record remembers every change from the start for it.
    pub followed: bool,
    pub transport: TransportSpec,
    pub program: String,
    pub arguments: Vec<String>,
    pub working_directory: PathBuf,
    pub environment: BTreeMap<String, String>,
    pub unset_environment: std::collections::BTreeSet<String>,
}
impl std::fmt::Debug for ProcessSpec {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let arguments: Vec<_> = self
            .arguments
            .iter()
            .map(|argument| {
                // Settings or servers handed over whole may hold a key.
                if argument.trim_start().starts_with('{') {
                    "<redacted>"
                } else {
                    argument
                }
            })
            .collect();
        formatter
            .debug_struct("ProcessSpec")
            .field("transport", &self.transport)
            .field("program", &self.program)
            .field("arguments", &arguments)
            .field("working_directory", &self.working_directory)
            .field("environment", &"<redacted>")
            .finish()
    }
}
impl From<&crate::model::LaunchRecipe> for ProcessSpec {
    fn from(recipe: &crate::model::LaunchRecipe) -> Self {
        Self {
            execution: None,
            messages: None,
            stdout_noise: None,
            followed: false,
            transport: TransportSpec::JsonLines,
            program: recipe.program.clone(),
            arguments: recipe.arguments.clone(),
            working_directory: recipe.working_directory.clone(),
            environment: recipe.environment.clone(),
            unset_environment: crate::account::launch_credential_overrides(recipe),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LaunchOutcome {
    #[default]
    NoProvider,
    TeardownProved,
    Uncertain,
}

/// An exact owner, retained until startup is installed or cleanup is proved.
/// Implementations must be bounded and idempotent; a caller timeout or an
/// unverified process exit is not a teardown receipt.
pub trait LaunchCleanup: Send + Sync {
    fn cleanup(&self) -> Result<LaunchOutcome, String>;

    /// Signal an uninstalled retained launch without waiting for its helper.
    fn request_startup_cancel(&self) {}

    /// The exact teardown proof, if observable without waiting.
    fn startup_cleanup_proof(&self) -> Option<LaunchOutcome> {
        None
    }

    fn retained_startup_identity(&self) -> Option<super::runtime::ActorIdentity> {
        None
    }

    fn startup_needs_semantic_cleanup(&self) -> bool {
        false
    }

    fn startup_ended_uninstalled(&self) -> bool {
        false
    }

    fn startup_reaped(&self) -> bool {
        false
    }

    /// The helper owning the startup, once it was reaped without saying how it
    /// ended.
    fn killed_startup(&self) -> Option<KilledStartup> {
        None
    }
}

/// A helper that was reaped without the exit by which it says how its startup
/// ended. No further report of it can come.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KilledStartup {
    pub terminal: crate::model::TerminalId,
    /// Unknown when it was gone before its creation could be read.
    pub helper: Option<crate::daemon::holder_registry::Process>,
}

#[derive(Default)]
struct LaunchOwnership {
    outcome: LaunchOutcome,
    owner: Option<std::sync::Arc<dyn LaunchCleanup>>,
    startup_cancelled: bool,
    installed: bool,
    census_source: Option<super::Session>,
}

#[derive(Default)]
pub struct ExecutionContext {
    pub directory: Option<std::sync::Arc<std::fs::File>>,
    expected_directory: Option<crate::agent_execution::DirectoryIdentity>,
    ownership: std::sync::Mutex<LaunchOwnership>,
    provider_directory: std::sync::Mutex<Option<PathBuf>>,
}

impl ExecutionContext {
    #[cfg(any(test, feature = "test-support"))]
    pub fn capture(path: &std::path::Path) -> Result<Self, String> {
        Self::capture_for_start(path).map_err(|error| error.to_string())
    }

    /// Pin the selected directory before an ordinary native provider starts.
    /// The descriptor remains authoritative after a same-filesystem move;
    /// opening a replacement at the old spelling never changes its identity.
    pub fn capture_for_start(path: &std::path::Path) -> Result<Self, SetupError> {
        use std::os::unix::fs::OpenOptionsExt;
        let relative = path.strip_prefix("/").map_err(|_| {
            SetupError::Invalid("The selected provider directory must be absolute".into())
        })?;
        let root = crate::fs_safety::Root::open("/".as_ref())
            .map_err(|error| SetupError::Unavailable(error.to_string()))?;
        let directory = if relative.as_os_str().is_empty() {
            std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open("/")
                .map_err(|error| {
                    SetupError::Unavailable(format!(
                        "Cannot pin the selected provider directory {}: {error}",
                        path.display()
                    ))
                })
        } else {
            crate::fs_safety::open_beneath(&root, relative).map_err(|error| {
                let message = format!(
                    "Cannot pin the selected provider directory {}: {error}",
                    path.display()
                );
                match error {
                    crate::fs_safety::ResolveError::Escaped { .. } => SetupError::Invalid(message),
                    crate::fs_safety::ResolveError::Io { .. } => SetupError::Unavailable(message),
                }
            })
        }?;
        if !directory
            .metadata()
            .map_err(|error| SetupError::Unavailable(error.to_string()))?
            .is_dir()
        {
            return Err("The selected provider directory is not a folder".into());
        }
        let context = Self::new(Some(std::sync::Arc::new(directory)));
        context.verify_directory_for_start(path)?;
        Ok(context)
    }

    pub fn new(directory: Option<std::sync::Arc<std::fs::File>>) -> Self {
        Self {
            directory,
            ..Default::default()
        }
    }
    pub fn restored(identity: crate::agent_execution::DirectoryIdentity) -> Self {
        Self {
            expected_directory: Some(identity),
            ..Default::default()
        }
    }
    pub fn directory_identity(
        &self,
    ) -> Result<Option<crate::agent_execution::DirectoryIdentity>, String> {
        self.directory_identity_for_start()
            .map_err(|error| error.to_string())
    }
    pub(crate) fn directory_identity_for_start(
        &self,
    ) -> Result<Option<crate::agent_execution::DirectoryIdentity>, SetupError> {
        match &self.directory {
            Some(directory) => directory
                .metadata()
                .map(|metadata| {
                    Some(crate::agent_execution::DirectoryIdentity::from_metadata(
                        &metadata,
                    ))
                })
                .map_err(|error| SetupError::Unavailable(error.to_string())),
            None => Ok(self.expected_directory),
        }
    }
    pub(crate) fn directory_descriptor(&self) -> Option<std::sync::Arc<std::fs::File>> {
        self.directory.clone()
    }
    /// Return the descriptor used by spawn, never a new lookup of its pathname.
    #[cfg(test)]
    pub(crate) fn pinned_launch_directory(
        &self,
    ) -> Result<
        (
            crate::agent_execution::DirectoryIdentity,
            std::sync::Arc<std::fs::File>,
        ),
        String,
    > {
        let directory = self
            .directory_descriptor()
            .ok_or("This provider has no original launch-directory descriptor")?;
        let identity = directory.metadata().map_err(|error| error.to_string())?;
        let identity = crate::agent_execution::DirectoryIdentity::from_metadata(&identity);
        validate_launch_directory(&directory, identity)?;
        if self
            .expected_directory
            .is_some_and(|expected| expected != identity)
        {
            return Err("Original launch-directory identity changed".into());
        }
        Ok((identity, directory))
    }
    /// Claim before asynchronous work may spawn, or synchronously at child
    /// creation when the caller itself performs the entire spawn attempt.
    pub fn claim_owner(&self, owner: std::sync::Arc<dyn LaunchCleanup>) {
        let mut state = self.ownership.lock().unwrap_or_else(|p| p.into_inner());
        if state.startup_cancelled {
            owner.request_startup_cancel();
        }
        state.outcome = LaunchOutcome::Uncertain;
        state.installed = false;
        state.census_source = None;
        state.owner = Some(owner);
    }

    pub fn request_startup_cancel(&self) {
        let mut state = self.ownership.lock().unwrap_or_else(|p| p.into_inner());
        if !state.startup_cancelled {
            state.startup_cancelled = true;
            if let Some(owner) = &state.owner {
                owner.request_startup_cancel();
            }
        }
    }

    pub fn startup_cancel_requested(&self) -> bool {
        self.ownership
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .startup_cancelled
    }

    pub fn retained_startup_identity(&self) -> Option<super::runtime::ActorIdentity> {
        self.ownership
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .owner
            .as_ref()?
            .retained_startup_identity()
    }

    pub fn startup_needs_semantic_cleanup(&self) -> bool {
        let state = self.ownership.lock().unwrap_or_else(|p| p.into_inner());
        state.installed
            || state
                .owner
                .as_ref()
                .is_some_and(|owner| owner.startup_needs_semantic_cleanup())
    }

    pub fn startup_ended_uninstalled(&self) -> bool {
        self.ownership
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .owner
            .as_ref()
            .is_some_and(|owner| owner.startup_ended_uninstalled())
    }

    /// The original Child.wait finished. This proves process reaping only;
    /// callers still need the exact semantic retirement or private outcome.
    pub fn startup_reaped(&self) -> bool {
        self.ownership
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .owner
            .as_ref()
            .is_some_and(|owner| owner.startup_reaped())
    }

    /// The startup's helper, once nothing more can come from it.
    pub fn killed_startup(&self) -> Option<KilledStartup> {
        self.ownership
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .owner
            .as_ref()
            .and_then(|owner| owner.killed_startup())
    }

    pub fn remember_startup_census(
        &self,
        identity: &super::runtime::ActorIdentity,
        source: super::Session,
    ) {
        let mut state = self.ownership.lock().unwrap_or_else(|p| p.into_inner());
        if state
            .owner
            .as_ref()
            .and_then(|owner| owner.retained_startup_identity())
            .as_ref()
            == Some(identity)
        {
            state.census_source = Some(source);
        }
    }

    pub fn startup_census_source(&self) -> Option<super::Session> {
        self.ownership
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .census_source
            .clone()
    }

    /// An unclaimed launch may still be preparing. Wait for the exact holder
    /// to prove teardown or for the host to record a transfer into its care.
    pub fn settle_cancelled_startup(&self, preparing: bool) -> bool {
        let mut state = self.ownership.lock().unwrap_or_else(|p| p.into_inner());
        if state.installed && state.owner.is_none() {
            return true;
        }
        if preparing {
            return false;
        }
        let proof = match &state.owner {
            Some(owner) => owner.startup_cleanup_proof(),
            None => Some(state.outcome),
        };
        if let Some(proof @ (LaunchOutcome::NoProvider | LaunchOutcome::TeardownProved)) = proof {
            state.outcome = proof;
            if state
                .owner
                .as_ref()
                .is_none_or(|owner| owner.retained_startup_identity().is_none())
            {
                state.owner = None;
            }
            true
        } else {
            false
        }
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn outcome(&self) -> LaunchOutcome {
        self.ownership
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .outcome
    }
    /// Local actors hold their context, so drop that ownership cycle after
    /// publication. A retained proxy has no such cycle and its original sole
    /// waiter is still needed until named startup confirmation finishes.
    pub fn installed(&self) {
        let mut state = self.ownership.lock().unwrap_or_else(|p| p.into_inner());
        if state
            .owner
            .as_ref()
            .is_none_or(|owner| owner.retained_startup_identity().is_none())
        {
            state.owner = None;
        }
        state.installed = true;
    }
    pub fn reconcile_cleanup(&self) -> Result<LaunchOutcome, String> {
        let owner = {
            let state = self.ownership.lock().unwrap_or_else(|p| p.into_inner());
            if state.outcome != LaunchOutcome::Uncertain {
                return Ok(state.outcome);
            }
            match &state.owner {
                Some(owner) => owner.clone(),
                None => return Ok(state.outcome),
            }
        };
        let outcome = owner.cleanup()?;
        let mut state = self.ownership.lock().unwrap_or_else(|p| p.into_inner());
        // A worker may have transferred ownership to a helper while the caller
        // was joining it. Its receipt cannot prove that new owner's teardown.
        if state
            .owner
            .as_ref()
            .is_some_and(|current| std::sync::Arc::ptr_eq(current, &owner))
            && outcome != LaunchOutcome::Uncertain
        {
            state.outcome = outcome;
            if owner.retained_startup_identity().is_none() {
                state.owner = None;
            }
        }
        Ok(state.outcome)
    }
    /// Minted only after typed preparation has pinned the private launch and
    /// updated the adapter before initialize. A process cwd alone is no proof
    /// of a resumed provider thread's operational directory.
    pub(crate) fn observe_provider_directory(&self, path: &std::path::Path) -> Result<(), String> {
        if self.directory_descriptor().is_none() {
            return Err("Provider scope requires its admitted directory descriptor".into());
        }
        self.verify_directory(path)?;
        *self
            .provider_directory
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(path.to_owned());
        Ok(())
    }
    pub(crate) fn provider_directory_observed(
        &self,
        path: &std::path::Path,
    ) -> Result<bool, String> {
        if self
            .provider_directory
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_deref()
            != Some(path)
        {
            return Ok(false);
        }
        self.verify_directory(path)?;
        Ok(true)
    }
    pub fn verify_directory(&self, path: &std::path::Path) -> Result<(), String> {
        self.verify_directory_for_start(path)
            .map_err(|error| error.to_string())
    }
    pub fn verify_directory_for_start(&self, path: &std::path::Path) -> Result<(), SetupError> {
        let Some(expected) = self.directory_identity_for_start()? else {
            return Ok(());
        };
        let current = std::fs::symlink_metadata(path)
            .map_err(|error| SetupError::Unavailable(error.to_string()))?;
        if !current.is_dir()
            || expected != crate::agent_execution::DirectoryIdentity::from_metadata(&current)
        {
            return Err("The approved agent directory changed before provider dispatch".into());
        }
        Ok(())
    }
}
/// Validate both local and received pins without reopening a filesystem path.
pub(crate) fn validate_launch_directory(
    directory: &std::fs::File,
    expected: crate::agent_execution::DirectoryIdentity,
) -> Result<(), String> {
    use std::os::fd::AsRawFd;
    let metadata = directory.metadata().map_err(|error| error.to_string())?;
    if !metadata.is_dir()
        || crate::agent_execution::DirectoryIdentity::from_metadata(&metadata) != expected
    {
        return Err("Launch-directory descriptor does not match its original identity".into());
    }
    // Received descriptors must not escape through a subsequent provider exec.
    let flags = unsafe { libc::fcntl(directory.as_raw_fd(), libc::F_GETFD) };
    if flags < 0 || flags & libc::FD_CLOEXEC == 0 {
        return Err("Launch-directory descriptor is not close-on-exec".into());
    }
    Ok(())
}

impl ProcessSpec {
    /// Remove what the process must not receive: the launch's removals, and
    /// any provider session's identity, which a recipe saved before it was
    /// withheld may still hold.
    pub fn withhold_environment(&mut self) {
        self.environment.retain(|name, _| {
            !self.unset_environment.contains(name) && !crate::agent::is_session_variable(name)
        });
    }
}
/// A conversation's move to a new provider process, which an adapter asks
/// for once its provider is idle: the actor ends the running process, then
/// starts its command line with `remove` replaced by `add` and hands the new
/// process to `adapter`, starting with `initial`.
pub struct ProviderRestart {
    pub remove: Vec<String>,
    pub add: Vec<String>,
    pub adapter: Box<dyn Adapter>,
    pub initial: Step,
}

impl ProviderRestart {
    /// The running command line `arguments` with the old process's own
    /// options replaced by the new one's.
    pub fn apply(&self, arguments: &mut Vec<String>) -> Result<(), String> {
        if !self.remove.is_empty() {
            let at = arguments
                .windows(self.remove.len())
                .rposition(|window| window == self.remove.as_slice())
                .ok_or("The running provider's permission options could not be found")?;
            arguments.drain(at..at + self.remove.len());
        }
        arguments.extend(self.add.iter().cloned());
        Ok(())
    }
}

#[derive(Debug, Default)]
pub struct Step {
    /// The decoder has not qualified this frame as the current turn. Its
    /// transcript and exact managed execution evidence remain valid, but it
    /// cannot replace the current conversation's notification context/error.
    /// This transport-local flag never enters the shared wire codec.
    pub suppress_current_notification: bool,
    /// Context for the keyed outcome in a suppressed step. It supplies the
    /// prior turn's notice without changing the live conversation's state.
    pub detached_turn_content: Option<crate::notifications::Content>,
    /// An exact run is settling without an attributable stream or usage.
    pub execution_without_usage: Option<crate::model::RunId>,
    /// Some provider turns remain provisional until the exact request resolves.
    pub execution_capture: Option<ExecutionCapture>,
    /// Bounded pre-acknowledgement context selected by the exact accepted
    /// provider turn. Restores only notification metadata, never transcript
    /// deltas that would otherwise be appended a second time.
    pub notification_preview: Option<super::notification::Preview>,
    /// The decoder released an exact local start reservation while suppressing
    /// the reply's stale provider turn context.
    pub released_reservation: Option<String>,
    /// Written in order before the next incoming frame is processed.
    pub writes: Vec<Value>,
    pub events: Vec<Event>,
    /// The frame only counted what the provider has thought so far, which it
    /// may send instead of the thinking itself.
    pub thinking_progress: bool,
    /// Persisted rows discovered at an established position after opening.
    pub history_append: Option<HistoryAppend>,
    /// Private settlement of the adapter's current tracked compaction.
    pub compaction: Option<crate::agent_execution::CompactionOutcome>,
    /// A provider reply for one exact interactive submission, separate from
    /// the output and lifecycle of whichever turn is currently running.
    pub prompt_acknowledgement: Option<PromptAcknowledgement>,
    /// The prompt only went to the provider's queue, so no turn begins until
    /// the provider says one did.
    pub prompt_queued: bool,
    /// The reader's messages in these events that the reader queued for
    /// after the turn under way, by item ID, where the provider takes them
    /// into the same run. Each begins an exchange of its own rather than
    /// steering the work before it.
    pub follow_ups: Vec<String>,
    /// The `session/prompt` in `writes` whose input the adapter keeps
    /// recoverable until [`Adapter::queued_turn_written`].
    pub held_prompt: Option<HeldPrompt>,
    /// How [`Adapter::branch_before`] went, for the actor to tell its asker:
    /// the ID of the conversation it started, or why it started none.
    pub branched: Option<Result<String, String>>,
}

/// A prompt by its request ID, whose input the adapter holds until the actor
/// has written its full frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeldPrompt {
    /// Begins a turn with what was queued. The step's events start with the
    /// new queue listing, followed by the transcript items and turn-start
    /// state, and the items leave the transcript if the frame never goes.
    Turn(u64),
    /// Goes into the running turn. The transcript shows its messages only
    /// once the agent reads them.
    Steer(u64),
}

impl Step {
    /// Whether this is only more of a message's text or thinking, with the
    /// session and run that providers name on every frame. Every tool call,
    /// hook, request and turn boundary is another kind of event, or none this
    /// build knows, so a call that is about to start a command is something for
    /// which this is false.
    pub(in crate::chat) fn only_text(&self) -> bool {
        let mut text = self.thinking_progress;
        self.writes.is_empty()
            && self.events.iter().all(|event| match event {
                Event::TextDelta { .. } | Event::SubagentTextDelta { .. } => {
                    text = true;
                    true
                }
                Event::Session { title: None, .. }
                | Event::Execution {
                    event: ProviderEvent::Scope,
                    ..
                } => true,
                _ => false,
            })
            && text
    }

    /// Adds the answer to one submission to those the step already gives.
    pub(in crate::chat) fn settle_prompt(&mut self, request: String, result: Result<(), String>) {
        let mut settled = self
            .prompt_acknowledgement
            .take()
            .map_or_else(Vec::new, PromptAcknowledgement::settled);
        settled.push((request, result));
        self.prompt_acknowledgement = Some(PromptAcknowledgement::SettledTogether(settled));
    }
}

#[derive(Debug)]
pub enum PromptAcknowledgement {
    Pending(String),
    Settled {
        request: String,
        result: Result<(), String>,
    },
    /// Several submissions that one frame answers for.
    SettledTogether(Vec<(String, Result<(), String>)>),
}

impl PromptAcknowledgement {
    /// Each submission this answers, with its result.
    pub(in crate::chat) fn settled(self) -> Vec<(String, Result<(), String>)> {
        match self {
            Self::Pending(_) => Vec::new(),
            Self::Settled { request, result } => vec![(request, result)],
            Self::SettledTogether(settled) => settled,
        }
    }
}

#[derive(Debug)]
pub enum ExecutionCapture {
    Provisional,
    Confirm(crate::model::RunId),
    Discard {
        run: crate::model::RunId,
        diagnostic: Option<&'static str>,
    },
}

/// What a stop does to a turn the provider began by itself after the turn it was
/// asked during, or between two.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopReach {
    /// The turn is none of the stop's.
    Missed,
    /// The turn may be the stop's to end: whose it is, or whether the provider
    /// took the stop, isn't known yet.
    Open,
    /// The stop was sent to the turn.
    Reached,
}

#[derive(Debug)]
pub struct HistoryAppend {
    pub after: Option<String>,
    pub items: Vec<crate::chat::Item>,
    /// Persisted result blocks can settle a call already present in the Store.
    pub settles_tools: bool,
    /// Rows already supplied live by this record. Keep their cached contents.
    pub relocate: Vec<String>,
}
/// Account identity verified during initialize on the actual server connection.
/// A holder can retain it when the account directory is subsequently removed.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ServerIdentity {
    pub user_agent: String,
    pub canonical_home: PathBuf,
    pub reported_home: String,
}
impl ServerIdentity {
    /// Whether both are what one server said of itself, to whichever clients.
    ///
    /// Codex ends its user agent with the name and version of the client that
    /// asks, as in "cagents/0.179.0 (Linux; x86_64) unknown (cagents; 0.2.21)",
    /// so the next version of cagents hears another one from the same server.
    /// Its system can also be updated beneath it. The program and its version,
    /// which come first, stay the server's own for as long as it runs.
    pub fn is_same_server(&self, other: &Self) -> bool {
        fn program(identity: &ServerIdentity) -> Option<&str> {
            identity.user_agent.split_whitespace().next()
        }
        self.canonical_home == other.canonical_home
            && self.reported_home == other.reported_home
            && program(self).is_some()
            && program(self) == program(other)
    }
}
/// What became of a stop an adapter held, unsent, until the provider named
/// the turn it was for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HeldStop {
    /// No stop is held: none was asked for, or it went out at once.
    #[default]
    None,
    /// Held until the provider names the turn.
    Waiting,
    /// Sent once the provider named the turn.
    Sent,
    /// Never sent: the provider refused the turn or had already finished it.
    Dropped,
}

/// When an adapter's local metadata should be read again, independently of
/// provider messages on the transport.
#[derive(Clone, Copy, Debug)]
pub struct MetadataWake {
    pub at: std::time::Instant,
    /// How much later will do as well, for the kernel to join this wake with
    /// another.
    pub slack: std::time::Duration,
}

impl MetadataWake {
    /// One wake for both checks: when the first is due, and no later than
    /// either allows.
    pub fn with(self, other: Self) -> Self {
        let at = self.at.min(other.at);
        let latest = (self.at + self.slack).min(other.at + other.slack);
        Self {
            at,
            slack: latest.saturating_duration_since(at),
        }
    }

    pub fn retry(at: std::time::Instant) -> Self {
        Self {
            at,
            slack: std::time::Duration::ZERO,
        }
    }
}

/// Provider-specific launch and live-session metadata exposed through the
/// provider-neutral [`Adapter::provider_metadata`] boundary rather than
/// per-provider trait methods.
#[derive(Clone, Default)]
pub enum ProviderMetadata {
    #[default]
    None,
    Claude {
        prepared_identity: Option<claude::PreparedIdentity>,
    },
    Codex {
        idle_policy: Option<codex::IdleResumePolicy>,
    },
    Acp {
        transcript_home: Option<AntigravityTranscriptHome>,
        startup_policy: Option<acp::antigravity::StartupPermissionPolicy>,
        login_version: Option<String>,
        prepared: Option<acp::Prepared>,
    },
    Omp {
        /// The approval mode its process holds, where it is known.
        approval_mode: Option<&'static str>,
    },
}

impl ProviderMetadata {
    pub fn prepared_claude_identity(&self) -> Option<claude::PreparedIdentity> {
        match self {
            Self::Claude { prepared_identity } => prepared_identity.clone(),
            _ => None,
        }
    }

    pub fn codex_idle_policy(&self) -> Option<codex::IdleResumePolicy> {
        match self {
            Self::Codex { idle_policy } => idle_policy.clone(),
            _ => None,
        }
    }

    pub fn antigravity_transcript_home(&self) -> Option<AntigravityTranscriptHome> {
        match self {
            Self::Acp {
                transcript_home, ..
            } => transcript_home.clone(),
            _ => None,
        }
    }

    pub fn antigravity_startup_policy(&self) -> Option<acp::antigravity::StartupPermissionPolicy> {
        match self {
            Self::Acp { startup_policy, .. } => startup_policy.clone(),
            _ => None,
        }
    }

    fn into_prepared_acp(self) -> Option<acp::Prepared> {
        match self {
            Self::Acp { prepared, .. } => prepared,
            _ => None,
        }
    }

    fn omp_approval_mode(&self) -> Option<&'static str> {
        match self {
            Self::Omp { approval_mode } => *approval_mode,
            _ => None,
        }
    }

    pub fn antigravity_login_version(&self) -> Option<&str> {
        match self {
            Self::Acp { login_version, .. } => login_version.as_deref(),
            _ => None,
        }
    }

    pub fn into_antigravity_login_version(self) -> Option<String> {
        match self {
            Self::Acp { login_version, .. } => login_version,
            _ => None,
        }
    }
}

/// A conversation's launch as its process gets it, and what its adapter
/// decided while it was prepared. The helper that keeps the conversation
/// makes the same adapter from this with [`create_prepared`].
#[derive(Clone)]
pub struct Prepared {
    pub(crate) launch: Launch,
    pub(crate) claude: Option<claude::PreparedIdentity>,
    pub(crate) acp: Option<acp::Prepared>,
}

impl Prepared {
    /// What `adapter`, made for `launch`, decided. It fails where a helper
    /// could not make that adapter again.
    pub fn of(launch: &Launch, adapter: &dyn Adapter) -> Result<Self, String> {
        use crate::agent::Provider;
        let metadata = adapter.provider_metadata();
        let claude = metadata.prepared_claude_identity();
        let omp_mode = metadata.omp_approval_mode();
        let acp = metadata.into_prepared_acp();
        let complete = if launch.provider.is_acp() {
            acp.is_some()
        } else {
            match launch.provider {
                Provider::Claude => claude.is_some(),
                Provider::Omp => true,
                _ => false,
            }
        };
        if !complete {
            return Err(format!(
                "{} was not prepared to run in a helper",
                launch.provider.label()
            ));
        }
        let mut launch = launch.clone();
        // The mode Oh My Pi's settings gave when it was prepared holds for the
        // session, so the helper is told it. The last one named counts.
        if let Some(mode) = omp_mode {
            let arguments = &mut launch.recipe.arguments;
            arguments.extend(["--approval-mode".into(), mode.into()]);
        }
        Ok(Self {
            launch,
            claude,
            acp,
        })
    }
}

/// Makes the adapter that was [`Prepared`] elsewhere, for a process started
/// here.
pub(crate) fn create_prepared(
    prepared: Prepared,
) -> Result<(ProcessSpec, Box<dyn Adapter>), String> {
    use crate::agent::Provider;
    let Prepared {
        launch,
        claude,
        acp,
    } = prepared;
    if launch.provider.is_acp() {
        return acp::create_prepared(
            &launch,
            acp.ok_or("Retained ACP actor launch lacks what was prepared for it")?,
        );
    }
    match launch.provider {
        Provider::Claude => claude::create_prepared(
            &launch,
            claude.ok_or("Retained Claude actor launch lacks prepared identity")?,
        ),
        // Its command line says all that was decided. Its settings, which may
        // have changed since, are not asked again.
        Provider::Omp => omp::create_unread(&launch),
        Provider::Codex => Err(
            "Codex uses the Unix WebSocket native holder rather than the JsonLines retained actor"
                .into(),
        ),
        provider => Err(format!(
            "{} has no retained actor to start",
            provider.label()
        )),
    }
}

/// Provider-specific continuity state captured when an actor stops, exposed
/// through the provider-neutral [`Adapter::stopped_continuity`] boundary.
#[derive(Clone, Default)]
pub enum StoppedContinuity {
    #[default]
    None,
    Claude(claude::ResumeSettings),
    Antigravity(acp::antigravity::StartupPermissionPolicy),
    Codex {
        policy: Option<codex::ThreadPolicy>,
        /// The objective of a Codex goal that was neither done nor cleared.
        unfinished_goal: Option<String>,
    },
}

impl StoppedContinuity {
    pub fn claude_settings(&self) -> Option<claude::ResumeSettings> {
        match self {
            Self::Claude(settings) => Some(settings.clone()),
            _ => None,
        }
    }

    pub fn antigravity_policy(&self) -> Option<acp::antigravity::StartupPermissionPolicy> {
        match self {
            Self::Antigravity(policy) => Some(policy.clone()),
            _ => None,
        }
    }
    pub fn codex_policy(&self) -> Option<codex::ThreadPolicy> {
        match self {
            Self::Codex { policy, .. } => policy.clone(),
            _ => None,
        }
    }

    pub fn unfinished_goal(&self) -> Option<String> {
        match self {
            Self::Codex {
                unfinished_goal, ..
            } => unfinished_goal.clone(),
            _ => None,
        }
    }
}

/// An adapter is confined to one daemon worker. No UI state, subprocesses,
/// unbounded transcript storage, credentials, or global mutable state live here.
pub trait Adapter: Send {
    fn needs_private_temp(&self) -> bool {
        false
    }

    /// What restricts `process`, about to start, that the provider's mode does
    /// not report, such as Antigravity's sandbox, strict review or permission
    /// rules, or Claude Code's sandbox. Asked once for each process: the
    /// settings this may read can be its agent's to edit once it runs.
    fn delegation_restrictions(
        &self,
        _process: &ProcessSpec,
    ) -> Vec<crate::agent_execution::permission::Restriction> {
        Vec::new()
    }

    /// Writes out what the provider's process reads for as long as it runs,
    /// such as Antigravity's private settings, which hold what it must ask
    /// for, and names it in that process's `arguments`. The files last as
    /// long as this adapter, so only the actor that keeps both calls this,
    /// once and right before the process starts. An error refuses the start.
    fn place_private_files(&mut self, _arguments: &mut Vec<String>) -> Result<(), String> {
        Ok(())
    }

    /// Which provider this adapter speaks for, when it represents one.
    fn provider(&self) -> Option<crate::agent::Provider> {
        None
    }

    /// Provider-specific launch and live-session metadata needed by the runtime
    /// or daemon (for example bootstrap identity, idle-resume policy, or pinned
    /// account metadata).
    fn provider_metadata(&self) -> ProviderMetadata {
        ProviderMetadata::None
    }

    /// Whether the provider runs the conversation, and doesn't only show what
    /// is saved of it.
    fn thread_loaded(&self) -> bool {
        true
    }

    /// Provider-specific continuity evidence captured when the local actor
    /// stops.
    fn stopped_continuity(&self) -> StoppedContinuity {
        StoppedContinuity::None
    }

    /// The conversation came from another account with `goal` unfinished,
    /// which the provider keeps for each account apart.
    fn goal_stayed_behind(&mut self, _goal: String) -> Step {
        Step::default()
    }

    /// Whether the mode the provider last reported is the one the person last
    /// chose. False while a choice waits or is unanswered: a provider that
    /// stops then must not be started again in the mode it had before.
    fn permission_mode_settled(&self) -> bool {
        true
    }

    /// The permission mode the person last chose, where the provider hasn't
    /// shown it. It may have taken it all the same.
    fn unanswered_permission_mode(&self) -> Option<String> {
        None
    }

    /// Whether the permission mode is known to say all that the conversation
    /// may not do, so that another one launched in it may do no more.
    fn mode_tells_all(&self) -> bool {
        true
    }

    /// Whether the provider may begin work by itself as soon as the
    /// conversation is opened again, or could for all that is known.
    fn may_begin_by_itself(&self) -> bool {
        false
    }
    /// Maintain the saved receipt for a turn whose outcome the provider
    /// could not confirm. An idle unknown outcome supplies its finish time.
    fn maintain_turn_outcome(&mut self, _unknown: Option<super::UnknownTurnOutcome>) {}
    /// Settles whether the conversation's project is trusted, for providers
    /// that take it with the conversation rather than as a launch option.
    /// Called before [`Self::initialize`].
    fn trust_project(&mut self, _trust: crate::project_trust::CodexTrust) {}
    /// Says that the person's settings were read and turn off neither the
    /// conversation's project nor one around it. Called before
    /// [`Self::initialize`].
    fn project_is_on(&mut self) {}
    /// What [`Self::trust_project`] left the conversation, for the adapter that
    /// takes it up from a server that outlives this one.
    fn project_limits(&self) -> super::native_holder::ProjectLimits {
        super::native_holder::ProjectLimits::Unrecorded
    }
    /// Keeps the conversation to `limits`, those of its launch's settings that
    /// come from a project that is off, for a provider whose settings are
    /// replaced once it runs. Called before [`Self::initialize`].
    fn restrict(&mut self, _limits: &serde_json::Map<String, Value>) {}
    /// Starts the conversation with Codex's strictest approval policy where its
    /// launch and project name none, for a configuration Codex takes it from
    /// no longer. Called after [`Self::trust_project`].
    fn always_ask(&mut self) {}
    /// How the conversation starts should its provider refuse the project's
    /// own configuration. Called before [`Self::initialize`].
    fn fall_back_without_project(&mut self, _fallback: crate::project_trust::CodexFallback) {}
    fn initialize(&mut self) -> Result<Step, String>;
    /// Preserve resource failures during history preparation without treating
    /// malformed initialization data as an invitation to repeat it.
    fn initialize_for_start(&mut self) -> Result<Step, SetupError> {
        self.initialize().map_err(SetupError::Invalid)
    }
    /// Whether the initial handshake still needs its matching provider reply.
    /// Advisory frames do not complete it; later readiness changes are separate.
    fn initialization_pending(&self) -> bool {
        false
    }
    /// What became of a stop this adapter held until the provider named
    /// the turn it is for.
    fn held_stop(&self) -> HeldStop {
        HeldStop::None
    }
    /// Whether the turn the last [`Command::Interrupt`] was for has ended. A
    /// provider that begins turns by itself may be in another by then.
    fn interrupted_turn_ended(&self) -> bool {
        false
    }
    /// Whether the provider, idle now, is about to begin another turn by itself.
    /// True only for a moment, so one that never does holds nothing up.
    fn next_turn_due(&self) -> bool {
        false
    }
    /// Whether the provider's process keeps something that may start a turn by
    /// itself and is lost with the process. What a [`Event::Schedule`] listed is
    /// counted from that.
    fn timer_pending(&self) -> bool {
        false
    }
    /// Whether a turn is under way that no interrupt was sent for. A provider
    /// that starts turns by itself can start one as the turn that closing
    /// interrupted ends, and closing then interrupts that one too.
    fn unstopped_turn_runs(&self) -> bool {
        false
    }
    /// Whether a settled turn's outcome still waits on a provider reply, such
    /// as the acknowledgement of an interrupt sent before its result arrived.
    /// Closing keeps reading while the outcome is pending.
    fn outcome_pending(&self) -> bool {
        false
    }
    /// The current conversation can be reopened safely after an idle close.
    fn can_reopen_after_idle_retirement(&self) -> bool {
        true
    }
    /// Ask for provider-specific evidence needed before accepting an idle close.
    fn inspect_idle_retirement(&mut self) -> Result<Option<Step>, String> {
        Ok(None)
    }
    /// A user operation outside the parent turn still awaits the provider.
    fn control_pending(&self) -> bool {
        false
    }
    /// A permission mode was asked for that the provider hasn't answered, so
    /// the one shown isn't the last one chosen.
    fn mode_pending(&self) -> bool {
        false
    }
    /// The process is gone. What to show where a mode it had taken only waited
    /// for a turn in the one before to end, or was still to follow that.
    fn settle_mode_at_exit(&mut self) -> Vec<Event> {
        Vec::new()
    }
    /// The conversation is to have `mode`, which this process is still to be
    /// given. So nothing goes on there by itself before that. Said before the
    /// adapter is initialized.
    fn await_permission_mode(&mut self, _mode: &str) {}
    /// An agent or an automation started the conversation, in `mode` where one
    /// was named. That is no more than its starter had then. Said before the
    /// adapter is initialized.
    fn started_by_agent(&mut self, _mode: Option<&str>) {}
    /// Somebody named the chat, or it is called after what started it, so the
    /// provider need not be asked for a title. Said before the adapter is
    /// initialized.
    fn already_named(&mut self) {}
    /// Nobody chose the mode just [awaited](Self::await_permission_mode): only
    /// the provider's own record of the conversation names it. So nothing is
    /// refused for want of it, unless the thread allows more than it was opened
    /// with.
    fn awaited_mode_is_recorded(&mut self) {}
    /// The conversation is to have no more than the mode just
    /// [awaited](Self::await_permission_mode). So nothing waits for it where the
    /// thread opens with less.
    fn awaited_mode_is_most(&mut self) {}
    /// The conversation had `mode` under the account it leaves, and this
    /// process isn't given it, since nobody is known to have chosen it. Said
    /// before the adapter is initialized.
    fn left_permission_mode(&mut self, _mode: &str) {}
    /// The conversation's last process left this to finish, as its
    /// [`Event::LeftToDo`] said. Also said before the adapter is initialized.
    fn take_over(&mut self, _left: &str) {}
    /// What such a mode waits for, and what the person can do about it, where
    /// that can take long: a sentence that goes on with what it then allows.
    fn mode_wait(&self) -> Option<String> {
        None
    }
    /// The first pending outcome that can settle without another frame.
    fn outcome_deadline(&self) -> Option<Instant> {
        None
    }
    /// Settle one due outcome in its own step so its turn keeps its scope.
    fn expire_outcome(&mut self, _now: Instant) -> Option<Step> {
        None
    }
    /// When the adapter next looks at provider state that arrives in no
    /// frame, such as the records of a subagent the stream never ends.
    fn observation_deadline(&self) -> Option<Instant> {
        None
    }
    /// Looks at that state once its deadline has passed. It sets its next
    /// deadline, if any, after the given time.
    fn observe(&mut self, _now: Instant) -> Option<Step> {
        None
    }
    /// Whether [`observe`](Self::observe) now sends queued messages into the
    /// running turn.
    fn queue_goes_midturn(&self, _now: Instant) -> bool {
        false
    }
    /// Keeps those messages in the queue for the reader instead.
    fn hold_midturn_queue(&mut self) {}
    /// Exact inputs still known to be held, in the order they would run.
    /// `None` means this adapter has no verified recovery queue to report.
    fn recovery_queue(&self) -> Option<Vec<super::QueuedMessage>> {
        None
    }
    /// Whether the adapter currently holds locally buffered user messages
    /// solely because of a usage limit, so an account-limit move may carry
    /// them onto another account.
    fn limit_held_queue(&self) -> bool {
        false
    }
    fn command(&mut self, command: Command) -> Result<Step, String>;
    /// The person themselves chose `mode` for this conversation, which nothing
    /// that acts for an agent may claim. Where a turn under way can't have it
    /// yet, that is also their answer to what the turn asks and `mode` allows.
    fn mode_chosen_by_person(&mut self, mode: String) -> Result<Step, String> {
        self.command(Command::SetPermissionMode { mode })
    }
    /// Stops the one task [`super::Snapshot::left_running`] lists as `item`,
    /// and nothing else that runs. The step's acknowledgement is
    /// [`PromptAcknowledgement::Pending`] until the provider says how it went.
    fn stop_task(&mut self, _item: &str) -> Result<Step, String> {
        Err("This agent can't stop one command".into())
    }
    /// An earlier page nobody asked for, to fill a window that has room for
    /// it. `None` if it would take reading far more than a page, which waits
    /// until someone pages back.
    fn fill_earlier(&mut self) -> Result<Option<Step>, String> {
        self.command(Command::LoadEarlier).map(Some)
    }
    /// Keeps that `by` stopped the turn whose marker is `marker`, so that the
    /// marker says so wherever the conversation is read again. A provider
    /// whose transcript leaves no such marker keeps nothing.
    fn remember_stop(&mut self, _marker: &str, _by: &crate::chat::StopCause) {}

    /// A Stop requested through the chat surface. Adapters report reader
    /// attribution only for an exact Stop they can confirm.
    fn interrupt_by_reader(&mut self) -> Result<Step, String> {
        self.command(Command::Interrupt)
    }

    /// The interrupt that closing the chat sends.
    fn interrupt_for_close(&mut self) -> Result<Step, String> {
        self.command(Command::Interrupt)
    }

    /// The daemon's own interrupt, for an update.
    fn interrupt_for_daemon(&mut self) -> Result<Step, String> {
        self.command(Command::Interrupt)
    }

    /// Stops the parent turn the actor has just checked, for a prompt that is
    /// to go next. A provider that starts turns of its own may have advanced
    /// before the actor sees that event, so its adapter refuses whenever a
    /// message the person queued could be the turn the stop reaches. The
    /// error says why nothing was stopped.
    fn interrupt_interactive_turn(&mut self) -> Result<Step, String> {
        Err("its provider can't stop the turn for another prompt".into())
    }

    /// The actor has checked that this exact run still owns an execution.
    /// Shared providers can target its turn even after another start is visible.
    fn interrupt_run(&mut self, _run: crate::model::RunId) -> Result<Step, String> {
        self.command(Command::Interrupt)
    }

    /// A Stop someone asked for from outside the conversation, such as with
    /// `cagents agent interrupt`. As with the reader's, what was queued
    /// before it is not to start by itself. With `subagents`, they asked for
    /// the background subagents to end with the turn, where the provider's
    /// interrupt can take them along.
    fn interrupt_by_owner(
        &mut self,
        run: Option<crate::model::RunId>,
        _subagents: bool,
    ) -> Result<Step, String> {
        match run {
            Some(run) => self.interrupt_run(run),
            None => self.command(Command::Interrupt),
        }
    }

    fn tracked_compaction(&mut self) -> Result<Step, String> {
        let mut step = self.command(Command::Compact)?;
        step.compaction = Some(crate::agent_execution::CompactionOutcome::Unconfirmed(
            "This provider does not report compaction outcomes".into(),
        ));
        Ok(step)
    }
    /// The first model choice is awaiting provider replies. Its command
    /// acknowledgement waits so a caller can send the first prompt after it.
    fn first_model_pending(&self) -> bool {
        false
    }
    /// A compaction request can be in flight before the provider reports
    /// itself busy. The actor must not admit courier work in that gap.
    fn compaction_pending(&self) -> bool {
        false
    }
    /// A queue operation or listing still awaits the provider's reply, so the
    /// conversation's queue state is not yet settled for readiness checks.
    fn queue_pending(&self) -> bool {
        false
    }
    /// The provider has yet to answer a stop that can still reach a turn it
    /// began by itself. What is sent meanwhile could join that turn and end
    /// with it, so it waits.
    fn stop_unconfirmed(&self) -> bool {
        false
    }
    /// What the last stop does to the turn under way, when that turn began
    /// after the one it was asked during had ended.
    fn stop_reach(&self) -> StopReach {
        StopReach::Missed
    }
    /// Whether the provider says it is compacting the conversation now, by
    /// itself or when asked to: the snapshot's `compacting`, which tells the
    /// reader why what the turn is to take in waits. Read after each step,
    /// so it ends whenever the adapter's state does, however the compaction
    /// ended.
    fn compacting(&self) -> bool {
        false
    }
    /// The messages the person sent into the running turn that the provider
    /// has yet to record. Another agent's are left out, as is what the queue
    /// it reports holds. Read after each step.
    fn unread_prompts(&self) -> super::UnreadPrompts {
        super::UnreadPrompts::Unsaid
    }
    /// Whether the courier may steer a message into the running turn now: the
    /// provider either takes it into the turn as it is sent, or says whether
    /// it took it (see [`Self::courier_steer_pending`]) before the courier
    /// counts it delivered. Providers that hold a steer in the person's queue
    /// until they admit it keep the courier waiting for the turn to end.
    fn courier_steers(&self) -> bool {
        false
    }
    /// Whether the provider takes the courier's messages into its running
    /// turns at all, whatever stands in the way at this moment. While it
    /// does, a message waits for the turn instead of for its end.
    fn takes_courier_steers(&self) -> bool {
        false
    }
    /// Starts a turn with the courier's `command`, a [`Command::Prompt`]
    /// that another agent wrote and not the person.
    fn courier_prompt(&mut self, command: Command) -> Result<Step, String> {
        self.command(command)
    }
    /// Steers the courier's `command`, a steering [`Command::Prompt`], into
    /// the running turn. Unlike the person's steer, a provider's refusal is
    /// the courier's to act on, not the conversation's error.
    fn courier_steer(&mut self, command: Command) -> Result<Step, String> {
        self.command(command)
    }
    /// The provider has yet to answer whether it took the courier's steer;
    /// [`Self::take_courier_steer`] gives the answer once it has.
    fn courier_steer_pending(&self) -> bool {
        false
    }
    /// The provider's answer to the courier's steer, once: taken, refused
    /// and why, or let go of in a way that leaves unknown whether it ran.
    fn take_courier_steer(&mut self) -> Option<Result<(), super::runtime::Rejection>> {
        None
    }
    /// Whether the courier's steer, still unanswered when the provider's
    /// output ended and it exited, never ran: Claude Code drops what it has
    /// yet to start as it closes, and says when it starts one.
    fn courier_steer_unrun_at_close(&self) -> bool {
        false
    }
    /// What to tell the reader about a settings change they made that the
    /// provider, now closed, had yet to confirm, so that the conversation
    /// won't have it when it runs again.
    fn unkept_change_at_exit(&self) -> Option<super::Item> {
        None
    }
    /// Whether the conversation is busy only because the provider holds a
    /// courier message to start a turn of its own, the one it was meant for
    /// having ended. Closing need not wait for that turn, nor stop it: the
    /// message is answered as the provider closes.
    fn busy_only_for_courier(&self) -> bool {
        false
    }
    /// The conversation is closing. Ends the wait for a prompt that was
    /// stopped before its turn started, in case it starts after all: closing
    /// ends the provider, so it no longer can.
    fn leave_stopped_prompt(&mut self) -> Option<Step> {
        None
    }

    /// An earlier provider operation can still start work before this
    /// compaction. Recheck at dispatch, since the resident can look idle.
    fn compaction_admission_pending(&self) -> bool {
        self.compaction_pending()
    }
    /// Whether this exact pending answer refuses work. Providers with opaque
    /// action IDs must inspect their retained decision, never its UI label.
    fn answer_declines(&self, _request_id: &str, action: &str) -> bool {
        super::declines(action)
    }
    /// Whether this exact pending answer grants or refuses more than this
    /// one request, as a choice remembered for the session or later does.
    /// Read from the retained request: `None` for a request that isn't
    /// pending or an action it doesn't offer, which nobody but the person may
    /// then give. A provider that says nothing here has no agent answer it.
    fn answer_lasts(&self, _request_id: &str, _action: &str) -> Option<bool> {
        None
    }
    /// Whether this pending request is the person's alone to answer, whichever
    /// way, as a provider that marks requests for a person says. `None` for a
    /// request this provider doesn't know
    /// as it is shown, which is never taken for one anybody may answer. See
    /// [`crate::chat::Request::only_a_person_answers`].
    fn only_a_person_answers(&self, request: &crate::chat::Request) -> Option<bool> {
        for choice in &request.actions {
            self.answer_lasts(&request.id, &choice.id)?;
        }
        Some(false)
    }
    /// How this provider reads one action of a pending request when it is
    /// offered as a one-tap answer: a plain allow, a plain refusal, or
    /// neither. Only an action that answers this one request and nothing
    /// more reads either way; providers whose action IDs carry no meaning
    /// read their retained decision instead.
    fn plain_answer(
        &self,
        request: &crate::chat::Request,
        action: &str,
    ) -> Option<crate::chat::PlainAnswer> {
        if self.answer_lasts(&request.id, action) == Some(true) {
            return None;
        }
        request.plain_answer_by_id(action)
    }
    /// What a pending approval would do, stated from the call this adapter
    /// was asked about, never read back from the request's text; see
    /// [`crate::chat::ApprovalLine`]. Without one the approval is never
    /// offered in one tap.
    fn approval_line(&self, _request: &crate::chat::Request) -> Option<crate::chat::ApprovalLine> {
        None
    }
    fn command_for_run(
        &mut self,
        _run: crate::model::RunId,
        _command: Command,
    ) -> Result<Step, String> {
        Err("This provider transport does not support correlated agent runs".into())
    }
    /// A managed run still awaiting evidence that it owns the provider's turn.
    /// Its exit receipt must omit the conversation's usage.
    fn execution_without_usage_at_exit(&self) -> Option<crate::model::RunId> {
        None
    }

    fn receive(&mut self, frame: Value) -> Result<Step, String>;
    /// The decoded frame settled its parent and reserved a queued successor.
    /// The actor applies all of that frame's events before preparing the next
    /// prompt. The adapter keeps the exact input recoverable until the actor
    /// writes the full successor prompt frame to the provider.
    fn queued_turn_pending(&self) -> bool {
        false
    }
    /// Releases an unprepared successor reservation while retaining its input.
    fn defer_queued_turn(&mut self) {}
    /// The runtime verified that the conversation's sign-in failure recovered
    /// while the conversation is idle. An adapter that held its queue for that
    /// sign-in failure may release it here and reserve the queued turn for
    /// [`Self::prepare_queued_turn`].
    fn login_recovered(&mut self) {}
    /// A local send step with one `session/prompt` write. The events start
    /// with the new queue listing, followed by the transcript items and
    /// turn-start state. The actor commits them before releasing the writes.
    fn prepare_queued_turn(&mut self) -> Result<Step, String> {
        Err("Provider has no queued turn to prepare".into())
    }
    /// The transport accepted the full frame of a [`HeldPrompt`]. A turn's
    /// input is ineligible for replay from here, independent of provider
    /// consumption. A steer can now be read by the agent.
    fn queued_turn_written(&mut self, _request: u64) {}
    /// Optional provider work that may start when a conversation is shown.
    fn refresh_visible_context(&mut self, _observed: &dyn Fn() -> bool) -> Option<Step> {
        None
    }
    /// The conversation came on screen, or left it. One on screen should show
    /// what the provider's files say now.
    fn set_visible(&mut self, _visible: bool) {}
    fn metadata_wake(&self) -> Option<MetadataWake> {
        None
    }
    fn refresh_metadata(&mut self) -> Option<Step> {
        None
    }
    /// A move to a new provider process this adapter has asked for and can
    /// make now, its provider idle with nothing of its left to write. An
    /// `Err` withdraws the request, saying why, and leaves the running
    /// process as it was.
    fn take_restart(&mut self) -> Option<Result<ProviderRestart, String>> {
        None
    }
    /// Starts a conversation of its own, called `name`, that holds what came
    /// before the reader's message `item` and nothing from it on. This one
    /// stays as it is. The new one is either left for [`Self::take_branch`],
    /// or told of in [`Step::branched`].
    fn branch_before(&mut self, _item: &str, _name: &str) -> Result<Step, String> {
        Err(crate::chat::BRANCHES_ELSEWHERE.into())
    }
    /// A copy of the conversation that [`Self::branch_before`] asked for,
    /// which the actor has made beside it.
    fn take_branch(&mut self) -> Option<Branch> {
        None
    }
    /// Whether `frame`, one of this adapter's queued writes, is a request it
    /// made on its own for display data. A provider that exits cleanly
    /// before reading such a request lost no input of the reader's.
    fn expendable_write(&self, _frame: &Value) -> bool {
        false
    }
    /// Identity reported by the initialized server on this exact connection.
    /// Only a holder with a verified provider contract can use it for durable
    /// ownership; an executable's separate `--version` output is insufficient.
    fn server_identity(&self) -> Option<&ServerIdentity> {
        None
    }
}

/// Keeps the submitted input alongside the projection shown while it waits.
/// Most messages fit in the projection, so they need no separate text.
pub(crate) struct QueuedInput {
    preview: super::QueuedMessage,
    full_text: Option<String>,
}

impl QueuedInput {
    fn new(
        id: String,
        text: String,
        attachments: Vec<super::Attachment>,
        delivery: super::QueueDelivery,
    ) -> Self {
        let (preview_text, full_text) = if text.len() > super::QueuedMessage::PREVIEW_BYTES {
            // Let the ordinary preview formatter mark the text as truncated
            // without cloning the entire input for it.
            let end = text.ceil_char_boundary(super::QueuedMessage::PREVIEW_BYTES + 1);
            (text[..end].to_owned(), Some(text))
        } else {
            (text, None)
        };
        let mut preview = super::QueuedMessage::new(id, preview_text);
        preview.attachments = attachments;
        preview.delivery = delivery;
        Self { preview, full_text }
    }

    fn recovery(&self) -> super::QueuedMessage {
        super::QueuedMessage {
            id: self.preview.id.clone(),
            text: self
                .full_text
                .as_ref()
                .unwrap_or(&self.preview.text)
                .clone(),
            editable: true,
            delivery: self.preview.delivery,
            attachments: self.preview.attachments.clone(),
        }
    }
}

pub fn create(launch: &Launch) -> Result<(ProcessSpec, Box<dyn Adapter>), String> {
    create_chat(launch).map(|created| pinned(launch, created))
}

/// The process `launch` would start, for its environment alone: nothing is
/// read that only the start itself needs, such as Oh My Pi's settings.
pub fn create_for_environment(launch: &Launch) -> Result<(ProcessSpec, Box<dyn Adapter>), String> {
    match launch.provider {
        crate::agent::Provider::Omp => omp::create_unread(launch),
        _ => create_chat(launch),
    }
    .map(|created| pinned(launch, created))
}

/// The provider's own adapter for `launch`, before the launch's pins apply.
fn create_chat(launch: &Launch) -> Result<(ProcessSpec, Box<dyn Adapter>), String> {
    use crate::agent::Provider;
    match launch.provider {
        Provider::Omp => omp::create(launch),
        Provider::Claude => claude::create(launch),
        Provider::Codex => codex::create(launch),
        provider => match acp::profile(provider) {
            Some(profile) => acp::create(profile, launch),
            None => Err(provider.native_chat_refusal()),
        },
    }
}

/// Prepare a native writer from the live terminal's observed launch. If ACP
/// needs to bypass Muse's launcher, its extra options are unverified. Refuse
/// before the daemon gives up the terminal.
pub fn create_for_terminal_handoff(
    launch: &Launch,
) -> Result<(ProcessSpec, Box<dyn Adapter>), SetupError> {
    if launch.provider == crate::agent::Provider::Muse
        && let Some(profile) = acp::profile(launch.provider)
    {
        let (spec, adapter) = acp::create_with_loaded_model_preference(profile, launch, false)
            .map_err(SetupError::Invalid)
            .map(|created| pinned(launch, created))?;
        if spec.program != launch.recipe.program {
            return Err("Switching to chat would bypass the Muse launcher. Its approval and sandbox options cannot be verified. Resume this conversation directly with muse-upstream and the options you want, then switch to chat.".into());
        }
        return Ok((spec, adapter));
    }
    let pinned_launch = pin_unreported_antigravity_terminal_mode(launch);
    // The live terminal's mode is newer than any the chat saved.
    create_for_start_following(pinned_launch.as_ref().unwrap_or(launch), false)
}

fn pin_unreported_antigravity_terminal_mode(launch: &Launch) -> Option<Launch> {
    let provider = crate::agent::Provider::Antigravity;
    if launch.provider != provider || super::antigravity_names_permissions(&launch.recipe) {
        return None;
    }
    // A live terminal may have changed modes since this conversation last ran
    // in native chat. Its observed recipe takes precedence over that receipt.
    let mut pinned = launch.clone();
    super::apply_native_permission_mode(&mut pinned.recipe, provider, "default");
    Some(pinned)
}

pub fn create_for_start(launch: &Launch) -> Result<(ProcessSpec, Box<dyn Adapter>), SetupError> {
    create_for_start_following(launch, true)
}

/// Prepares a Claude conversation for a helper that serves it. The adapter
/// says how to start it and which conversation it is, and shows no history.
pub fn create_unread_claude(
    launch: &Launch,
    settings: Option<claude::ResumeSettings>,
) -> Result<(ProcessSpec, Box<dyn Adapter>), SetupError> {
    claude::create_unread(launch, settings).map(|created| pinned(launch, created))
}

/// See [`claude::create_anew`].
pub fn create_claude_anew(
    launch: &Launch,
    settings: Option<claude::ResumeSettings>,
) -> Result<(ProcessSpec, Box<dyn Adapter>), SetupError> {
    claude::create_anew(launch, settings).map(|created| pinned(launch, created))
}

/// Starts `launch`, where an Antigravity conversation `follows_choice` of a
/// mode the person chose for it after it started, over its launch's.
fn create_for_start_following(
    launch: &Launch,
    follows_choice: bool,
) -> Result<(ProcessSpec, Box<dyn Adapter>), SetupError> {
    match launch.provider {
        crate::agent::Provider::Codex => codex::create_for_start(launch),
        crate::agent::Provider::Claude => claude::create_for_start(launch),
        crate::agent::Provider::Antigravity => {
            acp::create_antigravity_for_start(launch, false, follows_choice)
                .map_err(SetupError::Invalid)
        }
        _ => return create(launch).map_err(SetupError::Invalid),
    }
    .map(|created| pinned(launch, created))
}

/// Restore a saved Antigravity card using its last provider-confirmed mode,
/// even when the immutable launch recipe records the original choice.
pub fn create_for_antigravity_restart(
    launch: &Launch,
) -> Result<(ProcessSpec, Box<dyn Adapter>), SetupError> {
    acp::create_antigravity_for_start(launch, true, true)
        .map(|created| pinned(launch, created))
        .map_err(SetupError::Invalid)
}

pub fn create_for_antigravity_policy_resume(
    launch: &Launch,
    policy: &acp::antigravity::StartupPermissionPolicy,
) -> Result<(ProcessSpec, Box<dyn Adapter>), SetupError> {
    acp::create_antigravity_with_policy(launch, false, false, Some(policy))
        .map(|created| pinned(launch, created))
        .map_err(SetupError::Invalid)
}

/// The provider's process keeps its sign-in where the daemon can read it,
/// whatever the launch recipe it was created from says: a conversation
/// resumed from a recipe saved before cagents set it is started the same as
/// a new one. See [`crate::account::credential_storage`].
fn pinned(
    launch: &Launch,
    (mut spec, adapter): (ProcessSpec, Box<dyn Adapter>),
) -> (ProcessSpec, Box<dyn Adapter>) {
    crate::account::pin_credential_storage(
        launch.provider,
        &mut spec.environment,
        &mut spec.unset_environment,
    );
    (spec, adapter)
}

/// Whether a line that failed JSON decoding can be skipped safely.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbeddedFrame {
    Absent,
    Present,
    Unchecked,
}

fn embedded_frame(line: &[u8], has_frame_shape: impl Fn(&Value) -> bool) -> EmbeddedFrame {
    // Bound parse attempts even when a damaged prefix contains many braces.
    const CANDIDATES: usize = 64;
    let mut start = 0;
    for _ in 0..CANDIDATES {
        let Some(offset) = line[start..].iter().position(|byte| *byte == b'{') else {
            return EmbeddedFrame::Absent;
        };
        let at = start + offset;
        let mut values = serde_json::Deserializer::from_slice(&line[at..]).into_iter::<Value>();
        match values.next() {
            Some(Ok(value)) => {
                if has_frame_shape(&value) {
                    return EmbeddedFrame::Present;
                }
                // A nested object in a complete diagnostic is not a frame.
                start = at + values.byte_offset();
            }
            _ => start = at + 1,
        }
    }
    // A frame may follow the last candidate we could afford to inspect.
    let suffix = &line[start..];
    if suffix
        .iter()
        .position(|byte| *byte == b'{')
        .is_some_and(|at| suffix[at..].contains(&b'}'))
    {
        EmbeddedFrame::Unchecked
    } else {
        EmbeddedFrame::Absent
    }
}

/// A bounded diagnostic prefix, with terminal controls escaped. Inspect only
/// the prefix needed for the preview, even when the provider sends a huge line.
pub(crate) fn diagnostic_preview(bytes: &[u8], limit: usize) -> String {
    let text = String::from_utf8_lossy(&bytes[..bytes.len().min(limit)]);
    let mut result = String::new();
    for ch in text.chars() {
        let escaped = if ch.is_control() {
            ch.escape_default().to_string()
        } else {
            ch.to_string()
        };
        if result.len() + escaped.len() > limit {
            break;
        }
        result.push_str(&escaped);
    }
    result
}

/// Reconstruct a saved reader without granting permission to launch a provider.
/// Support is deliberately limited to adapters with a local history transport.
pub fn create_history(launch: &Launch) -> Result<(ProcessSpec, Box<dyn Adapter>), String> {
    create_history_for_start(launch).map_err(|error| error.to_string())
}

/// A reader of only the pages of a saved Claude conversation. Unlike
/// [`create_history`], it doesn't say the conversation's saved title, which
/// takes a read of the whole transcript however little of it a page needs.
///
/// With an `ending`, it reads about that many of the last bytes, and fails
/// rather than show a page that needs anything earlier; one without reads those.
pub fn create_claude_history_pages(
    launch: &Launch,
    ending: Option<u64>,
) -> Result<(ProcessSpec, Box<dyn Adapter>), String> {
    claude::create_history_pages(launch, ending).map_err(|error| error.to_string())
}

/// A reader of the pages of a conversation in Oh My Pi's session file.
pub fn create_omp_history_pages(
    launch: &Launch,
) -> Result<(ProcessSpec, Box<dyn Adapter>), String> {
    omp::saved_history::create_history_pages(launch).map_err(|error| error.to_string())
}

/// How much of the end of a Claude transcript of `length` bytes to try before
/// reading all of it, the least first. One that is most of the file saves too
/// little to be tried.
pub fn claude_history_endings(length: u64) -> impl Iterator<Item = u64> {
    const ENDINGS: [u64; 2] = [8 * 1024 * 1024, 64 * 1024 * 1024];
    ENDINGS.into_iter().filter(move |bytes| *bytes < length / 2)
}

/// How long a saved Claude conversation's transcript is, or 0 where it can't be
/// opened: reading it says why.
pub fn claude_transcript_length(launch: &Launch) -> u64 {
    claude::transcript_length(launch)
}

/// A reader that opens on the newest page of a saved Claude conversation from
/// about its last `bytes`, and reads the rest once an earlier page is asked
/// for. It fails to open if the newest page needs more.
pub fn create_claude_history_page(
    launch: &Launch,
    bytes: u64,
) -> Result<(ProcessSpec, Box<dyn Adapter>), SetupError> {
    claude::create_history_page(launch, bytes)
}

/// Where a provider saved a conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SavedTranscript {
    At(PathBuf),
    /// In a SQLite database of its own.
    Database(PathBuf),
    /// There is nothing of it.
    Missing,
}

/// Finds what the provider of `launch` saved of the conversation it resumes,
/// under the account it resumes it with.
pub fn saved_transcript(launch: &Launch) -> Result<SavedTranscript, SetupError> {
    match launch.provider {
        crate::agent::Provider::Claude => claude::saved_transcript(launch),
        crate::agent::Provider::Codex => codex::saved_transcript(launch),
        crate::agent::Provider::Antigravity => acp::saved_history::saved_transcript(launch),
        _ => Err("This provider saves no history that can be read without it".into()),
    }
}

/// A reader of only the pages of a saved conversation: with an `ending` of
/// [`saved_endings`], from about that much of its end.
pub fn create_saved_pages(
    launch: &Launch,
    ending: Option<u64>,
) -> Result<(ProcessSpec, Box<dyn Adapter>), SetupError> {
    match launch.provider {
        crate::agent::Provider::Claude => claude::create_history_pages(launch, ending),
        _ => create_history_for_start(launch),
    }
}

/// How much of the end of what `provider` saved in `length` bytes to try
/// before all of it, the least first.
pub fn saved_endings(provider: crate::agent::Provider, length: u64) -> impl Iterator<Item = u64> {
    claude_history_endings(if provider == crate::agent::Provider::Claude {
        length
    } else {
        0
    })
}

pub fn create_history_for_start(
    launch: &Launch,
) -> Result<(ProcessSpec, Box<dyn Adapter>), SetupError> {
    match launch.provider {
        crate::agent::Provider::Claude => claude::create_history_for_start(launch),
        crate::agent::Provider::Codex => {
            codex::create_history_for_start(launch, crate::chat::ReadOnlyReason::NOT_STARTED)
        }
        crate::agent::Provider::Antigravity => acp::saved_history::create_history_pages(launch),
        // Muse replays a conversation only to the process serving it.
        _ => {
            Err("This provider does not support restoring a local read-only history reader".into())
        }
    }
}

/// Reopen transcripts for an automation whose exact provider stop is
/// already recorded.
pub fn create_automation_history_for_start(
    launch: &Launch,
) -> Result<(ProcessSpec, Box<dyn Adapter>), SetupError> {
    match launch.provider {
        crate::agent::Provider::Codex => {
            codex::create_history_for_start(launch, "This automation run has finished.")
        }
        _ => create_history_for_start(launch),
    }
}

/// Record a provider-confirmed conversation rotation in the launch recipe.
///
/// Upgrade checkpointing stamps the live confirmed identity onto
/// `session_id`, but the recipe still names the originally launched resume
/// ID — a checkpoint that neither validates nor restarts the final
/// conversation. This rewrites the provider's resume arguments to the
/// confirmed identity. Only call with an identity the live provider
/// reported, never user input: strict `create()` forgery checks stay intact
/// everywhere else. OMP needs nothing: it derives `--resume` from the
/// session ID when creating the process spec.
pub fn align_resume_identity(launch: &mut Launch) -> Result<(), String> {
    let Some(id) = launch.session_id.clone() else {
        return Ok(());
    };
    if launch.provider.is_acp() {
        acp::align_resume_identity(launch.provider, &mut launch.recipe.arguments, id);
        return Ok(());
    }
    match launch.provider {
        crate::agent::Provider::Claude => {
            claude::align_resume_identity(&mut launch.recipe.arguments, &id)
        }
        crate::agent::Provider::Codex => {
            codex::align_resume_identity(&mut launch.recipe.arguments, &id)
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod conformance_tests;

#[cfg(test)]
mod fixture_workspace_tests;

#[cfg(test)]
mod launch_tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    struct Cleanup(Mutex<LaunchOutcome>);
    impl LaunchCleanup for Cleanup {
        fn cleanup(&self) -> Result<LaunchOutcome, String> {
            Ok(*self.0.lock().unwrap())
        }
    }

    #[test]
    fn an_antigravity_terminal_without_a_mode_carries_ask_into_native_chat() {
        let mut launch = Launch {
            provider: crate::agent::Provider::Antigravity,
            recipe: crate::model::LaunchRecipe {
                program: "agy".into(),
                arguments: vec!["--conversation".into(), "existing".into()],
                working_directory: "/".into(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            session_id: Some("existing".into()),
            draft_model: None,
        };
        let pinned = pin_unreported_antigravity_terminal_mode(&launch).unwrap();
        assert_eq!(pinned.session_id, launch.session_id);
        assert_eq!(
            pinned.recipe.arguments,
            ["--mode", "default", "--conversation", "existing"]
        );
        launch
            .recipe
            .arguments
            .push(crate::agent::antigravity::BYPASS_SWITCH.into());
        assert!(pin_unreported_antigravity_terminal_mode(&launch).is_none());
    }

    #[test]
    fn a_conversation_never_receives_the_session_its_recipe_was_saved_inside() {
        let recipe = crate::model::LaunchRecipe {
            program: "claude".into(),
            arguments: Vec::new(),
            working_directory: "/".into(),
            environment: BTreeMap::from([
                ("CLAUDECODE".into(), "1".into()),
                (
                    "CLAUDE_CODE_MESSAGING_SOCKET".into(),
                    "/run/parent.sock".into(),
                ),
                ("CLAUDE_CODE_SESSION_ID".into(), "parent".into()),
                ("CLAUDE_CONFIG_DIR".into(), "/home/a/.claude".into()),
                ("ANTHROPIC_API_KEY".into(), "removed".into()),
            ]),
            unset_environment: ["ANTHROPIC_API_KEY".into()].into(),
        };
        let mut spec = ProcessSpec::from(&recipe);
        spec.withhold_environment();
        assert_eq!(
            spec.environment,
            BTreeMap::from([("CLAUDE_CONFIG_DIR".into(), "/home/a/.claude".into())])
        );
        let mut environment = recipe.environment.clone();
        recipe.withhold_environment(&mut environment);
        assert_eq!(environment, spec.environment);
    }

    #[test]
    fn provider_directory_observation_requires_a_pinned_exact_launch_directory() {
        let root = crate::test_fixture::tempdir().unwrap();
        let original = root.path().join("original");
        let other = root.path().join("other");
        std::fs::create_dir(&original).unwrap();
        std::fs::create_dir(&other).unwrap();
        let context = ExecutionContext::capture(&original).unwrap();
        let identity = context.directory_identity().unwrap().unwrap();
        assert!(!context.provider_directory_observed(&original).unwrap());
        assert!(context.observe_provider_directory(&other).is_err());
        assert!(!context.provider_directory_observed(&other).unwrap());
        context.observe_provider_directory(&original).unwrap();
        assert!(context.provider_directory_observed(&original).unwrap());
        assert!(!context.provider_directory_observed(&other).unwrap());
        assert!(
            ExecutionContext::default()
                .observe_provider_directory(&original)
                .is_err()
        );
        assert!(
            ExecutionContext::restored(identity)
                .observe_provider_directory(&original)
                .is_err()
        );

        // Renaming preserves the retained descriptor but never grants authority
        // to the replacement at the original spelling or observes a new path.
        let moved = root.path().join("moved");
        std::fs::rename(&original, &moved).unwrap();
        std::fs::create_dir(&original).unwrap();
        assert_eq!(context.directory_identity().unwrap(), Some(identity));
        assert!(context.provider_directory_observed(&original).is_err());
        assert!(!context.provider_directory_observed(&moved).unwrap());
    }

    #[test]
    fn startup_directory_io_retries_same_pin_but_replacement_and_unsafe_paths_do_not() {
        let root = crate::test_fixture::tempdir().unwrap();
        let original = root.path().join("original");
        let parked = root.path().join("parked");
        assert!(matches!(
            ExecutionContext::capture_for_start(&original),
            Err(SetupError::Unavailable(_))
        ));
        std::fs::create_dir(&original).unwrap();
        let context = ExecutionContext::capture_for_start(&original).unwrap();
        let identity = context.directory_identity().unwrap();
        std::fs::rename(&original, &parked).unwrap();
        assert!(matches!(
            context.verify_directory_for_start(&original),
            Err(SetupError::Unavailable(_))
        ));
        std::fs::rename(&parked, &original).unwrap();
        assert!(context.verify_directory_for_start(&original).is_ok());
        assert_eq!(context.directory_identity().unwrap(), identity);
        std::fs::rename(&original, &parked).unwrap();
        std::fs::create_dir(&original).unwrap();
        assert!(matches!(
            context.verify_directory_for_start(&original),
            Err(SetupError::Invalid(_))
        ));
        assert!(matches!(
            ExecutionContext::capture_for_start(std::path::Path::new("relative")),
            Err(SetupError::Invalid(_))
        ));
        let alias = root.path().join("alias");
        std::os::unix::fs::symlink(&parked, &alias).unwrap();
        assert!(matches!(
            ExecutionContext::capture_for_start(&alias),
            Err(SetupError::Invalid(_))
        ));
    }

    #[test]
    fn execution_directory_capture_refuses_relative_paths_files_and_symlinks() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("file");
        std::fs::write(&file, b"fixture").unwrap();
        let alias = root.path().join("alias");
        std::os::unix::fs::symlink(root.path(), &alias).unwrap();
        assert!(ExecutionContext::capture(std::path::Path::new("relative")).is_err());
        assert!(ExecutionContext::capture(&file).is_err());
        assert!(ExecutionContext::capture(&alias).is_err());
        assert!(ExecutionContext::capture(&alias.join("file")).is_err());
        assert!(ExecutionContext::capture(std::path::Path::new("/")).is_ok());
    }

    #[test]
    fn uncertain_cleanup_retains_owner_until_its_receipt_proves_teardown() {
        let context = ExecutionContext::default();
        assert_eq!(context.outcome(), LaunchOutcome::NoProvider);
        let owner = Arc::new(Cleanup(Mutex::new(LaunchOutcome::Uncertain)));
        context.claim_owner(owner.clone());
        assert_eq!(
            context.reconcile_cleanup().unwrap(),
            LaunchOutcome::Uncertain
        );
        *owner.0.lock().unwrap() = LaunchOutcome::TeardownProved;
        assert_eq!(
            context.reconcile_cleanup().unwrap(),
            LaunchOutcome::TeardownProved
        );
        assert_eq!(
            context.reconcile_cleanup().unwrap(),
            LaunchOutcome::TeardownProved
        );
        assert_eq!(Arc::strong_count(&owner), 1);
    }

    #[test]
    fn shutdown_reaches_late_and_transferred_startup_owners_until_exact_settlement() {
        struct Startup(Mutex<(bool, LaunchOutcome)>);
        impl LaunchCleanup for Startup {
            fn cleanup(&self) -> Result<LaunchOutcome, String> {
                panic!("Shutdown must not wait in startup cleanup")
            }

            fn request_startup_cancel(&self) {
                self.0.lock().unwrap().0 = true;
            }

            fn startup_cleanup_proof(&self) -> Option<LaunchOutcome> {
                Some(self.0.lock().unwrap().1)
            }
        }

        let context = ExecutionContext::default();
        context.request_startup_cancel();
        assert!(!context.settle_cancelled_startup(true));

        let early = Arc::new(Startup(Mutex::new((false, LaunchOutcome::Uncertain))));
        context.claim_owner(early.clone());
        assert!(early.0.lock().unwrap().0);
        let attached = Arc::new(Startup(Mutex::new((false, LaunchOutcome::Uncertain))));
        context.claim_owner(attached.clone());
        assert!(attached.0.lock().unwrap().0);
        early.0.lock().unwrap().1 = LaunchOutcome::TeardownProved;
        assert!(!context.settle_cancelled_startup(false));

        attached.0.lock().unwrap().1 = LaunchOutcome::TeardownProved;
        assert!(context.settle_cancelled_startup(false));
        assert_eq!(context.outcome(), LaunchOutcome::TeardownProved);
    }

    #[test]
    fn old_worker_receipt_cannot_clear_transferred_helper_ownership() {
        struct Transfer(std::sync::Weak<ExecutionContext>, Arc<Cleanup>);
        impl LaunchCleanup for Transfer {
            fn cleanup(&self) -> Result<LaunchOutcome, String> {
                self.0.upgrade().unwrap().claim_owner(self.1.clone());
                Ok(LaunchOutcome::TeardownProved)
            }
        }
        let context = Arc::new(ExecutionContext::default());
        let helper = Arc::new(Cleanup(Mutex::new(LaunchOutcome::Uncertain)));
        context.claim_owner(Arc::new(Transfer(Arc::downgrade(&context), helper.clone())));
        assert_eq!(
            context.reconcile_cleanup().unwrap(),
            LaunchOutcome::Uncertain
        );
        *helper.0.lock().unwrap() = LaunchOutcome::TeardownProved;
        assert_eq!(
            context.reconcile_cleanup().unwrap(),
            LaunchOutcome::TeardownProved
        );
    }
}
