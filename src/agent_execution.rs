//! Headless agent execution shared by the CLI, daemon, and windows.
//!
//! An agent is a conversation; a run is one accepted prompt. Provider turn
//! identifiers are evidence attached to a run, never a replacement for its
//! identity. A restarted daemon must not resend an accepted prompt merely
//! because it cannot determine whether the provider received it.

use std::{borrow::Cow, path::PathBuf};

#[cfg(feature = "host")]
pub mod bundled;
pub mod children;
pub mod concurrency;
pub mod directory;
pub mod mailbox;
pub mod permission;
pub mod resume;
pub mod schedule;
pub mod terminal_hook;
pub mod topology;
pub mod transcript;

use serde::{Deserialize, Serialize};

use crate::{
    account::AccountId,
    agent::Provider,
    chat,
    model::{AgentId, ChannelId, RunId, TerminalId, TerminalSession},
    workspace_model::{names_nothing, request_title},
};

pub const MAX_PROMPT_BYTES: usize = 256 * 1024;
pub const MAX_RESULT_BYTES: usize = 1024 * 1024;
pub const MAX_DIAGNOSTIC_BYTES: usize = 16 * 1024;
pub const MAX_PARENT_DEPTH: usize = 8;

/// The identity shown for a delegated agent, before or after its conversation
/// loads. The accepted task supplies a stable preview, which its conversation's
/// own title takes the place of ([`agent_title`]); individual surfaces
/// truncate this shared label to their own width.
/// An agent spawned without a name goes by its task alone, as does one whose
/// name is its task in the same words, such as `fix-login` for "Fix login".
pub fn agent_label(name: &str, task: Option<&str>) -> String {
    let (name, task) = agent_label_parts(name, task);
    match task {
        Some(task) if same_words(&name, &task) => task,
        Some(task) => format!("{name}{LABEL_JOIN}{task}"),
        None => name,
    }
}

/// What joins an agent's name to its task, and a saved command's to what it
/// runs on.
const LABEL_JOIN: &str = " · ";

fn same_words(a: &str, b: &str) -> bool {
    fn words(text: &str) -> impl Iterator<Item = String> + '_ {
        text.split(|c: char| !c.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .map(str::to_lowercase)
    }
    words(a).eq(words(b))
}

/// What an agent's chat is called, given the title of its `conversation`:
/// that title, after the name of an agent that has one, since what its
/// provider says the chat is about says more than the first words of a task.
/// `label` is what [`agent_label`] made of its `name` and task, and stays
/// while the conversation has no title, or one that names nothing. So does a
/// label made of the saved command that started it and what that runs on; a
/// command that runs on nothing in particular is told apart by the title.
pub fn agent_title<'a>(
    name: Option<&str>,
    label: &'a str,
    conversation: Option<&'a str>,
) -> Cow<'a, str> {
    let Some(title) = conversation.map(str::trim) else {
        return label.into();
    };
    let name = name.and_then(|name| label_part(name, NAME_CHARS));
    let Some(name) = name else {
        let keeps = title.is_empty() || names_nothing(title) || label.contains(LABEL_JOIN);
        return Cow::Borrowed(if keeps { label } else { title });
    };
    // A window may have saved the chat under its whole label.
    let after = |text: &'a str| text.strip_prefix(&*name)?.strip_prefix(LABEL_JOIN);
    let title = after(title).unwrap_or(title);
    if title.is_empty()
        || names_nothing(title)
        || same_words(&name, title)
        || !(after(label).is_some() || same_words(&name, label))
    {
        return label.into();
    }
    format!("{name}{LABEL_JOIN}{title}").into()
}

/// The most of an agent's name its label holds.
const NAME_CHARS: usize = 60;

/// At most `limit` characters of `text`; where it shows, a name too long for
/// its room fades rather than ending in an ellipsis.
fn label_part(text: &str, limit: usize) -> Option<String> {
    let text = crate::names::normalize_card_name(text)?;
    Some(text.chars().take(limit).collect())
}

/// The name and task line shared by pane titles and coordination rows.
/// An agent without a name is named by its task's short form
/// ([`request_title`]), as its conversation is, with no task after it; "an
/// agent" names only an agent with neither. A named one whose task's short
/// form would say nothing of it ([`names_nothing`]) goes by its name alone.
pub fn agent_label_parts(name: &str, task: Option<&str>) -> (String, Option<String>) {
    // Already normalized and bounded.
    let task = task.and_then(request_title);
    match (label_part(name, NAME_CHARS), task) {
        (Some(name), task) => (name, task.filter(|task| !names_nothing(task))),
        (None, Some(task)) => (task, None),
        (None, None) => ("an agent".into(), None),
    }
}

/// What a run says whose agent was closed during its turn, where nothing else
/// says why.
pub const CLOSED_UNREPORTED: &str =
    "The agent was closed before its provider reported a final result";

/// How the daemon begins reporting a follow-up whose run ended before the
/// agent received its prompt. Its key's acceptance is spent, so the prompt
/// goes again only as a new send.
pub const NOT_SENT: &str = "Not sent: ";
/// How the daemon begins reporting a follow-up whose run was interrupted
/// with no proof of whether the agent received its prompt. Retrying its key
/// reports the same run.
pub const OUTCOME_UNKNOWN: &str = "Outcome unknown: ";
/// How the daemon begins reporting a follow-up whose run the agent took and
/// that has since ended. Retrying its key reports the same run.
pub const ENDED: &str = "Ended: ";
/// How the daemon ends reporting that an interrupting follow-up stopped
/// nothing, or can't tell whether it did. Its run is accepted, so there is
/// nothing to retry.
pub const WAITS_NEXT: &str = "waits, unsent, and goes ahead of the other waiting prompts once the agent's current work ends; don't send it again";
pub const AUTHORITY_ENV: &str = "CAGENTS_AGENT_AUTHORITY";
/// Ephemeral launcher proof for a console waiting for daemon startup. It is
/// never a capability, durable launch recipe, or permission to send a prompt.
pub const CONSOLE_STARTUP_OWNER_ENV: &str = "CAGENTS_CONSOLE_STARTUP_OWNER";

/// Presentation routing only. Daemon ownership additionally requires its
/// private exact console recipe and the issued paired session descriptor.
pub fn console_agent(recipe: &crate::model::LaunchRecipe) -> Option<AgentId> {
    let [command, surface, agent] = recipe.arguments.as_slice() else {
        return None;
    };
    (command == "agent" && surface == "console")
        .then(|| agent.parse().ok())
        .flatten()
}

/// A session capability injected by the daemon, never copied into a public
/// launch recipe or diagnostic. The daemon checks the socket peer before
/// allowing connections without a session credential to act for the user.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Authority {
    token: Option<String>,
    /// Who presented it, as the daemon saw on the connection it came by.
    #[serde(skip)]
    presenter: Option<std::sync::Arc<Presenter>>,
}

/// The same credential, whoever presented it.
impl PartialEq for Authority {
    fn eq(&self, other: &Self) -> bool {
        self.token == other.token
    }
}

impl Eq for Authority {}

impl std::fmt::Debug for Authority {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(if self.token.is_some() {
            "Authority::Session(<redacted>)"
        } else {
            "Authority::User"
        })
    }
}

impl Authority {
    pub fn from_environment() -> Self {
        Self::from_token(match std::env::var(AUTHORITY_ENV) {
            Ok(token) => Some(token),
            Err(std::env::VarError::NotPresent) => None,
            // Presence must not become User scope. Empty credentials already
            // fail the normal authority parser without exposing the raw value.
            Err(std::env::VarError::NotUnicode(_)) => Some(String::new()),
        })
    }
    pub fn session(token: String) -> Self {
        Self::from_token(Some(token))
    }
    fn from_token(token: Option<String>) -> Self {
        Self {
            token,
            presenter: None,
        }
    }
    pub fn token(&self) -> Option<&str> {
        self.token.as_deref()
    }
    /// Who presented this authority, when the daemon could tell.
    pub fn presenter(&self) -> Option<&Presenter> {
        self.presenter.as_deref()
    }
    /// Records who presented this authority. Only the daemon calls this, for
    /// a request that arrived on a connection whose process it inspected.
    pub fn presented_by(&mut self, presenter: std::sync::Arc<Presenter>) {
        self.presenter = Some(presenter);
    }
}

/// One live agent CLI observed in the presenting process's ancestry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresentedAgent {
    pub launch: crate::model::LaunchRecipe,
    /// Kernel `(pid, start_time_ticks)` of this agent process when observed
    /// from the OS process tree. `None` only in synthetic unit tests.
    pub process: Option<(i32, u64)>,
}

impl PresentedAgent {
    pub fn launch(launch: crate::model::LaunchRecipe) -> Self {
        Self {
            launch,
            process: None,
        }
    }
}

/// What the daemon saw of the process that opened a connection from inside
/// one of its terminals, read from the kernel's process tree when the
/// connection opened. Nothing a client sends can set it.
///
/// It lets the daemon tell apart, among the processes that inherit a
/// terminal's [`Authority`], the person typing in a shell they opened from an
/// agent CLI running in that shell, and hold each agent CLI to its own
/// permission mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Presenter {
    /// The terminal whose first process the presenting process descends
    /// from, without having left its process tree.
    pub terminal: TerminalId,
    /// The launch and process identity of each agent CLI between the
    /// presenting process and that first process, both included, innermost
    /// first.
    pub agents: Vec<PresentedAgent>,
    /// Whether the final entry in [`Self::agents`] is the terminal's own first
    /// process (whose settings-derived ceiling was snapshotted when cagents
    /// launched it as a provider CLI), rather than a process observed inside a
    /// shell or beneath another process.
    pub root_is_agent: bool,
    /// The terminal is a plain shell the person opened and no agent CLI runs
    /// between it and the presenting process, so the person is the one
    /// acting.
    pub person: bool,
}

/// Internal acceptance failures; these are never serialized onto the wire.
#[cfg(feature = "host")]
#[derive(Debug, thiserror::Error)]
pub enum AcceptanceError {
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    MailboxFull(String),
    #[error("{0}")]
    StoreBusy(String),
    #[error("An update is in progress. Try sending the prompt again when it finishes.")]
    UpdateInProgress,
    /// Nothing was accepted; the same request succeeds once a slot frees.
    #[error("{0}")]
    LimitReached(concurrency::LimitReached),
    /// Nothing was accepted: the sender asked to be told first of a message
    /// that would wake `session` at this cost.
    #[error("Waking session {session} makes it read its whole context again")]
    WakesCold {
        session: TerminalId,
        cost: directory::WakeCost,
    },
}

/// The refusal's own sentence, for a caller that reports only text.
#[cfg(feature = "host")]
impl From<AcceptanceError> for String {
    fn from(error: AcceptanceError) -> Self {
        error.to_string()
    }
}

#[cfg(feature = "host")]
impl From<String> for AcceptanceError {
    fn from(value: String) -> Self {
        Self::Invalid(value)
    }
}

#[cfg(feature = "host")]
impl From<&str> for AcceptanceError {
    fn from(value: &str) -> Self {
        Self::Invalid(value.into())
    }
}

/// A session and its successors: each relaunch, crash recovery or account
/// recovery of a session gets a new ID but stays in its lineage, named by the
/// first session's ID. Ownership and addresses that must outlive one process
/// use it; resuming a conversation in a new session starts a new lineage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Lineage(pub TerminalId);

impl std::fmt::Display for Lineage {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(formatter)
    }
}

/// Assigned after caller authentication. A raw parent ID in a request grants
/// no authority to address another session's children.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub enum Origin {
    User,
    /// Started by a session; every session of its lineage owns it.
    Child {
        parent: Lineage,
    },
    Automation {
        id: uuid::Uuid,
    },
    /// Started by a saved command from the browser.
    Browser,
}

/// The first protocol whose execution receipts identify browser command runs.
pub(crate) const BROWSER_ORIGIN_PROTOCOL: u16 = 271;

impl Serialize for Origin {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // Older CLI clients show browser-started work as user-started. This
        // projection is only applied to IPC; the daemon keeps its exact origin.
        let origin = if matches!(self, Self::Browser)
            && !serializer.is_human_readable()
            && crate::terminal_ipc::encoding_before(BROWSER_ORIGIN_PROTOCOL)
        {
            &Self::User
        } else {
            self
        };
        Self::serialize(origin, serializer)
    }
}

impl<'de> Deserialize<'de> for Origin {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::deserialize(deserializer)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Surface {
    #[default]
    Chat,
    Terminal,
}

/// Exact daemon-owned pane placement. A worktree strip is not a channel.
pub use crate::workspace_model::views::Scope as Placement;

#[derive(Deserialize)]
#[serde(untagged)]
enum CompatiblePlacement {
    Scoped(Placement),
    Channel(ChannelId),
}
impl CompatiblePlacement {
    fn placement(self) -> Placement {
        match self {
            Self::Scoped(scope) => scope,
            Self::Channel(id) => Placement::Channel(id),
        }
    }
}
pub(crate) fn placement_from_legacy<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Placement, D::Error> {
    if deserializer.is_human_readable() {
        CompatiblePlacement::deserialize(deserializer).map(CompatiblePlacement::placement)
    } else {
        Placement::deserialize(deserializer)
    }
}
fn optional_placement_from_legacy<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Placement>, D::Error> {
    if deserializer.is_human_readable() {
        Option::<CompatiblePlacement>::deserialize(deserializer)
            .map(|value| value.map(CompatiblePlacement::placement))
    } else {
        Option::<Placement>::deserialize(deserializer)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Target {
    pub repository: PathBuf,
    pub directory: PathBuf,
    /// An exact shared view, or a fresh channel created atomically with
    /// acceptance. Neither window focus nor cwd grants pane membership.
    #[serde(
        default,
        alias = "channel",
        deserialize_with = "optional_placement_from_legacy"
    )]
    pub placement: Option<Placement>,
}

impl Target {
    pub fn channel(&self) -> Option<ChannelId> {
        match self.placement.as_ref() {
            Some(Placement::Channel(id)) => Some(*id),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Spec {
    pub provider: Provider,
    pub account: Option<AccountId>,
    pub target: Target,
    pub surface: Surface,
    pub model: Option<String>,
    pub permission_mode: Option<String>,
    /// The provider's own effort name, such as `low` or `xhigh`, applied
    /// through its launch policy before the first prompt. Absent in
    /// definitions saved before it existed, which keep the provider default.
    #[serde(default)]
    pub reasoning_effort: Option<String>,
}

impl Spec {
    /// Refuses a permission mode the provider has no such mode for, as
    /// another provider's name for one would be: started anyway, the agent
    /// would ignore it or refuse to start, and run under a policy nobody
    /// chose.
    pub fn check_permission_mode(&self) -> Result<(), String> {
        self.permission_mode
            .as_deref()
            .map_or(Ok(()), |mode| self.provider.check_permission_mode(mode))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Destination {
    New(Spec),
    Existing(AgentId),
    /// A new agent that goes on with a conversation its provider keeps in its
    /// history, which the prompt continues. `Spec::account` names the account
    /// that keeps it. Only the person may ask, and only for a conversation
    /// nothing else has open: one a pane shows reopens there, with
    /// [`Operation::Resume`]. Since protocol
    /// [`crate::terminal_ipc::SAVED_CONVERSATIONS`].
    Saved(Spec, Saved),
}

/// A conversation in a provider's history, as its catalog lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Saved {
    /// The provider's own ID for the conversation.
    pub conversation: String,
    /// The transcript it was found in.
    pub transcript: PathBuf,
    /// What the catalog calls it, which names the channel it opens in.
    pub title: Option<String>,
}

impl Destination {
    /// How the agent this starts launches; `None` for one that exists.
    pub fn launch(&self) -> Option<&Spec> {
        match self {
            Self::New(spec) | Self::Saved(spec, _) => Some(spec),
            Self::Existing(_) => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Submit {
    /// Optional owner-scoped handle for a newly spawned agent.
    #[serde(default)]
    pub name: Option<String>,
    pub destination: Destination,
    pub prompt: String,
    /// Stable within the authenticated origin. Retrying an identical request
    /// returns its original acceptance; reusing the key for other work fails.
    pub idempotency_key: String,
}

impl Submit {
    /// What names the agent this starts: its first task, or for a
    /// conversation it goes on with, that conversation's title.
    pub fn subject(&self) -> &str {
        match &self.destination {
            Destination::Saved(_, saved) => saved.title.as_deref(),
            Destination::New(_) | Destination::Existing(_) => None,
        }
        .filter(|title| !title.trim().is_empty())
        .unwrap_or(&self.prompt)
    }
}

/// The most images and files a new agent's first message carries.
pub const MAX_START_ATTACHMENTS: usize = 32;

/// Why `attachments` can't go with a new agent's first message.
pub fn check_start_attachments(attachments: &[chat::Attachment]) -> Result<(), String> {
    if attachments.len() > MAX_START_ATTACHMENTS {
        return Err(format!(
            "A first message carries at most {MAX_START_ATTACHMENTS} images and files"
        ));
    }
    if attachments
        .iter()
        .any(|attachment| !attachment.path.is_absolute())
    {
        return Err("Name each attached file by its absolute path".into());
    }
    Ok(())
}

/// Prefixes the idempotency key of the run an agent takes a message as, so
/// each message becomes at most one run. Only the daemon's courier makes such
/// keys: [`Submit::validate_client`] refuses them from clients, so no client
/// key can claim to carry a message.
pub const MESSAGE_RUN_KEY: &str = "cagents-message:";

/// Prefixes the idempotency key of a run an agent session gave an agent it
/// started, followed by that session's ID: `cagents-owner:SESSION:KEY`. A
/// linked computer's session has none here, so its peer lineage's ID stands
/// there, which is also the agent's owner's. The
/// daemon writes it when it accepts the run, where it knows who asked, so
/// the run is delivered as that session's message rather than as the
/// person's words. Clients cannot use it, as with [`MESSAGE_RUN_KEY`].
pub const OWNER_RUN_KEY: &str = "cagents-owner:";

/// The key a run `session` asked for is kept under: the session, then the
/// caller's own `key`, or its digest where the two would not fit in a key.
/// The same request always maps to the same key, so a retry finds its run.
pub fn owner_run_key(session: TerminalId, key: &str) -> String {
    format!("{OWNER_RUN_KEY}{session}:{}", owner_run_tail_of(key))
}

/// The part of an owner run key after its session, for the caller's `key`:
/// the key itself, or its digest where the two would not fit in 256 bytes.
/// A session ID always has the same length, so the choice depends on the
/// key alone, and runs of one key from different sessions share their tail.
pub fn owner_run_tail_of(key: &str) -> std::borrow::Cow<'_, str> {
    if OWNER_RUN_KEY.len() + OWNER_RUN_SESSION_LEN + 1 + key.len() <= 256 {
        return key.into();
    }
    format!("sha256:{}", crate::digest::sha256_hex(key.as_bytes())).into()
}

/// The length of a session ID as an owner run key writes it.
pub const OWNER_RUN_SESSION_LEN: usize = 36;

/// The session whose message a run is, from its key; see [`owner_run_key`].
pub fn owner_run_session(key: &str) -> Option<TerminalId> {
    let (session, _) = key.strip_prefix(OWNER_RUN_KEY)?.split_once(':')?;
    session.parse().ok()
}

/// The part of an owner run `key` after its session: the caller's key or its
/// digest ([`owner_run_tail_of`]). `None` for any other key.
pub fn owner_run_tail(key: &str) -> Option<&str> {
    let (session, tail) = key.strip_prefix(OWNER_RUN_KEY)?.split_once(':')?;
    (session.len() == OWNER_RUN_SESSION_LEN && session.parse::<TerminalId>().is_ok())
        .then_some(tail)
}

impl Submit {
    /// [`Submit::validate`] for a request a client made, whose idempotency
    /// key cannot use the daemon's reserved message-run namespace.
    pub fn validate_client(&self) -> Result<(), String> {
        self.validate()?;
        for reserved in [MESSAGE_RUN_KEY, OWNER_RUN_KEY] {
            if self.idempotency_key.starts_with(reserved) {
                return Err(format!(
                    "Idempotency keys starting with {reserved} are reserved for messages"
                ));
            }
        }
        Ok(())
    }

    pub fn validate(&self) -> Result<(), String> {
        // Every agent runs as a native conversation, even one shown in a
        // terminal.
        if let Some(spec) = self.destination.launch()
            && !spec.provider.has_native_chat()
        {
            return Err(spec.provider.native_chat_refusal());
        }
        if let Some(name) = &self.name {
            if self.destination.launch().is_none() {
                return Err("Only a new agent can be named".into());
            }
            if uuid::Uuid::parse_str(name).is_ok() {
                return Err("Whole UUIDs are reserved for agent and run IDs".into());
            }
            if name.is_empty()
                || name.len() > 64
                || !name.bytes().all(|byte| {
                    byte.is_ascii_lowercase()
                        || byte.is_ascii_digit()
                        || matches!(byte, b'-' | b'_')
                })
                || !name.as_bytes()[0].is_ascii_lowercase()
            {
                return Err("An agent name must start with a lowercase letter and contain at most 64 lowercase letters, digits, hyphens or underscores".into());
            }
        }
        if self.prompt.trim().is_empty() || self.prompt.len() > MAX_PROMPT_BYTES {
            return Err(format!(
                "A prompt must contain text and be at most {MAX_PROMPT_BYTES} bytes"
            ));
        }
        if self.prompt.contains('\0') {
            return Err("A prompt cannot contain a NUL byte".into());
        }
        if self.idempotency_key.is_empty()
            || self.idempotency_key.len() > 256
            || self.idempotency_key.chars().any(char::is_control)
        {
            return Err("An idempotency key must be 1–256 bytes without control characters".into());
        }
        if let Destination::Saved(spec, saved) = &self.destination {
            // The ID becomes one argument of the provider's command line.
            if saved.conversation.len() > 256
                || !saved
                    .conversation
                    .starts_with(|c: char| c.is_ascii_alphanumeric())
                || saved
                    .conversation
                    .chars()
                    .any(|c| c.is_control() || c.is_whitespace())
            {
                return Err("Invalid saved conversation".into());
            }
            if !saved.transcript.is_absolute() {
                return Err("A saved conversation's transcript must be absolute".into());
            }
            if spec.account.is_none() {
                return Err("Name the account that keeps the saved conversation".into());
            }
        }
        if let Some(spec) = self.destination.launch() {
            if !spec.target.repository.is_absolute() || !spec.target.directory.is_absolute() {
                return Err("Agent repository and working directory must be absolute".into());
            }
            if let Some(Placement::Worktree { repository, path }) = &spec.target.placement
                && (!repository.is_absolute() || !path.is_absolute())
            {
                return Err(
                    "Agent worktree placement must name an absolute repository and view path"
                        .into(),
                );
            }
            for (name, value) in [
                ("model", spec.model.as_deref()),
                ("permission mode", spec.permission_mode.as_deref()),
            ] {
                if value.is_some_and(|value| {
                    value.is_empty() || value.len() > 256 || value.chars().any(char::is_control)
                }) {
                    return Err(format!("Invalid {name}"));
                }
            }
            if let Some(effort) = &spec.reasoning_effort
                && !valid_reasoning_effort(effort)
            {
                return Err(format!("Invalid reasoning effort {effort:?}"));
            }
            spec.check_permission_mode()?;
        }
        Ok(())
    }
}

/// An effort is a provider token that becomes one argument, or a Codex
/// configuration value, so it is a plain word rather than free text: nothing
/// that could read as an option or carry quoting into another grammar.
pub fn valid_reasoning_effort(effort: &str) -> bool {
    (1..=64).contains(&effort.len())
        && effort.starts_with(|c: char| c.is_ascii_alphanumeric())
        && effort
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HostedSession {
    Chat(chat::Session),
    Terminal(TerminalSession),
}

impl HostedSession {
    /// Equality alone also compares absent proofs. Explicit live activation
    /// requires a complete issued proof before comparing current descriptors.
    pub fn has_complete_proof(&self) -> bool {
        self.proof().is_some_and(|proof| proof.is_complete())
    }

    /// Which daemon, on which start of the computer, issued this process.
    pub fn proof(&self) -> Option<crate::model::HostSessionProof> {
        match self {
            Self::Chat(session) => session.proof.clone(),
            Self::Terminal(session) => session.continuity.live_proof(),
        }
    }

    /// Runtime ownership excludes mutable conversation/presentation metadata.
    /// A successor proof or different launch never identifies this process.
    pub fn same_process(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Chat(a), Self::Chat(b)) => same_chat_process(a, b),
            (Self::Terminal(a), Self::Terminal(b)) => same_terminal_process(a, b),
            _ => false,
        }
    }

    pub fn id(&self) -> TerminalId {
        match self {
            Self::Chat(session) => session.id,
            Self::Terminal(session) => session.id,
        }
    }
}

/// Mutable thread and presentation metadata do not change runtime ownership.
pub fn same_chat_process(a: &chat::Session, b: &chat::Session) -> bool {
    a.id == b.id
        && a.proof == b.proof
        && a.launch.provider == b.launch.provider
        && a.launch.recipe.starts_the_same(&b.launch.recipe)
}

pub fn same_terminal_process(a: &TerminalSession, b: &TerminalSession) -> bool {
    a.id == b.id
        && a.launch == b.launch
        && a.continuity.live_proof().is_some()
        && a.continuity.live_proof() == b.continuity.live_proof()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Agent {
    /// Unique among this owner's open agents.
    #[serde(default)]
    pub name: Option<String>,
    pub id: AgentId,
    pub origin: Origin,
    pub spec: Spec,
    #[serde(alias = "channel", deserialize_with = "placement_from_legacy")]
    pub placement: Placement,
    pub session: Option<HostedSession>,
    #[serde(default)]
    pub console: Option<TerminalSession>,
    pub created_ms: u64,
    pub closed: bool,
}

impl Agent {
    pub fn runs_for_bot(&self) -> bool {
        matches!(self.origin, Origin::Automation { .. })
    }

    pub fn channel(&self) -> Option<ChannelId> {
        match &self.placement {
            Placement::Channel(id) => Some(*id),
            Placement::Worktree { .. } => None,
        }
    }

    /// Whether this agent is a session `channel` still holds without showing
    /// it: open, placed there, and its pane never closed there. A window
    /// adopts such an agent into the channel, and one whose adoption has not
    /// happened yet, or failed, is recovery evidence rather than emptiness.
    /// A headless automation run is never adopted, but it is still live work
    /// placed in the channel, which a reused run returns to.
    /// `closed_panes` are the channel view's retired panes.
    pub fn awaits_pane_in(
        &self,
        channel: ChannelId,
        closed_panes: &[crate::model::CardId],
    ) -> bool {
        !self.closed
            && self.channel() == Some(channel)
            && !closed_panes.contains(&crate::model::CardId::from_uuid(self.id.as_uuid()))
    }

    /// An open user agent placed in `channel` that has not started a session.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn fixture_placed_in(channel: ChannelId) -> Self {
        let placement = Placement::Channel(channel);
        Self {
            name: None,
            id: AgentId::new(),
            origin: Origin::User,
            spec: Spec {
                provider: Provider::Claude,
                account: None,
                target: Target {
                    repository: "/repo".into(),
                    directory: "/repo".into(),
                    placement: Some(placement.clone()),
                },
                surface: Surface::Chat,
                model: None,
                permission_mode: None,
                reasoning_effort: None,
            },
            placement,
            session: None,
            console: None,
            created_ms: 0,
            closed: false,
        }
    }
}

/// Private launch policy stored with the accepted agent, not a path-based
/// replacement authority. A restart can reconstruct checks without opening a
/// replacement directory or blocking interruption of an existing provider.
#[cfg(feature = "host")]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectoryIdentity {
    pub device: u64,
    pub inode: u64,
}

#[cfg(feature = "host")]
impl DirectoryIdentity {
    pub fn from_metadata(metadata: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum State {
    Accepted,
    Running,
    Waiting,
    Succeeded,
    Failed,
    Cancelled,
    /// Ownership or delivery evidence was lost. This is not permission to
    /// retry a prompt: its effects may already have occurred.
    Interrupted,
}

impl State {
    const ALL: [Self; 7] = [
        Self::Accepted,
        Self::Running,
        Self::Waiting,
        Self::Succeeded,
        Self::Failed,
        Self::Cancelled,
        Self::Interrupted,
    ];

    /// The state's lowercase name, as stores and refusals spell it.
    pub const fn key(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Running => "running",
            Self::Waiting => "waiting",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Interrupted => "interrupted",
        }
    }

    /// The state [`State::key`] names.
    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|state| state.key() == key)
    }

    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Succeeded | Self::Failed | Self::Cancelled | Self::Interrupted
        )
    }

    pub fn wait_ready(self) -> bool {
        self.is_terminal() || self == Self::Waiting
    }
}

/// How a provider ended that failed before its prompt's final result. The
/// run's diagnostic opens with it, in words [`ProviderExit::said_in`] reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderExit {
    Status(i32),
    Signal(i32),
}

const EXITED_WITH_STATUS: &str = "The provider exited with status ";
const TERMINATED_BY_SIGNAL: &str = "The provider was terminated by signal ";

impl ProviderExit {
    /// `None` when the provider exited cleanly.
    pub fn of(status: std::process::ExitStatus) -> Option<Self> {
        use std::os::unix::process::ExitStatusExt;
        match status.code() {
            Some(0) => None,
            Some(code) => Some(Self::Status(code)),
            None => status.signal().map(Self::Signal),
        }
    }

    pub fn diagnostic(self) -> String {
        let (ended, number) = match self {
            Self::Status(code) => (EXITED_WITH_STATUS, code),
            Self::Signal(signal) => (TERMINATED_BY_SIGNAL, signal),
        };
        format!("{ended}{number} before reporting this prompt's final result")
    }

    pub fn said_in(diagnostic: &str) -> Option<Self> {
        let number = |ended: &str| -> Option<i32> {
            let (number, _) = diagnostic.strip_prefix(ended)?.split_once(' ')?;
            number.parse().ok()
        };
        number(EXITED_WITH_STATUS)
            .map(Self::Status)
            .or_else(|| number(TERMINATED_BY_SIGNAL).map(Self::Signal))
    }
}

impl std::fmt::Display for ProviderExit {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Status(code) => write!(formatter, "exit {code}"),
            Self::Signal(signal) => write!(formatter, "signal {signal}"),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub struct ResultSummary {
    /// Everything the agent said to its owner, a blank line between messages.
    pub text: String,
    pub truncated: bool,
    pub usage: chat::Usage,
    pub diagnostic: Option<String>,
    /// How many bytes at the end of `text` are its last message, where its
    /// conversation says. See [`Self::last_message`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_bytes: Option<usize>,
}

/// The layout the numbered protocol recorded. Postcard is positional, so a
/// field added since travels only as JSON, which is how a conversation reports
/// a result and how the daemon stores it.
#[derive(Serialize, Deserialize)]
#[serde(remote = "ResultSummary", rename = "ResultSummary")]
struct BaselineResultSummary {
    text: String,
    truncated: bool,
    usage: chat::Usage,
    diagnostic: Option<String>,
    #[serde(skip)]
    last_bytes: Option<usize>,
}

impl Serialize for ResultSummary {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            ResultSummary::serialize(self, serializer)
        } else {
            BaselineResultSummary::serialize(self, serializer)
        }
    }
}

impl<'de> Deserialize<'de> for ResultSummary {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if deserializer.is_human_readable() {
            ResultSummary::deserialize(deserializer)
        } else {
            BaselineResultSummary::deserialize(deserializer)
        }
    }
}

impl ResultSummary {
    /// What the agent said last, without what it said on the way there.
    /// `None` where that can't be told apart: the text was cut, or a
    /// conversation from before that was recorded said more than a paragraph.
    pub fn last_message(&self) -> Option<&str> {
        if self.truncated {
            return None;
        }
        match self.last_bytes {
            Some(bytes) => self.text.get(self.text.len().checked_sub(bytes)?..),
            None => (!self.text.trim().contains("\n\n")).then_some(&self.text),
        }
    }

    pub fn bound(&mut self) {
        self.truncated |= truncate(&mut self.text, MAX_RESULT_BYTES);
        if let Some(diagnostic) = &mut self.diagnostic {
            truncate(diagnostic, MAX_DIAGNOSTIC_BYTES);
        }
    }
}

pub fn truncate(text: &mut String, limit: usize) -> bool {
    if text.len() <= limit {
        return false;
    }
    let mut boundary = limit;
    while !text.is_char_boundary(boundary) {
        boundary -= 1;
    }
    text.truncate(boundary);
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Run {
    pub id: RunId,
    pub agent: AgentId,
    pub state: State,
    pub revision: u64,
    pub accepted_ms: u64,
    pub started_ms: Option<u64>,
    pub finished_ms: Option<u64>,
    /// Opaque correlation key for the submitted provider request. This is not
    /// a provider session ID and need not be a provider-generated turn ID.
    pub provider_key: Option<String>,
    pub result: ResultSummary,
}

impl Run {
    /// How the provider ended, where it exited by itself in the middle of this
    /// run and that failed it.
    pub fn provider_exit(&self) -> Option<ProviderExit> {
        (self.state == State::Failed && self.started_ms.is_some())
            .then(|| ProviderExit::said_in(self.result.diagnostic.as_deref()?))
            .flatten()
    }
}

/// How many times a run that was cut off goes on by itself, where each cut
/// came within a day of the last.
pub const MOST_CUTS: u32 = 3;

/// A run whose turn ended with its process, because cagents or the computer
/// stopped, and that cagents has go on without anyone asking. It is kept with
/// what the run left, not sent: [`Run`] reaches older programs in a form that
/// takes no new fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CutOff {
    /// Which time this is, of [`MOST_CUTS`].
    pub times: u32,
    /// When it went on. `None` while it has yet to.
    pub went_on_ms: Option<u64>,
    /// Whether the computer went down under it, without being shut down.
    pub went_down: bool,
}

#[cfg(feature = "host")]
impl CutOff {
    /// Whether the run has yet to go on.
    pub fn is_pending(&self) -> bool {
        self.went_on_ms.is_none()
    }

    /// That the run was cut off and cagents had it go on without being asked.
    pub fn said(&self, calendar: &crate::moment::Calendar) -> String {
        let attempt = format!("attempt {} of {MOST_CUTS}", self.times);
        match self.went_on_ms.and_then(crate::moment::timestamp_ms) {
            Some(at) => format!(
                "It was cut off, and cagents had it go on by itself at {} ({attempt}).",
                calendar.dated(at)
            ),
            None => format!(
                "It was cut off, and cagents has it go on by itself as soon as it can ({attempt})."
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Accepted {
    pub agent: Agent,
    pub run: Run,
    /// False when an identical earlier request is being acknowledged again.
    pub created: bool,
}

/// A request that was accepted, as it was made, and its agent and run as they
/// are now.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Submitted {
    pub request: Submit,
    pub accepted: Accepted,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Operation {
    Submit(Submit),
    Status(AgentId),
    Run(RunId),
    List,
    Close(AgentId),
    Console {
        agent: AgentId,
        command: ConsoleCommand,
    },
    /// Read the caller and the sessions in a scope. Grants no control.
    Directory(directory::Scope),
    /// Read non-secret cached account allowances and authenticated caller usage.
    AccountInfo(crate::account::info::Query),
    /// The latest run's pending questions and approvals. Owner only.
    Requests(AgentId),
    /// Act on the latest run without a console. Owner only.
    Control {
        agent: AgentId,
        command: Control,
    },
    /// Leave a message for another session, or answer one.
    SendMessage(mailbox::Outgoing),
    /// Read the messages left for the caller.
    Inbox(mailbox::Inbox),
    /// Read without settling messages; acknowledge only after receiving them.
    PeekInbox(mailbox::Inbox),
    /// Settle exact received IDs in the authenticated recipient's mailbox.
    AcknowledgeInbox(mailbox::Receipt),
    /// Read a page of a session's conversation. Grants no control.
    Transcript(transcript::Query),
    /// List the sessions in this channel, or in the caller's own when absent.
    Members(Option<crate::model::ChannelId>),
    /// Read the caller and the sessions in a scope as members, with each
    /// one's usage limit and account. `Directory` is this read without them,
    /// as older CLIs make it. Grants no control.
    Sessions(directory::Scope),
    /// Leave a message for another session, or answer one, and learn what
    /// its recipient can do with it now. `SendMessage` is this as older CLIs
    /// send it.
    Send(mailbox::Outgoing),
    /// `Submit` for an existing agent that also says whether its prompt was
    /// sent now or waits behind the agent's current work. `interrupt` stops
    /// that work first, so the prompt goes as soon as it has stopped.
    Prompt {
        request: Submit,
        interrupt: bool,
    },
    /// `Send` that also says how an agent recipient takes the message: as a
    /// run started now, or one waiting behind its current work.
    Deliver(mailbox::Outgoing),
    /// Read sessions and the caller's durable channel fallback. Older
    /// directory and session replies retain their positional wire layout.
    Context {
        scope: directory::Scope,
        standing: bool,
    },
    /// List the sessions in a scope whose provider stopped, which `Resume`
    /// can reopen. Grants no control.
    Stopped(resume::Scope),
    /// Reopen the conversation of a session whose provider stopped, named by
    /// session, lineage or agent ID or a prefix of one, as its pane would.
    Resume(String),
    /// Compact a live conversation when it can take the command.
    Compact(String),
    CompactTracked(String),
    CompactionStatus(uuid::Uuid),
    SessionsWithPlacement(directory::Scope),
    /// Submit a new prompt after inspecting this exact interrupted run.
    ContinueInterrupted {
        request: Submit,
        interrupted: RunId,
    },
    /// Close an agent if this interruption still blocks it.
    CloseInterrupted {
        agent: AgentId,
        interrupted: RunId,
    },
    /// Stop the turn under way in conversation `chat` for a confirmed
    /// update, whoever owns it. The provider refuses if a background
    /// subagent is still running, which the update stops first on its own.
    /// When an agent's run is under way there, unlike `Control::Interrupt`
    /// every prompt queued behind it stays queued for after the update, and
    /// the run is recorded as the update's before its turn stops, so the
    /// agent goes on to its queue even if the daemon stops before the
    /// provider confirms the turn's end. Only the person's own update may
    /// ask, while it holds new turns. Since protocol
    /// [`crate::terminal_ipc::UPDATE_SUSPENSION_PROTOCOL`].
    SuspendForUpdate {
        chat: TerminalId,
    },
    /// Take the messages waiting for the caller, a provider in a terminal,
    /// into its agent's turn: its hook asks before the agent's next step.
    /// The call proves that the provider runs the hook. Answered with
    /// [`Reply::Hook`]. Since protocol
    /// [`crate::terminal_ipc::TERMINAL_HOOKS`].
    Hook(mailbox::Hook),
    /// Read what the caller submitted under this idempotency key, for one
    /// whose answer was lost and that can't, or shouldn't, build the same
    /// request again. Answered with [`Reply::Submitted`]. Since protocol
    /// [`crate::terminal_ipc::SAVED_CONVERSATIONS`].
    ///
    /// The person can also give the ID of an agent, whoever started it. If
    /// everything asked of it ended without being sent, that finds the
    /// request that created it, its prompt followed by those that waited
    /// behind it. Anything else, or an older daemon, finds nothing.
    Submitted(String),
}

/// The model, reasoning effort and fast mode an owner asks of its agent's
/// conversation. Each that is absent stays as it is. A model named without an
/// effort keeps the current effort when the new model offers it, as the
/// chat's model picker does.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settings {
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub fast: Option<bool>,
}

impl Settings {
    pub fn is_empty(&self) -> bool {
        self.model.is_none() && self.reasoning_effort.is_none() && self.fast.is_none()
    }

    /// Refuses what no provider could take, before asking the agent's: the
    /// same limits [`Submit::validate_client`] puts on a new agent's model
    /// and effort.
    pub fn validate(&self) -> Result<(), String> {
        if self.is_empty() {
            return Err("Choose a model, a reasoning effort or fast mode to change".into());
        }
        if self.model.as_deref().is_some_and(|model| {
            model.is_empty() || model.len() > 256 || model.chars().any(char::is_control)
        }) {
            return Err("Invalid model".into());
        }
        if let Some(effort) = &self.reasoning_effort
            && !valid_reasoning_effort(effort)
        {
            return Err(format!("Invalid reasoning effort {effort:?}"));
        }
        Ok(())
    }
}

/// What an agent's conversation is set to after
/// [`crate::terminal_ipc::named::AgentSettings`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppliedSettings {
    /// The model the conversation reports chosen; `None` is its provider's
    /// default.
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    /// Whether fast mode is on, when the provider has one.
    pub fast: Option<bool>,
    /// Whether the conversation reported every change asked for before the
    /// reply. A provider confirms some only as its next turn starts.
    pub confirmed: bool,
    /// Whether the agent's stopped conversation was reopened to take them.
    pub reopened: bool,
    /// Whether a turn was under way, which finishes as it began.
    pub busy: bool,
}

/// What [`crate::terminal_ipc::named::InterruptAgent`] did to the runs that
/// waited behind the one it stopped.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Interrupted {
    /// The owner's own waiting prompts, withdrawn unsent.
    pub withdrawn: Vec<RunId>,
    /// The earliest prompt or message left waiting, such as one another
    /// session sent; it runs next.
    pub next: Option<RunId>,
}

/// How the daemon's refusal to resume begins where no conversation is left
/// under the name given, as after the person closed its agent. One that is
/// open still, such as in a terminal's pane, is refused in other words.
/// Clients know it by exactly this text.
pub const NO_CONVERSATION: &str = "No session or agent matches";

/// The diagnostic of a run accepted while every agent slot was taken. It
/// waits, unsent, holding none, and the diagnostic goes once it takes one. The
/// daemon knows such a run by exactly this text.
pub const WAITS_FOR_SLOT: &str =
    "Not sent yet: no agent slot is free for its owner. It starts once one is.";

/// How the diagnostic of a new agent's first run begins, once it is settled
/// which account the agent starts on where its project was given another while
/// it waited. The daemon knows by this text that it is settled, so rewording it
/// would have saved runs that still wait settled again.
pub const STARTED_ON: &str = "Started on ";

/// What the diagnostic of an unfinished run says that this version leaves to a
/// later one. A CLI knows such a run by this text.
pub const WAITS_FOR_NEWER: &str =
    "It waits for a newer version of cagents, and goes on once that is installed.";

/// How the diagnostic of an interrupted run begins once a person took its
/// agent over, in what its owner reads: nothing else tells the owner that the
/// run's work may go on, or be done, without them. A CLI knows such a run by
/// this text.
pub const TAKEN_OVER_AFTER_INTERRUPTION: &str = "A person took this agent over and may have had it carry on with this work. Check its chat before starting the work again.";

/// What became of a prompt accepted for an existing agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Start {
    /// Dispatch began immediately. `resumed` when the agent's process had
    /// ended, so its conversation was reopened to take the prompt.
    Sent { resumed: bool },
    /// It waits, unsent, until the agent's current work ends: the named run,
    /// or a turn no run started, such as one a background task woke. A run
    /// behind nothing whose diagnostic is [`WAITS_FOR_SLOT`] waits for that.
    Queued { behind: Option<RunId> },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Control {
    /// Interrupt the latest run while it is active.
    Interrupt { including_subagents: bool },
    /// Answer one displayed request with one of its explicit actions.
    Answer {
        request_id: String,
        action: String,
        answers: Vec<chat::Answer>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ConsoleCommand {
    Interrupt {
        including_subagents: bool,
    },
    Read {
        after_generation: Option<u64>,
        after_run: Option<(RunId, u64)>,
    },
    Submit {
        prompt: String,
        idempotency_key: String,
    },
    Control(chat::Command),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConsoleView {
    pub generation: u64,
    pub text: String,
    pub truncated: bool,
    pub requests: Vec<chat::Request>,
    pub ready: bool,
    pub run: Run,
}

impl Operation {
    /// Whether this gives an agent that exists another prompt.
    pub fn follows_up(&self) -> bool {
        matches!(
            self,
            Self::Submit(request)
                | Self::Prompt { request, .. }
                | Self::ContinueInterrupted { request, .. }
                if matches!(request.destination, Destination::Existing(_))
        )
    }
}

/// An open agent and its standing run: its unacknowledged interruption,
/// when one blocks work, or its latest run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Summary {
    pub agent: Agent,
    pub run: RunId,
    /// The live parent turn's state while it works or waits. Otherwise this
    /// is the standing run's state. A blocking interruption takes precedence.
    pub state: State,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Reply {
    Accepted(Accepted),
    Status {
        agent: Agent,
        run: Run,
    },
    Listed(Vec<Summary>),
    Closed(Agent),
    Console(Option<ConsoleView>),
    Directory(directory::Directory),
    AccountInfo(crate::account::info::Report),
    /// Requests still pending after a read or a control.
    Requests(Vec<chat::Request>),
    Sent(mailbox::Sent),
    Inbox(Vec<mailbox::Message>),
    InboxAcknowledged,
    Transcript(transcript::Page),
    Members(directory::Members),
    Sessions(directory::Sessions),
    Delivered(mailbox::Delivery),
    Prompted {
        accepted: Accepted,
        start: Start,
    },
    Handed(mailbox::Handed),
    Context(directory::Context),
    Stopped(resume::StoppedSessions),
    Resumed(resume::Resumed),
    Compact(Compaction),
    TrackedCompaction(TrackedCompaction),
    SessionsWithPlacement(directory::SessionsWithPlacement),
    /// The framed messages a hook gives its agent, already settled as
    /// delivered to the caller; `None` when none wait or the caller is not a
    /// provider in a terminal.
    Hook(Option<String>),
    /// What [`Operation::Submitted`] found; `None` when nothing was accepted
    /// under the key.
    Submitted(Option<Box<Submitted>>),
}

/// The state of a compaction request for the selected session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Compaction {
    pub session: TerminalId,
    pub state: CompactionState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CompactionState {
    Submitted,
    Queued,
    Unsupported,
    Unconfirmed(String),
    Completed,
    Failed(String),
}

/// The receipt identifies one command on the conversation that accepted it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackedCompaction {
    pub request: Option<uuid::Uuid>,
    pub compaction: Compaction,
}

/// Terminal evidence from the actor that dispatched the provider command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CompactionOutcome {
    Completed,
    Failed(String),
    Unconfirmed(String),
}

impl From<CompactionOutcome> for CompactionState {
    fn from(outcome: CompactionOutcome) -> Self {
        match outcome {
            CompactionOutcome::Completed => Self::Completed,
            CompactionOutcome::Failed(reason) => Self::Failed(reason),
            CompactionOutcome::Unconfirmed(reason) => Self::Unconfirmed(reason),
        }
    }
}

/// Already correlated to one accepted RunId by the provider adapter. A late
/// outcome must never be assigned to the agent's currently active run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Update {
    Started {
        provider_key: String,
    },
    Waiting,
    Resumed,
    /// Every version of cagents keeps this name and `result`'s: a daemon that
    /// can't read the rest still learns from them that the run ended.
    Finished {
        state: State,
        result: ResultSummary,
    },
}

/// Adapter-local evidence. Settlement freezes the result before a deferred
/// cancellation decision can arrive during a later prompt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProviderEvent {
    Started {
        key: String,
    },
    /// Only this frame's output belongs to the named run. Shared providers
    /// may interleave other clients' turns, history, or background work.
    Scope,
    Settled,
    Finished {
        outcome: crate::notifications::Kind,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What an earlier version reads and writes of a result stays as it was:
    /// the numbered protocol has no room for the new field, and a stored one
    /// without it is read by its paragraphs.
    #[test]
    fn a_result_says_what_its_last_message_was_only_where_that_travels() {
        let result = ResultSummary {
            text: "I read the script.\n\nDenied. It deletes your files.".into(),
            truncated: false,
            usage: Default::default(),
            diagnostic: None,
            last_bytes: Some("Denied. It deletes your files.".len()),
        };
        assert_eq!(
            result.last_message(),
            Some("Denied. It deletes your files.")
        );
        let stored = serde_json::to_value(&result).unwrap();
        assert_eq!(
            serde_json::from_value::<ResultSummary>(stored.clone()).unwrap(),
            result
        );
        let mut earlier = stored;
        earlier.as_object_mut().unwrap().remove("last_bytes");
        let read: ResultSummary = serde_json::from_value(earlier).unwrap();
        assert_eq!(read.last_message(), None, "it said more than one thing");
        let positional = postcard::to_allocvec(&result).unwrap();
        assert_eq!(
            positional,
            postcard::to_allocvec(&(&result.text, false, &result.usage, &result.diagnostic))
                .unwrap()
        );
        let read: ResultSummary = postcard::from_bytes(&positional).unwrap();
        assert_eq!(
            (read.text.as_str(), read.last_bytes),
            (result.text.as_str(), None)
        );

        let only = |text: &str, truncated, last_bytes| ResultSummary {
            text: text.into(),
            truncated,
            last_bytes,
            ..result.clone()
        };
        assert_eq!(
            only("Allowed.", false, None).last_message(),
            Some("Allowed.")
        );
        assert_eq!(only("Allowed.", true, Some(8)).last_message(), None);
        // A count that fits nothing in the text says nothing.
        assert_eq!(only("Allowed.", false, Some(9)).last_message(), None);
        assert_eq!(only("\u{e9}", false, Some(1)).last_message(), None);
    }

    #[test]
    fn one_key_from_any_session_shares_its_tail() {
        let (first, second) = (TerminalId::new(), TerminalId::new());
        assert_eq!(first.to_string().len(), OWNER_RUN_SESSION_LEN);
        for key in ["follow-up", "a:b", &"k".repeat(205), &"k".repeat(206)] {
            let tail = owner_run_tail_of(key);
            assert!(owner_run_key(first, key).len() <= 256);
            assert_eq!(owner_run_tail(&owner_run_key(first, key)), Some(&*tail));
            assert_eq!(owner_run_tail(&owner_run_key(second, key)), Some(&*tail));
        }
        assert_eq!(owner_run_tail_of(&"k".repeat(205)), "k".repeat(205));
        assert!(owner_run_tail_of(&"k".repeat(206)).starts_with("sha256:"));
        assert_eq!(owner_run_tail("follow-up"), None);
        assert_eq!(owner_run_tail(&format!("{OWNER_RUN_KEY}x:follow-up")), None);
    }

    #[test]
    fn browser_origin_appends_a_tag_and_projects_as_user_for_older_ipc_peers() {
        use crate::terminal_ipc::{
            CANDIDATE_LINE_PROTOCOL, PROTOCOL_VERSION, ServerMessage, ServerResponse, encoding_for,
        };

        let origins = [
            Origin::User,
            Origin::Child {
                parent: Lineage(TerminalId::new()),
            },
            Origin::Automation {
                id: uuid::Uuid::new_v4(),
            },
            Origin::Browser,
        ];
        for (tag, origin) in origins.iter().enumerate() {
            let encoded = encoding_for(PROTOCOL_VERSION, || postcard::to_stdvec(origin)).unwrap();
            assert_eq!(encoded[0], tag as u8);
            assert_eq!(&postcard::from_bytes::<Origin>(&encoded).unwrap(), origin);
        }
        let before_browser = encoding_for(BROWSER_ORIGIN_PROTOCOL - 1, || {
            postcard::to_stdvec(&Origin::Browser)
        })
        .unwrap();
        assert_eq!(before_browser, postcard::to_stdvec(&Origin::User).unwrap());
        let (browser, user, persisted) = encoding_for(CANDIDATE_LINE_PROTOCOL, || {
            let mut agent = Agent::fixture_placed_in(ChannelId::new());
            let closed = |agent| ServerMessage::Response {
                response: ServerResponse::Agent(Reply::Closed(agent)),
            };
            let user = postcard::to_stdvec(&closed(agent.clone())).unwrap();
            agent.origin = Origin::Browser;
            (
                postcard::to_stdvec(&closed(agent)).unwrap(),
                user,
                serde_json::to_string(&Origin::Browser).unwrap(),
            )
        });
        assert_eq!(browser, user);
        assert_eq!(
            serde_json::from_str::<Origin>(&persisted).unwrap(),
            Origin::Browser
        );
    }

    #[test]
    fn agent_labels_share_a_bounded_first_line_without_formatting_controls() {
        assert_eq!(
            agent_label(
                "reviewer",
                Some("Review the one-row cards\nDetailed instructions")
            ),
            "reviewer · Review the one-row cards"
        );
        assert_eq!(
            agent_label(
                "\u{202e}reviewer",
                Some(" \n Review\t the\u{7} cards \nMore")
            ),
            "reviewer · Review the cards"
        );
        assert_eq!(agent_label("reviewer", None), "reviewer");
        assert_eq!(agent_label("", Some("\u{202e}")), "an agent");
        // An unnamed agent, as `cagents agent spawn` without `--name` makes
        // one, goes by its task rather than "an agent · task".
        assert_eq!(
            agent_label(
                "",
                Some("Add a regression test for the refresh race.\nThen run it")
            ),
            "Add a regression test for the refresh race"
        );
        assert_eq!(
            agent_label_parts("\u{202e}", Some("Review the cards")),
            ("Review the cards".into(), None)
        );
        // A task that opens on a heading is named by what follows it.
        assert_eq!(
            agent_label(
                "",
                Some("# Task\n\nFix the token refresh race.\nThen run it")
            ),
            "Fix the token refresh race"
        );
        // One named for its task says it once, in the task's spelling.
        assert_eq!(
            agent_label("check-expiry-alerts", Some("Check expiry alerts")),
            "Check expiry alerts"
        );
        assert_eq!(
            agent_label("check-expiry", Some("Check expiry alerts")),
            "check-expiry · Check expiry alerts"
        );
        // A task whose words would be any other agent's leaves the name alone.
        assert_eq!(
            agent_label("gate-47", Some("Read first: /srv/briefs/gate.md")),
            "gate-47"
        );
        assert_eq!(
            agent_label(
                "gate-47",
                Some("You review pull requests for the editor. Review the paging change")
            ),
            "gate-47 · Review the paging change"
        );
        assert_eq!(agent_label("scout", Some("continue")), "scout · continue");
        let label = agent_label(&"界".repeat(100), Some(&"界".repeat(300)));
        // Bounded, with no ellipsis: where it shows, what has no room fades.
        assert_eq!(label.chars().count(), 60 + 3 + 80);
        assert!(!label.contains('…'));
        assert!(!label.chars().any(char::is_control));
    }

    #[test]
    fn a_conversations_own_title_replaces_the_words_of_its_task() {
        let given = Some("Landing of pull request 12");
        for (name, label, conversation, title) in [
            (
                Some("gate-47"),
                "gate-47 · Check the lane",
                given,
                "gate-47 · Landing of pull request 12",
            ),
            (
                Some("gate-47"),
                "gate-47",
                given,
                "gate-47 · Landing of pull request 12",
            ),
            (None, "Check the lane", given, "Landing of pull request 12"),
            (
                Some("check-lane"),
                "Check lane",
                given,
                "check-lane · Landing of pull request 12",
            ),
            // Nothing yet, or nothing that tells it from another agent.
            (
                Some("gate-47"),
                "gate-47 · Check the lane",
                None,
                "gate-47 · Check the lane",
            ),
            (None, "Check the lane", Some(" "), "Check the lane"),
            (Some("gate-47"), "gate-47", Some("gate-47"), "gate-47"),
            (
                Some("gate-47"),
                "gate-47",
                Some("gate-47 · Read first: /srv/brief.md"),
                "gate-47",
            ),
            (
                None,
                "Check the lane",
                Some("You review pull requests"),
                "Check the lane",
            ),
            // Saved with its name already.
            (
                Some("gate-47"),
                "gate-47 · Check the lane",
                Some("gate-47 · Landing of pull request 12"),
                "gate-47 · Landing of pull request 12",
            ),
            // A saved command and what it runs on are no words of a prompt.
            (None, "Read PR · PR #12", given, "Read PR · PR #12"),
            (
                Some("gate-47"),
                "Read PR · PR #12",
                given,
                "Read PR · PR #12",
            ),
        ] {
            assert_eq!(
                agent_title(name, label, conversation),
                title,
                "{name:?} {label:?}"
            );
        }
    }

    #[test]
    fn a_task_is_named_as_its_conversation_is() {
        for (task, line) in [
            ("Fix the race\nThen test", Some("Fix the race")),
            (
                "## Fix the refresh race\nDetails",
                Some("Fix the refresh race"),
            ),
            (
                "# Task\n\nFix the token refresh race.",
                Some("Fix the token refresh race"),
            ),
            (
                "**Instructions:**\n- **Fix the race**",
                Some("Fix the race"),
            ),
            ("Steps:\n1. Fix the race\n2. Test it", Some("Fix the race")),
            ("Task: fix the race", Some("Fix the race")),
            ("**Task:**", Some("Task")),
            ("```rust\n```", None),
            ("Instructions:", Some("Instructions")),
            ("```\nlet x = 1;\n```\nFix the race", Some("Fix the race")),
            (
                "---\n# Context\n## Goal\nShip it today",
                Some("Ship it today"),
            ),
            ("# Port the parser to C#", Some("Port the parser to C#")),
            // With no line a title would take, the first line with words.
            ("# Task\n", Some("Task")),
            ("Refactor", Some("Refactor")),
            (
                "# 修复登录刷新竞态问题\n请运行测试",
                Some("修复登录刷新竞态问题"),
            ),
            ("#5838", Some("#5838")),
            ("", None),
            ("#\n\n```\n**\n", None),
        ] {
            assert_eq!(request_title(task).as_deref(), line, "{task:?}");
        }
        // The first of two tasks.
        assert_eq!(
            request_title("Review the one-row cards\nCheck the narrow layout too").as_deref(),
            Some("Review the one-row cards")
        );
    }

    #[test]
    fn waiting_is_observable_without_settling_the_run() {
        assert!(State::Waiting.wait_ready());
        assert!(!State::Waiting.is_terminal());
        assert!(!State::Accepted.wait_ready());
        assert!(!State::Running.wait_ready());
        assert!(State::Interrupted.is_terminal());
    }

    #[test]
    fn a_diagnostic_says_how_its_provider_ended() {
        use std::os::unix::process::ExitStatusExt;
        let exit = |raw| ProviderExit::of(std::process::ExitStatus::from_raw(raw));
        assert_eq!(exit(0), None);
        for (raw, expected, words) in [
            (3 << 8, ProviderExit::Status(3), "exit 3"),
            (9, ProviderExit::Signal(9), "signal 9"),
        ] {
            assert_eq!(exit(raw), Some(expected));
            assert_eq!(expected.to_string(), words);
            let diagnostic = format!("{}. And more", expected.diagnostic());
            assert_eq!(ProviderExit::said_in(&diagnostic), Some(expected));
        }
        assert_eq!(ProviderExit::said_in("You've hit your limit"), None);
    }

    #[test]
    fn bounded_results_preserve_utf8_and_report_truncation() {
        let mut result = ResultSummary {
            text: "€".repeat(MAX_RESULT_BYTES / 3 + 1),
            diagnostic: Some("é".repeat(MAX_DIAGNOSTIC_BYTES)),
            ..Default::default()
        };
        result.bound();
        assert!(result.truncated);
        assert!(result.text.len() <= MAX_RESULT_BYTES);
        assert!(result.text.ends_with('€'));
        assert_eq!(result.diagnostic.unwrap().len(), MAX_DIAGNOSTIC_BYTES);
    }

    fn spec() -> Spec {
        Spec {
            provider: Provider::Codex,
            account: None,
            target: Target {
                repository: "/repo".into(),
                directory: "/repo".into(),
                placement: None,
            },
            surface: Surface::Chat,
            model: Some("gpt-test".into()),
            permission_mode: None,
            reasoning_effort: Some("low".into()),
        }
    }

    #[test]
    fn typed_agent_placement_reads_legacy_channels_and_roundtrips_worktree_wire() {
        let channel = ChannelId::new();
        let mut spec = spec();
        spec.target.placement = Some(Placement::Channel(channel));
        let agent = Agent {
            name: None,
            id: AgentId::new(),
            origin: Origin::User,
            spec,
            placement: Placement::Channel(channel),
            session: None,
            console: None,
            created_ms: 0,
            closed: false,
        };
        let mut legacy = serde_json::to_value(&agent).unwrap();
        legacy.as_object_mut().unwrap().remove("placement");
        legacy["channel"] = serde_json::to_value(channel).unwrap();
        legacy["spec"]["target"]
            .as_object_mut()
            .unwrap()
            .remove("placement");
        legacy["spec"]["target"]["channel"] = serde_json::to_value(channel).unwrap();
        assert_eq!(serde_json::from_value::<Agent>(legacy).unwrap(), agent);
        let mut worktree = agent;
        worktree.placement = Placement::Worktree {
            repository: "/repo".into(),
            path: "/repo/tree".into(),
        };
        worktree.spec.target.placement = Some(worktree.placement.clone());
        assert!(worktree.channel().is_none());
        assert!(worktree.spec.target.channel().is_none());
        let bytes = postcard::to_allocvec(&worktree).unwrap();
        assert_eq!(postcard::from_bytes::<Agent>(&bytes).unwrap(), worktree);
        assert_eq!(
            serde_json::from_value::<Agent>(serde_json::to_value(&worktree).unwrap()).unwrap(),
            worktree
        );
        let mut target = worktree.spec.target;
        target.placement = None;
        let mut legacy = serde_json::to_value(&target).unwrap();
        legacy.as_object_mut().unwrap().remove("placement");
        legacy["channel"] = serde_json::Value::Null;
        assert_eq!(serde_json::from_value::<Target>(legacy).unwrap(), target);
    }

    #[test]
    fn named_requests_roundtrip_wire_and_followups_cannot_rename_agents() {
        let mut request = Submit {
            name: Some("reviewer".into()),
            destination: Destination::New(spec()),
            prompt: "Review this".into(),
            idempotency_key: "review".into(),
        };
        request.validate().unwrap();
        let decoded: Submit =
            postcard::from_bytes(&postcard::to_allocvec(&request).unwrap()).unwrap();
        assert_eq!(decoded, request);
        request.destination = Destination::Existing(AgentId::new());
        assert!(request.validate().unwrap_err().contains("Only a new agent"));
        request.name = None;
        request.validate().unwrap();
    }

    #[test]
    fn a_saved_conversation_names_its_account_and_only_one_plain_argument() {
        let saved = |account, conversation: &str, transcript: &str| Submit {
            name: None,
            destination: Destination::Saved(
                Spec { account, ..spec() },
                Saved {
                    conversation: conversation.into(),
                    transcript: transcript.into(),
                    title: None,
                },
            ),
            prompt: "Go on".into(),
            idempotency_key: "resume".into(),
        };
        let account = Some(crate::account::Account::system(spec().provider).id());
        let id = "f0e49307-af96-4edd-b23f-60b185fe4fea";
        let request = saved(account.clone(), id, "/history/one.jsonl");
        request.validate().unwrap();
        let decoded: Submit =
            postcard::from_bytes(&postcard::to_allocvec(&request).unwrap()).unwrap();
        assert_eq!(decoded, request);
        for refused in [
            saved(None, id, "/history/one.jsonl"),
            saved(account.clone(), "", "/history/one.jsonl"),
            saved(account.clone(), "--dangerous", "/history/one.jsonl"),
            saved(account.clone(), "one two", "/history/one.jsonl"),
            saved(account, id, "history/one.jsonl"),
        ] {
            refused.validate().unwrap_err();
        }
    }

    #[test]
    fn each_provider_takes_only_its_own_permission_modes() {
        let request = |provider, mode: &str| Submit {
            name: None,
            destination: Destination::New(Spec {
                provider,
                permission_mode: Some(mode.into()),
                ..spec()
            }),
            prompt: "work".into(),
            idempotency_key: "key".into(),
        };
        for provider in Provider::ALL {
            for mode in provider
                .permission_modes()
                .iter()
                .chain(provider.permission_mode_aliases())
            {
                assert_eq!(
                    request(provider, mode).validate(),
                    Ok(()),
                    "{provider:?} {mode}"
                );
            }
            // An ACP agent's modes are named by what they mean, which is
            // also how the interface offers and the launch reads them.
            for meaning in provider
                .acp()
                .into_iter()
                .flat_map(|acp| acp.mode_meanings())
            {
                assert!(
                    provider.permission_modes().contains(&meaning),
                    "{provider:?} {meaning}"
                );
            }
        }
        // Muse's aliases are its terminal's names for its modes.
        assert!(
            Provider::Muse
                .acp()
                .unwrap()
                .modes
                .iter()
                .map(|(own, _)| *own)
                .eq(Provider::Muse.permission_mode_aliases().iter().copied())
        );
        // Antigravity's terminal names every mode its sessions have, so its
        // list is exactly its mode table's.
        assert!(
            Provider::Antigravity
                .acp()
                .unwrap()
                .mode_meanings()
                .eq(Provider::Antigravity.permission_modes().iter().copied())
        );
        // Muse's terminal spells approval its own way; main accepted those
        // names, and saved automations may still use them.
        for alias in ["never", "on-request", "untrusted"] {
            assert_eq!(request(Provider::Muse, alias).validate(), Ok(()));
        }
        // Antigravity's bypass is a switch of its launch, named by its
        // meaning (#7753).
        assert_eq!(
            request(Provider::Antigravity, "bypassPermissions").validate(),
            Ok(())
        );
        for (provider, foreign) in [
            (Provider::Antigravity, "never"),
            (Provider::Muse, "plan"),
            (Provider::Muse, "acceptEdits"),
            (Provider::Claude, "never"),
            (Provider::Codex, "plan"),
            (Provider::Omp, "acceptEdits"),
        ] {
            assert!(
                request(provider, foreign).validate().is_err(),
                "{provider:?} accepted {foreign}"
            );
        }
        assert_eq!(
            request(Provider::Antigravity, "never").validate(),
            Err("Antigravity has no permission mode \"never\"; choose default, acceptEdits, auto, plan or bypassPermissions".into())
        );
        // Codex's `on-failure` is still taken where it was saved, but no longer
        // named, as newer versions of Codex refuse it (#10147).
        assert_eq!(
            request(Provider::Codex, "on-failure/read-only").validate(),
            Ok(())
        );
        assert_eq!(
            request(Provider::Codex, "plan").validate(),
            Err("Codex has no permission mode \"plan\"; choose untrusted, on-request or never, each optionally followed by /read-only, /workspace-write or /danger-full-access".into())
        );
        // Muse's "Deny unmatched actions" has no terminal option, but is a
        // mode of its native conversation.
        assert_eq!(request(Provider::Muse, "dontAsk").validate(), Ok(()));
        assert_eq!(
            request(Provider::Muse, "plan").validate(),
            Err("Muse has no permission mode \"plan\"; choose manual, auto, dontAsk or bypassPermissions, or its terminal's untrusted, on-request or never".into())
        );
    }

    #[test]
    fn agents_start_only_with_providers_that_run_as_native_chat() {
        for provider in Provider::ALL {
            let request = Submit {
                name: None,
                destination: Destination::New(Spec { provider, ..spec() }),
                prompt: "work".into(),
                idempotency_key: "key".into(),
            };
            if provider.has_native_chat() {
                assert_eq!(request.validate(), Ok(()), "{provider:?}");
            } else {
                assert_eq!(
                    request.validate(),
                    Err(provider.native_chat_refusal()),
                    "{provider:?}"
                );
            }
        }
        assert!(Provider::Antigravity.has_native_chat());
        assert!(Provider::Muse.has_native_chat());
    }

    #[test]
    fn specs_saved_before_reasoning_effort_keep_the_provider_default() {
        let saved = serde_json::json!({
            "provider": "Codex",
            "account": null,
            "target": {"repository": "/repo", "directory": "/repo", "channel": null},
            "surface": "Chat",
            "model": "gpt-test",
            "permission_mode": null,
        });
        let saved: Spec = serde_json::from_value(saved).unwrap();
        assert_eq!(saved.reasoning_effort, None);
        let current = spec();
        let roundtrip: Spec =
            serde_json::from_value(serde_json::to_value(&current).unwrap()).unwrap();
        assert_eq!(roundtrip, current);
        let wire: Spec = postcard::from_bytes(&postcard::to_allocvec(&current).unwrap()).unwrap();
        assert_eq!(wire, current);
    }

    #[test]
    fn reasoning_effort_is_a_single_provider_word() {
        let submit = |effort: &str| Submit {
            name: None,
            destination: Destination::New(Spec {
                reasoning_effort: Some(effort.into()),
                ..spec()
            }),
            prompt: "work".into(),
            idempotency_key: "key".into(),
        };
        for effort in ["low", "xhigh", "future-effort", "max_2"] {
            assert_eq!(submit(effort).validate(), Ok(()), "{effort}");
        }
        for effort in [
            "",
            "-low",
            "--dangerously-skip-permissions",
            "low high",
            "\"low\"",
            "a=b",
            "\u{e9}",
        ] {
            assert!(submit(effort).validate().is_err(), "{effort:?}");
        }
        assert!(submit(&"x".repeat(65)).validate().is_err());
    }
}
