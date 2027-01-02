use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    ffi::{CStr, CString},
    mem::MaybeUninit,
    path::{Path, PathBuf},
    ptr,
};

use serde::{Deserialize, Serialize};
use url::Url;
use uuid::Uuid;

pub use cagents_ids::{
    AgentId, BootId, BrowserId, CardId, ChannelId, HostIncarnation, HostSessionId, MIN_ID_PREFIX,
    MessageId, OperationId, ProjectId, RunId, TerminalId, WorkspaceId, WorktreeId, id_prefix,
};

/// The kernel's identifier for the current boot, which changes on every boot.
pub fn current_boot_id() -> std::io::Result<BootId> {
    crate::daemon::read_boot_id()
}

/// Durable card existence. Closing and closed cards remain durable so an
/// interrupted close cannot resurrect a card.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Existence {
    Open,
    Closing { operation_id: OperationId },
    Closed { tombstone: Tombstone },
}

impl Existence {
    pub fn is_open(&self) -> bool {
        matches!(self, Self::Open)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tombstone {
    pub operation_id: Option<OperationId>,
    pub closed_at_unix_ms: i64,
    pub reason: Option<String>,
}

/// Volatile viewport placement. This is deliberately not written to durable
/// storage; column order, width, and focus are the persisted layout intent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Exposure {
    Visible,
    Prefetch,
    Offscreen,
}

/// A typed runtime failure which is safe to present and persist in diagnostics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeError {
    pub code: String,
    pub message: String,
}

/// Volatile resource state. It is orthogonal to existence and exposure: an
/// open offscreen card can be hot, hibernated, hydrating, or failed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Residency {
    Cold,
    Hydrating {
        epoch: u64,
    },
    Hot,
    Evicting {
        epoch: u64,
    },
    Hibernated,
    Failed {
        typed_error: RuntimeError,
        retryable: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CardState {
    pub id: CardId,
    pub generation: u64,
    pub title: String,
    pub width_fraction: f32,
    pub existence: Existence,
    pub kind: CardKind,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CardKind {
    Terminal(TerminalSession),
    Chat(crate::chat::Session),
    Browser(BrowserSession),
    PullRequests(PullRequestView),
    Repository(RepositoryView),
    /// The window's settings pane. Its content is the application's global
    /// settings, so the card itself carries no payload.
    Settings,
    /// The window's account usage pane. Like settings it shows global state
    /// and carries no payload.
    Accounts,
    /// Daemon-owned schedules and their durable execution history.
    Automations,
    /// The daemon's Work board of every worktree and branch in progress.
    Work,
}

impl CardKind {
    /// Whether the card is one of the window's singleton utility panes, which
    /// show application state rather than a session, file or page, so a
    /// window holds at most one of each and they never hibernate.
    pub fn is_utility(&self) -> bool {
        matches!(
            self,
            Self::Settings | Self::Accounts | Self::Automations | Self::Work
        )
    }

    /// Whether the card may be shown in another project's channel than the
    /// one it belongs to (#6630). A session keeps working in its own
    /// checkout, which its pane names, and a page belongs to no project; a
    /// repository or pull request view is of its project's files and work,
    /// so it stays among that project's channels.
    pub fn moves_across_projects(&self) -> bool {
        matches!(self, Self::Terminal(_) | Self::Chat(_) | Self::Browser(_))
    }

    /// The provider conversation the card has, by the provider's own ID, once
    /// that is known: a chat's, or that of the agent in a terminal.
    pub fn conversation(&self) -> Option<(crate::agent::Provider, String)> {
        match self {
            Self::Chat(session) => {
                Some((session.launch.provider, session.launch.session_id.clone()?))
            }
            Self::Terminal(session) => {
                let recipe = session.agent_resume_recipe()?;
                let provider = crate::agent::Provider::from_program(&recipe.program)?;
                let id = provider.resume_id(&recipe.arguments)?.to_owned();
                Some((provider, id))
            }
            _ => None,
        }
    }
}

/// An argv-based launch recipe. `program` is never interpreted by a shell and
/// every argument and environment entry remains a separate value.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchRecipe {
    pub program: String,
    pub arguments: Vec<String>,
    pub working_directory: PathBuf,
    pub environment: BTreeMap<String, String>,
    /// Removed after every inherited and explicit environment layer. Names only;
    /// selected accounts must survive daemon restarts without saving credentials.
    #[serde(default)]
    pub unset_environment: BTreeSet<String>,
}

impl LaunchRecipe {
    /// Whether both start one program the same way: everything that decides
    /// what runs, and as whom, as every version writes it.
    pub fn starts_the_same(&self, other: &Self) -> bool {
        // A field added here has to be decided on, too.
        let Self {
            program,
            arguments,
            working_directory,
            environment,
            unset_environment,
        } = self;
        *program == other.program
            && *arguments == other.arguments
            && *working_directory == other.working_directory
            && *environment == other.environment
            && *unset_environment == other.unset_environment
    }
}

/// Environment values can carry credentials, so diagnostics name each variable
/// without printing its value.
impl std::fmt::Debug for LaunchRecipe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LaunchRecipe")
            .field("program", &self.program)
            .field("arguments", &self.arguments)
            .field("working_directory", &self.working_directory)
            .field("environment", &RedactedEnvironment(&self.environment))
            .field("unset_environment", &self.unset_environment)
            .finish()
    }
}

struct RedactedEnvironment<'a>(&'a BTreeMap<String, String>);

impl std::fmt::Debug for RedactedEnvironment<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_map()
            .entries(self.0.keys().map(|name| (name, format_args!("<redacted>"))))
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum LoginShellError {
    #[error(
        "no usable login shell was found in the effective user's passwd entry, SHELL, or /bin/sh"
    )]
    Unavailable,
}

impl LaunchRecipe {
    /// With a PTY, a recognized shell without a command or script operand is an
    /// interactive launch. Unknown invocation forms stay active conservatively.
    pub fn is_interactive_shell(&self) -> bool {
        let Some(name) = std::path::Path::new(&self.program)
            .file_name()
            .and_then(|name| name.to_str())
        else {
            return false;
        };
        match name {
            "sh" | "bash" | "zsh" | "fish" | "dash" | "ash" | "ksh" | "ksh93" | "mksh"
            | "pdksh" | "yash" | "csh" | "tcsh" => {
                let mut arguments = self.arguments.iter();
                while let Some(argument) = arguments.next() {
                    match argument.as_str() {
                        "--" => return arguments.next().is_none(),
                        "--login" | "--interactive" | "--noprofile" | "--norc" | "--no-config"
                        | "--posix" => {}
                        "--rcfile" | "--init-file" | "-o" | "+o" | "-O" | "+O" => {
                            if arguments.next().is_none() {
                                return false;
                            }
                        }
                        option
                            if option.starts_with('-')
                                && !option.starts_with("--")
                                && option.len() > 1
                                && option[1..]
                                    .bytes()
                                    .all(|byte| byte.is_ascii_alphabetic() && byte != b'c') => {}
                        _ => return false,
                    }
                }
                true
            }
            "nu" => self.arguments.iter().all(|argument| {
                matches!(
                    argument.as_str(),
                    "-l" | "--login"
                        | "-i"
                        | "--interactive"
                        | "-n"
                        | "--no-config-file"
                        | "--no-std-lib"
                        | "--no-history"
                )
            }),
            "xonsh" => self.arguments.iter().all(|argument| {
                matches!(
                    argument.as_str(),
                    "-l" | "--login"
                        | "-i"
                        | "--interactive"
                        | "--no-rc"
                        | "--no-env"
                        | "--no-script-cache"
                        | "--timings"
                )
            }),
            "elvish" => self
                .arguments
                .iter()
                .all(|argument| argument.as_str() == "-norc"),
            "pwsh" => self.arguments.iter().all(|argument| {
                matches!(
                    argument.to_ascii_lowercase().as_str(),
                    "-l" | "-login"
                        | "-i"
                        | "-interactive"
                        | "-nologo"
                        | "-nol"
                        | "-noprofile"
                        | "-nop"
                        | "-noexit"
                        | "-noe"
                )
            }),
            _ => false,
        }
    }

    pub fn shell(working_directory: PathBuf) -> Result<Self, LoginShellError> {
        Ok(Self {
            program: login_shell()?,
            arguments: Vec::new(),
            working_directory,
            environment: BTreeMap::new(),
            unset_environment: BTreeSet::new(),
        })
    }

    #[cfg(any(feature = "host", feature = "ui"))]
    /// Remove what this launch must not pass on: its explicit removals, the
    /// equivalent policy for legacy managed homes, and any provider session's
    /// identity, which a recipe saved before it was withheld may still hold.
    pub fn withhold_environment(&self, environment: &mut BTreeMap<String, String>) {
        let names = crate::account::launch_credential_overrides(self);
        environment
            .retain(|name, _| !names.contains(name) && !crate::agent::is_session_variable(name));
    }
}

/// The shell a new terminal runs: the passwd entry's, else `SHELL`, else
/// `/bin/sh`.
pub(crate) fn login_shell() -> Result<String, LoginShellError> {
    choose_login_shell(
        passwd_shell(),
        std::env::var_os("SHELL").and_then(|shell| shell.into_string().ok()),
        is_valid_shell,
    )
}

fn choose_login_shell(
    passwd: Option<String>,
    environment: Option<String>,
    is_valid: impl Fn(&str) -> bool,
) -> Result<String, LoginShellError> {
    if let Some(shell) = passwd.filter(|shell| is_valid(shell)) {
        return Ok(shell);
    }
    if let Some(shell) = environment.filter(|shell| is_valid(shell)) {
        return Ok(shell);
    }
    if is_valid("/bin/sh") {
        return Ok("/bin/sh".to_owned());
    }
    Err(LoginShellError::Unavailable)
}

fn passwd_shell() -> Option<String> {
    const INITIAL_BUFFER_SIZE: usize = 1_024;
    const MAX_BUFFER_SIZE: usize = 1024 * 1024;

    // SAFETY: sysconf and geteuid have no pointer arguments or preconditions.
    let suggested = unsafe { libc::sysconf(libc::_SC_GETPW_R_SIZE_MAX) };
    let size = usize::try_from(suggested)
        .ok()
        .filter(|size| *size > 0)
        .unwrap_or(INITIAL_BUFFER_SIZE)
        .clamp(INITIAL_BUFFER_SIZE, MAX_BUFFER_SIZE);
    let mut buffer = vec![0_u8; size];

    loop {
        let mut entry = MaybeUninit::<libc::passwd>::zeroed();
        let mut result = ptr::null_mut();
        // SAFETY: entry and result are valid writable pointers, and buffer
        // describes exactly `buffer.len()` writable bytes for the call.
        let status = unsafe {
            libc::getpwuid_r(
                libc::geteuid(),
                entry.as_mut_ptr(),
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                &mut result,
            )
        };
        if status == libc::ERANGE && buffer.len() < MAX_BUFFER_SIZE {
            buffer.resize(buffer.len().saturating_mul(2).min(MAX_BUFFER_SIZE), 0);
            continue;
        }
        if status != 0 || result.is_null() {
            return None;
        }

        // SAFETY: a successful getpwuid_r initialized `result` and keeps every
        // pointed-to string alive in `buffer` until this function returns.
        let shell = unsafe { (*result).pw_shell };
        if shell.is_null() {
            return None;
        }
        // SAFETY: passwd string fields are NUL-terminated by getpwuid_r.
        return unsafe { CStr::from_ptr(shell) }
            .to_str()
            .ok()
            .map(str::to_owned);
    }
}

pub(crate) fn is_valid_shell(candidate: &str) -> bool {
    let path = Path::new(candidate);
    if candidate.is_empty() || !path.is_absolute() {
        return false;
    }
    fs_metadata_is_executable(path)
}

fn fs_metadata_is_executable(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    let Some(bytes) = path.to_str().map(str::as_bytes) else {
        return false;
    };
    let Ok(path) = CString::new(bytes) else {
        return false;
    };
    // SAFETY: path is a live NUL-terminated string. AT_EACCESS asks Linux to
    // check execute permission using the process's effective credentials.
    unsafe { libc::faccessat(libc::AT_FDCWD, path.as_ptr(), libc::X_OK, libc::AT_EACCESS) == 0 }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalExit {
    pub code: Option<i32>,
    /// The signal that ended the process, as the host describes it. The PTY
    /// layer reports a name rather than a portable number, and the name is
    /// what the card has to show.
    pub signal: Option<String>,
    pub occurred_at_unix_ms: i64,
}

/// A terminal whose pane closed while its daemon had not yet released it, as
/// when the daemon couldn't be reached. The pane is gone; the window keeps
/// asking, in the background, until the daemon releases the terminal or
/// proves it gone, so its output and processes are never left behind.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReleasingTerminal {
    /// The pane that closed.
    pub card: CardId,
    /// The terminal as its pane closed.
    pub source: TerminalSession,
    /// The daemon a running terminal was hosted on as its pane closed. `None`
    /// for a terminal that had already ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proof: Option<HostSessionProof>,
    /// What the close may release. `None` while it is not yet known whether
    /// another window shows the pane, which is decided once every view this
    /// window shows has been admitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authority: Option<crate::workspace_model::removal::TerminalCleanupAuthority>,
    /// The worker last seen hosting it, which may release a result the
    /// daemon kept after the window lost its connection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_worker: Option<crate::workspace_model::views::TerminalRemovalBasis>,
    /// The connection to it was lost, so the release may only prove it gone.
    #[serde(default)]
    pub probe_only: bool,
    /// The person chose to stop what it was running.
    #[serde(default)]
    pub allow_active: bool,
    /// Processes the person chose to leave running.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub leave: Vec<crate::upgrade::UnreadableProcess>,
    /// The device whose daemon hosts it, named as its pane closed, as the
    /// closed pane no longer says. `None` for the window's own device. Only
    /// that device's daemon is ever asked for the release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<crate::device::DeviceId>,
}

/// A pane closed before the views this window shows had answered, so before
/// it was known whether the registry lists it. Its removal is captured from
/// what the pane held as it closed, once they have.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeferredPaneRemoval {
    /// The pane as it closed.
    pub pane: crate::workspace_model::views::Pane,
    /// The operation its tombstone names, which its removal is published as.
    pub operation: OperationId,
}

/// The window's presentation of a chat whose pane closed. A pending close
/// names a daemon receipt; settled entries keep existing notice and shared
/// pane removal state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoppingChat {
    /// The conversation as its pane closed.
    pub session: crate::chat::Session,
    /// The card it closed from, which keeps its unsent text.
    pub card: CardId,
    /// What its pane was called, to name it if it can't be stopped.
    #[serde(default)]
    pub title: String,
    /// Receipt to read when the daemon accepted or may have accepted the stop.
    /// Without one the stop was never sent; a later window offers it again
    /// rather than send it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub close_receipt: Option<uuid::Uuid>,
    /// Why the daemon refused to stop it. `None` while its answer is still
    /// to come.
    #[serde(default)]
    pub refused: Option<String>,
    /// Whether the reader dismissed the notice of its refusal. The
    /// conversation still runs, so reopening it by any route still attaches
    /// to what runs it rather than starting it again. While the stop waits
    /// for its computer, whether the reader dismissed the notice of that
    /// wait; a refusal heard afterwards clears it.
    #[serde(default)]
    pub dismissed: bool,
    /// Whether the daemon said it stopped. It stays saved only until the
    /// closed pane a shared view put back has gone, which the next launch
    /// takes away without asking again; a pane that reopened the
    /// conversation does not wait for it.
    #[serde(default)]
    pub stopped: bool,
    /// The device whose daemon runs the conversation, when it isn't the
    /// window's primary. Its stop, receipt and outcome go to that device
    /// alone, even after the pane that named it is gone. Saves from before
    /// windows showed several devices have none: theirs ran on the primary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<crate::device::DeviceId>,
    /// Whether the reader kept the conversation running rather than wait
    /// for its computer, which was never asked to stop it. It is kept as a
    /// dismissed refusal, so that reopening it by any route attaches to
    /// what runs it, but `refused` then says only that and is never shown.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub kept_running: bool,
}

impl StoppingChat {
    /// The device whose daemon runs the conversation.
    pub fn device_key(&self) -> crate::device::DeviceKey {
        self.device.map_or(
            crate::device::DeviceKey::Primary,
            crate::device::DeviceKey::Device,
        )
    }

    /// What [`Self::device`] records for a conversation on `device`: nothing
    /// for the primary, so a window that shows one device saves what it
    /// always has.
    pub fn recorded_device(device: crate::device::DeviceKey) -> Option<crate::device::DeviceId> {
        match device {
            crate::device::DeviceKey::Primary => None,
            crate::device::DeviceKey::Device(id) => Some(id),
        }
    }
}

/// Close outcomes this window applied and still owes a daemon an
/// acknowledgement for, paired with the device that kept each receipt.
///
/// Primary receipts serialize as bare UUID strings so a window that shows
/// one device saves the exact JSON array it always has, and saves from
/// before devices were recorded read back as the primary.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PendingChatCloseAcknowledgements(BTreeMap<Uuid, Option<crate::device::DeviceId>>);

impl PendingChatCloseAcknowledgements {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn insert(&mut self, receipt: Uuid, device: crate::device::DeviceKey) {
        self.0
            .insert(receipt, StoppingChat::recorded_device(device));
    }

    pub fn remove(&mut self, receipt: &Uuid) -> Option<crate::device::DeviceKey> {
        self.0.remove(receipt).map(Self::device_key)
    }

    pub fn contains(&self, receipt: &Uuid) -> bool {
        self.0.contains_key(receipt)
    }

    pub fn device(&self, receipt: &Uuid) -> Option<crate::device::DeviceKey> {
        self.0.get(receipt).copied().map(Self::device_key)
    }

    pub fn iter(&self) -> impl Iterator<Item = (Uuid, crate::device::DeviceKey)> + '_ {
        self.0
            .iter()
            .map(|(&receipt, &device)| (receipt, Self::device_key(device)))
    }

    fn device_key(device: Option<crate::device::DeviceId>) -> crate::device::DeviceKey {
        device.map_or(
            crate::device::DeviceKey::Primary,
            crate::device::DeviceKey::Device,
        )
    }
}

impl FromIterator<(Uuid, crate::device::DeviceKey)> for PendingChatCloseAcknowledgements {
    fn from_iter<T: IntoIterator<Item = (Uuid, crate::device::DeviceKey)>>(iter: T) -> Self {
        let mut acknowledgements = Self::new();
        for (receipt, device) in iter {
            acknowledgements.insert(receipt, device);
        }
        acknowledgements
    }
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum SavedChatCloseAcknowledgement {
    Primary(Uuid),
    OnDevice {
        receipt: Uuid,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        device: Option<crate::device::DeviceId>,
    },
}

impl Serialize for PendingChatCloseAcknowledgements {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for (&receipt, &device) in &self.0 {
            let entry = match device {
                None => SavedChatCloseAcknowledgement::Primary(receipt),
                Some(device) => SavedChatCloseAcknowledgement::OnDevice {
                    receipt,
                    device: Some(device),
                },
            };
            seq.serialize_element(&entry)?;
        }
        seq.end()
    }
}

impl<'de> Deserialize<'de> for PendingChatCloseAcknowledgements {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let entries = Vec::<SavedChatCloseAcknowledgement>::deserialize(deserializer)?;
        let mut map = BTreeMap::new();
        for entry in entries {
            match entry {
                SavedChatCloseAcknowledgement::Primary(receipt) => {
                    map.insert(receipt, None);
                }
                SavedChatCloseAcknowledgement::OnDevice { receipt, device } => {
                    map.insert(receipt, device);
                }
            }
        }
        Ok(Self(map))
    }
}

/// What a chat had not sent when its card closed: the composer's text and
/// attachments, with any first message or follow-ups it was holding folded
/// in, and the messages its provider was still holding, which stopped with
/// it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeptChatDraft {
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub attachments: Vec<crate::chat::Attachment>,
    #[serde(default)]
    pub waiting: Vec<crate::chat::QueuedMessage>,
    /// Scope proved when recording an actor's final `waiting` queue. An
    /// ordinary saved queue can only follow its original closed pane.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmed_waiting: Option<Box<ConfirmedQueueSource>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restored_queue: Option<RestoredQueue>,
    /// Whether `text` is the message the chat was still sending as it
    /// closed, which the conversation may have received.
    #[serde(default)]
    pub sending: bool,
    /// While `sending`, what the reader had said last when `text` was sent,
    /// which tells a reopened conversation's message `text` from an earlier
    /// one.
    #[serde(default)]
    pub sent_after: SentAfter,
    /// When the chat became a terminal in place, its archived draft is
    /// linked to the exact terminal that took its place.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub returned_terminal: Option<TerminalId>,
    /// Messages the conversation may already have: see [`UnconfirmedMessage`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unconfirmed: Vec<UnconfirmedMessage>,
    /// Whether the window that closed the chat still holds attachments its
    /// device never received. What carries those to its next process says so,
    /// and storage never does.
    #[serde(skip)]
    pub unsent_attachments: bool,
    pub closed_at_unix_ms: i64,
}

/// A message sent whose outcome nobody confirmed. The conversation may have
/// it, so it is never put in the composer nor sent by itself: the window that
/// shows the conversation next says so, and asks its daemon what became of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnconfirmedMessage {
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<crate::chat::Attachment>,
    pub mode: crate::chat::PromptMode,
    #[serde(flatten)]
    pub sending: MessageSending,
    /// Whether none of the person's messages at hand when it was sent read the
    /// same, so that one the conversation shows later is this one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub distinct: bool,
    /// The earlier times it was sent, oldest first. Each may have arrived.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub earlier: Vec<MessageSending>,
}

/// One time a message was sent: the key it went under, and the daemon it
/// went to, once it did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageSending {
    pub key: crate::chat::DeliveryKey,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<DaemonRun>,
    /// Whether what it was sent to went down before the conversation showed
    /// it, so that nothing has it unless the conversation does.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub lost: bool,
}

pub type ExitedQueueKey = (TerminalId, [u8; 32]);

mod drafted_queue;
pub use drafted_queue::{DraftedQueue, QueueConversation, SavedDraftedQueue};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfirmedQueueSource {
    pub source: crate::chat::Session,
    pub account_scope: Option<[u8; 32]>,
    pub confirmed_session: Option<String>,
    /// Identity of the full receipt, even after removing already returned entries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<[u8; 32]>,
    /// The completed direct archive's original IDs, including entries that
    /// had already returned before the rest of the queue was kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direct_queue_ids: Option<Vec<String>>,
}

impl ConfirmedQueueSource {
    pub fn receipt_key(&self) -> Option<ExitedQueueKey> {
        self.fingerprint
            .map(|fingerprint| (self.source.id, fingerprint))
    }
}

/// The reader's latest message in a conversation as it was sent another,
/// which the conversation then shows that one after if it received it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SentAfter {
    /// None, or one that read differently, so a latest message reading the
    /// same is the one sent. Drafts kept before this was recorded say so.
    #[default]
    Different,
    /// One that read the same, with this transcript item id: only a later
    /// message can be the one sent.
    Same(String),
    /// None was in view, so no message can be told apart as the one sent.
    Unseen,
}

impl KeptChatDraft {
    /// Entries kept that only remember a returned queue; the oldest give way.
    /// What the reader wrote is let go only by age.
    pub const RECEIPT_LIMIT: usize = 32;
    /// How long a draft waits for its chat to reopen. Pasted images it
    /// names are kept as long.
    pub const RETENTION_MS: i64 = 30 * 24 * 60 * 60 * 1000;

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
            && self.attachments.is_empty()
            && self.waiting.is_empty()
            && self.unconfirmed.is_empty()
            && !self.unsent_attachments
    }

    /// Those of the person's messages that were still queued, less what another
    /// agent or cagents sent, which is kept too.
    pub fn persons_waiting(&self) -> impl Iterator<Item = &crate::chat::QueuedMessage> {
        self.waiting
            .iter()
            .filter(|message| !message.sent_by_others())
    }

    /// Whether any of it is the person's unsent work, for what is said and
    /// offered to them. [`Self::is_empty`] is about what is stored.
    pub fn holds_unsent_work(&self) -> bool {
        !self.text.is_empty()
            || !self.attachments.is_empty()
            || !self.unconfirmed.is_empty()
            || self.unsent_attachments
            || self.persons_waiting().next().is_some()
    }

    pub fn has_saved_data(&self) -> bool {
        !self.is_empty() || self.restored_queue.is_some()
    }

    /// A shared view may still list an origin pane while its exact retired
    /// queue or the record of returning it belongs to the saved workspace.
    pub fn keeps_queue_at_origin(&self) -> bool {
        self.confirmed_waiting.is_some() || (self.is_empty() && self.restored_queue.is_some())
    }

    /// Keeps every draft closed within [`Self::RETENTION_MS`] of
    /// `now_unix_ms`, and the newest [`Self::RECEIPT_LIMIT`] entries that only
    /// remember a returned queue.
    pub fn retain_recent(drafts: &mut HashMap<CardId, Self>, now_unix_ms: i64) {
        drafts.retain(|_, draft| {
            draft.has_saved_data()
                && now_unix_ms.saturating_sub(draft.closed_at_unix_ms) <= Self::RETENTION_MS
        });
        let mut receipts = drafts
            .iter()
            .filter(|(_, draft)| draft.is_empty())
            .map(|(card, draft)| (draft.closed_at_unix_ms, *card))
            .collect::<Vec<_>>();
        receipts.sort_unstable_by(|a, b| b.cmp(a));
        for (_, card) in receipts.into_iter().skip(Self::RECEIPT_LIMIT) {
            drafts.remove(&card);
        }
    }
}

/// A prompt written to a conversation and not yet sent when its window was
/// saved, because a turn was running, the account was out of usage or an
/// update held new turns. The window that shows the conversation next, on
/// whichever daemon then serves it, holds it as [`HeldFor`] says.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateHeldPrompt {
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<crate::chat::Attachment>,
    /// Where the conversation stood when it was held, which a window that
    /// may have sent it before closing reads it after. Kept as recorded:
    /// a later window cannot know whether an earlier one sent it since.
    /// Prompts saved before this was recorded, and those held while the
    /// conversation's latest messages were out of view, have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor: Option<HeldPromptAnchor>,
    #[serde(default, skip_serializing_if = "HeldFor::is_update")]
    pub held_for: HeldFor,
    /// Whether the window that saved it knew that none had sent it. One
    /// that sends a saved prompt first saves it as gone, so this holds for
    /// as long as it is saved. Without it, a prompt nothing tells of is
    /// left to the reader.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unsent: bool,
}

/// What a saved prompt waits for, which decides whether it goes by itself
/// once its conversation is back.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HeldFor {
    /// An update that held new turns, and stopped the running one itself.
    /// Prompts saved before the others were recorded say so.
    #[default]
    Update,
    /// The conversation's next turn, unless the reader stopped the last one.
    Turn,
    /// The reader, who sends it or takes it back.
    Reader,
    /// The reader, as the conversation may already have it: it stays until
    /// they send or remove it, whatever else they send.
    Check,
}

impl HeldFor {
    fn is_update(&self) -> bool {
        *self == Self::Update
    }
}

/// Where a conversation stood when a prompt was held in its window: the
/// reader's last message in it then, with the conversation it belongs to.
/// A copy of the prompt the conversation shows after that message, or its
/// provider holds, is the prompt already sent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldPromptAnchor {
    #[serde(flatten)]
    conversation: ProviderConversation,
    /// The transcript item id of the reader's last message, or none where
    /// the conversation had none and its beginning was in view.
    pub last_user: Option<String>,
}

impl HeldPromptAnchor {
    pub fn new(session: &crate::chat::Session, last_user: Option<String>) -> Option<Self> {
        Some(Self {
            conversation: ProviderConversation::of(session)?,
            last_user,
        })
    }

    pub fn matches_session(&self, session: &crate::chat::Session) -> bool {
        self.conversation.matches_session(session)
    }

    /// Whether `session` continues the same conversation, also on another
    /// account, which keeps it in a home of its own.
    pub fn matches_conversation(&self, session: &crate::chat::Session) -> bool {
        self.conversation.matches_conversation_id(session)
    }
}

/// A chat provider's queue as last saved, with the daemon that held it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedQueue {
    /// The daemon hosting the provider that listed `messages`. Only a
    /// conversation last connected through that daemon can have lost them
    /// with it; a queue an older build left behind names an earlier one.
    pub host: Option<HostSessionProof>,
    pub messages: Vec<crate::chat::QueuedMessage>,
    /// Whether closing a card stopped the provider that held `messages`, so
    /// that none holds them now, whichever daemon the conversation's
    /// reopened card connects through.
    #[serde(default)]
    pub stopped: bool,
    /// Which of `messages`, by ID, the reader had asked back when the answer
    /// was lost. A queue that ends without one of them doesn't settle it: the
    /// provider may have let go of it, and its text is nowhere else then.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub returning: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restored: Option<RestoredQueue>,
}

impl SavedQueue {
    pub fn is_empty(&self) -> bool {
        self.messages.is_empty() && self.restored.is_none()
    }

    /// Settles the messages against the queue their conversation ended with,
    /// which names, by ID, all it still held. What is left was asked back and
    /// isn't in it, so its text is nowhere else.
    pub fn settle(&mut self, named: impl Fn(&str) -> bool) {
        self.messages
            .retain(|message| self.returning.contains(&message.id) && !named(&message.id));
    }
}

/// Message IDs already reconciled with a stopped provider's draft. The
/// exit publication and resume reply can contain overlapping queues.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoredQueue {
    pub source: TerminalId,
    pub ids: Vec<String>,
}

impl RestoredQueue {
    pub fn remember(&mut self, id: &str) -> bool {
        // At most one bounded exit snapshot and one final queue reply.
        if self.ids.len() < 2 * crate::chat::QueuedMessage::LIMIT
            && !self.ids.iter().any(|seen| seen == id)
        {
            self.ids.push(id.to_owned());
            true
        } else {
            false
        }
    }

    pub fn contains(&self, id: &str) -> bool {
        self.ids.iter().any(|seen| seen == id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostSessionProof {
    pub host_session_id: HostSessionId,
    pub boot_id: BootId,
    pub host_incarnation: HostIncarnation,
}

impl HostSessionProof {
    pub fn is_complete(&self) -> bool {
        !self.host_session_id.as_str().is_empty()
            && !self.boot_id.as_str().is_empty()
            && !self.host_incarnation.as_str().is_empty()
    }
}

/// How many daemons, this one included, have taken over from each other since
/// this boot's first. Read from and written with the daemon's lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DaemonTurn(std::num::NonZeroU64);

impl DaemonTurn {
    pub const FIRST: Self = Self(std::num::NonZeroU64::MIN);

    /// The turn of the daemon that takes over from this one.
    #[must_use]
    pub fn next(self) -> Self {
        Self(self.0.saturating_add(1))
    }
}

impl std::fmt::Display for DaemonTurn {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(formatter)
    }
}

impl std::str::FromStr for DaemonTurn {
    type Err = std::num::ParseIntError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        value.parse().map(Self)
    }
}

/// One run of a daemon. Two runs that share a proof host the same sessions
/// under the same names. Only the same run still has what a daemon keeps in
/// memory alone: its counters, and what it would know had it arrived.
///
/// Never store or send this where a helper or a receipt compares a whole
/// [`HostSessionProof`]; the turn goes beside it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonRun {
    #[serde(flatten)]
    pub proof: HostSessionProof,
    /// `None` for a daemon that names no turn. Those take a new proof at every
    /// start, so the pair still tells their runs apart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<DaemonTurn>,
}

impl From<HostSessionProof> for DaemonRun {
    fn from(proof: HostSessionProof) -> Self {
        Self { proof, turn: None }
    }
}

/// Durable terminal continuity evidence. A row marked `Live` is only attached
/// as live after all three proof fields match the current host proof.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalContinuity {
    Live {
        host_session_id: HostSessionId,
        boot_id: BootId,
        host_incarnation: HostIncarnation,
    },
    DetachedSameBoot {
        host_session_id: HostSessionId,
        boot_id: BootId,
        host_incarnation: HostIncarnation,
    },
    RelaunchAvailable {
        recipe: LaunchRecipe,
        last_exit: Option<TerminalExit>,
    },
    Exited {
        last_exit: TerminalExit,
    },
    Failed {
        typed_error: RuntimeError,
        retryable: bool,
    },
}

impl TerminalContinuity {
    pub fn live_proof(&self) -> Option<HostSessionProof> {
        match self {
            Self::Live {
                host_session_id,
                boot_id,
                host_incarnation,
            }
            | Self::DetachedSameBoot {
                host_session_id,
                boot_id,
                host_incarnation,
            } => Some(HostSessionProof {
                host_session_id: host_session_id.clone(),
                boot_id: boot_id.clone(),
                host_incarnation: host_incarnation.clone(),
            }),
            Self::RelaunchAvailable { .. } | Self::Exited { .. } | Self::Failed { .. } => None,
        }
    }

    pub fn can_resume_live(&self, proof: &HostSessionProof) -> bool {
        if !proof.is_complete() {
            return false;
        }
        matches!(
            self,
            Self::Live {
                host_session_id,
                boot_id,
                host_incarnation,
            }
            | Self::DetachedSameBoot {
                host_session_id,
                boot_id,
                host_incarnation,
            } if host_session_id == &proof.host_session_id
                && boot_id == &proof.boot_id
                && host_incarnation == &proof.host_incarnation
        )
    }
}

/// Display-only wall time; ordering is exclusively the current worker sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalOutputActivity {
    pub sequence: u64,
    pub last_output_at_unix_ms: i64,
}

#[path = "agent_recovery.rs"]
pub mod agent_recovery;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalSession {
    pub id: TerminalId,
    /// Native Codex listener provenance retained while this is its CLI view.
    #[serde(default)]
    pub owned_codex_listener: Option<crate::chat::OwnedCodexListener>,
    /// Stable provenance across replacement daemon incarnations. Unlike the
    /// current terminal ID, this remains unchanged through repeated recovery.
    #[serde(default)]
    pub recovery_origin: Option<TerminalId>,
    /// The exact session this one replaces. The daemon offers this session
    /// that one's lineage, and with it the agents it owns, when it first
    /// starts; `recovery_origin` names only the root of the chain.
    #[serde(default)]
    pub predecessor: Option<TerminalId>,
    pub launch: LaunchRecipe,
    pub transcript_path: Option<PathBuf>,
    pub resume_hint: Option<String>,
    pub continuity: TerminalContinuity,
}

impl TerminalSession {
    /// Whether `other` names this same terminal: its ID, launch, lineage and
    /// Codex listener. What the terminal reports about itself while it runs
    /// (the conversation it would resume, its transcript) and how it
    /// continues are observations a window can miss, not identity.
    pub fn same_terminal(&self, other: &Self) -> bool {
        // Exhaustive, so a new field has to choose a side.
        let Self {
            id,
            owned_codex_listener,
            recovery_origin,
            predecessor,
            launch,
            transcript_path: _,
            resume_hint: _,
            continuity: _,
        } = self;
        *id == other.id
            && *owned_codex_listener == other.owned_codex_listener
            && *recovery_origin == other.recovery_origin
            && *predecessor == other.predecessor
            && launch.starts_the_same(&other.launch)
    }

    /// Whether both name one terminal as one service had it. A holder and a
    /// service of another version may each know something of a terminal that
    /// the other leaves out when it repeats it.
    pub fn same_ownership(&self, other: &Self) -> bool {
        self.same_terminal(other) && self.continuity.live_proof() == other.continuity.live_proof()
    }

    pub fn owns_codex_listener(&self) -> bool {
        crate::agent::Provider::from_program(&self.launch.program)
            == Some(crate::agent::Provider::Codex)
            && self
                .owned_codex_listener
                .as_ref()
                .is_some_and(|owned| owned.matches(self.id, &self.launch))
    }

    /// An exact saved agent identity, never a newest-session guess.
    pub fn agent_resume_recipe(&self) -> Option<LaunchRecipe> {
        if let Some(hint) = self.resume_hint.as_deref() {
            if let Some(recipe) = agent_recovery::recipe_from_hint(hint) {
                return Some(recipe);
            }
            // Current recognition-only evidence withholds exact identity:
            // the original argv may still name a conversation since cleared.
            if agent_recovery::withholds_original_resume(hint) {
                return None;
            }
        }
        agent_recovery::resume_recipe(&self.launch)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptMetadata {
    pub path: PathBuf,
    pub byte_len: u64,
    pub durable_offset: u64,
    pub updated_at_unix_ms: i64,
    /// Fresh host evidence for the private transcript-location action. Saved
    /// metadata without this receipt is never authority to reveal a path.
    #[serde(default)]
    pub location: Option<TranscriptLocationReceipt>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptLocationReceipt {
    pub root_device: u64,
    pub root_inode: u64,
    pub file_device: u64,
    pub file_inode: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserRestoreFidelity {
    /// The in-memory live view is still attached. This value is never promised
    /// after process restart and is downgraded before persistence.
    ExactLive,
    HistoryAndScroll,
    UrlOnly,
}

/// How many history entries a browser card retains.
///
/// The whole history vector is re-serialized into `browser_restore.history_json`
/// on every navigation, so an uncapped history makes each single navigation cost
/// time proportional to the card's entire lifetime — on both the serializer and
/// the SQLite blob write. A few hundred entries is far more back-history than
/// any user traverses while keeping that per-navigation cost flat; older
/// entries are dropped from the front.
pub const BROWSER_HISTORY_LIMIT: usize = 256;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BrowserSession {
    pub id: BrowserId,
    pub current_url: Url,
    pub history: Vec<Url>,
    pub history_index: usize,
    pub scroll_x: f64,
    pub scroll_y: f64,
    pub fidelity: BrowserRestoreFidelity,
}

impl BrowserSession {
    /// The site the page is on, as its address names it without what may be
    /// private there, or [`Self::UNSITED`] on a page that has none.
    pub fn site(&self) -> &str {
        let url = &self.current_url;
        if !matches!(url.scheme(), "http" | "https") {
            return Self::UNSITED;
        }
        let site = &url[url::Position::BeforeHost..url::Position::AfterPort];
        site.strip_prefix("www.")
            .filter(|rest| rest.contains('.'))
            .unwrap_or(site)
    }

    /// What a page on no site is called.
    pub const UNSITED: &str = "Browser";

    /// Returns a descriptor that makes only restart-safe claims.
    pub fn durable_descriptor(&self) -> Self {
        let mut descriptor = self.clone();
        if matches!(self.fidelity, BrowserRestoreFidelity::UrlOnly) {
            descriptor.history = vec![descriptor.current_url.clone()];
            descriptor.history_index = 0;
            descriptor.scroll_x = 0.0;
            descriptor.scroll_y = 0.0;
            descriptor.fidelity = BrowserRestoreFidelity::UrlOnly;
            return descriptor;
        }

        if descriptor.history.is_empty() {
            descriptor.history.push(descriptor.current_url.clone());
            descriptor.history_index = 0;
        } else if descriptor.history_index >= descriptor.history.len() {
            descriptor.history_index = descriptor.history.len() - 1;
        }
        trim_browser_history(&mut descriptor.history, &mut descriptor.history_index);
        descriptor.fidelity = BrowserRestoreFidelity::HistoryAndScroll;
        descriptor
    }
}

/// Drops entries until the history fits [`BROWSER_HISTORY_LIMIT`], keeping
/// `index` pointed at the same entry it pointed at before.
///
/// The oldest entries go first. Only when the current entry is too close to
/// the start for that, as after going far back, do the newest forward entries
/// go instead. The current page is never dropped, and neither is the entry
/// before it, so a page that can go back still shows that it can.
pub fn trim_browser_history(history: &mut Vec<Url>, index: &mut usize) {
    let Some(excess) = history.len().checked_sub(BROWSER_HISTORY_LIMIT) else {
        return;
    };
    let older = excess.min(index.saturating_sub(1));
    history.drain(..older);
    *index -= older;
    history.truncate(BROWSER_HISTORY_LIMIT);
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestView {
    pub repository: PathBuf,
    pub selected_number: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_panel_width: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_panel_collapsed: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepositoryView {
    pub project: ProjectId,
    pub repository: PathBuf,
    pub worktree: PathBuf,
    /// A dedicated file editor, rooted at `worktree`, rather than a repository
    /// browser. The relative path survives restore without requiring a file list.
    #[serde(
        default,
        with = "crate::selected_file_path",
        skip_serializing_if = "Option::is_none"
    )]
    pub selected_file: Option<PathBuf>,
    /// The line of `selected_file` someone last asked the pane to show, as
    /// `cagents pane open PATH:LINE` asks. A window shows it when it first
    /// sees the request; the person's own scrolling and navigation are not
    /// recorded here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reveal: Option<LineReveal>,
}

/// A request that an editor pane show a line. Each request has its own
/// `request`, so asking again for the line the pane was last asked for shows
/// it again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LineReveal {
    /// Counted from 1.
    pub line: u32,
    pub request: uuid::Uuid,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectState {
    pub id: ProjectId,
    pub generation: u64,
    pub name: String,
    pub repository: PathBuf,
    #[serde(default)]
    pub kind: ProjectKind,
    pub existence: Existence,
}

/// A folder keeps its identity when Git metadata appears or disappears later.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProjectKind {
    #[default]
    Git,
    Folder,
}

impl ProjectKind {
    /// The kind of an open project once it is opened again as `kind`. A folder
    /// becomes a Git project in place, unless the `.git` inside it is a project
    /// of its own; a Git project never goes back, whatever a client that has
    /// not heard of the change says.
    pub fn opened_again(self, kind: Self, own_git_open: bool) -> Self {
        if kind == Self::Git && !own_git_open {
            Self::Git
        } else {
            self
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeState {
    pub id: WorktreeId,
    pub project_id: ProjectId,
    pub generation: u64,
    pub path: PathBuf,
    pub branch: Option<String>,
    pub existence: Existence,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectChannel {
    pub id: ChannelId,
    pub project_id: ProjectId,
    pub title: String,
    /// Saved with an agent's name as the person's, the only given name an
    /// older build reads, beside a mark it ignores that restores the agent's.
    #[serde(flatten, with = "saved_title_source")]
    pub title_source: ChannelTitleSource,
    /// The creation rank the shared registry assigned, mirrored here so the
    /// order survives a restart without a daemon round trip.
    ///
    /// A workspace serialized before the shared model existed has no rank, and
    /// zero is the right default for it: such a channel predates every ranked
    /// one, and ties keep their durable order, so the pre-existing channels stay
    /// in the order they were created in.
    #[serde(default)]
    pub ordinal: u32,
    /// The linked worktree the channel works in, mirrored from the shared
    /// registry's `ModelChannel::checkout`. `None` is the project's main
    /// checkout, as it is for every channel saved before channels had one,
    /// and is left out of the saved record so those records stay as they are.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkout: Option<PathBuf>,
    /// Whether the registry this window last reconciled against is known to
    /// hold this channel.
    ///
    /// This is what makes the registry's silence about a channel mean something.
    /// A channel the registry lacks and this window never shared is new to the
    /// registry, so it is published; a channel the registry lacks that this
    /// window did share was deleted somewhere else, so it retires. Without the
    /// flag the two cases are indistinguishable, and treating them alike either
    /// tombstones a diverged window's cards or never honours a deletion.
    ///
    /// A workspace serialized before the shared model existed has shared
    /// nothing, so `false` is both the default and the truth.
    #[serde(default)]
    pub shared: bool,
    pub cards: Vec<CardId>,
    pub focused: Option<CardId>,
}

/// Who named a channel, which decides who may name it again. Ordered by
/// rank: a person's name beats an agent's, which beats the names a channel's
/// conversation gives it. Legacy nonempty names and explicit renames remain
/// authoritative. Automatic names may refresh only with the current
/// conversation's shared-view proof.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
pub enum ChannelTitleSource {
    Prompt,
    Provider,
    /// The person's name.
    #[default]
    Manual,
    /// An agent's name (`ModelEdit::AgentRetitleChannel`), which only an
    /// agent changes and a person's name hides. Appended in
    /// [`AGENT_NAMES`]; an older client is sent it as `Manual`.
    ///
    /// [`AGENT_NAMES`]: crate::terminal_ipc::AGENT_NAMES
    Agent,
}

impl ChannelTitleSource {
    const fn rank(self) -> u8 {
        match self {
            Self::Prompt => 0,
            Self::Provider => 1,
            Self::Agent => 2,
            Self::Manual => 3,
        }
    }

    /// Whether someone gave the name, the person or an agent, rather than
    /// the channel's conversation.
    pub fn is_given(self) -> bool {
        matches!(self, Self::Manual | Self::Agent)
    }

    /// Refreshes from the same conversation only after its shared ownership has
    /// been checked. Legacy unproven suggestions retain the stricter upgrade rule.
    pub fn accepts_refresh(self, title: &str, suggested: Self) -> bool {
        !suggested.is_given() && (title.is_empty() || suggested >= self)
    }
}

impl Ord for ChannelTitleSource {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.rank().cmp(&other.rank())
    }
}

impl PartialOrd for ChannelTitleSource {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// As derived, except that a client from before [`AGENT_NAMES`] is sent an
/// agent's name as the person's, the only given name it knows.
///
/// [`AGENT_NAMES`]: crate::terminal_ipc::AGENT_NAMES
impl Serialize for ChannelTitleSource {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let source = match self {
            Self::Agent
                if crate::terminal_ipc::encoding_before(crate::terminal_ipc::AGENT_NAMES) =>
            {
                Self::Manual
            }
            source => *source,
        };
        let (index, name) = match source {
            Self::Prompt => (0, "Prompt"),
            Self::Provider => (1, "Provider"),
            Self::Manual => (2, "Manual"),
            Self::Agent => (3, "Agent"),
        };
        serializer.serialize_unit_variant("ChannelTitleSource", index, name)
    }
}

/// A window's saved channel keeps an agent's name as a name someone gave,
/// so a build from before [`ChannelTitleSource::Agent`] still opens the
/// workspace after a rollback, as the registry's own downgrade keeps it. The
/// `agent_named` mark, which such a build ignores, gives it back to the agent
/// here, so a channel republished from this record stays the agent's to name.
mod saved_title_source {
    use super::ChannelTitleSource;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Serialize, Deserialize)]
    struct Saved {
        #[serde(default)]
        title_source: ChannelTitleSource,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        agent_named: bool,
    }

    pub(super) fn serialize<S: Serializer>(
        source: &ChannelTitleSource,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let agent_named = *source == ChannelTitleSource::Agent;
        Saved {
            title_source: if agent_named {
                ChannelTitleSource::Manual
            } else {
                *source
            },
            agent_named,
        }
        .serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<ChannelTitleSource, D::Error> {
        let saved = Saved::deserialize(deserializer)?;
        Ok(
            if saved.agent_named && saved.title_source == ChannelTitleSource::Manual {
                ChannelTitleSource::Agent
            } else {
                saved.title_source
            },
        )
    }
}

/// Repair navigation references without deleting any durable card. First
/// ownership wins for malformed imports; empty channels remain usable scopes.
/// A title an earlier version cut from a prompt loses the ellipsis it was
/// cut with, as the shared model's copy does.
#[doc(hidden)]
pub fn normalize_project_channels(
    channels: &mut Vec<ProjectChannel>,
    active: &mut Option<ChannelId>,
    open_cards: &HashSet<CardId>,
) {
    let mut ids = HashSet::new();
    let mut owned = HashSet::new();
    channels.retain(|channel| ids.insert(channel.id));
    for channel in channels.iter_mut() {
        crate::workspace_model::tidy_channel_title(&mut channel.title, channel.title_source);
    }
    for channel in channels.iter_mut() {
        channel
            .cards
            .retain(|id| open_cards.contains(id) && owned.insert(*id));
        if !channel
            .focused
            .is_some_and(|id| channel.cards.contains(&id))
        {
            channel.focused = channel.cards.first().copied();
        }
    }
    if active.is_some_and(|id| !ids.contains(&id)) {
        *active = None;
    }
}

/// A stable navigation identity, independent of a window's focused pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WorkspaceDestination {
    Folder(ProjectId),
    Worktree(WorktreeId),
    Channel(ChannelId),
    /// A bot's place. Released versions read a stored history whole or not at
    /// all, so one is never stored.
    #[serde(skip)]
    Bot(uuid::Uuid),
}

/// Editor navigation belongs to a window, independently of a shared pane's recipe.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RepositoryNavigation {
    pub project: ProjectId,
    pub worktree: PathBuf,
    #[serde(with = "crate::selected_file_path")]
    pub selected_file: Option<PathBuf>,
    pub editor: Option<EditorNavigation>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct EditorPosition {
    pub line: usize,
    pub column: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct EditorNavigation {
    pub caret: EditorPosition,
    pub selection: Option<EditorPosition>,
    pub scroll_line: usize,
    pub scroll_vertical: f32,
    pub scroll_horizontal: f32,
}

/// A value shared between copies of the workspace until one of them changes
/// it.
///
/// The durable workspace is copied on write whenever the session writer still
/// holds the snapshot it was last handed, which is from every save until that
/// save's flush settles. Each card is behind one of these, so that copy shares
/// every card, and an edit through it copies only the card it changes.
#[derive(Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Shared<T>(std::sync::Arc<T>);

impl<T: std::fmt::Debug> std::fmt::Debug for Shared<T> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(formatter)
    }
}

impl<T> Shared<T> {
    pub fn new(value: T) -> Self {
        Self(std::sync::Arc::new(value))
    }

    /// Whether `self` and `other` are the same value, not merely equal ones.
    pub fn ptr_eq(this: &Self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&this.0, &other.0)
    }
}

impl<T> Clone for Shared<T> {
    fn clone(&self) -> Self {
        Self(std::sync::Arc::clone(&self.0))
    }
}

impl<T> std::ops::Deref for Shared<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T: Clone> std::ops::DerefMut for Shared<T> {
    /// Copies the value first if another workspace still shares it.
    fn deref_mut(&mut self) -> &mut T {
        std::sync::Arc::make_mut(&mut self.0)
    }
}

impl<T> From<T> for Shared<T> {
    fn from(value: T) -> Self {
        Self::new(value)
    }
}

/// Compares the values, even when both are the same one: a card holds
/// floating-point widths, so it need not equal itself.
impl<T: PartialEq> PartialEq for Shared<T> {
    fn eq(&self, other: &Self) -> bool {
        *self.0 == *other.0
    }
}

impl<T: PartialEq<T>> PartialEq<T> for Shared<T> {
    fn eq(&self, other: &T) -> bool {
        *self.0 == *other
    }
}

/// A workspace's cards, in order.
///
/// Reading a card, or copying the list, never copies a card: the list is
/// shared with the snapshot the session writer holds, card by card. Changing a
/// card through `get_mut`, `iter_mut` or indexing copies only that card, and
/// only while a snapshot still shares it. Moving a card moves it as it is.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Cards(
    crate::revision::Revisioned<Vec<Shared<CardState>>>,
    #[serde(skip)] CardStructure,
);

#[derive(Clone, Copy, PartialEq, Eq)]
enum UtilityKind {
    Settings,
    Accounts,
    Automations,
    Work,
}

impl UtilityKind {
    fn from_card_kind(kind: &CardKind) -> Option<Self> {
        match kind {
            CardKind::Settings => Some(Self::Settings),
            CardKind::Accounts => Some(Self::Accounts),
            CardKind::Automations => Some(Self::Automations),
            CardKind::Work => Some(Self::Work),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct CardIndexKey {
    id: CardId,
    open: bool,
    terminal: Option<TerminalId>,
    utility: Option<UtilityKind>,
}

impl From<&CardState> for CardIndexKey {
    fn from(card: &CardState) -> Self {
        Self {
            id: card.id,
            open: card.existence.is_open(),
            terminal: match &card.kind {
                CardKind::Terminal(session) => Some(session.id),
                _ => None,
            },
            utility: UtilityKind::from_card_kind(&card.kind),
        }
    }
}

/// A mutable borrow can escape its accessor. Compare the old index keys on
/// the next read or write, using the content revision if they changed. Bulk
/// borrows are resolved once; a per-card borrow needs a single comparison.
#[derive(Clone)]
enum CardStructure {
    Known(u64),
    Length {
        before: u64,
        len: usize,
    },
    One {
        before: u64,
        index: usize,
        key: CardIndexKey,
    },
    Many {
        before: u64,
        keys: std::sync::Arc<[CardIndexKey]>,
        resolved: std::sync::OnceLock<u64>,
    },
}

impl Default for CardStructure {
    fn default() -> Self {
        Self::Known(crate::revision::next_revision())
    }
}

impl PartialEq for Cards {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl std::fmt::Debug for Cards {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_list().entries(self.iter()).finish()
    }
}

impl Cards {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn revision(&self) -> u64 {
        crate::revision::Revisioned::revision(&self.0)
    }

    /// Revision of saved card order, identity, open state and terminal keys.
    /// Presentation and launch metadata still advance [`Self::revision`].
    pub fn structural_revision(&self) -> u64 {
        match &self.1 {
            CardStructure::Known(revision) => *revision,
            CardStructure::Length { before, len } => {
                if self.len() == *len {
                    *before
                } else {
                    self.revision()
                }
            }
            CardStructure::One { before, index, key } => {
                if CardIndexKey::from(&self[*index]) == *key {
                    *before
                } else {
                    self.revision()
                }
            }
            CardStructure::Many {
                before,
                keys,
                resolved,
            } => *resolved.get_or_init(|| {
                if self.iter().map(CardIndexKey::from).eq(keys.iter().copied()) {
                    *before
                } else {
                    self.revision()
                }
            }),
        }
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn iter(&self) -> CardsIter<'_> {
        CardsIter(self.0.iter())
    }

    /// Each card, copied only when it is written through. Passing one on as
    /// `&mut CardState` writes through it, so read first and write only the
    /// cards that change.
    pub fn iter_mut(&mut self) -> std::slice::IterMut<'_, Shared<CardState>> {
        self.1 = CardStructure::Many {
            before: self.structural_revision(),
            keys: self.iter().map(CardIndexKey::from).collect(),
            resolved: std::sync::OnceLock::new(),
        };
        self.0.iter_mut()
    }

    pub fn get(&self, index: usize) -> Option<&CardState> {
        self.0.get(index).map(|card| &**card)
    }

    /// The card at `index`, copied first if a snapshot still shares it.
    pub fn get_mut(&mut self, index: usize) -> Option<&mut CardState> {
        let key = CardIndexKey::from(self.get(index)?);
        self.1 = CardStructure::One {
            before: self.structural_revision(),
            index,
            key,
        };
        Some(&mut self.0[index])
    }

    /// The conversation each open chat card holds, by card.
    pub fn open_chats(&self) -> HashMap<CardId, &crate::chat::Session> {
        self.iter()
            .filter(|card| card.existence.is_open())
            .filter_map(|card| match &card.kind {
                CardKind::Chat(session) => Some((card.id, session)),
                _ => None,
            })
            .collect()
    }

    pub fn first(&self) -> Option<&CardState> {
        self.get(0)
    }

    pub fn last(&self) -> Option<&CardState> {
        self.0.last().map(|card| &**card)
    }

    pub fn push(&mut self, card: impl Into<Shared<CardState>>) {
        self.0.push(card.into());
        self.1 = CardStructure::Known(self.revision());
    }

    pub fn insert(&mut self, index: usize, card: impl Into<Shared<CardState>>) {
        self.0.insert(index, card.into());
        self.1 = CardStructure::Known(self.revision());
    }

    /// Replaces a card without copying the value held by other snapshots.
    pub fn replace(&mut self, index: usize, card: CardState) {
        let before = self.structural_revision();
        let keys_changed = CardIndexKey::from(&self[index]) != CardIndexKey::from(&card);
        self.0[index] = card.into();
        self.1 = CardStructure::Known(if keys_changed {
            self.revision()
        } else {
            before
        });
    }

    /// Takes the card out as it is, so that putting it back elsewhere copies
    /// nothing.
    pub fn remove(&mut self, index: usize) -> Shared<CardState> {
        let card = self.0.remove(index);
        self.1 = CardStructure::Known(self.revision());
        card
    }

    /// The cards `keep` accepts, in order, shared with these.
    pub fn filtered(&self, mut keep: impl FnMut(&CardState) -> bool) -> Self {
        let cards = self
            .0
            .iter()
            .filter(|card| keep(card))
            .cloned()
            .collect::<Vec<_>>();
        let structure = if cards.len() == self.len() {
            CardStructure::Known(self.structural_revision())
        } else {
            CardStructure::default()
        };
        Self(cards.into(), structure)
    }

    /// Puts the cards `order` names into the places those cards already hold,
    /// in the order it gives, and leaves every other card where it is. A card
    /// named twice keeps its first place in `order`.
    pub fn arrange_within(&mut self, order: &[CardId]) {
        let mut rank = HashMap::with_capacity(order.len());
        for (place, id) in order.iter().enumerate() {
            rank.entry(*id).or_insert(place);
        }
        let slots = self
            .0
            .iter()
            .enumerate()
            .filter(|(_, card)| rank.contains_key(&card.id))
            .map(|(slot, _)| slot)
            .collect::<Vec<_>>();
        let mut members = slots
            .iter()
            .map(|slot| self.0[*slot].clone())
            .collect::<Vec<_>>();
        members.sort_by_key(|card| rank[&card.id]);
        if slots
            .iter()
            .zip(&members)
            .any(|(&slot, card)| self[slot].id != card.id)
        {
            let entries = &mut *self.0;
            for (slot, card) in slots.into_iter().zip(members) {
                entries[slot] = card;
            }
            self.1 = CardStructure::Known(self.revision());
        }
    }

    pub fn retain(&mut self, mut keep: impl FnMut(&CardState) -> bool) {
        self.track_card_length();
        self.0.retain(|card| keep(card));
    }

    pub fn clear(&mut self) {
        if !self.is_empty() {
            self.0.clear();
            self.1 = CardStructure::Known(self.revision());
        }
    }

    pub fn swap(&mut self, a: usize, b: usize) {
        let before = self.structural_revision();
        self.0.swap(a, b);
        self.1 = CardStructure::Known(if a == b { before } else { self.revision() });
    }

    fn track_card_length(&mut self) {
        self.1 = CardStructure::Length {
            before: self.structural_revision(),
            len: self.len(),
        };
    }
}

#[cfg(any(test, feature = "test-support"))]
impl Cards {
    /// How many of these are the very cards `other` holds at the same place,
    /// shared rather than copied.
    pub fn shared_with(&self, other: &Self) -> usize {
        self.0
            .iter()
            .zip(&other.0)
            .filter(|(a, b)| Shared::ptr_eq(a, b))
            .count()
    }

    /// The cards both lists hold that these hold a copy of rather than the
    /// very card `other` holds, wherever each sits.
    pub fn copied_from(&self, other: &Self) -> Vec<CardId> {
        let theirs = other
            .0
            .iter()
            .map(|card| (card.id, card))
            .collect::<HashMap<_, _>>();
        self.0
            .iter()
            .filter(|card| {
                theirs
                    .get(&card.id)
                    .is_some_and(|their| !Shared::ptr_eq(card, their))
            })
            .map(|card| card.id)
            .collect()
    }
}

impl std::ops::Index<usize> for Cards {
    type Output = CardState;

    fn index(&self, index: usize) -> &CardState {
        &self.0[index]
    }
}

impl std::ops::IndexMut<usize> for Cards {
    /// Copies the card first if a snapshot still shares it.
    fn index_mut(&mut self, index: usize) -> &mut CardState {
        self.get_mut(index).expect("card index out of bounds")
    }
}

impl From<Vec<CardState>> for Cards {
    fn from(cards: Vec<CardState>) -> Self {
        cards.into_iter().collect()
    }
}

impl<const N: usize> From<[CardState; N]> for Cards {
    fn from(cards: [CardState; N]) -> Self {
        cards.into_iter().collect()
    }
}

impl FromIterator<CardState> for Cards {
    fn from_iter<I: IntoIterator<Item = CardState>>(cards: I) -> Self {
        Self(
            cards.into_iter().map(Shared::new).collect(),
            CardStructure::default(),
        )
    }
}

impl Extend<CardState> for Cards {
    fn extend<I: IntoIterator<Item = CardState>>(&mut self, cards: I) {
        self.track_card_length();
        self.0.extend(cards.into_iter().map(Shared::new));
    }
}

impl<'a> IntoIterator for &'a Cards {
    type Item = &'a CardState;
    type IntoIter = CardsIter<'a>;

    fn into_iter(self) -> CardsIter<'a> {
        self.iter()
    }
}

/// The cards of a [`Cards`], in order.
#[derive(Debug, Clone)]
pub struct CardsIter<'a>(std::slice::Iter<'a, Shared<CardState>>);

impl<'a> Iterator for CardsIter<'a> {
    type Item = &'a CardState;

    fn next(&mut self) -> Option<&'a CardState> {
        self.0.next().map(|card| &**card)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }

    fn nth(&mut self, n: usize) -> Option<&'a CardState> {
        self.0.nth(n).map(|card| &**card)
    }
}

impl DoubleEndedIterator for CardsIter<'_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        self.0.next_back().map(|card| &**card)
    }
}

impl ExactSizeIterator for CardsIter<'_> {}

impl std::iter::FusedIterator for CardsIter<'_> {}

impl<'a> IntoIterator for &'a mut Cards {
    type Item = &'a mut Shared<CardState>;
    type IntoIter = std::slice::IterMut<'a, Shared<CardState>>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter_mut()
    }
}

/// The model and effort a draft shows, kept with the window so it reopens on them.
/// `model: None` is the provider's default, chosen or never changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatDraftModel {
    /// The draft this was chosen in. A card whose conversation is replaced by
    /// another, even of the same provider, does not take this choice with it.
    pub session: TerminalId,
    pub provider: crate::agent::Provider,
    pub model: Option<String>,
    #[serde(default)]
    pub reasoning: Option<String>,
}

impl ChatDraftModel {
    /// Whether `session` is the unstarted draft this choice was made in.
    pub fn applies_to(&self, session: &crate::chat::Session) -> bool {
        session.is_unstarted()
            && session.id == self.session
            && session.launch.provider == self.provider
    }
}

/// What a person chose for a started chat's next message, kept with the window
/// so that the message still goes that way once the window opens again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatNextChoices {
    pub provider: crate::agent::Provider,
    /// The conversation it was chosen in, as its provider names it.
    pub conversation: String,
    /// The person's last message there when `settings` were saved, by its item
    /// ID. Absent where that wasn't in view.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
    /// The permission mode the chat had then. Absent where nothing told.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub over: Option<String>,
    /// The account the message takes the chat to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<ChatNextAccount>,
    /// Settings that the chat's agent wasn't there to take, in the order they
    /// are set.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub settings: Vec<ChatNextSetting>,
}

impl ChatNextChoices {
    /// Whether `session` is still the conversation it was chosen in.
    pub fn applies_to(&self, session: &crate::chat::Session) -> bool {
        session.launch.provider == self.provider
            && session.launch.session_id.as_ref() == Some(&self.conversation)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatNextAccount {
    pub account: crate::account::Account,
    /// What the person calls that account, which the window shows before it
    /// has read its accounts.
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatNextSetting {
    /// The command that sets it.
    pub command: crate::chat::Command,
    #[serde(default)]
    pub terms: ChatSettingTerms,
}

/// What a setting was chosen with.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ChatSettingTerms {
    #[default]
    Plain,
    /// New chats start in it too, once the agent takes it.
    Remember,
    /// Chosen as "Allow edits", so only where that changes nothing else about
    /// the permissions the chat comes back with.
    OnlyEdits,
    /// A model chosen before the chat's agent told its settings. What was saved
    /// of the effort can be wrong, so the agent's own stays, where the model
    /// offers it.
    KeepsEffort,
    /// An effort chosen before the agent told its settings, for the model the
    /// chat really has, where that offers it.
    KeepsModel,
}

/// The transcript position for a repeated prompt restored to an open composer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatDraftDelivery {
    pub anchor: String,
    #[serde(flatten)]
    conversation: ProviderConversation,
    draft_hash: [u8; 32],
}

impl ChatDraftDelivery {
    pub fn new(session: &crate::chat::Session, anchor: String, draft: &str) -> Option<Self> {
        Some(Self {
            anchor,
            conversation: ProviderConversation::of(session)?,
            draft_hash: Self::draft_hash(draft),
        })
    }

    pub fn matches_session(&self, session: &crate::chat::Session) -> bool {
        self.conversation.matches_session(session)
    }

    /// Keep the current spelling once an equivalent provider home is proved.
    /// Subsequent transcript updates can use the path equality fast path.
    pub fn rebind_session(&mut self, session: &crate::chat::Session) -> bool {
        self.conversation.rebind_session(session)
    }

    pub fn matches_draft(&self, text: &str) -> bool {
        Self::draft_hash(text) == self.draft_hash
    }

    fn draft_hash(text: &str) -> [u8; 32] {
        use sha2::{Digest, Sha256};
        Sha256::digest(text.as_bytes()).into()
    }
}

/// A provider conversation, as its own identity and where its provider
/// keeps it, which outlive the session that showed it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ProviderConversation {
    provider: crate::agent::Provider,
    provider_session: String,
    working_directory: PathBuf,
    provider_home: Option<PathBuf>,
}

impl ProviderConversation {
    fn of(session: &crate::chat::Session) -> Option<Self> {
        let launch = &session.launch;
        Some(Self {
            provider: launch.provider,
            provider_session: launch.session_id.clone()?,
            working_directory: launch.recipe.working_directory.clone(),
            provider_home: Self::provider_home(launch),
        })
    }

    fn matches_session(&self, session: &crate::chat::Session) -> bool {
        self.matches_conversation_id(session)
            && self.matches_home(Self::provider_home(&session.launch).as_deref())
    }

    fn rebind_session(&mut self, session: &crate::chat::Session) -> bool {
        if !self.matches_conversation_id(session) {
            return false;
        }
        let home = Self::provider_home(&session.launch);
        if !self.matches_home(home.as_deref()) {
            return false;
        }
        self.provider_home = home;
        true
    }

    fn matches_conversation_id(&self, session: &crate::chat::Session) -> bool {
        let launch = &session.launch;
        launch.provider == self.provider
            && launch.session_id.as_deref() == Some(self.provider_session.as_str())
            && launch.recipe.working_directory == self.working_directory
    }

    fn matches_home(&self, home: Option<&Path>) -> bool {
        let saved = self.provider_home.as_deref();
        saved == home
            || saved.zip(home).is_some_and(|(saved, current)| {
                saved
                    .canonicalize()
                    .ok()
                    .zip(current.canonicalize().ok())
                    .is_some_and(|(saved, current)| saved == current)
            })
    }

    fn provider_home(launch: &crate::chat::Launch) -> Option<PathBuf> {
        launch.provider.session_root(&launch.recipe).or_else(|| {
            let variable = crate::account::home_variable(launch.provider)?;
            let home = launch
                .recipe
                .environment
                .get(variable)
                .filter(|home| !home.is_empty())?;
            Some(launch.recipe.working_directory.join(home))
        })
    }
}

/// A provider-declined submission kept separately from an active composer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveredChatPrompt {
    pub text: String,
    pub attachments: Vec<crate::chat::Attachment>,
}

/// The exact Oh My Pi thread in a launch's provider storage namespace.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct RecoveredChatPromptScope {
    thread: String,
    working_directory: PathBuf,
    storage: [u8; 32],
}

impl RecoveredChatPromptScope {
    pub fn for_thread(session: &crate::chat::Session, thread: &str) -> Option<Self> {
        if session.launch.provider != crate::agent::Provider::Omp || thread.is_empty() {
            return None;
        }
        Some(Self {
            thread: thread.to_owned(),
            working_directory: session.launch.recipe.working_directory.clone(),
            storage: crate::agent::omp_prompt_namespace(&session.launch.recipe)?,
        })
    }

    pub fn thread(&self) -> &str {
        &self.thread
    }

    pub fn belongs_to(&self, session: &crate::chat::Session) -> bool {
        Self::for_thread(session, &self.thread).as_ref() == Some(self)
    }
}

/// Ordered, unsent submissions for one exact provider/account identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveredChatPrompts {
    pub owner: RecoveredChatPromptScope,
    pub prompts: Vec<RecoveredChatPrompt>,
}

/// A local History pane and any exact transition the person asked it to make.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SavedHistoryChat {
    Reading(TerminalId),
    Resuming { source: Box<crate::chat::Session> },
}

impl SavedHistoryChat {
    pub fn id(&self) -> TerminalId {
        match self {
            Self::Reading(id) => *id,
            Self::Resuming { source } => source.id,
        }
    }
}

/// What a window store saves of its chats, by navigation field, that can hold
/// something typed there and not sent. Each is a map or a list, empty when
/// nothing is.
pub const UNSENT_CHAT_FIELDS: [&str; 9] = [
    "chat_drafts",
    "chat_draft_attachments",
    "chat_waiting_messages",
    "chat_update_held",
    "chat_reader_held",
    "chat_unconfirmed",
    "recovered_chat_prompts",
    "kept_chat_drafts",
    "kept_chat_unconfirmed",
];

/// What a person typed in this window outside its chats and has not sent, so
/// that it comes back however the window went.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnsentText {
    /// Feedback, by the candidate it is on.
    #[serde(default)]
    pub feedback: BTreeMap<crate::candidates::CandidateId, crate::candidates::UnsentFeedback>,
    /// Comments sent to the agents of pull requests that didn't arrive, or
    /// that nobody has said did.
    #[serde(default)]
    pub comments: Vec<crate::candidates::SentComment>,
    /// The keys that chats were started under for comments on pull requests
    /// nobody was known to have made, by the pull request's address, the
    /// likeliest first. They are no text of the person's: the next comment
    /// goes to the same chat.
    #[serde(default)]
    pub comment_chats: BTreeMap<String, Vec<String>>,
    /// What saved commands were to run on and with, by the command.
    #[serde(default)]
    pub runs: BTreeMap<Uuid, crate::commands::UnsentRun>,
    /// Commit messages, by the checkout each was written for.
    #[serde(default)]
    pub commits: BTreeMap<PathBuf, UnsentCommit>,
    /// Commit messages typed in a device's files.
    #[serde(default)]
    pub device_commits: Vec<UnsentDeviceCommit>,
    /// Pull requests, one for each checkout and branch.
    #[serde(default)]
    pub pull_requests: Vec<UnsentPullRequest>,
    /// Edited messages of merges, one for each pull request.
    #[serde(default)]
    pub merges: Vec<UnsentMerge>,
    /// Answers begun to the questions agents ask in chats.
    #[serde(default)]
    pub answers: Vec<UnsentAnswer>,
    /// Automations and saved commands written in their forms.
    #[serde(default)]
    pub automations: Vec<crate::automations::UnsentAutomation>,
    #[serde(default)]
    pub commands: Vec<crate::commands::UnsentCommand>,
    /// What each bot did as the person last saved it or turned it on in this
    /// window, by its [`crate::automations::Automation::what_it_does`]. It is
    /// no text of the person's: turning such a bot on again asks nothing.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub agreed_bots: BTreeMap<Uuid, String>,
    /// The chat being written over the window, in no channel yet.
    #[serde(default)]
    pub chat: Option<UnsentChat>,
    /// The clipboard picture last put in such a chat, by its content's hash.
    /// It is no text of the person's: it only keeps the picture from being
    /// put in again.
    #[serde(default)]
    pub chat_picture: Option<String>,
    /// The messages being written in the boxes of the window's pages, by page.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub page_chats: BTreeMap<String, UnsentChat>,
}

impl UnsentText {
    pub fn is_empty(&self) -> bool {
        self.feedback.is_empty()
            && self.comments.is_empty()
            && self.runs.is_empty()
            && self.commits.is_empty()
            && self.device_commits.is_empty()
            && self.pull_requests.is_empty()
            && self.merges.is_empty()
            && self.answers.is_empty()
            && self.automations.is_empty()
            && self.commands.is_empty()
            && self.chat.is_none()
            && self.page_chats.is_empty()
    }
}

/// A new chat a person wrote over the window and has not sent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnsentChat {
    /// What it starts as: its provider, account, permissions and folder.
    pub session: crate::chat::Session,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub attachments: Vec<crate::chat::Attachment>,
}

/// A commit message a person wrote and has not committed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnsentCommit {
    pub message: String,
    #[serde(default)]
    pub amend: bool,
    /// The commit it was written to amend, once that was known.
    #[serde(default)]
    pub amends: Option<String>,
    /// The message Git prepared that it was edited from, which is not
    /// offered again.
    #[serde(default)]
    pub prepared: Option<String>,
}

/// A commit message a person typed in a device's files and has not committed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnsentDeviceCommit {
    /// The device it was typed for, or `None` for this computer.
    #[serde(default)]
    pub device: Option<String>,
    /// The folder that was open there, the only one it is put back in.
    pub directory: PathBuf,
    pub message: String,
}

/// An answer a person began to one field of an agent's question and has not
/// sent. A secret one is never kept.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnsentAnswer {
    pub chat: TerminalId,
    pub request: String,
    pub field: String,
    /// A digest of what was asked, the only question it is put back to.
    pub asked: String,
    pub values: Vec<String>,
    /// Which of `values` is the person's own words rather than a choice:
    /// those outlive a question that is never asked again.
    #[serde(default)]
    pub typed: Option<usize>,
    /// Whether it was sent and nothing said that it didn't arrive.
    #[serde(default)]
    pub sent: bool,
}

/// How a person edited the message of a merge that has not been made.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnsentMerge {
    pub pull_request: crate::github_identity::PullRequestKey,
    /// What GitHub would have had the commit say when it was edited. A part
    /// GitHub has changed since is shown as GitHub has it.
    pub suggested: cagents_repository::github::merging::MergeMessage,
    pub message: cagents_repository::github::merging::MergeMessage,
    /// Other edits of it, still offered, the next one last.
    #[serde(default)]
    pub earlier: Vec<MergeEdit>,
}

/// A merge's message as a person edited it from one GitHub suggested.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeEdit {
    pub suggested: cagents_repository::github::merging::MergeMessage,
    pub message: cagents_repository::github::merging::MergeMessage,
}

/// A pull request a person wrote and has not created.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnsentPullRequest {
    pub project: ProjectId,
    /// The checkout it was written for, or `None` for the whole project.
    #[serde(default)]
    pub worktree: Option<PathBuf>,
    /// The branch that was checked out there, the only one it is put back
    /// for. Empty when none was known.
    #[serde(default)]
    pub branch: String,
    pub base: String,
    pub head: String,
    pub title: String,
    pub body: String,
    #[serde(default)]
    pub draft: bool,
    /// The candidate it is opened from.
    #[serde(default)]
    pub candidate: Option<crate::candidates::CandidateId>,
    /// Whether it was sent and GitHub's answer isn't known, so it may exist.
    #[serde(default)]
    pub sent: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceState {
    pub schema_version: u32,
    pub id: WorkspaceId,
    pub generation: u64,
    /// The last change this window carries beside its database, places on
    /// screen aside, that was made before this was captured, which has them
    /// all. `None` in a window that carries none. Storage notes it with the
    /// save.
    #[serde(skip)]
    pub carried: Option<u64>,
    pub existence: Existence,
    pub cards: Cards,
    pub focused: Option<CardId>,
    #[serde(default)]
    pub active_worktree: Option<PathBuf>,
    #[serde(default)]
    pub worktree_focus: HashMap<PathBuf, CardId>,
    #[serde(default)]
    pub project_order: Vec<ProjectId>,
    /// A workspace serialized before the project-level container was renamed
    /// spells these `threads` and `active_thread`; the aliases are what let
    /// such a payload restore its channels instead of defaulting them away.
    #[serde(default, alias = "threads")]
    pub channels: Vec<ProjectChannel>,
    #[serde(default, alias = "active_thread")]
    pub active_channel: Option<ChannelId>,
    /// Explicit workspace filing, independent of a card's launch directory.
    ///
    /// Adoption records the chosen workspace without rewriting launch recipes.
    /// Cloning and reopening preserve that ownership, including editors whose
    /// descriptor points into a nested directory, so startup projection keeps
    /// them in the workspace where they were opened.
    #[serde(default)]
    pub card_scopes: crate::revision::Revisioned<HashMap<CardId, PathBuf>>,
    /// Unsent native-chat composer text, keyed by the card that owns it.
    #[serde(default)]
    pub chat_drafts: HashMap<CardId, String>,
    #[serde(default)]
    pub chat_draft_attachments: HashMap<CardId, Vec<crate::chat::Attachment>>,
    /// Delivery checks that still apply to the saved open composers.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub chat_draft_deliveries: HashMap<CardId, ChatDraftDelivery>,
    /// Saved open composers holding a message that was being sent, which its
    /// conversation may have, with what the reader had said last by then.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub chat_drafts_sending: HashMap<CardId, SentAfter>,
    /// The model and effort each unstarted chat's draft shows, keyed by its card.
    #[serde(default)]
    pub chat_draft_models: HashMap<CardId, ChatDraftModel>,
    /// What was chosen for each started chat's next message, keyed by its
    /// card.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub chat_next_choices: HashMap<CardId, ChatNextChoices>,
    /// The messages each chat's provider held in its queue when this was
    /// saved. A provider that does not come back takes its queue with it, so
    /// a reopened conversation returns these to its composer, unsent.
    #[serde(default)]
    pub chat_waiting_messages: HashMap<CardId, SavedQueue>,
    /// Prompts a confirmed update held, in the order they were written,
    /// keyed by the chat's card: see [`UpdateHeldPrompt`].
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub chat_update_held: HashMap<CardId, Vec<UpdateHeldPrompt>>,
    /// Messages each chat may already have, in the order they were written:
    /// see [`UnconfirmedMessage`].
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub chat_unconfirmed: HashMap<CardId, Vec<UnconfirmedMessage>>,
    /// Provider-declined prompts outlive a runtime and its pane allocation.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recovered_chat_prompts: Vec<RecoveredChatPrompts>,
    /// What chats closed in this window had not sent, keyed by the closed
    /// card, so reopening the conversation brings it back to the composer.
    #[serde(default)]
    pub kept_chat_drafts: HashMap<CardId, KeptChatDraft>,
    /// What was typed outside the chats and not sent: see [`UnsentText`].
    #[serde(default, skip_serializing_if = "UnsentText::is_empty")]
    pub unsent_text: UnsentText,
    /// Complete final queues recovered from exact historical panes. A new
    /// checkpoint names its recipient until the writer has saved its draft.
    #[serde(skip)]
    pub returned_chat_queues: BTreeMap<CardId, BTreeMap<ExitedQueueKey, Option<CardId>>>,
    /// Which messages actually reached each saved composer. Only the window
    /// store can attest that the recipient was saved with them.
    #[serde(skip)]
    pub drafted_chat_queues: std::sync::Arc<HashMap<CardId, DraftedQueue>>,
    /// Chats closed in this window that the daemon has not yet said were
    /// stopped, or refused to stop, oldest first.
    #[serde(default)]
    pub stopping_chats: Vec<StoppingChat>,
    /// What this window shows of devices other than its primary, by device.
    /// Their channels and panes are kept apart from [`Self::channels`] and
    /// [`Self::cards`], so nothing that reconciles, sweeps or retires the
    /// primary's ever sees them. A window that shows one device holds none.
    ///
    /// An older build ignores them but leaves them stored: a window it saves
    /// keeps the layouts of the last build that understood them, and they
    /// return, possibly stale, once a newer build opens the window again.
    /// Whatever restores them against the devices' daemons has to reconcile
    /// that rather than trust them.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub device_layouts: BTreeMap<crate::device::DeviceId, DeviceLayout>,
    /// Close outcomes this window applied and still owes a daemon an acknowledgement for.
    #[serde(
        default,
        skip_serializing_if = "PendingChatCloseAcknowledgements::is_empty"
    )]
    pub pending_chat_close_acknowledgements: PendingChatCloseAcknowledgements,
    /// The device of each closed card that was on a device other than the
    /// window's primary, by the ID its daemon reports, kept while the card
    /// is. A closed card has left its channel, which named its device, and
    /// what its conversation left behind is still given up there. A closed
    /// card without an entry was the primary's.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub closed_card_devices: BTreeMap<CardId, crate::device::DeviceId>,
    /// Returned panes still to close, keyed by pane identity and bound to the
    /// conversation they held. The conversation may already have reopened.
    #[serde(default)]
    pub pending_chat_pane_removals: HashMap<CardId, crate::chat::Session>,
    /// Committed local closes with an exact shared removal still outstanding.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub pending_pane_closes: HashMap<CardId, crate::workspace_model::views::PendingPaneClose>,
    /// Terminals whose panes closed before the daemon released them, oldest
    /// first. Each is released in the background, and a shared pane's
    /// removal is published only once its terminal has been.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub releasing_terminals: Vec<ReleasingTerminal>,
    /// Panes closed before the views answered, whose shared removal waits
    /// for them.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub deferred_pane_removals: HashMap<CardId, DeferredPaneRemoval>,
    /// Unseen semantic agent updates, including their last known worktree owner.
    #[serde(default)]
    pub agent_updates: BTreeMap<CardId, Option<(ProjectId, WorktreeId)>>,
    /// Most recently visited workspace identities, newest first. Missing
    /// identities are pruned when navigation opens; this grants no ownership.
    #[serde(default)]
    pub workspace_history: Vec<WorkspaceDestination>,
    /// The bots whose page was open beside their chat when this window left
    /// them. One page serves them all, so it comes back with its bot.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub bot_pages: BTreeSet<uuid::Uuid>,
    /// The chats that bots' places show because a run began, rather than
    /// because somebody opened them. The next run's takes their place.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub bot_runs: BTreeSet<CardId>,
    /// Current file, caret and viewport for each editor in this window.
    #[serde(default)]
    pub repository_navigation: HashMap<CardId, RepositoryNavigation>,
    /// The shared registry this window last reconciled against.
    ///
    /// Paired with [`ProjectChannel::shared`]: a flag only means anything
    /// relative to the registry it was set against. A daemon whose data
    /// directory was replaced presents a new identity, and every flag has to be
    /// cleared then, because nothing local has been shared with *that* registry.
    #[serde(default)]
    pub workspace_model_identity: Option<uuid::Uuid>,
    #[serde(default)]
    pub local_only_cards: HashSet<CardId>,
    /// Exact local chat readers whose panes restore history without provider ownership.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub history_chat_readers: HashMap<CardId, SavedHistoryChat>,
    /// Saved shared sources kept inert until their exact descriptor is admitted.
    /// This is local presentation state, never provider or retirement authority.
    #[serde(default)]
    pub pending_chat_admissions: HashMap<CardId, crate::chat::Session>,
    /// Explicit terminal creations awaiting the daemon's accepted view. Their
    /// exact recipe, scope and insertion order are stored with the pane.
    #[serde(default)]
    pub pending_terminal_creations: HashSet<CardId>,
}

/// The channels a window shows of another device, and their panes. The
/// device's daemon holds their terminals and chats; the window keeps where
/// it shows them.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DeviceLayout {
    #[serde(default)]
    pub channels: Vec<ProjectChannel>,
    /// The panes filed in [`Self::channels`], each in exactly one of them.
    /// A pane of another device is always filed: only the primary's may be
    /// unfiled, and a channel lists only panes held here.
    #[serde(default)]
    pub cards: Vec<CardState>,
}

impl DeviceLayout {
    pub fn is_empty(&self) -> bool {
        self.channels.is_empty() && self.cards.is_empty()
    }

    /// Whether `card` is one of this device's panes.
    pub fn holds_card(&self, card: CardId) -> bool {
        self.channels
            .iter()
            .any(|channel| channel.cards.contains(&card))
    }

    pub fn holds_channel(&self, channel: ChannelId) -> bool {
        self.channels
            .iter()
            .any(|candidate| candidate.id == channel)
    }
}

impl Default for WorkspaceState {
    fn default() -> Self {
        Self {
            schema_version: 1,
            id: WorkspaceId::new(),
            generation: 0,
            carried: None,
            existence: Existence::Open,
            cards: Cards::new(),
            focused: None,
            active_worktree: None,
            worktree_focus: HashMap::new(),
            project_order: Vec::new(),
            channels: Vec::new(),
            active_channel: None,
            card_scopes: Default::default(),
            chat_drafts: HashMap::new(),
            chat_draft_attachments: HashMap::new(),
            chat_draft_deliveries: HashMap::new(),
            chat_drafts_sending: HashMap::new(),
            chat_draft_models: HashMap::new(),
            chat_next_choices: HashMap::new(),
            chat_waiting_messages: HashMap::new(),
            chat_update_held: HashMap::new(),
            chat_unconfirmed: HashMap::new(),
            recovered_chat_prompts: Vec::new(),
            kept_chat_drafts: HashMap::new(),
            unsent_text: UnsentText::default(),
            returned_chat_queues: BTreeMap::new(),
            drafted_chat_queues: Default::default(),
            stopping_chats: Vec::new(),
            device_layouts: BTreeMap::new(),
            pending_chat_close_acknowledgements: PendingChatCloseAcknowledgements::new(),
            closed_card_devices: BTreeMap::new(),
            pending_chat_pane_removals: Default::default(),
            pending_pane_closes: Default::default(),
            releasing_terminals: Vec::new(),
            deferred_pane_removals: HashMap::new(),
            agent_updates: BTreeMap::new(),
            workspace_history: Vec::new(),
            bot_pages: BTreeSet::new(),
            bot_runs: BTreeSet::new(),
            repository_navigation: HashMap::new(),
            workspace_model_identity: None,
            local_only_cards: HashSet::new(),
            history_chat_readers: Default::default(),
            pending_chat_admissions: Default::default(),
            pending_terminal_creations: HashSet::new(),
        }
    }
}

impl WorkspaceState {
    pub fn normalize_channels(&mut self) {
        let open_cards = self
            .cards
            .iter()
            .filter(|card| card.existence.is_open())
            .map(|card| card.id)
            .collect();
        normalize_project_channels(&mut self.channels, &mut self.active_channel, &open_cards);
    }

    pub fn focused_index(&self) -> Option<usize> {
        let focused = self.focused?;
        self.cards
            .iter()
            .position(|card| card.id == focused && card.existence.is_open())
    }

    pub fn normalize_focus(&mut self) {
        if self.focused_index().is_none() {
            self.focused = self
                .cards
                .iter()
                .find(|card| card.existence.is_open())
                .map(|card| card.id);
        }
    }

    /// Leaves each pane read from storage only the unsent work that is still
    /// about the conversation it holds. A pane that is `unrestored`, open but
    /// unreadable, keeps all of its own.
    pub fn settle_unsent(&mut self, unrestored: impl Fn(&CardId) -> bool, now_unix_ms: i64) {
        let open_chats = self.cards.open_chats();
        let shown_or_unrestored = |id: &CardId| open_chats.contains_key(id) || unrestored(id);
        self.chat_draft_deliveries.retain(|id, delivery| {
            open_chats.get(id).map_or_else(
                || unrestored(id),
                |session| delivery.matches_session(session),
            ) && self
                .chat_drafts
                .get(id)
                .is_some_and(|text| delivery.matches_draft(text))
                && self
                    .chat_draft_attachments
                    .get(id)
                    .is_none_or(Vec::is_empty)
        });
        self.chat_drafts_sending.retain(|id, _| {
            shown_or_unrestored(id)
                && (self.chat_drafts.contains_key(id)
                    || self.chat_draft_attachments.contains_key(id))
        });
        self.chat_update_held
            .retain(|id, held| shown_or_unrestored(id) && !held.is_empty());
        self.chat_unconfirmed
            .retain(|id, messages| shown_or_unrestored(id) && !messages.is_empty());
        self.chat_waiting_messages.retain(|id, queue| {
            let source = open_chats.get(id);
            if source.is_none() && !unrestored(id) {
                return false;
            }
            queue.restored = queue
                .restored
                .take()
                .filter(|receipt| source.is_none_or(|source| receipt.source == source.id));
            !queue.is_empty()
        });
        // A choice applies only to the draft it was made in. A replacement
        // committed before the snapshot that would have dropped the choice
        // does not inherit it.
        self.chat_draft_models.retain(|id, model| {
            open_chats
                .get(id)
                .map_or_else(|| unrestored(id), |session| model.applies_to(session))
        });
        self.chat_next_choices.retain(|id, next| {
            open_chats
                .get(id)
                .map_or_else(|| unrestored(id), |session| next.applies_to(session))
        });
        for (origin, draft) in &mut self.kept_chat_drafts {
            if draft
                .confirmed_waiting
                .as_ref()
                .and_then(|proof| proof.receipt_key())
                .is_some_and(|receipt| {
                    self.returned_chat_queues
                        .get(origin)
                        .is_some_and(|queues| queues.contains_key(&receipt))
                })
            {
                draft.confirmed_waiting = None;
                draft.waiting.clear();
            }
        }
        // A closed chat's draft waits for that chat to reopen as another card.
        self.kept_chat_drafts
            .retain(|id, draft| !open_chats.contains_key(id) || draft.keeps_queue_at_origin());
        KeptChatDraft::retain_recent(&mut self.kept_chat_drafts, now_unix_ms);
    }
}

#[cfg(test)]
mod durable_save_workload;

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A rolled-back build reads every saved channel name, so an agent's
    /// is saved as one someone gave, as the registry's downgrade keeps it.
    #[test]
    fn a_saved_channel_keeps_an_agents_name_readable_by_older_builds() {
        let channel = ProjectChannel {
            title_source: ChannelTitleSource::Agent,
            id: ChannelId::new(),
            project_id: ProjectId::new(),
            title: "Release".into(),
            ordinal: 1,
            shared: true,
            cards: Vec::new(),
            focused: None,
            checkout: None,
        };
        let saved = serde_json::to_value(&channel).unwrap();
        assert_eq!(saved["title_source"], "Manual");
        assert_eq!(saved["agent_named"], true);
        // This build gives the name back to the agent.
        let read: ProjectChannel = serde_json::from_value(saved.clone()).unwrap();
        assert_eq!(read, channel);
        // An older build, which knows no mark, reads a name someone gave.
        let mut older = saved;
        older.as_object_mut().unwrap().remove("agent_named");
        let read: ProjectChannel = serde_json::from_value(older).unwrap();
        assert_eq!(read.title, "Release");
        assert_eq!(read.title_source, ChannelTitleSource::Manual);
        // Other sources save as before, with no mark, and a record from
        // before sources existed reads as the default.
        let person = ProjectChannel {
            title_source: ChannelTitleSource::Manual,
            ..channel
        };
        let saved = serde_json::to_value(&person).unwrap();
        assert!(saved.get("agent_named").is_none());
        assert_eq!(
            serde_json::from_value::<ProjectChannel>(saved.clone()).unwrap(),
            person
        );
        let mut unsourced = saved;
        unsourced.as_object_mut().unwrap().remove("title_source");
        assert_eq!(
            serde_json::from_value::<ProjectChannel>(unsourced)
                .unwrap()
                .title_source,
            ChannelTitleSource::default()
        );
    }

    #[test]
    fn card_structure_tracks_keys_across_writers_and_restored_snapshots() {
        let mut cards = Cards::from([titled("First"), titled("Second")]);
        let saved = cards.clone();
        let structure = cards.structural_revision();
        cards[0].title = "Renamed".into();
        for card in &mut cards {
            card.width_fraction = 0.75;
        }
        cards.retain(|_| true);
        cards.arrange_within(&[saved[0].id, saved[1].id]);
        assert_eq!(cards.structural_revision(), structure);
        assert_ne!(cards.revision(), saved.revision());
        assert_eq!(cards.filtered(|_| true).structural_revision(), structure);

        cards.arrange_within(&[saved[1].id, saved[0].id]);
        assert_eq!(cards[0].id, saved[1].id);
        assert_ne!(cards.structural_revision(), structure);
        let reordered = cards.clone();
        cards.iter_mut().next().unwrap().id = CardId::new();
        assert_ne!(cards.structural_revision(), reordered.structural_revision());
        assert_eq!(saved.structural_revision(), structure);

        let json = serde_json::to_string(&cards).unwrap();
        assert!(json.starts_with('['), "the saved payload stays a list");
        let restored: Cards = serde_json::from_str(&json).unwrap();
        assert_eq!(cards, restored);
        assert_ne!(cards.structural_revision(), restored.structural_revision());
    }

    fn claude_session(session_id: &str) -> crate::chat::Session {
        crate::chat::Session {
            native_continuity: Default::default(),
            owned_codex_listener: None,
            id: TerminalId::new(),
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Claude,
                recipe: LaunchRecipe {
                    unset_environment: Default::default(),
                    program: "/usr/bin/claude".into(),
                    arguments: Vec::new(),
                    working_directory: PathBuf::from("/repo"),
                    environment: Default::default(),
                },
                session_id: Some(session_id.into()),
                draft_model: None,
            },
            proof: None,
            terminal: None,
        }
    }

    /// A draft delivery keeps the shape it was saved in, and a prompt an
    /// update held, saved before anything said where it was held, loads
    /// with nothing to say so.
    #[test]
    fn saved_chat_deliveries_and_held_prompts_keep_their_shape() {
        let session = claude_session("thread");
        let delivery = ChatDraftDelivery::new(&session, "u-1".into(), "draft").unwrap();
        let saved = serde_json::to_value(&delivery).unwrap();
        let mut keys: Vec<_> = saved.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        assert_eq!(
            keys,
            [
                "anchor",
                "draft_hash",
                "provider",
                "provider_home",
                "provider_session",
                "working_directory"
            ]
        );
        assert_eq!(
            serde_json::from_value::<ChatDraftDelivery>(saved).unwrap(),
            delivery
        );

        let earlier: UpdateHeldPrompt =
            serde_json::from_value(serde_json::json!({ "text": "held" })).unwrap();
        assert_eq!(earlier.anchor, None);
        let held = UpdateHeldPrompt {
            text: "held".into(),
            attachments: Vec::new(),
            anchor: HeldPromptAnchor::new(&session, Some("u-1".into())),
            held_for: HeldFor::Update,
            unsent: false,
        };
        let saved = serde_json::to_value(&held).unwrap();
        assert!(saved.get("held_for").is_none(), "read as it was before");
        assert!(saved.get("unsent").is_none() && !earlier.unsent);
        assert_eq!(earlier.held_for, HeldFor::Update);
        for (held_for, name) in [
            (HeldFor::Turn, "turn"),
            (HeldFor::Reader, "reader"),
            (HeldFor::Check, "check"),
        ] {
            let waiting = UpdateHeldPrompt {
                held_for,
                ..held.clone()
            };
            let saved = serde_json::to_value(&waiting).unwrap();
            assert_eq!(saved["held_for"], name);
            assert_eq!(
                serde_json::from_value::<UpdateHeldPrompt>(saved).unwrap(),
                waiting
            );
        }
        assert_eq!(saved["anchor"]["last_user"], "u-1");
        assert_eq!(saved["anchor"]["provider_session"], "thread");
        let loaded: UpdateHeldPrompt = serde_json::from_value(saved).unwrap();
        assert_eq!(loaded, held);
        let anchor = loaded.anchor.unwrap();
        assert!(anchor.matches_session(&session));
        assert!(!anchor.matches_session(&claude_session("another")));
    }

    #[test]
    fn launch_recipe_debug_names_environment_without_values() {
        let mut recipe = LaunchRecipe {
            program: "/bin/sh".into(),
            arguments: vec!["-l".into()],
            working_directory: "/work".into(),
            environment: BTreeMap::new(),
            unset_environment: BTreeSet::from(["OLD_TOKEN".into()]),
        };
        recipe
            .environment
            .insert("API_TOKEN".into(), "secret-value".into());

        let diagnostic = format!("{recipe:?}");
        assert!(diagnostic.contains("API_TOKEN"), "{diagnostic}");
        assert!(diagnostic.contains("OLD_TOKEN"), "{diagnostic}");
        assert!(diagnostic.contains("/bin/sh"), "{diagnostic}");
        assert!(!diagnostic.contains("secret-value"), "{diagnostic}");
    }

    fn titled(title: &str) -> CardState {
        CardState {
            id: CardId::new(),
            generation: 0,
            title: title.into(),
            width_fraction: 0.5,
            existence: Existence::Open,
            kind: CardKind::Settings,
        }
    }

    /// A copy of the cards shares each of them; changing one through the copy
    /// copies that card alone and leaves the original as it was.
    #[test]
    fn a_copy_of_the_cards_copies_only_the_card_it_changes() {
        let original = Cards::from([titled("a"), titled("b"), titled("c")]);
        let mut copy = original.clone();
        assert_eq!(copy.shared_with(&original), 3);
        copy[1].title = "changed".into();
        assert_eq!(copy.shared_with(&original), 2);
        assert_eq!(original[1].title, "b");
        assert_ne!(copy, original);
        for card in copy.iter_mut() {
            // Reading through a mutable reference copies nothing.
            assert!(!card.title.is_empty());
        }
        assert_eq!(copy.shared_with(&original), 2);
    }

    #[test]
    fn shared_cards_preserve_nan_value_inequality() {
        let mut card = titled("non-reflexive width");
        card.width_fraction = f32::NAN;
        let shared = Shared::new(card.clone());
        let alias = shared.clone();
        assert!(Shared::ptr_eq(&shared, &alias));
        assert_ne!(shared, shared);
        assert_ne!(shared, alias);

        let cards = Cards::from([card]);
        let copy = cards.clone();
        assert!(copy.copied_from(&cards).is_empty());
        assert_ne!(cards, cards);
        assert_ne!(cards, copy);
    }

    /// Moving, filtering and rearranging cards hands on the cards themselves.
    #[test]
    fn moving_cards_copies_none_of_them() {
        let original = Cards::from([titled("a"), titled("b"), titled("c"), titled("d")]);
        let ids = original.iter().map(|card| card.id).collect::<Vec<_>>();
        let mut copy = original.clone();
        let moved = copy.remove(0);
        copy.insert(2, moved);
        assert_eq!(
            copy.iter().map(|card| card.id).collect::<Vec<_>>(),
            [ids[1], ids[2], ids[0], ids[3]]
        );
        assert!(copy.copied_from(&original).is_empty());

        let filtered = original.filtered(|card| card.title != "b");
        assert_eq!(filtered.len(), 3);
        assert!(filtered.copied_from(&original).is_empty());

        // "b" and "d" swap the places they hold; "a" and "c" stay put.
        let mut arranged = original.clone();
        arranged.arrange_within(&[ids[3], ids[1], ids[3]]);
        assert_eq!(
            arranged.iter().map(|card| card.id).collect::<Vec<_>>(),
            [ids[0], ids[3], ids[2], ids[1]]
        );
        assert!(arranged.copied_from(&original).is_empty());
    }

    /// Cards are stored as the plain list they always were.
    #[test]
    fn cards_serialize_as_a_plain_list() {
        let cards = vec![titled("a"), titled("b")];
        assert_eq!(
            serde_json::to_value(Cards::from(cards.clone())).unwrap(),
            serde_json::to_value(&cards).unwrap()
        );
        let restored: Cards =
            serde_json::from_value(serde_json::to_value(&cards).unwrap()).unwrap();
        assert_eq!(restored, Cards::from(cards));
    }

    #[test]
    fn legacy_repository_descriptor_remains_a_browser() {
        let view: RepositoryView = serde_json::from_value(serde_json::json!({
            "project": ProjectId::new(), "repository": "/repo", "worktree": "/repo/worktree"
        }))
        .unwrap();
        assert_eq!(view.selected_file, None);
        assert!(
            serde_json::to_value(view)
                .unwrap()
                .get("selected_file")
                .is_none()
        );
    }

    #[test]
    fn review_file_panel_preferences_round_trip_and_old_descriptors_keep_auto_layout() {
        let mut view: PullRequestView = serde_json::from_value(
            serde_json::json!({ "repository": "/repo", "selected_number": 12 }),
        )
        .unwrap();
        assert_eq!(view.file_panel_width, None);
        assert_eq!(view.file_panel_collapsed, None);
        view.file_panel_width = Some(360);
        view.file_panel_collapsed = Some(true);
        assert_eq!(
            serde_json::from_slice::<PullRequestView>(&serde_json::to_vec(&view).unwrap()).unwrap(),
            view
        );
    }

    #[test]
    fn legacy_workspace_descriptor_defaults_navigation_context() {
        let id = WorkspaceId::new();
        let descriptor = serde_json::json!({
            "schema_version": 1,
            "id": id,
            "generation": 0,
            "existence": "open",
            "cards": [],
            "focused": null,
        });
        let restored: WorkspaceState = serde_json::from_value(descriptor).unwrap();
        assert_eq!(restored.id, id);
        assert_eq!(restored.active_worktree, None);
        assert!(restored.worktree_focus.is_empty());
        assert!(restored.channels.is_empty());
        assert_eq!(restored.active_channel, None);
    }

    /// A workspace saved before the project-level container was renamed spells
    /// its navigation state `threads` and `active_thread`. Such a payload must
    /// restore complete: the channel's identity, its chats, which chat it had
    /// focused, its title, and which channel was selected.
    #[test]
    fn workspace_saved_before_the_channel_rename_restores_its_channels() {
        let workspace_id = WorkspaceId::new();
        let project_id = ProjectId::new();
        let investigation = ChannelId::new();
        let review = ChannelId::new();
        let planner = CardId::new();
        let reader = CardId::new();
        let reviewer = CardId::new();
        let chat = |id: CardId, title: &str| {
            serde_json::to_value(CardState {
                id,
                generation: 9,
                title: title.to_owned(),
                width_fraction: 0.5,
                existence: Existence::Open,
                kind: CardKind::Chat(crate::chat::Session {
                    native_continuity: Default::default(),
                    owned_codex_listener: None,
                    id: TerminalId::new(),
                    launch: crate::chat::Launch {
                        provider: crate::agent::Provider::Omp,
                        recipe: LaunchRecipe {
                            unset_environment: Default::default(),
                            program: "/usr/bin/omp".into(),
                            arguments: Vec::new(),
                            working_directory: PathBuf::from("/repo"),
                            environment: Default::default(),
                        },
                        session_id: None,
                        draft_model: None,
                    },
                    proof: None,
                    terminal: None,
                }),
            })
            .unwrap()
        };
        let descriptor = serde_json::json!({
            "schema_version": 1,
            "id": workspace_id,
            "generation": 12,
            "existence": "open",
            "focused": reader,
            "active_worktree": "/repo",
            "worktree_focus": { "/repo": reader },
            "project_order": [project_id],
            "cards": [
                chat(planner, "Plan the migration"),
                chat(reader, "Read the parser"),
                chat(reviewer, "Review the diff"),
            ],
            "threads": [
                {
                    "id": investigation,
                    "project_id": project_id,
                    "title": "Investigate startup",
                    "cards": [planner, reader],
                    "focused": reader,
                },
                {
                    "id": review,
                    "project_id": project_id,
                    "title": "",
                    "cards": [reviewer],
                    "focused": reviewer,
                },
            ],
            "active_thread": investigation,
        });

        let mut restored: WorkspaceState = serde_json::from_value(descriptor).unwrap();
        restored.normalize_channels();
        assert_eq!(restored.id, workspace_id);
        assert_eq!(restored.active_channel, Some(investigation));
        assert_eq!(restored.channels.len(), 2);
        assert_eq!(restored.channels[0].id, investigation);
        assert_eq!(restored.channels[0].project_id, project_id);
        assert_eq!(restored.channels[0].title, "Investigate startup");
        assert_eq!(restored.channels[0].cards, vec![planner, reader]);
        assert_eq!(restored.channels[0].focused, Some(reader));
        assert_eq!(restored.channels[1].id, review);
        assert_eq!(restored.channels[1].cards, vec![reviewer]);
        assert_eq!(restored.channels[1].focused, Some(reviewer));
        assert!(restored.channels[1].title.is_empty());
    }

    #[test]
    fn channel_reference_repair_keeps_empty_scopes_and_exclusive_card_ownership() {
        let first = CardId::new();
        let second = CardId::new();
        let missing = CardId::new();
        let project_id = ProjectId::new();
        let a = ChannelId::new();
        let b = ChannelId::new();
        let mut channels = vec![
            ProjectChannel {
                title_source: Default::default(),
                id: a,
                project_id,
                title: "A".into(),
                ordinal: 1,
                shared: false,
                cards: vec![first, first, missing],
                focused: Some(missing),
                checkout: None,
            },
            ProjectChannel {
                title_source: Default::default(),
                id: b,
                project_id,
                title: "B".into(),
                ordinal: 2,
                shared: false,
                cards: vec![first, second],
                focused: Some(first),
                checkout: None,
            },
        ];
        let mut active = Some(b);
        normalize_project_channels(&mut channels, &mut active, &HashSet::from([first, second]));
        assert_eq!(channels[0].cards, vec![first]);
        assert_eq!(channels[0].focused, Some(first));
        assert_eq!(channels[1].cards, vec![second]);
        assert_eq!(channels[1].focused, Some(second));
        normalize_project_channels(&mut channels, &mut active, &HashSet::from([first]));
        assert!(channels[1].cards.is_empty());
        assert_eq!(channels[1].focused, None);
        assert_eq!(active, Some(b));
        active = Some(ChannelId::new());
        normalize_project_channels(&mut channels, &mut active, &HashSet::from([first]));
        assert_eq!(active, None);
    }

    #[test]
    fn passwd_shell_wins_when_environment_is_absent_or_stale() {
        let valid = |candidate: &str| candidate == "/bin/fish";

        assert_eq!(
            choose_login_shell(Some("/bin/fish".into()), None, valid).unwrap(),
            "/bin/fish"
        );
        assert_eq!(
            choose_login_shell(
                Some("/bin/fish".into()),
                Some("/stale/environment-shell".into()),
                valid,
            )
            .unwrap(),
            "/bin/fish"
        );
    }

    #[test]
    fn shell_selection_falls_back_in_documented_order() {
        let valid = |candidate: &str| matches!(candidate, "/bin/zsh" | "/bin/sh");
        assert_eq!(
            choose_login_shell(Some("relative".into()), Some("/bin/zsh".into()), valid,).unwrap(),
            "/bin/zsh"
        );
        assert_eq!(
            choose_login_shell(Some("relative".into()), None, valid).unwrap(),
            "/bin/sh"
        );
        assert_eq!(
            choose_login_shell(Some("relative".into()), None, |_| false),
            Err(LoginShellError::Unavailable)
        );
    }

    #[test]
    fn valid_shell_must_be_absolute_regular_and_executable() {
        let directory = tempfile::tempdir().unwrap();
        let executable = directory.path().join("shell");
        std::fs::write(&executable, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();

        assert!(is_valid_shell(executable.to_str().unwrap()));
        assert!(!is_valid_shell("shell"));

        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(!is_valid_shell(executable.to_str().unwrap()));
        assert!(!is_valid_shell(directory.path().to_str().unwrap()));
    }

    #[test]
    fn explicit_launch_recipe_round_trip_is_unchanged() {
        let recipe = LaunchRecipe {
            unset_environment: BTreeSet::from(["ANTHROPIC_API_KEY".into()]),
            program: "/usr/bin/env".into(),
            arguments: vec!["printf".into(), "%s".into(), "unchanged".into()],
            working_directory: PathBuf::from("/tmp/worktree"),
            environment: BTreeMap::from([("EXPLICIT".into(), "yes".into())]),
        };

        let encoded = serde_json::to_vec(&recipe).unwrap();
        assert_eq!(
            serde_json::from_slice::<LaunchRecipe>(&encoded).unwrap(),
            recipe
        );
        let mut legacy = serde_json::to_value(&recipe).unwrap();
        legacy.as_object_mut().unwrap().remove("unset_environment");
        assert!(
            serde_json::from_value::<LaunchRecipe>(legacy)
                .unwrap()
                .unset_environment
                .is_empty()
        );
        let wire = postcard::to_allocvec(&recipe).unwrap();
        assert_eq!(postcard::from_bytes::<LaunchRecipe>(&wire).unwrap(), recipe);
    }

    #[test]
    fn browser_history_trim_drops_the_oldest_entries_and_follows_the_cursor() {
        let mut history: Vec<Url> = (0..BROWSER_HISTORY_LIMIT + 10)
            .map(|index| Url::parse(&format!("https://example.test/{index}")).unwrap())
            .collect();
        let newest = history.last().cloned().unwrap();
        let mut index = history.len() - 1;

        trim_browser_history(&mut history, &mut index);

        assert_eq!(history.len(), BROWSER_HISTORY_LIMIT);
        assert_eq!(history[index], newest, "the cursor must follow its entry");
        assert_eq!(
            history[0],
            Url::parse("https://example.test/10").unwrap(),
            "the oldest entries are the ones dropped"
        );

        // Far back in a long history, the newest forward entries go instead
        // of the page the cursor is on.
        let mut history: Vec<Url> = (0..BROWSER_HISTORY_LIMIT + 10)
            .map(|index| Url::parse(&format!("https://example.test/{index}")).unwrap())
            .collect();
        let mut index = 4;
        trim_browser_history(&mut history, &mut index);
        assert_eq!(history.len(), BROWSER_HISTORY_LIMIT);
        assert_eq!(index, 1, "the page can still go back");
        assert_eq!(
            history.last(),
            Some(
                &Url::parse(&format!(
                    "https://example.test/{}",
                    BROWSER_HISTORY_LIMIT + 2
                ))
                .unwrap()
            )
        );
        assert_eq!(
            history[index],
            Url::parse("https://example.test/4").unwrap()
        );

        // Already inside the bound: nothing moves.
        let mut short = vec![Url::parse("https://example.test/only").unwrap()];
        let mut short_index = 0;
        trim_browser_history(&mut short, &mut short_index);
        assert_eq!(short.len(), 1);
        assert_eq!(short_index, 0);
    }

    #[test]
    fn interactive_shell_covers_posix_and_modern_shells_conservatively() {
        let recipe = |program: &str, arguments: &[&str]| LaunchRecipe {
            program: program.into(),
            arguments: arguments.iter().map(|arg| (*arg).into()).collect(),
            working_directory: PathBuf::from("/tmp"),
            environment: BTreeMap::new(),
            unset_environment: BTreeSet::new(),
        };
        for (program, arguments, expected) in [
            ("/bin/bash", &["-l"][..], true),
            ("/bin/sh", &["-c", "echo hi"][..], false),
            ("/usr/bin/nu", &[][..], true),
            ("/usr/bin/nu", &["--login", "--no-config-file"][..], true),
            ("/usr/bin/nu", &["-c", "ls"][..], false),
            ("/usr/bin/nu", &["-e", "ls"][..], false),
            ("/usr/bin/nu", &["--execute", "ls"][..], false),
            ("/usr/bin/nu", &["script.nu"][..], false),
            ("/usr/bin/xonsh", &[][..], true),
            ("/usr/bin/xonsh", &["-l", "--no-rc"][..], true),
            ("/usr/bin/xonsh", &["-c", "print(1)"][..], false),
            ("/usr/bin/xonsh", &["script.xsh"][..], false),
            ("/usr/bin/elvish", &[][..], true),
            ("/usr/bin/elvish", &["-norc"][..], true),
            ("/usr/bin/elvish", &["-c", "echo hi"][..], false),
            ("/usr/bin/elvish", &["-compileonly"][..], false),
            ("/usr/bin/elvish", &["script.elv"][..], false),
            ("/usr/bin/pwsh", &[][..], true),
            (
                "/usr/bin/pwsh",
                &["-Login", "-NoLogo", "-NoProfile"][..],
                true,
            ),
            ("/usr/bin/pwsh", &["-c", "Get-Date"][..], false),
            ("/usr/bin/pwsh", &["-Command", "Get-Date"][..], false),
            ("/usr/bin/pwsh", &["-File", "script.ps1"][..], false),
            ("/usr/bin/pwsh", &["-EncodedCommand", "AAAA"][..], false),
            ("/usr/bin/pwsh", &["script.ps1"][..], false),
        ] {
            assert_eq!(
                recipe(program, arguments).is_interactive_shell(),
                expected,
                "{program} {arguments:?}"
            );
        }
    }

    #[test]
    fn pending_chat_close_acknowledgements_preserve_legacy_and_per_device_formats() {
        use crate::device::{DeviceId, DeviceKey};

        let first = Uuid::parse_str("11111111-1111-4111-8111-111111111111").unwrap();
        let second = Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap();
        let remote: DeviceId = "6affbec6-604a-4dab-a8fe-ec78ba8ab341".parse().unwrap();

        // Legacy bare-UUID JSON arrays deserialize as Primary.
        let legacy_json = serde_json::to_string(&BTreeSet::from([first, second])).unwrap();
        let legacy: PendingChatCloseAcknowledgements = serde_json::from_str(&legacy_json).unwrap();
        assert_eq!(legacy.device(&first), Some(DeviceKey::Primary));
        assert_eq!(legacy.device(&second), Some(DeviceKey::Primary));

        // Primary-only saves serialize identically to the legacy bare-UUID array.
        assert_eq!(serde_json::to_string(&legacy).unwrap(), legacy_json);

        // Mixed primary and non-primary receipts round-trip with their devices.
        let mut mixed = PendingChatCloseAcknowledgements::new();
        mixed.insert(first, DeviceKey::Primary);
        mixed.insert(second, DeviceKey::Device(remote));
        let encoded = serde_json::to_string(&mixed).unwrap();
        let decoded: PendingChatCloseAcknowledgements = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, mixed);
        assert_eq!(decoded.device(&first), Some(DeviceKey::Primary));
        assert_eq!(decoded.device(&second), Some(DeviceKey::Device(remote)));

        // An object entry without a device also reads as Primary.
        let implicit_primary: PendingChatCloseAcknowledgements =
            serde_json::from_str(&format!(r#"[{{"receipt":"{first}"}}]"#)).unwrap();
        assert_eq!(implicit_primary.device(&first), Some(DeviceKey::Primary));
    }
}
