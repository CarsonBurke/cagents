use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    ffi::{OsStr, OsString},
    fs,
    io::{self, IsTerminal, Read, Write},
    os::{
        fd::{AsFd, AsRawFd},
        unix::{
            fs::{MetadataExt as _, OpenOptionsExt},
            net::UnixStream,
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::{ChildStdout, Command, ExitCode, Stdio},
    thread,
    time::{Duration, Instant},
};

use clap::{Parser, Subcommand, error::ErrorKind as ClapErrorKind};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;

mod accounts;
pub use accounts::AccountCommand;
mod boot;
pub use boot::BootCommand;
#[cfg(test)]
mod agent_start_authority_tests;
mod agents;

#[cfg(test)]
mod automation_work_authority_tests;
mod channels;
mod chat;
#[cfg(test)]
mod device_peer_tests;
mod mobile_notify;
#[cfg(test)]
mod project_channel_authority_tests;
pub use chat::ChatCommand;
mod devices;
mod fields;
mod format;
mod gh;
pub use agents::{AgentCommand, PlacedIn};
pub use gh::GhCommand;
mod automations;
mod compact;
mod completions;
pub use automations::AutomationCommand;
#[cfg(all(test, feature = "host"))]
mod daemon_stop_tests;
#[cfg(target_os = "macos")]
mod darwin_ui;
mod sessions;
#[cfg(test)]
mod startup_route;
mod terminal_list;
#[cfg(test)]
mod terminal_start_authority_tests;
mod transcript;
pub use sessions::SessionsArgs;
pub use transcript::TranscriptArgs;
mod messages;
pub use messages::{Arrival, AskArgs, InboxArgs, ReplyArgs, SendArgs};
mod linear;
pub use linear::LinearCommand;
mod providers;
pub use providers::ProviderCommand;
mod resume;
pub use resume::ResumeArgs;
mod work;
pub use work::{WorkCommand, WorkListArgs};
#[cfg(feature = "ui")]
pub(crate) mod invocation;

/// Whether a command's text, file or definition argument names standard
/// input: a lone `-`, wherever a command reads one.
pub(crate) fn standard_input(word: impl AsRef<std::ffi::OsStr>) -> bool {
    word.as_ref() == "-"
}

use crate::{
    agent_execution::Authority,
    instance::{
        self, UI_LAUNCH_ERROR_PREFIX, UI_LAUNCH_HANDSHAKE_ENV, UI_LAUNCH_PANE_NOTES_ENV,
        UI_LAUNCH_PANE_NOTES_PREFIX, UI_LAUNCH_READY, UI_LAUNCH_RECOVERY_INCOMPLETE_PREFIX,
        UI_LAUNCH_RECOVERY_PROGRESS_PREFIX,
    },
    model::{
        ChannelId, HostSessionProof, LaunchRecipe, TerminalContinuity, TerminalId, TerminalSession,
    },
    terminal::{
        self, TerminalSpawnOptions,
        ipc::{
            ClientEnvelope, ClientRequest, FrameError, PROTOCOL_VERSION, ProtocolError,
            ProtocolErrorCode, SHUTDOWN_VERSION, ServerEnvelope, ServerMessage, ServerResponse,
            ShutdownCapability, ShutdownOperation, ShutdownOutcome, ShutdownPreflight,
            TerminalDescriptor, TerminalSnapshot, TerminalVisibility,
            client_session::{
                DeadlineReader, DeadlineWriter, HandshakeError, ReplyError, connect_until,
                validate_handshake,
            },
            daemon_socket_path, read_frame, write_frame,
        },
    },
    workspace_model::{
        ModelChannel, ModelEdit, ModelProject, WorkspaceModel, canonical_repository,
        repository_display_name,
    },
};

/// The ordinary budget for one control exchange: a connect, a handshake, a
/// write, or the wait for a reply. Read it through [`io_timeout`].
const IO_TIMEOUT: Duration = Duration::from_secs(5);
/// A complete paged inventory shares this budget, even while every page advances.
const TERMINAL_LIST_TIMEOUT: Duration = Duration::from_secs(30);

const DAEMON_STOP_TIMEOUT: Duration = Duration::from_secs(30);
/// Maintenance can download and verify a full provider binary before replying.
const PROVIDER_MAINTENANCE_TIMEOUT: Duration = Duration::from_secs(5 * 60);
// Match the window's attachment budget, which gives the daemon time to
// publish and acknowledge a newly started holder.
const TERMINAL_SPAWN_REPLY_TIMEOUT: Duration =
    terminal::SPAWN_START_TIMEOUT.saturating_add(Duration::from_secs(10));
// A live close may outlast a slow commit or shared request at the daemon's fence
// before its own teardown. Timing out earlier would call that wait unresponsive.
const TERMINAL_CLOSE_TIMEOUT: Duration = Duration::from_secs(20);
// A window's claim may wait out another writer's slow commit to reach the
// registry. It retries in the background, so that wait is not an unresponsive
// daemon either.
const NOTIFICATION_PRESENCE_TIMEOUT: Duration = Duration::from_secs(20);
// An agent submission is answered only after its acceptance and its dispatch
// claim are durable. Each waits on an fsync, which a heavily loaded disk can
// hold for several seconds; that wait is not an unresponsive daemon.
const AGENT_SUBMIT_TIMEOUT: Duration = Duration::from_secs(30);
// A prompt or message for an agent whose process stopped first reopens its
// conversation, which waits for the provider to confirm it, then submits.
const AGENT_RESUME_TIMEOUT: Duration = Duration::from_secs(90);
// Close is acknowledged only after interruption and process teardown. Allow
// those grace periods plus time to schedule the worker and deliver its reply.
const CHAT_CLOSE_TIMEOUT: Duration = crate::chat::INTERRUPT_TIMEOUT
    .saturating_add(crate::chat::TERMINATE_GRACE)
    .saturating_add(Duration::from_secs(8));
// Retained-owner cleanup can retire both the native holder and its paired PTY.
/// Ending a lost conversation's processes gives each a grace period to stop,
/// then waits for them to be collected, for at most ten seconds in all.
const LOST_PROCESSES_TIMEOUT: Duration = Duration::from_secs(20);
const RETAINED_CHAT_CLOSE_TIMEOUT: Duration = Duration::from_secs(75);
const SNAPSHOT_RETRY_INTERVAL: Duration = Duration::from_millis(25);
const WAIT_POLL_INTERVAL: Duration = Duration::from_millis(100);
const UI_LAUNCH_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a handshake with a device's daemon waits for its first answer,
/// which crosses SSH and may start the daemon.
pub(crate) const REMOTE_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
/// How long `cagents ui` waits for a window that has closed, and so refuses
/// activations, to finish exiting and release its lease. An exiting UI waits
/// for its language servers (bounded at 5s) and its window's removal (2s),
/// then flushes its session.
const UI_PREDECESSOR_EXIT_TIMEOUT: Duration = Duration::from_secs(10);

/// The ordinary budget in force on this thread. A test that has to wait one
/// out lowers it for its own threads with [`ordinary_budget::quick`]; nothing
/// else can change it.
fn io_timeout() -> Duration {
    #[cfg(any(test, feature = "test-support"))]
    {
        ordinary_budget::current()
    }
    #[cfg(not(any(test, feature = "test-support")))]
    {
        IO_TIMEOUT
    }
}

#[cfg(any(test, feature = "test-support"))]
pub mod ordinary_budget {
    use std::cell::Cell;
    use std::time::Duration;

    /// Short enough that waiting one out costs little, and still long beside
    /// an in-process exchange.
    pub const QUICK: Duration = Duration::from_secs(1);

    thread_local! {
        static BUDGET: Cell<Duration> = const { Cell::new(super::IO_TIMEOUT) };
    }

    pub(super) fn current() -> Duration {
        BUDGET.get()
    }

    /// Lower the ordinary budget on this thread to [`QUICK`] until the guard
    /// drops. A client must be created and used on a thread holding it.
    #[must_use = "the budget is restored when the guard drops"]
    pub fn quick() -> impl Drop {
        struct Restore(Duration);
        impl Drop for Restore {
            fn drop(&mut self) {
                BUDGET.set(self.0);
            }
        }
        Restore(BUDGET.replace(QUICK))
    }
}
const UI_PREDECESSOR_EXIT_POLL: Duration = Duration::from_millis(200);
pub const MAX_UI_LAUNCH_HANDSHAKE_BYTES: usize = 4096;
const MAX_WAIT_SECONDS: f64 = 24.0 * 60.0 * 60.0;

#[derive(Debug, Parser)]
#[command(
    name = "cagents",
    version = crate::version(),
    about = "Manage cagents agents, sessions, automations, projects, channels, terminals, messaging, Linear and accounts",
    mut_subcommands = quiet_global_options
)]
pub struct Cli {
    #[command(flatten)]
    pub global: GlobalOptions,

    #[command(subcommand)]
    pub command: TopCommand,
}

/// Options every command accepts, before or after its name.
#[derive(Debug, clap::Args)]
#[command(next_help_heading = "Global options")]
pub struct GlobalOptions {
    /// Backend device from devices.json; local is the default.
    #[arg(long, global = true)]
    pub device: Option<String>,
    /// Emit stable JSON envelopes for automation.
    #[arg(long, global = true)]
    pub json: bool,
    /// Connect to an existing daemon without starting one (also CAGENTS_NO_START=1).
    #[arg(long, global = true)]
    pub no_start: bool,
}

/// What a subcommand's help says in place of listing the global options.
const GLOBAL_OPTIONS_NOTE: &str =
    "Also takes --device, --json and --no-start; see `cagents --help`.";

/// Lists the global options in `cagents --help` alone. Each top-level
/// subcommand gets a hidden copy of them, which clap propagates in place of
/// the visible originals, since it skips a subcommand that already has an
/// argument of that ID. The copies are still global, so they reach every
/// nested subcommand and are accepted wherever the originals were, and a
/// value given to one still reaches [`GlobalOptions`]. Shell completions keep
/// offering them: the generators include hidden options.
fn quiet_global_options(command: clap::Command) -> clap::Command {
    use clap::Args;
    let options = GlobalOptions::augment_args(clap::Command::new("cagents"));
    let hidden = options
        .get_arguments()
        .map(|argument| argument.clone().hide(true));
    note_global_options(command.args(hidden))
}

/// Ends `command`'s help, and its subcommands', with [`GLOBAL_OPTIONS_NOTE`].
fn note_global_options(command: clap::Command) -> clap::Command {
    let note = match command.get_after_help() {
        Some(help) => {
            let mut help = help.clone();
            help.push_str("\n\n");
            help.push_str(GLOBAL_OPTIONS_NOTE);
            help
        }
        None => GLOBAL_OPTIONS_NOTE.into(),
    };
    command
        .after_help(note)
        .mut_subcommands(note_global_options)
}

impl TopCommand {
    /// Whether this is a listing given `--fields`.
    fn selects_fields(&self) -> bool {
        match self {
            Self::Sessions(arguments) => arguments.selects_fields(),
            Self::Whoami(fields) => fields.selected(),
            Self::Transcript(arguments) => arguments.selects_fields(),
            Self::Agent {
                command: AgentCommand::List { fields },
            } => !fields.is_empty(),
            Self::Work { command, list } => match command {
                Some(WorkCommand::List(list)) => list.selects_fields(),
                Some(_) => false,
                None => list.selects_fields(),
            },
            _ => false,
        }
    }
}

impl Cli {
    /// What the grammar alone cannot refuse. `work`'s list options sit beside
    /// its subcommands so `cagents work` lists, but mean nothing to one.
    /// Clap's own conflict would also refuse the global options there.
    fn validated(self) -> Result<Self, clap::Error> {
        if let TopCommand::Work {
            command: Some(_),
            list,
        } = &self.command
            && *list != WorkListArgs::default()
        {
            use clap::CommandFactory;
            return Err(Self::command().error(
                ClapErrorKind::ArgumentConflict,
                "the list options of `cagents work` cannot be used with a subcommand; \
                 give a subcommand its own options after it, as in \
                 `cagents work rm CARD --project PROJECT`",
            ));
        }
        Ok(self)
    }
}

#[derive(Debug, Subcommand)]
pub enum TopCommand {
    /// Generate a shell completion script without contacting services.
    Completions {
        /// Shell whose completion script should be generated.
        #[arg(value_enum)]
        shell: clap_complete::Shell,
    },
    /// Read bounded private diagnostics without starting services.
    Diagnostics,
    /// Read and update Linear tickets, or link a ticket to this Git worktree.
    Linear(LinearCommand),
    /// Link this computer to saved devices and choose which sessions here may use them.
    Device {
        #[command(subcommand)]
        command: devices::DeviceCommand,
    },
    /// Set up optional phone notifications for agent attention.
    Mobile {
        #[command(subcommand)]
        command: mobile_notify::MobileCommand,
    },
    /// Read GitHub status through a shared local cache.
    Gh {
        #[command(subcommand)]
        command: GhCommand,
    },
    /// Show this session and the sessions related to it.
    #[command(after_help = "Lists its parent and agents, and peers in its channel or checkout.")]
    Whoami(sessions::FieldsArgs),
    /// Inspect account plan allowances and the calling session’s context.
    Account {
        #[command(subcommand)]
        command: AccountCommand,
    },
    /// Inspect and update the provider CLIs this daemon uses.
    Provider {
        #[command(subcommand)]
        command: ProviderCommand,
    },
    /// List live agent sessions in this project, or your channel's with --channel.
    #[command(
        visible_alias = "ls",
        after_help = "Includes every session in scope, whoever started it. Use --fields id,context to see context tokens, the compaction budget and the fraction used."
    )]
    Sessions(SessionsArgs),
    /// Read a session's conversation, newest last.
    #[command(
        visible_alias = "history",
        after_help = "Shows its messages, tool calls and compactions."
    )]
    Transcript(TranscriptArgs),
    /// Reopen the conversations of sessions whose provider stopped.
    #[command(
        after_help = "With no sessions or scope, or with --list, lists what can be resumed and why each stopped, without resuming anything. Each resumes as its pane's Resume would in the app: the exact saved conversation, in its original directory and on its original account. It then waits idle for its next message. With --device, resumes that machine's sessions, as after a reboot with no one logged in."
    )]
    Resume(ResumeArgs),
    /// Inspect native resident capacity and explicitly release completed handles.
    Chat {
        #[command(subcommand)]
        command: ChatCommand,
    },
    /// Message another session.
    #[command(after_help = "A live conversation receives the message once it is idle.")]
    Send(SendArgs),
    /// Compact one or more live conversations.
    #[command(
        after_help = "A busy conversation compacts after its turn and any queued follow-ups. Submitted means the daemon handed off the command. Use --wait to report provider-confirmed outcomes. A wait timeout leaves requests queued or running."
    )]
    Compact(compact::CompactArgs),
    /// Message another session and wait for its reply.
    Ask(AskArgs),
    /// Answer a message this session received.
    Reply(ReplyArgs),
    /// Read the messages left for this session.
    Inbox(InboxArgs),
    /// List, pin or remove this project's worktrees and branches in progress.
    #[command(
        after_help = "Alone, `cagents work` lists them, newest activity first, and takes the list options above."
    )]
    Work {
        #[command(subcommand)]
        command: Option<WorkCommand>,
        #[command(flatten)]
        list: WorkListArgs,
    },
    /// Manage recurring daemon-owned work and its durable run history.
    #[command(alias = "automations")]
    Automation {
        #[command(subcommand)]
        command: AutomationCommand,
    },
    /// Start, message, inspect, wait for, and close owned provider agents.
    Agent {
        #[command(subcommand)]
        command: AgentCommand,
    },
    /// Launch the native cagents UI and return immediately.
    Ui {
        /// Open another durable window slot instead of activating a running UI.
        #[arg(long, conflicts_with = "window")]
        new_window: bool,
        /// Reopen or activate a named window slot.
        #[arg(long, value_parser = parse_window_slot)]
        window: Option<String>,
        /// Copy initial navigation from this same-device client window.
        #[arg(long, value_parser = parse_window_slot, requires = "new_window")]
        source: Option<String>,
        /// The calling window shows a startup failure itself.
        #[arg(long, hide = true)]
        caller_reports_startup_failure: bool,
    },
    /// Manage the persistent cagents daemon.
    Daemon {
        #[command(subcommand)]
        command: DaemonCommand,
    },
    /// Manage daemon-hosted terminal sessions.
    Terminal {
        #[command(subcommand)]
        command: TerminalCommand,
    },
    /// Manage the projects every window shares.
    Project {
        #[command(subcommand)]
        command: ProjectCommand,
    },
    /// Manage the channels every window shares.
    Channel {
        #[command(subcommand)]
        command: ChannelCommand,
    },
    /// Run the detached updater started by an explicit application Update action.
    #[command(hide = true)]
    UpdateWorker {
        #[arg(help = "Detached update job ID.")]
        job_id: String,
    },
    /// Finish an accepted Linux application update after the updater exits.
    #[cfg(target_os = "linux")]
    #[command(hide = true)]
    FinishUpdateHandoff,
    /// Cooperatively fence application windows around an external installer.
    #[command(hide = true)]
    CoordinateInstall {
        #[arg(long)]
        #[arg(help = "Installation destination prefix.")]
        prefix: PathBuf,
        #[arg(long)]
        #[arg(help = "Installer executable to run.")]
        installer: PathBuf,
        /// Publish files while preserving running windows and the daemon.
        #[arg(long)]
        stage_only: bool,
        /// Run an offline publication script under the launch fence.
        #[arg(long, conflicts_with = "stage_only")]
        publish_only: bool,
        #[arg(last = true)]
        #[arg(help = "Arguments passed to the installer after --.")]
        arguments: Vec<OsString>,
    },
    /// Validate a launch fence inherited from the update coordinator.
    #[command(hide = true)]
    VerifyInstallGuard {
        #[arg(long)]
        #[arg(help = "Stage an installation while retaining running windows.")]
        stage_only: bool,
        /// Check the launch fence for offline publication.
        #[arg(long, conflicts_with = "stage_only")]
        publish_only: bool,
    },
    /// Record that staged files must retain windows on the running daemon's UI.
    #[command(hide = true)]
    RecordDeferredInstall {
        #[arg(long, requires_all = ["prefix", "version_root"])]
        #[arg(help = "Stage an installation while retaining running windows.")]
        stage_only: bool,
        #[arg(long, requires = "stage_only")]
        #[arg(help = "Installation destination prefix.")]
        prefix: Option<PathBuf>,
        #[arg(long, requires = "stage_only")]
        #[arg(help = "Directory containing the staged executable version.")]
        version_root: Option<PathBuf>,
    },
    /// Settle launcher changes after an older update worker exits.
    #[command(hide = true)]
    SettleEditorInstall {
        /// Installed version the older update worker can restore.
        previous: PathBuf,
        /// Update job whose exit allows launcher cleanup.
        #[arg(long)]
        job: Option<String>,
    },
    /// Serve an installed version while preserving running windows and daemon.
    #[command(hide = true)]
    SelectInstall {
        #[arg(long)]
        #[arg(help = "Installation destination prefix.")]
        prefix: PathBuf,
        #[arg(long)]
        #[arg(help = "Installed version directory to serve.")]
        version_root: PathBuf,
        #[arg(long)]
        #[arg(help = "Link target current must still hold.")]
        expect_current: PathBuf,
    },
    /// Save, close and reopen every window with this installation's executables.
    #[command(hide = true)]
    RestartWindows {
        /// The instance the asking window belongs to.
        #[arg(long)]
        instance: String,
    },
}

fn parse_window_slot(value: &str) -> Result<String, String> {
    instance::validate_window_slot(value).map_err(|error| error.to_string())?;
    Ok(value.to_owned())
}

#[derive(Debug, Subcommand)]
pub enum DaemonCommand {
    /// Forward a framed daemon connection over stdin/stdout (used by SSH).
    #[command(hide = true)]
    Bridge {
        /// Serve the stable mobile API instead, as JSON lines (docs/mobile-api.md).
        #[arg(long, conflicts_with = "pair")]
        mobile: bool,
        /// Take one phone's pairing request for the pairing in this directory:
        /// the forced command of a one-time pairing key (docs/mobile-api.md).
        #[arg(long, value_name = "DIRECTORY")]
        pair: Option<PathBuf>,
    },
    /// Start the daemon if it is not already running.
    Start,
    /// Start the daemon when this computer boots, before anyone logs in.
    #[command(
        after_help = "Installs a systemd user unit that runs `cagents daemon start` at boot, beside the graphical-login autostart; whichever runs first starts the daemon. The user manager starts at boot only with lingering on (`loginctl enable-linger`), which `status` reports."
    )]
    Boot {
        #[command(subcommand)]
        command: BootCommand,
    },
    /// Report whether the daemon is running.
    Status,
    /// Validate inherited updater authority without probing daemon liveness.
    #[command(hide = true)]
    VerifyUpdateLease,
    /// Save the authenticated pre-update service inventory without starting a daemon.
    #[command(hide = true)]
    CaptureUpdateCensus {
        /// Write the private original service census to this new file.
        #[arg(long)]
        output: PathBuf,
        /// Use this installed target when inspecting pending recovery.
        #[arg(long)]
        candidate_cli: Option<PathBuf>,
    },
    /// Verify daemon readiness and inventory against the original update census.
    #[command(hide = true)]
    VerifyUpdateCensus {
        /// Retire exact settled recovery evidence after successful verification.
        #[arg(long, conflicts_with = "validate_only")]
        retire: bool,
        /// Require authenticated absence of both the original and current daemon.
        #[arg(long)]
        require_absent: bool,
        /// Validate the private census without probing or claiming readiness.
        #[arg(long)]
        validate_only: bool,
        /// Require the original source to remain the verified serving owner.
        #[arg(long)]
        require_original: bool,
        /// Accept verified absence when no source daemon was running.
        #[arg(long)]
        allow_absent: bool,
        /// Read the private original service census from this file.
        #[arg(long)]
        census: PathBuf,
        /// Save the verification receipt at this private output path.
        #[arg(long)]
        outcome: PathBuf,
    },
    /// Inspect retained update recovery and report its exact next step.
    #[command(hide = true)]
    InspectUpdateRecovery {
        /// Read the private original service census from this file.
        #[arg(long)]
        census: PathBuf,
        /// Save the typed recovery outcome at this private output path.
        #[arg(long)]
        outcome: PathBuf,
        /// Name the complete installed target executable for recovery.
        #[arg(long)]
        candidate_cli: Option<PathBuf>,
    },
    /// Inspect pending Prepared recovery before starting another update.
    #[command(hide = true)]
    InspectPendingUpdateRecovery {
        /// Name the complete installed target executable for recovery.
        #[arg(long)]
        candidate_cli: PathBuf,
        /// Bind the original standalone census when it is not already complete.
        #[arg(long)]
        census: Option<PathBuf>,
    },
    /// Recover retained owners from this candidate's exact Prepared checkpoint.
    RecoverUpdate {
        /// SHA256 of the checkpoint named by the failed update.
        #[arg(long)]
        checkpoint: String,
        /// Authorize recovery of this checkpoint without starting providers.
        #[arg(long)]
        yes: bool,
        /// The original private census retained by a standalone installer.
        #[arg(long)]
        census: Option<PathBuf>,
    },
    /// Reopen the saved windows from a failed update with the serving installation.
    ReopenUpdateWindows {
        /// Update job named in the failure message.
        #[arg(long)]
        job: String,
    },
    /// Update to a release, or finish a staged installation.
    #[command(after_help = "Goes through the app's reviewed update flow.")]
    Upgrade {
        /// Download and update to this release instead of a staged installation.
        #[arg(long, value_name = "VERSION")]
        version: Option<String>,
        /// Approve the displayed impact without an interactive prompt.
        #[arg(long)]
        yes: bool,
        /// Permit active native turns and their background subagents to stop.
        #[arg(long)]
        interrupt: bool,
        /// Require the signed release approved by the computer controlling this Mac.
        #[arg(long, value_name = "SHA256", requires_all = ["version", "require_protocol"])]
        require_release: Option<String>,
        /// Require this daemon protocol in the signed release and the downloaded Mac build.
        #[arg(long, value_name = "PROTOCOL", requires = "require_release")]
        require_protocol: Option<u16>,
    },
    /// Stop the daemon.
    #[command(
        after_help = "Waits up to 30 seconds for the daemon to exit. Without a value, --confirm prompts on the terminal. \
            A service unit or script has no terminal, so it may pass a capability from \
            `daemon preflight` instead, the same counted authority \
            `cagents-ui --confirm-daemon-stop` uses."
    )]
    Stop {
        #[arg(long, conflicts_with = "confirm")]
        #[arg(help = "Refuse shutdown while hosted sessions remain.")]
        require_empty: bool,
        #[arg(long, conflicts_with = "confirm", value_name = "N")]
        #[arg(help = "Refuse shutdown if the observed session inventory generation changed.")]
        expected_generation: Option<u64>,
        /// Confirm termination of the counted hosted sessions, as described
        /// below.
        #[arg(long, value_name = "CAPABILITY_JSON", num_args = 0..=1)]
        confirm: Option<Option<String>>,
        /// Return when shutdown is accepted, before the daemon has exited.
        #[arg(long)]
        no_wait: bool,
    },
    /// Print a short-lived shutdown capability for `daemon stop --confirm`.
    Preflight,
    /// Checkpoint resumable sessions and stop for a full application upgrade.
    PrepareUpgrade {
        /// Restart hosted sessions, stopping their turns and background subagents.
        #[arg(long)]
        yes: bool,
        /// Relaunch identified agents without an exact resume ID into their resume picker.
        /// Without this or --no-relaunch-agents, Settings decides; it defaults to on.
        #[arg(long, conflicts_with = "no_relaunch_agents")]
        relaunch_agents: bool,
        /// Refuse the upgrade while identified agents have no exact resume ID.
        #[arg(long)]
        no_relaunch_agents: bool,
    },
    /// Archive an interrupted upgrade checkpoint without resuming its processes.
    AbandonUpgrade {
        /// Require explicit manual recovery of conversations in the archived checkpoint.
        #[arg(long)]
        yes: bool,
    },
    /// Print this executable's wire protocol version.
    #[command(after_help = "Contacts no daemon.")]
    ProtocolVersion,
    /// Print the schema of the shared-model store on disk.
    #[command(after_help = "Prints nothing if there is no store. Refuses while a daemon runs.")]
    StoreSchema,
    /// Convert the shared-model store back to an older schema.
    #[command(after_help = "Lets an older release's daemon open it. Refuses while a daemon runs.")]
    DowngradeStore {
        /// The schema to convert to, such as one `daemon store-schema` printed
        /// before an update.
        schema: u32,
    },
    /// Stop any development daemon without relying on its wire protocol, waiting
    /// up to 30 seconds for it to exit.
    #[command(hide = true)]
    StopForRebuild {
        /// Confirm that every development job, including background subagents, stops.
        #[arg(long)]
        including_subagents: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum TerminalCommand {
    /// List running terminals with their observed state and title.
    List {
        /// Include retained terminals that are not running.
        #[arg(long, conflicts_with = "exited")]
        all: bool,
        /// Show only terminals with a recorded process exit.
        #[arg(long)]
        exited: bool,
    },
    /// Read one terminal's full descriptor, including launch and recovery details.
    Show {
        /// The daemon terminal ID.
        terminal_id: TerminalId,
    },
    /// Spawn a terminal with an optional argv-based command.
    Spawn {
        /// Working directory for the terminal (defaults to the current directory).
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// Program and arguments after `--`. Omit to launch the user's standard shell.
        #[arg(last = true, num_args = 1.., value_name = "COMMAND")]
        argv: Vec<String>,
    },
    /// Write UTF-8 text to a terminal.
    Write {
        #[arg(help = "The daemon terminal ID.")]
        terminal_id: TerminalId,
        #[arg(help = "UTF-8 text to write.")]
        text: String,
    },
    /// Explicitly terminate a terminal.
    Close {
        /// The daemon terminal ID.
        terminal_id: TerminalId,
    },
    /// Read a current immutable terminal snapshot.
    Snapshot {
        /// The daemon terminal ID.
        terminal_id: TerminalId,
    },
    /// Wait until a current terminal snapshot contains text.
    Wait {
        #[arg(help = "The daemon terminal ID.")]
        terminal_id: TerminalId,
        #[arg(long)]
        #[arg(help = "Text that must appear in the terminal snapshot.")]
        text: String,
        /// Maximum time to wait, in seconds.
        #[arg(long, default_value_t = 30.0, value_parser = parse_positive_seconds)]
        timeout: f64,
    },
}

#[derive(Debug, Subcommand)]
pub enum ProjectCommand {
    /// Open a project in every window's sidebar, with or without a window
    /// running.
    Open {
        /// A folder or path inside a Git repository (defaults to the current directory).
        path: Option<PathBuf>,
    },
    /// List shared projects in the order the sidebar shows them.
    List,
    /// Close a project and every channel in it.
    Close {
        /// A folder or path inside a Git repository, or a key `project list`
        /// prints, which still names a project whose checkout was removed
        /// (defaults to the current directory).
        path: Option<PathBuf>,
        /// Confirm deleting the channels the project still holds. Closing a
        /// project takes its channels with it in every window, and a shell has
        /// no sidebar to see them in first.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum ChannelCommand {
    /// Move a live pane, hosted session or agent into another channel of its
    /// project, or into a new channel made for it. From an agent session,
    /// with no pane named, this moves the session's own pane.
    #[command(group(clap::ArgGroup::new("destination").required(true).args(["to", "new"])))]
    Move {
        /// Full pane/session ID, agent ID or unique prefix, or unique agent
        /// name. An agent session leaves it out to move its own pane.
        target: Option<String>,
        /// Destination channel in the same project (`channel list` shows them).
        #[arg(long)]
        to: Option<ChannelId>,
        /// Make a channel with this title in the pane's project and move the
        /// pane into it.
        #[arg(long, value_name = "TITLE")]
        new: Option<String>,
    },
    /// Create a channel in a project, with or without a window running.
    Spawn {
        /// Folder or Git repository the channel belongs to (defaults to the
        /// current directory).
        #[arg(long)]
        repository: Option<PathBuf>,
        /// Channel title. Empty - the default - leaves the channel awaiting its
        /// conversation's first title, exactly as one created in a window does.
        #[arg(long, default_value = "")]
        title: String,
        /// Worktree of the project the channel works in, where its new panes
        /// start (defaults to the main checkout). The project defaults to
        /// this worktree's.
        #[arg(long)]
        checkout: Option<PathBuf>,
    },
    /// List shared channels, newest first.
    List {
        /// Only list channels in this repository, or in the project named by
        /// a key `project list` prints.
        #[arg(long)]
        repository: Option<PathBuf>,
    },
    /// Delete a channel everywhere.
    Close {
        /// The shared channel ID.
        channel_id: ChannelId,
    },
}

/// A `--project` value: a path, made absolute, or the name of an open
/// project, which the daemon looks up. A single word that is no directory
/// here is a name.
fn project_argument(value: PathBuf) -> Result<PathBuf, AppError> {
    let mut components = value.components();
    let word = matches!(
        (components.next(), components.next()),
        (Some(std::path::Component::Normal(_)), None)
    );
    if word && !value.exists() {
        return Ok(value);
    }
    std::path::absolute(value).map_err(|e| AppError::new("target", e))
}

fn parse_positive_seconds(value: &str) -> Result<f64, String> {
    let seconds = value
        .parse::<f64>()
        .map_err(|_| "timeout must be a number of seconds".to_owned())?;
    if !seconds.is_finite() || seconds <= 0.0 {
        return Err("timeout must be a finite number greater than zero".to_owned());
    }
    if seconds > MAX_WAIT_SECONDS {
        return Err("timeout must not exceed 86400 seconds".to_owned());
    }
    Ok(seconds)
}

#[derive(Debug, Error)]
pub enum ControlError {
    #[error("could not connect to the daemon: {0}")]
    Connect(#[source] io::Error),
    #[error("could not configure the daemon connection: {0}")]
    Configure(#[source] io::Error),
    #[error(transparent)]
    Frame(#[from] FrameError),
    #[error("the daemon did not answer within {}", reply_budget(*timeout))]
    ReplyTimeout {
        timeout: Duration,
        #[source]
        error: FrameError,
    },
    #[error("the daemon closed the connection before responding")]
    ConnectionClosed,
    #[error("daemon protocol version {actual} is unsupported; expected {PROTOCOL_VERSION}")]
    UnsupportedVersion { actual: u16 },
    #[error("the daemon returned an incomplete session proof")]
    IncompleteProof,
    #[error("the daemon response proof does not match the pinned session proof")]
    ProofMismatch,
    #[error("daemon response request ID {actual:?} does not match {expected}")]
    RequestIdMismatch { expected: u64, actual: Option<u64> },
    #[error("unexpected daemon message while waiting for {expected}: {actual}")]
    UnexpectedMessage {
        expected: &'static str,
        actual: &'static str,
    },
    #[error("unexpected daemon response while waiting for {expected}: {actual}")]
    UnexpectedResponse {
        expected: &'static str,
        actual: &'static str,
    },
    /// A busy refusal reads as the daemon's own sentence, without the
    /// rejected-with-a-code framing that makes it look like a fault: it is
    /// a wait-and-retry (`is_daemon_busy`), and nothing was admitted.
    #[error("{}", remote_display(*.code, .message, *.retryable))]
    Remote {
        code: ProtocolErrorCode,
        message: String,
        retryable: bool,
    },
    #[error("the daemon is dropping the connection ({code:?}): {message}")]
    ConnectionRejected {
        code: ProtocolErrorCode,
        message: String,
        retryable: bool,
    },
    #[error("daemon returned terminal {actual} for requested terminal {expected}")]
    TerminalMismatch {
        expected: TerminalId,
        actual: TerminalId,
    },
    #[error("the daemon did not publish a current terminal snapshot before the deadline")]
    SnapshotTimeout,
    #[error("timed out listing the terminal inventory")]
    TerminalListTimeout,
    #[error("the daemon returned a terminal list page that does not follow the previous one")]
    StalledListPage,
    #[error("the daemon returned an invalid page for the retired input queue")]
    InvalidExitedQueuePage,
    #[error("timed out waiting for terminal {terminal_id} to contain {text:?}")]
    WaitTimeout {
        terminal_id: TerminalId,
        text: String,
    },
    #[error("the wait timeout is too large for the monotonic clock")]
    InvalidTimeout,
    #[error("daemon answered a full-snapshot request with an incremental one it could not resolve")]
    IncrementalSnapshot,
    #[error("shutdown request rejected: {0:?}")]
    ShutdownRejected(ShutdownOutcome),
    /// This computer or the device refused to let the calling session act on
    /// the device, for the reason the message gives.
    #[error("{0}")]
    DeviceAccess(String),
}

fn remote_display(code: ProtocolErrorCode, message: &str, retryable: bool) -> String {
    if Refusal::from_class(crate::terminal_ipc::FailureClass::new(code, retryable)).is_some()
        || crate::agent_execution::concurrency::LimitReached::recognize(message, retryable)
            .is_some()
    {
        message.to_owned()
    } else {
        format!(
            "daemon rejected the request ({:?}): {message}",
            code.legacy_code()
        )
    }
}

impl ControlError {
    /// Whether the daemon refused an exclusive request only because another
    /// operation held it past the request's deadline. Nothing was admitted,
    /// so the same request may be sent again.
    pub fn is_daemon_busy(&self) -> bool {
        self.refusal() == Some(Refusal::Busy)
    }

    pub fn failure_class(&self) -> Option<crate::terminal_ipc::FailureClass> {
        match self {
            Self::Remote {
                code, retryable, ..
            } => Some(crate::terminal_ipc::FailureClass::new(*code, *retryable)),
            _ => None,
        }
    }

    /// The daemon's refusal before it did anything, if this is one.
    pub fn refusal(&self) -> Option<Refusal> {
        self.failure_class().and_then(Refusal::from_class)
    }

    /// The daemon's own sentence for a person; every other failure as it stands.
    pub fn reason(self) -> String {
        match self {
            Self::Remote { message, .. } => message,
            other => other.to_string(),
        }
    }
}

#[derive(Clone, Copy)]
enum RequestDeadline {
    Request(Instant),
    TerminalList(Instant),
}

/// Why a request a person is waiting on did not complete, separating the
/// daemon's refusals before it did anything, after which the same request may
/// be sent again, from every other failure.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RequestError {
    #[error(transparent)]
    Refused(Refusal),
    #[error("{0}")]
    Failed(String),
}

impl From<ControlError> for RequestError {
    fn from(error: ControlError) -> Self {
        match error.refusal() {
            Some(refusal) => Self::Refused(refusal),
            None => Self::Failed(error.to_string()),
        }
    }
}

/// Why the daemon refused a request before it had any effect. Its sentence
/// is the daemon's own; [`Refusal::cause`] words it for a notice that says
/// what was not done.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    /// It was busy finishing another operation.
    #[error("{}", crate::terminal_ipc::DAEMON_BUSY)]
    Busy,
    /// Another process held the account list.
    #[error(transparent)]
    AccountList(crate::account::remote::ListHeld),
}

impl Refusal {
    fn from_class(class: crate::terminal_ipc::FailureClass) -> Option<Self> {
        use crate::{
            account::remote::ListHeld,
            terminal_ipc::{Admission, RetryAdvice},
        };
        if class.admission() != Admission::Refused || class.retry_advice() != RetryAdvice::Retry {
            return None;
        }
        match class.reason {
            ProtocolErrorCode::DaemonBusy => Some(Self::Busy),
            ProtocolErrorCode::AccountRegistryBusy => Some(Self::AccountList(ListHeld::Registry)),
            ProtocolErrorCode::AccountLifecycleBusy => Some(Self::AccountList(ListHeld::Lifecycle)),
            _ => None,
        }
    }

    /// What was happening, to begin "‹cause›, so ‹what› was not ‹done›."
    pub fn cause(self) -> &'static str {
        use crate::account::remote::ListHeld;
        match self {
            Self::Busy => "The cagents daemon was busy finishing another operation",
            Self::AccountList(ListHeld::Registry) => "Another window was saving the account list",
            Self::AccountList(ListHeld::Lifecycle) => {
                "Another window was changing accounts, or an agent was starting on one"
            }
        }
    }
}

impl From<String> for RequestError {
    fn from(error: String) -> Self {
        Self::Failed(error)
    }
}

/// Ends a [`ControlClient`]'s connection from another thread.
pub struct Hangup(UnixStream);

impl Hangup {
    pub fn hang_up(&self) {
        let _ = self.0.shutdown(std::net::Shutdown::Both);
    }
}

/// Arms an inode watch on a directory that can contain a control socket. The
/// returned descriptor becomes readable when an entry changes.
pub fn watch_control_directory(path: &Path) -> io::Result<impl AsFd> {
    let directory = fs::File::open(path)?;
    crate::fs_watch::FileWatches::shared()
        .and_then(|watches| watches.watch(&directory))
        .ok_or_else(|| io::Error::other("could not watch the control directory"))
}

/// One shared-model edit another client applied, as a watcher receives it.
#[derive(Clone, Debug, PartialEq)]
pub struct ModelEdge {
    /// The registry's sequence after the edit.
    pub sequence: u64,
    pub edit: ModelEdit,
    pub effects: crate::workspace_model::delta::EditEffects,
}

/// The old provider's independently verified queue and the successor result.
pub type PreparedChatResume = (
    Option<crate::chat::ExitedQueue>,
    Result<crate::chat::Session, ProtocolError>,
);

/// A bounded, synchronous client for the current cagents daemon protocol.
pub struct ControlClient {
    stream: UnixStream,
    proof: HostSessionProof,
    /// The envelope version this connection speaks: `PROTOCOL_VERSION`,
    /// except for an update source admitted by `from_stream_at_source_protocol`.
    protocol: u16,
    next_request_id: u64,
    /// Inventory edges that arrived while a correlated response was pending.
    ///
    /// A subscribed connection can be told about a terminal between sending a
    /// request and reading its answer. Buffering keeps the request/response
    /// discipline intact without losing the edge that motivated subscribing.
    observed: VecDeque<TerminalDescriptor>,
    /// Shared-model edges that arrived while a correlated response was pending,
    /// buffered for the same reason `observed` buffers an inventory edge.
    observed_model: VecDeque<ModelEdge>,
    observed_notifications: VecDeque<crate::notifications::Update>,
    mobile_watch: Option<crate::terminal::ipc::MobileWatch>,
    mobile_changed: bool,
    /// The newest Work board pushed while a correlated response was pending.
    /// Each carries the whole board, so only the newest matters.
    observed_work: Option<(u64, Box<crate::work::Board>)>,
    observed_conversation: Option<(u64, Box<crate::work::ConversationPullRequests>)>,
    /// The newest device reading pushed while a correlated response was
    /// pending; each is complete, so only the newest matters.
    observed_device_stats: Option<(u64, crate::device_stats::DeviceStats)>,
    /// Native chats this connection is attached to, whose change and activity
    /// notifications the daemon interleaves with responses.
    ///
    /// Attaching is only how this client earns the right to close a chat; it
    /// reads nothing from the chat's notifications, so they are dropped.
    attached_chats: BTreeSet<TerminalId>,
    /// Terminal streams this connection successfully requested. Their payloads
    /// are not retained, but queued notifications can outlive a Detach reply,
    /// so remember their IDs for this connection's lifetime.
    terminal_streams: BTreeSet<TerminalId>,
    /// On another device, the capability this connection proved for the
    /// calling session's lineage, used in place of the session's own.
    device_peer: Option<DevicePeer>,
}

/// Sends a `SignDeviceChallenge` to this computer's daemon.
type Signer = fn(ClientRequest, Option<Instant>) -> Result<ServerResponse, ControlError>;

fn sign_here(
    request: ClientRequest,
    deadline: Option<Instant>,
) -> Result<ServerResponse, ControlError> {
    let local = crate::terminal::ipc::local_daemon_socket_path().map_err(ControlError::Connect)?;
    let mut client = match deadline {
        Some(deadline) => {
            let now = Instant::now();
            let handshake = deadline.min(now + io_timeout());
            let stream = connect_control_socket(&local, handshake.saturating_duration_since(now))
                .map_err(ControlError::Connect)?;
            ControlClient::from_stream_with_deadline(stream, handshake)?
        }
        None => ControlClient::connect(&local)?,
    };
    client.device_proof_request(request, deadline)
}

/// The capability a connection proved on another device, and what it needs
/// to prove itself again.
struct DevicePeer {
    capability: Authority,
    proved: Instant,
    /// The calling session's own capability, which only this computer's
    /// daemon sees.
    session: Authority,
    device: String,
}

impl std::fmt::Debug for ControlClient {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ControlClient")
            .field("proof", &self.proof)
            .field("protocol", &self.protocol)
            .finish_non_exhaustive()
    }
}

pub fn connect_control_socket(path: &Path, timeout: Duration) -> io::Result<UnixStream> {
    connect_until(path, Instant::now() + timeout, || false)
}

/// How long a window waits for the device to answer one device operation.
pub const DEVICE_OPERATION_DEADLINE: Duration = Duration::from_secs(120);

/// What [`ControlClient::resident_terminals`] reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResidentTerminals {
    pub terminals: Vec<TerminalId>,
    pub transcripts: Vec<PathBuf>,
}

impl ControlClient {
    /// Connect and complete a proof-pinning handshake with no expected proof.
    pub fn connect(socket_path: &Path) -> Result<Self, ControlError> {
        Self::connect_observing_socket(socket_path, |_| Ok(()))
    }

    /// Let a blocking observer hand its owner the cancellation handle before
    /// the daemon handshake starts.
    pub fn connect_with_hangup(
        socket_path: &Path,
        connected: impl FnOnce(Hangup) -> io::Result<()>,
    ) -> Result<Self, ControlError> {
        Self::connect_observing_socket(socket_path, |stream| connected(Hangup(stream.try_clone()?)))
    }

    /// Make the socket available for cancellation before the handshake.
    pub(crate) fn connect_observing_socket(
        socket_path: &Path,
        connected: impl FnOnce(&UnixStream) -> io::Result<()>,
    ) -> Result<Self, ControlError> {
        #[cfg(feature = "ui")]
        let health_request = crate::daemon_health::begin();
        let deadline = Instant::now() + Self::handshake_timeout();
        let result = (|| {
            let stream = connect_until(
                socket_path,
                deadline.min(Instant::now() + io_timeout()),
                || false,
            )
            .map_err(ControlError::Connect)?;
            connected(&stream).map_err(ControlError::Configure)?;
            Self::from_stream_inner(
                stream,
                deadline,
                deadline.min(Instant::now() + io_timeout()),
            )
        })();
        #[cfg(feature = "ui")]
        crate::daemon_health::connection(socket_path, &result, health_request);
        result
    }

    pub fn from_stream(stream: UnixStream) -> Result<Self, ControlError> {
        let deadline = Instant::now() + Self::handshake_timeout();
        Self::from_stream_inner(
            stream,
            deadline,
            deadline.min(Instant::now() + io_timeout()),
        )
    }

    fn handshake_timeout() -> Duration {
        if crate::device::is_remote() {
            REMOTE_HANDSHAKE_TIMEOUT
        } else {
            io_timeout()
        }
    }

    /// Handshake with a daemon that may still be restoring behind its bound
    /// listener. The reply may arrive as late as `deadline`, and never gets
    /// less time than an ordinary handshake.
    #[cfg(not(target_os = "macos"))]
    pub(crate) fn from_stream_until(
        stream: UnixStream,
        deadline: Instant,
    ) -> Result<Self, ControlError> {
        let deadline = deadline.max(Instant::now() + Self::handshake_timeout());
        Self::from_stream_with_startup_budget(stream, deadline)
    }

    /// Complete hello within the remaining startup budget, including the write.
    pub(crate) fn from_stream_with_startup_budget(
        stream: UnixStream,
        deadline: Instant,
    ) -> Result<Self, ControlError> {
        Self::from_stream_inner(
            stream,
            deadline,
            deadline.min(Instant::now() + io_timeout()),
        )
    }

    /// Consult the restoration deadline only if the ordinary hello budget runs out.
    pub(crate) fn from_stream_with_startup_deadline(
        stream: UnixStream,
        startup_deadline: impl FnOnce() -> Instant,
    ) -> Result<Self, ControlError> {
        let now = Instant::now();
        Self::from_stream_at(
            stream,
            now + Self::handshake_timeout(),
            now + io_timeout(),
            PROTOCOL_VERSION,
            Some(startup_deadline),
        )
    }

    pub(crate) fn from_stream_with_deadline(
        stream: UnixStream,
        deadline: Instant,
    ) -> Result<Self, ControlError> {
        Self::from_stream_inner(stream, deadline, deadline)
    }

    /// Handshake with an update source at its own protocol number. Only the
    /// update source client calls this, for a number whose wire is this
    /// release's for the frozen lifecycle subset.
    pub(crate) fn from_stream_at_source_protocol(
        stream: UnixStream,
        deadline: Instant,
        protocol: u16,
    ) -> Result<Self, ControlError> {
        if !crate::update::source::is_qualified_source(protocol) {
            return Err(ControlError::UnsupportedVersion { actual: protocol });
        }
        Self::from_stream_at(
            stream,
            deadline,
            deadline,
            protocol,
            None::<fn() -> Instant>,
        )
    }

    fn from_stream_inner(
        stream: UnixStream,
        deadline: Instant,
        write_deadline: Instant,
    ) -> Result<Self, ControlError> {
        Self::from_stream_at(
            stream,
            deadline,
            write_deadline,
            PROTOCOL_VERSION,
            None::<fn() -> Instant>,
        )
    }

    fn from_stream_at(
        stream: UnixStream,
        deadline: Instant,
        write_deadline: Instant,
        protocol: u16,
        extend: Option<impl FnOnce() -> Instant>,
    ) -> Result<Self, ControlError> {
        crate::descriptor::keep_options_after_shutdown(std::os::fd::AsFd::as_fd(&stream))
            .map_err(ControlError::Configure)?;
        stream
            .set_read_timeout(Some(Self::handshake_timeout()))
            .map_err(ControlError::Configure)?;
        stream
            .set_write_timeout(Some(io_timeout()))
            .map_err(ControlError::Configure)?;
        let mut client = HandshakeClient {
            stream,
            next_request_id: 1,
            protocol,
        };
        let proof = client.handshake(deadline, write_deadline, extend)?;
        client
            .stream
            .set_read_timeout(Some(io_timeout()))
            .map_err(ControlError::Configure)?;
        client
            .stream
            .set_write_timeout(Some(io_timeout()))
            .map_err(ControlError::Configure)?;
        Ok(Self {
            stream: client.stream,
            proof,
            protocol,
            next_request_id: client.next_request_id,
            observed: VecDeque::new(),
            observed_model: VecDeque::new(),
            observed_notifications: VecDeque::new(),
            mobile_watch: None,
            mobile_changed: false,
            observed_work: None,
            observed_device_stats: None,
            observed_conversation: None,
            attached_chats: BTreeSet::new(),
            terminal_streams: BTreeSet::new(),
            device_peer: None,
        })
    }

    pub fn proof(&self) -> &HostSessionProof {
        &self.proof
    }

    /// The stream and proof of a connection that has asked nothing since its
    /// handshake, for a client that goes on in a protocol of its own, as a
    /// native chat does, without connecting and handshaking again.
    ///
    /// Panics if anything was asked on it: a reply or notification it read
    /// would be lost to the new owner.
    pub fn into_handshaken_stream(self) -> (UnixStream, HostSessionProof) {
        assert_eq!(
            self.next_request_id, 2,
            "the connection has already sent a request"
        );
        let (stream, proof, _) = self.into_unsubscribed_stream();
        (stream, proof)
    }

    /// Hand over a current-protocol connection after ordinary round trips.
    /// The new owner keeps the request sequence, and must subscribe itself.
    pub(crate) fn into_unsubscribed_stream(self) -> (UnixStream, HostSessionProof, u64) {
        assert!(
            self.protocol == PROTOCOL_VERSION
                && self.observed.is_empty()
                && self.observed_model.is_empty()
                && self.observed_notifications.is_empty()
                && self.mobile_watch.is_none()
                && self.observed_work.is_none()
                && self.observed_conversation.is_none()
                && self.attached_chats.is_empty()
                && self.terminal_streams.is_empty(),
            "only an unsubscribed current-protocol connection can be handed over"
        );
        (self.stream, self.proof, self.next_request_id)
    }

    /// Whether nothing has arrived on this connection since its last reply,
    /// and the daemon still holds it open. Asks nothing of the daemon and
    /// never blocks.
    ///
    /// A daemon that exits tells each connection it is shutting down before
    /// closing it, and one that crashes just closes it, so neither leaves a
    /// request-only connection quiet. Unsolicited input of any other kind
    /// also ends quiet, so a caller that reconnects whenever a kept
    /// connection isn't quiet never reads a replaced daemon through it.
    pub fn is_quiet(&self) -> bool {
        let mut byte = 0_u8;
        // SAFETY: the descriptor belongs to this live stream, and the one-byte
        // buffer is valid for the call. MSG_PEEK leaves any byte queued.
        let read = unsafe {
            libc::recv(
                self.stream.as_raw_fd(),
                (&mut byte as *mut u8).cast(),
                1,
                libc::MSG_PEEK | libc::MSG_DONTWAIT,
            )
        };
        read < 0 && io::Error::last_os_error().kind() == io::ErrorKind::WouldBlock
    }

    pub(crate) fn protocol(&self) -> u16 {
        self.protocol
    }

    /// Release a native-to-terminal replay receipt after its replacement is durable.
    #[cfg(any(
        feature = "ui",
        all(any(test, feature = "test-support"), feature = "host")
    ))]
    pub fn commit_terminal_handoff(&mut self, terminal_id: TerminalId) -> Result<(), ControlError> {
        match self.request_strict(ClientRequest::ChatCommitTerminal { terminal_id })? {
            ServerResponse::Accepted => Ok(()),
            response => Err(unexpected_response(
                "a terminal handoff acknowledgement",
                &response,
            )),
        }
    }

    /// Acts for the agent session `authority` was issued to, which may then
    /// change only the terminals it controls. Without a token the connection
    /// keeps acting for the user.
    pub fn authenticate(&mut self, authority: Authority) -> Result<(), ControlError> {
        match self.request_strict(ClientRequest::Authenticate { authority })? {
            ServerResponse::Accepted => Ok(()),
            response => Err(unexpected_response("authentication", &response)),
        }
    }

    /// The terminal inventory, read a page at a time so that no reply has to
    /// hold all of it. A current daemon refuses pages that cross a terminal
    /// ownership change; discard the partial result and retry. Older update
    /// sources may only offer the original unguarded listing.
    pub fn list(&mut self) -> Result<Vec<TerminalDescriptor>, ControlError> {
        self.list_until(Instant::now() + TERMINAL_LIST_TIMEOUT)
    }

    fn list_until(&mut self, deadline: Instant) -> Result<Vec<TerminalDescriptor>, ControlError> {
        let deadline = RequestDeadline::TerminalList(deadline);
        if self.protocol() < crate::terminal_ipc::LIST_PAGES_PROTOCOL {
            return match self.request_until(ClientRequest::List, None, deadline)? {
                ServerResponse::Listed { terminals } => Ok(terminals),
                response => Err(unexpected_response("a terminal list", &response)),
            };
        }
        const MAX_RESTARTS: usize = 2;
        let mut restarts = 0;
        let mut inventory: Vec<TerminalDescriptor> = Vec::new();
        loop {
            let after = inventory.last().map(|terminal| terminal.session.id);
            let reply = match self.request_until(ClientRequest::ListPage { after }, None, deadline)
            {
                Err(ControlError::Remote {
                    code: ProtocolErrorCode::NotAdmitted,
                    ref message,
                    retryable: true,
                }) if message == crate::terminal_ipc::TERMINAL_INVENTORY_CHANGED
                    && restarts < MAX_RESTARTS =>
                {
                    restarts += 1;
                    inventory.clear();
                    continue;
                }
                result => result?,
            };
            match reply {
                ServerResponse::ListedPage {
                    terminals,
                    complete,
                } => {
                    // Each page must move past `after`, or the listing would
                    // never end.
                    if !crate::terminal_ipc::page_follows(after, &terminals, complete) {
                        return Err(ControlError::StalledListPage);
                    }
                    inventory.extend(terminals);
                    if complete {
                        return Ok(inventory);
                    }
                }
                response => return Err(unexpected_response("a terminal list", &response)),
            }
        }
    }

    /// Every terminal and conversation the daemon holds or is starting, and
    /// the transcripts they write, read at one instant. A terminal is among
    /// them, with its transcript, from before its transcript writer starts
    /// until it is closed or retired.
    pub fn resident_terminals(&mut self) -> Result<ResidentTerminals, ControlError> {
        match self.request_strict(ClientRequest::ListResidentTerminals)? {
            ServerResponse::ResidentTerminals {
                terminals,
                transcripts,
            } => Ok(ResidentTerminals {
                terminals,
                transcripts,
            }),
            response => Err(unexpected_response("the resident terminals", &response)),
        }
    }

    /// Subscribes this connection to terminals created by other clients.
    ///
    /// Subscribe before listing: an edge that arrives between the two is
    /// buffered rather than lost, while the reverse order would miss a spawn
    /// that happened in the gap.
    pub fn watch_terminals(&mut self) -> Result<(), ControlError> {
        match self.request_strict(ClientRequest::WatchTerminals)? {
            ServerResponse::Accepted => Ok(()),
            response => Err(unexpected_response("inventory observation", &response)),
        }
    }

    /// Blocks until another client creates a terminal.
    ///
    /// An inventory edge has no deadline, so this drops the read timeout
    /// instead of polling: a timeout that expired mid-frame would desynchronize
    /// the stream, and a subscribed connection issues no further requests.
    pub fn next_created_terminal(&mut self) -> Result<TerminalDescriptor, ControlError> {
        if let Some(terminal) = self.observed.pop_front() {
            return Ok(terminal);
        }
        self.stream
            .set_read_timeout(None)
            .map_err(ControlError::Configure)?;
        loop {
            let envelope = self.read_envelope()?;
            self.validate_pinned_envelope(&envelope)?;
            match envelope.message {
                ServerMessage::TerminalCreated { terminal } => return Ok(terminal),
                // The daemon is about to close this connection. Reporting it as
                // a closed connection is what makes an observer reconnect and
                // resynchronize against the successor's inventory.
                ServerMessage::HostShuttingDown => return Err(ControlError::ConnectionClosed),
                ServerMessage::Error(error) => {
                    return Err(ControlError::Remote {
                        code: error.code,
                        message: error.message,
                        retryable: error.retryable,
                    });
                }
                _ => {}
            }
        }
    }

    /// A handle that ends this connection from another thread, so a read
    /// blocked in one of the `next_*` calls returns a closed connection.
    pub fn hangup(&self) -> Result<Hangup, ControlError> {
        self.stream
            .try_clone()
            .map(Hangup)
            .map_err(ControlError::Configure)
    }

    /// Subscribes this connection to the device's load and returns the latest
    /// reading, if one was taken yet, with the revision later readings from
    /// [`Self::next_device_stats`] supersede.
    pub fn watch_device_stats(
        &mut self,
    ) -> Result<(u64, Option<crate::device_stats::DeviceStats>), ControlError> {
        match self.request_strict(ClientRequest::WatchDeviceStats)? {
            ServerResponse::DeviceStats { revision, stats } => Ok((revision, stats)),
            response => Err(unexpected_response("a device load subscription", &response)),
        }
    }

    /// Blocks until the daemon sends a reading newer than `revision`.
    ///
    /// A reading comes only when a figure moves, so this drops the read
    /// timeout rather than polling; a subscribed connection issues no further
    /// requests.
    pub fn next_device_stats(
        &mut self,
        revision: u64,
    ) -> Result<(u64, crate::device_stats::DeviceStats), ControlError> {
        if let Some((observed, stats)) = self.observed_device_stats.take()
            && observed > revision
        {
            return Ok((observed, stats));
        }
        self.stream
            .set_read_timeout(None)
            .map_err(ControlError::Configure)?;
        loop {
            let envelope = self.read_envelope()?;
            self.validate_pinned_envelope(&envelope)?;
            match envelope.message {
                ServerMessage::DeviceStats {
                    revision: observed,
                    stats,
                } if observed > revision => return Ok((observed, stats)),
                // The daemon is about to close this connection; the watcher
                // reconnects to its successor.
                ServerMessage::HostShuttingDown => return Err(ControlError::ConnectionClosed),
                ServerMessage::Error(error) => {
                    return Err(ControlError::Remote {
                        code: error.code,
                        message: error.message,
                        retryable: error.retryable,
                    });
                }
                _ => {}
            }
        }
    }

    /// Subscribes to shared-model edges and returns the model in one round trip.
    ///
    /// Unlike `watch_terminals` this needs no separate read: the daemon answers
    /// the subscription with the model itself, so there is no gap between
    /// subscribing and reading for an edit to fall into.
    pub fn watch_workspace_model(&mut self) -> Result<WorkspaceModel, ControlError> {
        self.watch_workspace_state().map(|(model, _)| model)
    }

    /// Subscribe and read the model and closed identities from one snapshot.
    pub fn watch_workspace_state(
        &mut self,
    ) -> Result<(WorkspaceModel, Vec<crate::model::CardId>), ControlError> {
        match self.request_strict(ClientRequest::WatchWorkspaceModel)? {
            ServerResponse::WorkspaceSnapshot { model, closed } => Ok((model, closed)),
            response => Err(unexpected_response("a workspace snapshot", &response)),
        }
    }

    /// Read the same coherent baseline as a subscription, without a watch.
    pub fn read_workspace_state(
        &mut self,
    ) -> Result<(WorkspaceModel, Vec<crate::model::CardId>), ControlError> {
        match self.request_strict(ClientRequest::ReadWorkspaceSnapshot)? {
            ServerResponse::WorkspaceSnapshot { model, closed } => Ok((model, closed)),
            response => Err(unexpected_response("a workspace snapshot", &response)),
        }
    }

    pub fn workspace_registry_identity(&mut self) -> Result<uuid::Uuid, ControlError> {
        match self.request_strict(ClientRequest::ReadWorkspaceMetadata {
            query: crate::workspace_model::metadata::Query::Identity,
        })? {
            ServerResponse::WorkspaceMetadata(
                crate::workspace_model::metadata::Reply::Identity(identity),
            ) => Ok(identity),
            response => Err(unexpected_response(
                "the workspace registry identity",
                &response,
            )),
        }
    }

    pub fn read_workspace_projects(
        &mut self,
    ) -> Result<(uuid::Uuid, Vec<ModelProject>), ControlError> {
        match self.request_strict(ClientRequest::ReadWorkspaceMetadata {
            query: crate::workspace_model::metadata::Query::Projects,
        })? {
            ServerResponse::WorkspaceMetadata(
                crate::workspace_model::metadata::Reply::Projects { identity, projects },
            ) => Ok((identity, projects)),
            response => Err(unexpected_response("workspace projects", &response)),
        }
    }

    pub fn read_workspace_agents(
        &mut self,
    ) -> Result<(uuid::Uuid, Vec<crate::agent_execution::Agent>), ControlError> {
        match self.request_strict(ClientRequest::ReadWorkspaceMetadata {
            query: crate::workspace_model::metadata::Query::Agents,
        })? {
            ServerResponse::WorkspaceMetadata(
                crate::workspace_model::metadata::Reply::Agents { identity, agents },
            ) => Ok((identity, agents)),
            response => Err(unexpected_response("workspace agents", &response)),
        }
    }

    /// Stable names for managed agents, without loading their conversations.
    pub fn read_agent_labels(
        &mut self,
    ) -> Result<(uuid::Uuid, Vec<(crate::model::AgentId, String)>), ControlError> {
        match self.request_strict(ClientRequest::ReadWorkspaceMetadata {
            query: crate::workspace_model::metadata::Query::AgentLabels,
        })? {
            ServerResponse::WorkspaceMetadata(
                crate::workspace_model::metadata::Reply::AgentLabels { identity, labels },
            ) => Ok((identity, labels)),
            response => Err(unexpected_response("agent labels", &response)),
        }
    }

    /// Commit an edit without reading or transporting unrelated model state.
    pub fn apply_workspace_edit(
        &mut self,
        edit: ModelEdit,
    ) -> Result<crate::workspace_model::delta::EditReceipt, ControlError> {
        match self.request_strict(ClientRequest::ApplyWorkspaceEdit { edit })? {
            ServerResponse::WorkspaceEdit(receipt) => Ok(receipt),
            response => Err(unexpected_response("a workspace edit receipt", &response)),
        }
    }

    pub(crate) fn register_mobile_bridge(
        &mut self,
        endpoints: crate::terminal::ipc::MobileBridgeEndpoints,
    ) -> Result<(), ControlError> {
        self.accepted(ClientRequest::RegisterMobileBridge(endpoints))
    }

    pub fn watch_mobile_bridges(&mut self) -> Result<(), ControlError> {
        self.watch_mobile(crate::terminal::ipc::MobileWatch::BridgePresence)
    }

    pub fn next_mobile_bridge_change(&mut self) -> Result<(), ControlError> {
        self.next_mobile_change()
    }

    pub fn mobile_bridges(
        &mut self,
        include_endpoints: bool,
    ) -> Result<(usize, Vec<crate::terminal::ipc::MobileBridgeEndpoints>), ControlError> {
        self.stream
            .set_read_timeout(Some(io_timeout()))
            .map_err(ControlError::Configure)?;
        match self.request_strict(ClientRequest::ReadMobileBridges { include_endpoints })? {
            ServerResponse::MobileBridges { count, endpoints } => Ok((count, endpoints)),
            response => Err(unexpected_response("a mobile bridge snapshot", &response)),
        }
    }

    pub(crate) fn watch_mobile(
        &mut self,
        topic: crate::terminal::ipc::MobileWatch,
    ) -> Result<(), ControlError> {
        self.mobile_watch = Some(topic);
        self.accepted(ClientRequest::WatchMobile { topic })
    }

    /// Await the next invalidation. A read can be interrupted by a newer
    /// invalidation; keep that edge for the next pass.
    pub(crate) fn next_mobile_change(&mut self) -> Result<(), ControlError> {
        if std::mem::take(&mut self.mobile_changed) {
            return Ok(());
        }
        self.stream
            .set_read_timeout(None)
            .map_err(ControlError::Configure)?;
        let envelope = self.read_envelope()?;
        self.validate_pinned_envelope(&envelope)?;
        match envelope.message {
            ServerMessage::MobileChanged { topic }
                if envelope.request_id.is_none() && Some(topic) == self.mobile_watch =>
            {
                Ok(())
            }
            ServerMessage::HostShuttingDown => Err(ControlError::ConnectionClosed),
            message => Err(ControlError::UnexpectedMessage {
                expected: "a mobile watch update",
                actual: message_name(&message),
            }),
        }
    }

    pub(crate) fn mobile_sessions(
        &mut self,
    ) -> Result<Vec<crate::agent_execution::directory::Member>, ControlError> {
        self.stream
            .set_read_timeout(Some(io_timeout()))
            .map_err(ControlError::Configure)?;
        let reply = self.agent(
            Authority::default(),
            crate::agent_execution::Operation::Context {
                scope: crate::agent_execution::directory::Scope::All,
                standing: false,
            },
        )?;
        match reply {
            crate::agent_execution::Reply::Context(context) => Ok(context.sessions.sessions),
            _ => Err(ControlError::UnexpectedResponse {
                expected: "mobile sessions",
                actual: "agent reply",
            }),
        }
    }

    pub fn watch_notifications(
        &mut self,
        presence: crate::notifications::Presence,
    ) -> Result<crate::notifications::Snapshot, ControlError> {
        self.notification_snapshot_request(ClientRequest::WatchNotifications { presence })
    }

    pub fn read_notifications(&mut self) -> Result<crate::notifications::Snapshot, ControlError> {
        self.notification_snapshot_request(ClientRequest::ReadNotifications)
    }

    fn notification_snapshot_request(
        &mut self,
        request: ClientRequest,
    ) -> Result<crate::notifications::Snapshot, ControlError> {
        self.stream
            .set_read_timeout(Some(io_timeout()))
            .map_err(ControlError::Configure)?;
        match self.request_strict(request)? {
            ServerResponse::Notifications { snapshot } => Ok(snapshot),
            response => Err(unexpected_response("agent attention", &response)),
        }
    }

    fn accepted(&mut self, request: ClientRequest) -> Result<(), ControlError> {
        match self.request_strict(request)? {
            ServerResponse::Accepted => Ok(()),
            response => Err(unexpected_response("request acceptance", &response)),
        }
    }

    pub fn observe_review_requests(
        &mut self,
        observed: crate::notifications::review::ObservedRequests,
    ) -> Result<(), ControlError> {
        self.accepted(ClientRequest::ObserveReviewRequests { observed })
    }

    pub fn observe_review_monitor(
        &mut self,
        update: crate::notifications::review::MonitorUpdate,
    ) -> Result<(), ControlError> {
        self.accepted(ClientRequest::ObserveReviewMonitor { update })
    }

    pub fn notification_presence(
        &mut self,
        presence: crate::notifications::Presence,
    ) -> Result<(), ControlError> {
        match self.request_with_deadline(
            ClientRequest::NotificationPresence { presence },
            Instant::now() + NOTIFICATION_PRESENCE_TIMEOUT,
        )? {
            ServerResponse::Accepted => Ok(()),
            response => Err(unexpected_response("request acceptance", &response)),
        }
    }

    pub fn notification_preferences(
        &mut self,
        preferences: Option<crate::notifications::Preferences>,
    ) -> Result<(), ControlError> {
        self.accepted(ClientRequest::NotificationPreferencesChanged { preferences })
    }

    /// Asks the daemon to show a test notification and waits for the
    /// desktop's answer.
    pub fn send_test_notification(
        &mut self,
    ) -> Result<crate::notifications::TestOutcome, ControlError> {
        match self.request_with_deadline(
            ClientRequest::SendTestNotification,
            Instant::now() + crate::notifications::TEST_TIMEOUT + io_timeout(),
        )? {
            ServerResponse::NotificationTest { outcome } => Ok(outcome),
            response => Err(unexpected_response(
                "a test notification outcome",
                &response,
            )),
        }
    }

    fn send_test_mobile_notification(
        &mut self,
    ) -> Result<crate::notifications::TestOutcome, ControlError> {
        match self.request_with_deadline(
            ClientRequest::SendTestMobileNotification,
            Instant::now() + crate::notifications::TEST_TIMEOUT + io_timeout(),
        )? {
            ServerResponse::NotificationTest { outcome } => Ok(outcome),
            response => Err(unexpected_response(
                "a mobile test notification outcome",
                &response,
            )),
        }
    }

    pub fn acknowledge_notification(&mut self, id: uuid::Uuid) -> Result<(), ControlError> {
        self.accepted(ClientRequest::AcknowledgeNotification { id })
    }

    pub fn next_notification(&mut self) -> Result<crate::notifications::Update, ControlError> {
        if let Some(update) = self.observed_notifications.pop_front() {
            return Ok(update);
        }
        self.stream
            .set_read_timeout(None)
            .map_err(ControlError::Configure)?;
        loop {
            let envelope = self.read_envelope()?;
            self.validate_pinned_envelope(&envelope)?;
            match envelope.message {
                ServerMessage::NotificationsChanged => {
                    return Ok(crate::notifications::Update::Changed);
                }
                ServerMessage::NotificationActivated { target } => {
                    return Ok(crate::notifications::Update::Activated(target));
                }
                ServerMessage::AutomationProposalsChanged { repository } => {
                    return Ok(crate::notifications::Update::AutomationProposalsChanged(
                        repository,
                    ));
                }
                ServerMessage::HostShuttingDown => return Err(ControlError::ConnectionClosed),
                ServerMessage::Error(error) => {
                    return Err(ControlError::Remote {
                        code: error.code,
                        message: error.message,
                        retryable: error.retryable,
                    });
                }
                _ => {}
            }
        }
    }

    /// Reads the shared model without subscribing, for a client whose state
    /// machine has no place for an unsolicited frame.
    pub fn read_workspace_model(&mut self) -> Result<WorkspaceModel, ControlError> {
        self.expect_model(ClientRequest::ReadWorkspaceModel)
    }

    /// Reads one scope of the shared model: its view, `None` when the registry
    /// has no such scope, and the model sequence it is consistent with.
    pub fn read_workspace_view(
        &mut self,
        scope: crate::workspace_model::views::Scope,
    ) -> Result<(Option<crate::workspace_model::views::View>, u64), ControlError> {
        self.stream
            .set_read_timeout(Some(io_timeout()))
            .map_err(ControlError::Configure)?;
        match self.request_strict(ClientRequest::ReadWorkspaceView { scope })? {
            ServerResponse::WorkspaceView { view, sequence } => Ok((view, sequence)),
            response => Err(unexpected_response("a workspace view", &response)),
        }
    }

    /// Moves a pane into a channel of its project, or into a new one made for
    /// it; `pane: None` is the authenticated agent session's own pane.
    pub fn move_pane(
        &mut self,
        pane: Option<crate::model::CardId>,
        destination: crate::workspace_model::PaneDestination,
    ) -> Result<crate::workspace_model::PaneMove, ControlError> {
        match self.request_strict(ClientRequest::MovePane {
            pane,
            destination,
            operation: uuid::Uuid::new_v4(),
        })? {
            ServerResponse::PaneMoved(moved) => Ok(moved),
            response => Err(unexpected_response("a moved pane", &response)),
        }
    }

    /// Applies one edit and returns the resulting model, which is how the
    /// client that minted a channel learns the rank the registry gave it.
    pub fn edit_workspace_model(
        &mut self,
        edit: ModelEdit,
    ) -> Result<WorkspaceModel, ControlError> {
        self.expect_model(ClientRequest::EditWorkspaceModel { edit })
    }

    /// Blocks until another client edits the shared model.
    ///
    /// A model edge has no deadline, so this drops the read timeout rather than
    /// polling: a timeout expiring mid-frame would desynchronize the stream, and
    /// a subscribed connection issues no further requests.
    pub fn next_workspace_model_edit(&mut self) -> Result<ModelEdge, ControlError> {
        if let Some(edge) = self.observed_model.pop_front() {
            return Ok(edge);
        }
        self.stream
            .set_read_timeout(None)
            .map_err(ControlError::Configure)?;
        loop {
            let envelope = self.read_envelope()?;
            self.validate_pinned_envelope(&envelope)?;
            match envelope.message {
                ServerMessage::WorkspaceModelEdited {
                    sequence,
                    edit,
                    effects,
                } => {
                    return Ok(ModelEdge {
                        sequence,
                        edit,
                        effects,
                    });
                }
                // The daemon is about to close this connection. Reporting it as
                // a closed connection is what makes a watcher reconnect and
                // resynchronize against the successor's registry.
                ServerMessage::HostShuttingDown => return Err(ControlError::ConnectionClosed),
                ServerMessage::Error(error) => {
                    return Err(ControlError::Remote {
                        code: error.code,
                        message: error.message,
                        retryable: error.retryable,
                    });
                }
                _ => {}
            }
        }
    }

    fn expect_model(&mut self, request: ClientRequest) -> Result<WorkspaceModel, ControlError> {
        match self.request_strict(request)? {
            ServerResponse::WorkspaceModel { model } => Ok(model),
            response => Err(unexpected_response("the shared workspace model", &response)),
        }
    }

    pub fn list_chats(&mut self) -> Result<Vec<crate::chat::Session>, ControlError> {
        let deadline = Instant::now() + Duration::from_secs(30);
        crate::terminal_ipc::ChatInventoryPage::collect(
            |request| {
                self.request_with_deadline(request, deadline.min(Instant::now() + io_timeout()))
            },
            |message| ControlError::Configure(io::Error::other(message)),
        )
    }

    /// Keep one attachment while an updater observes an already listed owner.
    /// Old source protocols expose parent-turn state only in their resident
    /// snapshot. Attach once, then read only publications newer than the last
    /// observed generation; repeatedly attaching could recover history.
    pub(crate) fn observe_update_chat(
        &mut self,
        session: crate::chat::Session,
    ) -> Result<crate::chat::Snapshot, ControlError> {
        self.observe_update_chat_until(session, Instant::now() + io_timeout())
    }

    pub(crate) fn observe_update_chat_until(
        &mut self,
        session: crate::chat::Session,
        deadline: Instant,
    ) -> Result<crate::chat::Snapshot, ControlError> {
        let id = session.id;
        self.attached_chats.insert(id);
        let snapshot = match self.request_with_deadline(
            ClientRequest::ChatAttach {
                session: session.clone(),
            },
            deadline,
        )? {
            ServerResponse::ChatAttached {
                session: attached,
                snapshot,
            } if attached == session => snapshot,
            response => return Err(unexpected_response("the observed chat's owner", &response)),
        };
        match self.request_with_deadline(
            ClientRequest::ChatVisibility {
                chat_id: id,
                visible: true,
            },
            deadline,
        )? {
            ServerResponse::Accepted => Ok(snapshot),
            response => Err(unexpected_response("chat observation admission", &response)),
        }
    }

    pub(crate) fn read_update_chat(
        &mut self,
        chat_id: TerminalId,
        generation: u64,
    ) -> Result<Option<crate::chat::Snapshot>, ControlError> {
        self.read_update_chat_until(chat_id, generation, Instant::now() + io_timeout())
    }

    pub(crate) fn read_update_chat_until(
        &mut self,
        chat_id: TerminalId,
        generation: u64,
        deadline: Instant,
    ) -> Result<Option<crate::chat::Snapshot>, ControlError> {
        match self.request_with_deadline(
            ClientRequest::ChatRead {
                chat_id,
                after_generation: Some(generation),
            },
            deadline,
        )? {
            ServerResponse::ChatSnapshot {
                chat_id: actual,
                snapshot,
            } if actual == chat_id => Ok(snapshot),
            ServerResponse::ChatUpdate {
                chat_id: actual,
                update,
            } if actual == chat_id
                && update.base_generation == generation
                && update.metadata.generation > generation =>
            {
                // A presentation delta carries complete current metadata for
                // the parent and children. The update wait needs no transcript
                // reconstruction, but must still enforce the delta's base.
                Ok(Some(update.metadata))
            }
            response => Err(unexpected_response(
                "the observed chat's publication",
                &response,
            )),
        }
    }

    /// The update-only source boundary uses only these qualified, non-launching
    /// operations. Every request shares its caller's absolute quiescence budget.
    pub(crate) fn update_quiescence_request(
        &mut self,
        request: ClientRequest,
        deadline: Instant,
    ) -> Result<ServerResponse, ControlError> {
        if !matches!(
            &request,
            ClientRequest::ChatList
                | ClientRequest::ChatListPage { .. }
                | ClientRequest::UpgradeImpact { .. }
                | ClientRequest::ChatCommand {
                    command: crate::chat::Command::Interrupt
                        | crate::chat::Command::StopSubagent { .. },
                    ..
                }
                | ClientRequest::Agent {
                    operation: crate::agent_execution::Operation::Directory(
                        crate::agent_execution::directory::Scope::All
                    ),
                    ..
                }
                | ClientRequest::Agent {
                    operation: crate::agent_execution::Operation::Control {
                        command: crate::agent_execution::Control::Interrupt {
                            including_subagents: false
                        },
                        ..
                    },
                    ..
                }
        ) {
            return Err(ControlError::Configure(io::Error::other(
                "Unqualified update quiescence operation",
            )));
        }
        self.request_with_deadline(request, deadline)
    }

    /// Capture a listed chat's transcript immediately before acting on it.
    /// This can recover source history, so it must never be used for polling.
    pub(crate) fn capture_chat_snapshot(
        &mut self,
        session: crate::chat::Session,
    ) -> Result<crate::chat::Snapshot, ControlError> {
        let id = session.id;
        self.attached_chats.insert(id);
        let result = match self.request_strict(ClientRequest::ChatAttach {
            session: session.clone(),
        }) {
            Ok(ServerResponse::ChatAttached {
                session: attached,
                snapshot,
            }) if attached == session => Ok(snapshot),
            Ok(response) => Err(unexpected_response(
                "the reviewed chat's history",
                &response,
            )),
            Err(error @ ControlError::Remote { .. }) => {
                self.attached_chats.remove(&id);
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        let detached = self.request_strict(ClientRequest::ChatDetach { chat_id: id });
        if matches!(detached, Ok(ServerResponse::Detached)) {
            self.attached_chats.remove(&id);
        }
        match detached {
            Ok(ServerResponse::Detached) => result,
            Ok(response) => Err(unexpected_response("chat history detachment", &response)),
            Err(error) => Err(error),
        }
    }

    /// Closes a native chat this client did not open.
    ///
    /// The daemon honours a close only from an attached client, so this
    /// attaches first with the session as the inventory reported it. Closing
    /// interrupts the provider's work and frees the conversation; it is what
    /// worktree deletion does to the chats still running inside the directory.
    /// Its response deadline covers the provider's interruption and process
    /// termination grace periods; success still requires confirmed teardown.
    ///
    /// Attached, this connection is sent the chat's notifications until the
    /// close removes it - the interrupt the close delivers is itself reported
    /// as activity - so they are expected between the requests' responses.
    pub fn close_chat(&mut self, session: crate::chat::Session) -> Result<(), ControlError> {
        self.close_attached_chat(session, |_| true).map(|_| ())
    }

    /// The updater keeps the source's final transcript page after its own
    /// confirmed teardown, including output produced during interruption.
    pub fn close_chat_with_snapshot(
        &mut self,
        session: crate::chat::Session,
    ) -> Result<crate::chat::Snapshot, ControlError> {
        let reviewed = session.clone();
        self.close_attached_chat(session, |attached| attached == &reviewed)
    }

    fn close_attached_chat(
        &mut self,
        session: crate::chat::Session,
        accepts_attachment: impl Fn(&crate::chat::Session) -> bool,
    ) -> Result<crate::chat::Snapshot, ControlError> {
        let chat_id = session.id;
        // The daemon subscribes this connection before it answers the
        // attachment, so the chat's notifications can arrive ahead of that
        // answer.
        self.attached_chats.insert(chat_id);
        let closed = match self.request_strict(ClientRequest::ChatAttach { session }) {
            Ok(ServerResponse::ChatAttached {
                session: attached, ..
            }) if accepts_attachment(&attached) => self
                .request_with_deadline(
                    ClientRequest::ChatClose { chat_id },
                    Instant::now() + CHAT_CLOSE_TIMEOUT,
                )
                .and_then(|response| match response {
                    ServerResponse::ChatClosed { snapshot, .. } => Ok(snapshot),
                    response => Err(unexpected_response("a native chat close", &response)),
                }),
            Ok(response) => Err(unexpected_response("a native chat attachment", &response)),
            // The daemon refuses an attachment before it subscribes anyone.
            Err(error @ ControlError::Remote { .. }) => {
                self.attached_chats.remove(&chat_id);
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        let detached = match &closed {
            // The daemon removed the chat, and every notification about it,
            // before answering.
            Ok(_) => true,
            // The daemon answered, so the connection is still in step and can
            // stop the notifications of a chat it did not close.
            Err(ControlError::Remote { .. } | ControlError::UnexpectedResponse { .. }) => matches!(
                self.request_strict(ClientRequest::ChatDetach { chat_id }),
                Ok(ServerResponse::Detached)
            ),
            Err(_) => false,
        };
        if detached {
            self.attached_chats.remove(&chat_id);
        }
        closed
    }

    pub fn begin_chat_close(
        &mut self,
        receipt: uuid::Uuid,
        session: crate::chat::Session,
    ) -> Result<(), ControlError> {
        match self.request_strict(ClientRequest::BeginChatClose { receipt, session })? {
            ServerResponse::Accepted => Ok(()),
            response => Err(unexpected_response("acceptance of a chat close", &response)),
        }
    }

    pub fn read_chat_close(
        &mut self,
        receipt: uuid::Uuid,
    ) -> Result<crate::terminal_ipc::ChatCloseOutcome, ControlError> {
        match self.request_strict(ClientRequest::ReadChatClose { receipt })? {
            ServerResponse::ChatCloseOutcome(outcome) => Ok(outcome),
            response => Err(unexpected_response("a chat close outcome", &response)),
        }
    }

    pub fn acknowledge_chat_close(&mut self, receipt: uuid::Uuid) -> Result<(), ControlError> {
        match self.request_strict(ClientRequest::AcknowledgeChatClose { receipt })? {
            ServerResponse::Accepted => Ok(()),
            response => Err(unexpected_response(
                "acknowledgement of a chat close outcome",
                &response,
            )),
        }
    }

    /// Proves teardown without reopening provider history or creating an actor.
    pub fn close_retained_chat(
        &mut self,
        session: crate::chat::Session,
    ) -> Result<(), ControlError> {
        match self.request_with_deadline(
            ClientRequest::ChatCloseRetained { session },
            Instant::now() + RETAINED_CHAT_CLOSE_TIMEOUT,
        )? {
            ServerResponse::Accepted => Ok(()),
            response => Err(unexpected_response(
                "retained native owner teardown",
                &response,
            )),
        }
    }

    /// What still runs for a conversation whose Cagents helper died, after
    /// ending those of `end` proved to be the conversation's; see
    /// [`ClientRequest::ChatLostProcesses`].
    pub fn lost_chat_processes(
        &mut self,
        session: crate::chat::Session,
        end: Vec<crate::terminal::ipc::ProcessStart>,
    ) -> Result<Vec<crate::terminal::ipc::LostProcess>, ControlError> {
        match self.request_with_deadline(
            ClientRequest::ChatLostProcesses { session, end },
            Instant::now() + LOST_PROCESSES_TIMEOUT,
        )? {
            ServerResponse::ChatLostProcesses { processes } => Ok(processes),
            response => Err(unexpected_response(
                "a lost conversation's processes",
                &response,
            )),
        }
    }

    pub fn prepare_chat_resume(
        &mut self,
        source: crate::chat::Session,
    ) -> Result<crate::chat::Session, ControlError> {
        match self.request_strict(ClientRequest::ChatPrepareResume { source })? {
            ServerResponse::ChatResumePrepared { session } => Ok(session),
            response => Err(unexpected_response(
                "a prepared conversation resume",
                &response,
            )),
        }
    }

    /// Prepare an exact successor while preserving the old provider's
    /// verified final queue, even when later preparation is refused.
    pub fn prepare_chat_resume_with_queue(
        &mut self,
        source: crate::chat::Session,
    ) -> Result<PreparedChatResume, ControlError> {
        let expected = source.id;
        match self.request_strict(ClientRequest::ChatPrepareResumeWithQueue { source })? {
            ServerResponse::ChatResumePreparedWithQueue {
                source,
                queued,
                prepared,
            } if source == expected => {
                let queued = queued
                    .map(|first| {
                        crate::terminal_ipc::collect_exited_queue(
                            source,
                            first,
                            |request| self.request_strict(request),
                            || ControlError::InvalidExitedQueuePage,
                        )
                    })
                    .transpose()?;
                Ok((queued, prepared))
            }
            response => Err(unexpected_response(
                "a prepared conversation resume with its exact final queue",
                &response,
            )),
        }
    }

    /// A completed native actor's exact held input, without preparing or
    /// launching a successor. An unavailable receipt is distinct from empty.
    pub fn read_exited_chat_queue(
        &mut self,
        source: crate::chat::Session,
    ) -> Result<Option<crate::chat::ExitedQueue>, ControlError> {
        self.read_exited_chat_queue_bounded(source, None)
    }

    pub(crate) fn read_exited_chat_queue_bounded(
        &mut self,
        source: crate::chat::Session,
        max_bytes: Option<usize>,
    ) -> Result<Option<crate::chat::ExitedQueue>, ControlError> {
        let expected = source.id;
        match self.request_strict(ClientRequest::ChatReadExitedQueue {
            source,
            execution: None,
        })? {
            ServerResponse::ChatExitedQueue { source, queued } if source == expected => queued
                .filter(|first| max_bytes.is_none_or(|limit| first.total as usize <= limit))
                .map(|first| {
                    crate::terminal_ipc::collect_exited_queue(
                        source,
                        first,
                        |request| self.request_strict(request),
                        || ControlError::InvalidExitedQueuePage,
                    )
                })
                .transpose(),
            response => Err(unexpected_response(
                "a completed chat's exact queue",
                &response,
            )),
        }
    }

    /// Release a completed queue after the exact input and its replay
    /// checkpoint have been saved together.
    pub fn commit_exited_chat_queue(
        &mut self,
        source: crate::chat::Session,
        queue_ids: Vec<String>,
    ) -> Result<(), ControlError> {
        match self.request_strict(ClientRequest::ChatCommitExitedQueue { source, queue_ids })? {
            ServerResponse::Accepted => Ok(()),
            response => Err(unexpected_response(
                "an exited queue acknowledgement",
                &response,
            )),
        }
    }

    /// The exact recipient's captured provider account, resolved by the
    /// daemon hosting it rather than the machine running the window.
    pub fn chat_queue_recipient_scope(
        &mut self,
        session: crate::chat::Session,
    ) -> Result<Option<[u8; 32]>, ControlError> {
        let expected = session.id;
        match self.request_strict(ClientRequest::ChatQueueRecipientScope { session })? {
            ServerResponse::ChatQueueRecipientScope {
                source,
                account_scope,
            } if source == expected => Ok(account_scope),
            response => Err(unexpected_response(
                "a chat's captured queue scope",
                &response,
            )),
        }
    }

    pub fn resolve_upgrade_chat(
        &mut self,
        source: crate::chat::Session,
    ) -> Result<crate::chat::Session, ControlError> {
        match self.request_strict(ClientRequest::ResolveUpgradeChat { source })? {
            ServerResponse::UpgradeChatResolved { session } => Ok(session),
            response => Err(unexpected_response("a restored native chat", &response)),
        }
    }

    pub fn spawn(
        &mut self,
        session: TerminalSession,
        options: TerminalSpawnOptions,
    ) -> Result<TerminalDescriptor, ControlError> {
        let expected = session.id;
        let response = self.request_attached_with_deadline(
            ClientRequest::Spawn { session, options },
            expected,
            Instant::now() + TERMINAL_SPAWN_REPLY_TIMEOUT,
        )?;
        let terminal = match response {
            ServerResponse::Spawned { terminal } if terminal.session.id == expected => terminal,
            ServerResponse::Spawned { terminal } => {
                return Err(ControlError::TerminalMismatch {
                    expected,
                    actual: terminal.session.id,
                });
            }
            response => return Err(unexpected_response("a spawned terminal", &response)),
        };
        self.terminal_streams.insert(expected);
        self.read_attachment_replay(expected)?;
        Ok(terminal)
    }

    pub fn retry_pending_terminal_save(
        &mut self,
        pane: crate::model::CardId,
        terminal_id: TerminalId,
    ) -> Result<(), ControlError> {
        match self.request_strict(ClientRequest::RetryPendingTerminalSave { pane, terminal_id })? {
            ServerResponse::Accepted => Ok(()),
            response => Err(unexpected_response(
                "a terminal save acknowledgement",
                &response,
            )),
        }
    }

    pub fn complete_pending_terminal(
        &mut self,
        pane: crate::model::CardId,
        terminal_id: TerminalId,
        options: TerminalSpawnOptions,
    ) -> Result<TerminalDescriptor, ControlError> {
        // Persistence can fail after publication subscribed this connection.
        // Keep receiving this exact worker's output during recovery RPCs even
        // when completion returns an error; envelope and foreign-ID checks stay.
        self.terminal_streams.insert(terminal_id);
        let response = self.request_attached(
            ClientRequest::CompletePendingTerminal {
                pane,
                terminal_id,
                options,
            },
            terminal_id,
        )?;
        let terminal = match response {
            ServerResponse::Spawned { terminal } if terminal.session.id == terminal_id => terminal,
            ServerResponse::Spawned { terminal } => {
                return Err(ControlError::TerminalMismatch {
                    expected: terminal_id,
                    actual: terminal.session.id,
                });
            }
            response => return Err(unexpected_response("a reserved terminal", &response)),
        };
        self.read_attachment_replay(terminal_id)?;
        Ok(terminal)
    }

    pub fn write(&mut self, terminal_id: TerminalId, bytes: Vec<u8>) -> Result<(), ControlError> {
        self.attach_and_synchronize(terminal_id)?;
        let action = self.expect_accepted(ClientRequest::Input { terminal_id, bytes }, terminal_id);
        self.finish_attachment(terminal_id, action)
    }

    pub fn close_terminal(&mut self, terminal_id: TerminalId) -> Result<(), ControlError> {
        self.attach_and_synchronize(terminal_id)?;
        let action = self
            .request_attached_with_deadline(
                ClientRequest::ShutdownTerminal { terminal_id },
                terminal_id,
                Instant::now() + TERMINAL_CLOSE_TIMEOUT,
            )
            .and_then(|response| match response {
                ServerResponse::Accepted => Ok(()),
                response => Err(unexpected_response("request acceptance", &response)),
            });
        match action {
            // Accepted confirms retirement, which already removed this
            // subscription. Detaching that retired ID would hide success.
            Ok(()) => Ok(()),
            Err(error) => self.finish_attachment(terminal_id, Err(error)),
        }
    }

    pub fn release_completed_terminal(
        &mut self,
        session: crate::model::TerminalSession,
        allow_active: bool,
    ) -> Result<terminal::ipc::TerminalCloseResult, ControlError> {
        let id = session.id;
        // A completed PTY can still own a native provider actor. Its explicit
        // close must allow the same bounded teardown as closing the chat.
        match self.request_with_deadline(
            ClientRequest::ReleaseCompletedTerminal {
                session,
                allow_active,
            },
            Instant::now() + CHAT_CLOSE_TIMEOUT,
        )? {
            ServerResponse::TerminalCloseChecked {
                terminal_id,
                outcome,
            } if terminal_id == id => Ok(outcome),
            response => Err(unexpected_response("completed terminal release", &response)),
        }
    }

    pub fn terminal_removal_basis(
        &mut self,
        source: crate::model::TerminalSession,
    ) -> Result<crate::workspace_model::views::TerminalRemovalBasis, ControlError> {
        match self.request_strict(ClientRequest::ReadTerminalRemovalBasis { source })? {
            ServerResponse::TerminalRemovalBasis(basis) => Ok(basis),
            response => Err(unexpected_response("terminal removal basis", &response)),
        }
    }

    pub fn captured_terminal_removal_basis(
        &mut self,
        capture: crate::workspace_model::views::CapturedTerminalSource,
    ) -> Result<crate::workspace_model::views::TerminalRemovalBasis, ControlError> {
        match self.request_strict(ClientRequest::ReadCapturedTerminalRemovalBasis { capture })? {
            ServerResponse::TerminalRemovalBasis(basis) => Ok(basis),
            response => Err(unexpected_response("captured terminal source", &response)),
        }
    }

    pub fn close_terminal_source(
        &mut self,
        session: crate::model::TerminalSession,
        basis: crate::workspace_model::views::TerminalRemovalBasis,
        completed_only: bool,
        allow_active: bool,
    ) -> Result<terminal::ipc::TerminalCloseResult, ControlError> {
        self.close_captured_terminal_source(session, basis, completed_only, allow_active, None)
    }

    pub fn close_captured_terminal_source(
        &mut self,
        session: crate::model::TerminalSession,
        basis: crate::workspace_model::views::TerminalRemovalBasis,
        completed_only: bool,
        allow_active: bool,
        capture: Option<crate::workspace_model::views::CapturedTerminalSource>,
    ) -> Result<terminal::ipc::TerminalCloseResult, ControlError> {
        let terminal_id = session.id;
        if !completed_only && let Err(error) = self.attach_and_synchronize(terminal_id) {
            // The cleanup request has not been sent. Keep disappearance
            // distinct from an unconfirmed reply after cleanup admission.
            return Err(match error {
                ControlError::Remote {
                    code: ProtocolErrorCode::TerminalNotFound,
                    retryable: false,
                    ..
                } => ControlError::Remote {
                    code: ProtocolErrorCode::TerminalCloseSourceAbsent,
                    message: terminal::ipc::TERMINAL_CLOSE_SOURCE_ABSENT.into(),
                    retryable: false,
                },
                error => error,
            });
        }
        let request = ClientRequest::CloseTerminalSource {
            session,
            basis,
            completed_only,
            allow_active,
            capture,
        };
        let result = (if completed_only {
            self.request_with_deadline(request, Instant::now() + CHAT_CLOSE_TIMEOUT)
        } else {
            self.request_attached_with_deadline(
                request,
                terminal_id,
                Instant::now() + TERMINAL_CLOSE_TIMEOUT,
            )
        })
        .and_then(|response| match response {
            ServerResponse::TerminalCloseChecked {
                terminal_id: actual,
                outcome,
            } if actual == terminal_id => Ok(outcome),
            response => Err(unexpected_response(
                "a source-checked terminal close",
                &response,
            )),
        });
        if completed_only || matches!(result, Ok(terminal::ipc::TerminalCloseResult::Closed)) {
            result
        } else {
            self.finish_attachment(terminal_id, result)
        }
    }

    pub fn close_terminal_checked(
        &mut self,
        terminal_id: TerminalId,
        allow_active: bool,
    ) -> Result<terminal::ipc::TerminalCloseResult, ControlError> {
        self.attach_and_synchronize(terminal_id)?;
        let action = self
            .request_attached_with_deadline(
                ClientRequest::CloseTerminalChecked {
                    terminal_id,
                    allow_active,
                },
                terminal_id,
                Instant::now() + TERMINAL_CLOSE_TIMEOUT,
            )
            .and_then(|response| match response {
                ServerResponse::TerminalCloseChecked {
                    terminal_id: actual,
                    outcome,
                } if actual == terminal_id => Ok(outcome),
                response => Err(unexpected_response("a checked terminal close", &response)),
            });
        match action {
            Ok(terminal::ipc::TerminalCloseResult::Closed) => {
                Ok(terminal::ipc::TerminalCloseResult::Closed)
            }
            // Active, unknown, and failed decisions still own the ordinary
            // attachment cleanup path; preserve its existing error behavior.
            result => self.finish_attachment(terminal_id, result),
        }
    }

    pub fn snapshot(&mut self, terminal_id: TerminalId) -> Result<RenderedSnapshot, ControlError> {
        self.attach_and_synchronize(terminal_id)?;
        let visible = self.expect_accepted(
            ClientRequest::SetVisibility {
                terminal_id,
                visibility: TerminalVisibility::Visible,
            },
            terminal_id,
        );
        let result = match visible {
            Ok(()) => self.snapshot_until(terminal_id, Instant::now() + io_timeout()),
            Err(error) => Err(error),
        };
        self.finish_visible_attachment(terminal_id, result)
    }

    pub fn wait_for_text(
        &mut self,
        terminal_id: TerminalId,
        text: &str,
        timeout: Duration,
    ) -> Result<RenderedSnapshot, ControlError> {
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or(ControlError::InvalidTimeout)?;
        self.attach_and_synchronize(terminal_id)?;
        let visible = self.expect_accepted(
            ClientRequest::SetVisibility {
                terminal_id,
                visibility: TerminalVisibility::Visible,
            },
            terminal_id,
        );
        let result = match visible {
            Ok(()) => self.wait_attached(terminal_id, text, deadline),
            Err(error) => Err(error),
        };
        self.finish_visible_attachment(terminal_id, result)
    }

    pub fn shutdown_preflight(&mut self) -> Result<ShutdownPreflight, ControlError> {
        match self.request_strict(ClientRequest::ShutdownV1 {
            version: SHUTDOWN_VERSION,
            operation: ShutdownOperation::Preflight,
        })? {
            ServerResponse::ShutdownPreflight(preflight) => Ok(preflight),
            ServerResponse::ShutdownOutcome(outcome) => {
                Err(ControlError::ShutdownRejected(outcome))
            }
            response => Err(unexpected_response("shutdown preflight", &response)),
        }
    }

    pub fn prepare_upgrade(
        &mut self,
        capability: ShutdownCapability,
        relaunch_agents: bool,
    ) -> Result<(u64, u64), ControlError> {
        match self.request_strict(ClientRequest::PrepareUpgrade {
            capability,
            relaunch_agents,
        })? {
            ServerResponse::UpgradePrepared { terminals, chats } => Ok((terminals, chats)),
            response => Err(unexpected_response("an upgrade checkpoint", &response)),
        }
    }

    pub fn upgrade_impact(
        &mut self,
        policy: crate::update::impact::Policy,
    ) -> Result<crate::update::impact::DaemonImpact, ControlError> {
        self.upgrade_impact_with_deadline(policy, Instant::now() + Duration::from_secs(30))
    }

    /// Preview may scan a large owned inventory. Its complete operation has a
    /// separate budget; individual reads and unsolicited traffic cannot renew it.
    pub(crate) fn upgrade_impact_with_deadline(
        &mut self,
        policy: crate::update::impact::Policy,
        deadline: Instant,
    ) -> Result<crate::update::impact::DaemonImpact, ControlError> {
        match self.request_with_deadline(ClientRequest::UpgradeImpact { policy }, deadline)? {
            ServerResponse::UpgradeImpact(impact) => Ok(impact),
            response => Err(unexpected_response("update impact", &response)),
        }
    }

    pub fn prepare_confirmed_upgrade(
        &mut self,
        impact: crate::update::impact::DaemonImpact,
        relaunch_agents: bool,
    ) -> Result<(u64, u64), ControlError> {
        match self.request_with_deadline(
            ClientRequest::PrepareConfirmedUpgrade {
                impact,
                relaunch_agents,
            },
            Instant::now() + Duration::from_secs(60),
        )? {
            ServerResponse::UpgradePrepared { terminals, chats } => Ok((terminals, chats)),
            response => Err(unexpected_response(
                "confirmed upgrade checkpoint",
                &response,
            )),
        }
    }

    pub fn daemon_version(&mut self) -> Result<String, ControlError> {
        match self.request_strict(ClientRequest::BuildInfo)? {
            ServerResponse::BuildInfo { version } => Ok(version),
            response => Err(unexpected_response("daemon build information", &response)),
        }
    }

    /// The provider CLIs visible to the selected daemon.
    pub fn provider_status(
        &mut self,
    ) -> Result<Vec<crate::account::provider_install::ProviderStatus>, ControlError> {
        self.provider_operation(ClientRequest::ProviderStatus, Duration::from_secs(20))
    }

    /// Check the official release channel and update an eligible installation.
    pub fn provider_update(
        &mut self,
        provider: crate::agent::Provider,
    ) -> Result<Vec<crate::account::provider_install::ProviderStatus>, ControlError> {
        self.provider_operation(
            ClientRequest::ProviderUpdate { provider },
            PROVIDER_MAINTENANCE_TIMEOUT,
        )
    }

    /// Provision a managed install without replacing an existing external CLI.
    pub fn provider_manage(
        &mut self,
        provider: crate::agent::Provider,
    ) -> Result<Vec<crate::account::provider_install::ProviderStatus>, ControlError> {
        self.provider_operation(
            ClientRequest::ProviderManage { provider },
            PROVIDER_MAINTENANCE_TIMEOUT,
        )
    }

    fn provider_operation(
        &mut self,
        request: ClientRequest,
        timeout: Duration,
    ) -> Result<Vec<crate::account::provider_install::ProviderStatus>, ControlError> {
        match self.request_with_deadline(request, Instant::now() + timeout)? {
            ServerResponse::ProviderStatus(providers) => Ok(providers),
            response => Err(unexpected_response("provider status", &response)),
        }
    }

    /// Answered during startup recovery, when other requests are refused.
    pub fn startup_state(&mut self) -> Result<terminal::ipc::StartupState, ControlError> {
        self.startup_state_with_deadline(Instant::now() + io_timeout())
    }

    pub(crate) fn startup_state_with_deadline(
        &mut self,
        deadline: Instant,
    ) -> Result<terminal::ipc::StartupState, ControlError> {
        match self.request_with_deadline(ClientRequest::StartupState, deadline)? {
            ServerResponse::StartupState(state) => Ok(state),
            response => Err(unexpected_response("daemon startup state", &response)),
        }
    }

    pub fn shutdown_with_policy(
        &mut self,
        require_empty: bool,
        expected_generation: Option<u64>,
    ) -> Result<ShutdownOutcome, ControlError> {
        self.shutdown_operation(ShutdownOperation::Stop {
            require_empty,
            expected_generation,
        })
    }

    pub fn confirm_shutdown(
        &mut self,
        capability: ShutdownCapability,
    ) -> Result<ShutdownOutcome, ControlError> {
        self.shutdown_operation(ShutdownOperation::Confirm { capability })
    }

    fn shutdown_operation(
        &mut self,
        operation: ShutdownOperation,
    ) -> Result<ShutdownOutcome, ControlError> {
        match self.request_strict(ClientRequest::ShutdownV1 {
            version: SHUTDOWN_VERSION,
            operation,
        })? {
            ServerResponse::ShutdownOutcome(outcome) => Ok(outcome),
            response => Err(unexpected_response("shutdown outcome", &response)),
        }
    }

    fn wait_attached(
        &mut self,
        terminal_id: TerminalId,
        text: &str,
        deadline: Instant,
    ) -> Result<RenderedSnapshot, ControlError> {
        loop {
            if Instant::now() >= deadline {
                return Err(ControlError::WaitTimeout {
                    terminal_id,
                    text: text.to_owned(),
                });
            }
            self.limit_read_timeout(deadline)?;
            match self.request_snapshot(terminal_id) {
                Ok(Some(snapshot)) if snapshot.text.contains(text) => {
                    self.restore_read_timeout()?;
                    return Ok(snapshot);
                }
                Ok(_) => {}
                Err(error) if is_timeout_error(&error) => {
                    return Err(ControlError::WaitTimeout {
                        terminal_id,
                        text: text.to_owned(),
                    });
                }
                Err(error) => return Err(error),
            }
            let now = Instant::now();
            if now < deadline {
                thread::sleep(WAIT_POLL_INTERVAL.min(deadline.saturating_duration_since(now)));
            }
        }
    }

    fn snapshot_until(
        &mut self,
        terminal_id: TerminalId,
        deadline: Instant,
    ) -> Result<RenderedSnapshot, ControlError> {
        loop {
            if Instant::now() >= deadline {
                return Err(ControlError::SnapshotTimeout);
            }
            self.limit_read_timeout(deadline)?;
            match self.request_snapshot(terminal_id) {
                Ok(Some(snapshot)) => {
                    self.restore_read_timeout()?;
                    return Ok(snapshot);
                }
                Ok(None) => {}
                Err(error) if is_timeout_error(&error) => {
                    return Err(ControlError::SnapshotTimeout);
                }
                Err(error) => return Err(error),
            }
            thread::sleep(SNAPSHOT_RETRY_INTERVAL);
        }
    }

    fn request_snapshot(
        &mut self,
        terminal_id: TerminalId,
    ) -> Result<Option<RenderedSnapshot>, ControlError> {
        let response = self.request_attached(
            ClientRequest::Snapshot {
                terminal_id,
                after_generation: 0,
            },
            terminal_id,
        )?;
        match response {
            ServerResponse::Snapshot {
                terminal_id: actual,
                snapshot,
            } if actual == terminal_id => {
                if let Some(snapshot) = snapshot {
                    let generation = snapshot.generation;
                    let rendered = RenderedSnapshot::from_snapshot(terminal_id, snapshot)?;
                    self.expect_accepted(
                        ClientRequest::AcknowledgeRedraw {
                            terminal_id,
                            generation,
                        },
                        terminal_id,
                    )?;
                    Ok(Some(rendered))
                } else {
                    Ok(None)
                }
            }
            ServerResponse::Snapshot {
                terminal_id: actual,
                ..
            } => Err(ControlError::TerminalMismatch {
                expected: terminal_id,
                actual,
            }),
            response => Err(unexpected_response("a terminal snapshot", &response)),
        }
    }

    fn attach_and_synchronize(
        &mut self,
        terminal_id: TerminalId,
    ) -> Result<TerminalDescriptor, ControlError> {
        let response = self.request_attached(
            ClientRequest::Attach {
                terminal_id,
                after_generation: 0,
                after_event_sequence: 0,
            },
            terminal_id,
        )?;
        let terminal = match response {
            ServerResponse::Attached { terminal } if terminal.session.id == terminal_id => terminal,
            ServerResponse::Attached { terminal } => {
                return Err(ControlError::TerminalMismatch {
                    expected: terminal_id,
                    actual: terminal.session.id,
                });
            }
            response => return Err(unexpected_response("a terminal attachment", &response)),
        };
        self.terminal_streams.insert(terminal_id);
        self.read_attachment_replay(terminal_id)?;
        Ok(terminal)
    }

    fn read_attachment_replay(&mut self, terminal_id: TerminalId) -> Result<(), ControlError> {
        loop {
            let envelope = self.read_envelope()?;
            self.validate_pinned_envelope(&envelope)?;
            if envelope.request_id.is_some() {
                return Err(ControlError::RequestIdMismatch {
                    expected: self.next_request_id,
                    actual: envelope.request_id,
                });
            }
            match envelope.message {
                ServerMessage::TerminalWorker {
                    terminal_id: actual,
                    ..
                }
                | ServerMessage::Redraw {
                    terminal_id: actual,
                    ..
                }
                | ServerMessage::Snapshot {
                    terminal_id: actual,
                    ..
                }
                | ServerMessage::TerminalObserved {
                    terminal_id: actual,
                    ..
                }
                | ServerMessage::Event {
                    terminal_id: actual,
                    ..
                } if actual == terminal_id => {}
                ServerMessage::Synchronized {
                    terminal_id: actual,
                    ..
                } if actual == terminal_id => return Ok(()),
                // A subscribed connection can be told about another client's
                // terminal at any point, including mid-replay.
                message => {
                    if let Some(message) = self.absorb(message) {
                        return Err(ControlError::UnexpectedMessage {
                            expected: "the terminal attachment replay",
                            actual: message_name(&message),
                        });
                    }
                }
            }
        }
    }

    fn finish_attachment<T>(
        &mut self,
        terminal_id: TerminalId,
        result: Result<T, ControlError>,
    ) -> Result<T, ControlError> {
        let detached = self.detach(terminal_id);
        match result {
            Err(error) => Err(error),
            Ok(value) => detached.map(|()| value),
        }
    }

    fn finish_visible_attachment<T>(
        &mut self,
        terminal_id: TerminalId,
        result: Result<T, ControlError>,
    ) -> Result<T, ControlError> {
        let restored = self.restore_read_timeout();
        let hidden = self.expect_accepted(
            ClientRequest::SetVisibility {
                terminal_id,
                visibility: TerminalVisibility::Hidden,
            },
            terminal_id,
        );
        let detached = self.detach(terminal_id);
        match result {
            Err(error) => Err(error),
            Ok(value) => {
                restored?;
                hidden?;
                detached?;
                Ok(value)
            }
        }
    }

    fn detach(&mut self, terminal_id: TerminalId) -> Result<(), ControlError> {
        match self.request_attached(ClientRequest::Detach { terminal_id }, terminal_id)? {
            ServerResponse::Detached => Ok(()),
            response => Err(unexpected_response("a terminal detach", &response)),
        }
    }

    fn expect_accepted(
        &mut self,
        request: ClientRequest,
        terminal_id: TerminalId,
    ) -> Result<(), ControlError> {
        match self.request_attached(request, terminal_id)? {
            ServerResponse::Accepted => Ok(()),
            response => Err(unexpected_response("request acceptance", &response)),
        }
    }

    /// `request` as the calling session makes it on the selected device.
    ///
    /// A session's own capability names it only to this computer's daemon.
    /// On another device, the first request that carries it proves the
    /// session's lineage on this connection instead: the device sends a
    /// nonce, this computer's daemon signs it if a person allowed sessions
    /// here to use the device, and the device answers with a capability for
    /// that lineage, which every request of this connection then carries.
    ///
    /// The capability lapses unless the connection proves itself again, so
    /// a proved connection does so every
    /// [`CAPABILITY_RENEWAL`](crate::device_trust::CAPABILITY_RENEWAL) before
    /// its next request, whatever it is. This computer's daemon then vouches
    /// for the session as it is now: refusing once agents are denied, the
    /// device unlinked or the session ended, and with its current mode.
    fn for_device_with(
        &mut self,
        request: ClientRequest,
        sign: Signer,
        deadline: Option<Instant>,
    ) -> Result<ClientRequest, ControlError> {
        if let Some(peer) = &self.device_peer
            && peer.proved.elapsed() >= crate::device_trust::CAPABILITY_RENEWAL
            // A proof's own requests, which renewing sends.
            && !matches!(
                request,
                ClientRequest::PeerChallenge | ClientRequest::PeerAuthenticate { .. }
            )
        {
            let (session, device) = (peer.session.clone(), peer.device.clone());
            // A refusal ends the connection's use of the device; nothing
            // falls back to the capability it held.
            self.device_peer = None;
            // Timed from before the device issues it, so it is renewed early
            // rather than late.
            let proved = Instant::now();
            self.device_peer = Some(DevicePeer {
                capability: self.prove_session(session.clone(), &device, sign, deadline)?,
                proved,
                session,
                device,
            });
        }
        let session = match &request {
            ClientRequest::Agent { authority, .. }
            | ClientRequest::Automation { authority, .. }
            | ClientRequest::Authenticate { authority } => authority,
            _ => return Ok(request),
        };
        let Some(device) = crate::device::selected() else {
            return Ok(request);
        };
        if session.token().is_none() {
            return Ok(request);
        }
        let peer = match &self.device_peer {
            Some(peer) => peer.capability.clone(),
            None => {
                let proved = Instant::now();
                let peer = self.prove_session(session.clone(), &device.name, sign, deadline)?;
                self.device_peer = Some(DevicePeer {
                    capability: peer.clone(),
                    proved,
                    session: session.clone(),
                    device: device.name.clone(),
                });
                peer
            }
        };
        Ok(match request {
            ClientRequest::Agent { operation, .. } => ClientRequest::Agent {
                authority: peer,
                operation,
            },
            ClientRequest::Automation { operation, .. } => ClientRequest::Automation {
                authority: peer,
                operation,
            },
            ClientRequest::Authenticate { .. } => ClientRequest::Authenticate { authority: peer },
            request => request,
        })
    }

    fn device_proof_request(
        &mut self,
        request: ClientRequest,
        deadline: Option<Instant>,
    ) -> Result<ServerResponse, ControlError> {
        match deadline {
            Some(deadline) => {
                self.request_until(request, None, RequestDeadline::TerminalList(deadline))
            }
            None => self.request_strict(request),
        }
    }

    fn prove_session(
        &mut self,
        session: Authority,
        device: &str,
        sign: Signer,
        deadline: Option<Instant>,
    ) -> Result<Authority, ControlError> {
        // A daemon that answered, refusing or unable to use its device
        // links, is not a connection failure: say which computer and why,
        // rather than suggest starting the device's daemon.
        let answered = |whose: String| {
            move |error: ControlError| match error {
                ControlError::Remote {
                    code: ProtocolErrorCode::PermissionDenied,
                    message,
                    ..
                } => ControlError::DeviceAccess(message),
                ControlError::Remote {
                    code: ProtocolErrorCode::Internal,
                    message,
                    ..
                } => ControlError::DeviceAccess(format!("{whose}: {message}")),
                error => error,
            }
        };
        let nonce = match self.device_proof_request(ClientRequest::PeerChallenge, deadline)? {
            ServerResponse::PeerChallenge { nonce } => nonce,
            response => return Err(unexpected_response("a device challenge", &response)),
        };
        let (peer, claim, proof) = match sign(
            ClientRequest::SignDeviceChallenge {
                authority: session,
                device: device.to_owned(),
                nonce,
            },
            deadline,
        )
        .map_err(answered(
            "This computer could not vouch for the session".to_owned(),
        ))? {
            ServerResponse::DeviceProof { peer, claim, proof } => (peer, claim, proof),
            response => return Err(unexpected_response("a device proof", &response)),
        };
        match self
            .device_proof_request(
                ClientRequest::PeerAuthenticate { peer, claim, proof },
                deadline,
            )
            .map_err(answered(format!(
                "{device} could not check this computer's proof"
            )))? {
            ServerResponse::PeerAuthenticated { authority } => Ok(authority),
            response => Err(unexpected_response("a device capability", &response)),
        }
    }

    /// A person's request about this daemon's device links and peers.
    pub fn device_trust(
        &mut self,
        request: crate::device_trust::Request,
    ) -> Result<crate::device_trust::Reply, ControlError> {
        match self.request_strict(ClientRequest::DeviceTrust { request })? {
            ServerResponse::DeviceTrust(reply) => Ok(reply),
            response => Err(unexpected_response("a device link reply", &response)),
        }
    }

    pub fn device_operation(
        &mut self,
        operation: crate::device_service::Operation,
    ) -> Result<crate::device_service::Reply, ControlError> {
        match self.request_with_deadline(
            ClientRequest::DeviceOperation { operation },
            Instant::now() + DEVICE_OPERATION_DEADLINE,
        )? {
            ServerResponse::DeviceOperation { reply } => Ok(reply),
            response => Err(unexpected_response("device operation", &response)),
        }
    }

    /// Exercises the public control wire in host integration fixtures.
    #[cfg(all(any(test, feature = "test-support"), feature = "host"))]
    pub fn fixture_request(
        &mut self,
        request: ClientRequest,
    ) -> Result<ServerResponse, ControlError> {
        self.request_strict(request)
    }

    fn request_strict(&mut self, request: ClientRequest) -> Result<ServerResponse, ControlError> {
        self.request(request, None)
    }

    fn request_attached(
        &mut self,
        request: ClientRequest,
        terminal_id: TerminalId,
    ) -> Result<ServerResponse, ControlError> {
        self.request(request, Some(terminal_id))
    }

    fn request(
        &mut self,
        request: ClientRequest,
        streaming_terminal: Option<TerminalId>,
    ) -> Result<ServerResponse, ControlError> {
        self.request_inner(request, streaming_terminal, None)
    }

    fn request_with_deadline(
        &mut self,
        request: ClientRequest,
        deadline: Instant,
    ) -> Result<ServerResponse, ControlError> {
        self.request_until(request, None, RequestDeadline::Request(deadline))
    }

    fn request_attached_with_deadline(
        &mut self,
        request: ClientRequest,
        terminal_id: TerminalId,
        deadline: Instant,
    ) -> Result<ServerResponse, ControlError> {
        self.request_until(
            request,
            Some(terminal_id),
            RequestDeadline::Request(deadline),
        )
    }

    fn request_until(
        &mut self,
        request: ClientRequest,
        streaming_terminal: Option<TerminalId>,
        deadline: RequestDeadline,
    ) -> Result<ServerResponse, ControlError> {
        let result = self.request_inner(request, streaming_terminal, Some(deadline));
        let read_restored = self.restore_read_timeout();
        let write_restored = self
            .stream
            .set_write_timeout(Some(io_timeout()))
            .map_err(ControlError::Configure);
        // Restore both directions even when the request or either restoration fails.
        result.and_then(|response| read_restored.and(write_restored).map(|()| response))
    }

    fn request_inner(
        &mut self,
        request: ClientRequest,
        streaming_terminal: Option<TerminalId>,
        deadline: Option<RequestDeadline>,
    ) -> Result<ServerResponse, ControlError> {
        let inventory_deadline = match deadline {
            Some(RequestDeadline::TerminalList(deadline)) => Some(deadline),
            _ => None,
        };
        let inventory_timed_out =
            || inventory_deadline.is_some_and(|deadline| Instant::now() >= deadline);
        if inventory_timed_out() {
            return Err(ControlError::TerminalListTimeout);
        }
        let request = self
            .for_device_with(request, sign_here, inventory_deadline)
            .map_err(|error| {
                if inventory_timed_out() {
                    ControlError::TerminalListTimeout
                } else {
                    error
                }
            })?;
        let (deadline, list_limited) = match deadline {
            None => (None, false),
            Some(RequestDeadline::Request(deadline)) => (Some(deadline), false),
            Some(RequestDeadline::TerminalList(deadline)) => {
                let per_request = Instant::now() + io_timeout();
                (Some(deadline.min(per_request)), deadline <= per_request)
            }
        };
        #[cfg(feature = "ui")]
        let health_request = crate::daemon_health::begin();
        let result = self
            .request_inner_unobserved(request, streaming_terminal, deadline)
            .map_err(|error| {
                // An exhausted inventory budget can give a responsive daemon
                // only a few milliseconds for its last page.
                if list_limited && is_timeout_error(&error) {
                    ControlError::TerminalListTimeout
                } else {
                    error
                }
            });
        #[cfg(feature = "ui")]
        crate::daemon_health::request(&self.stream, &result, health_request);
        result
    }

    fn request_inner_unobserved(
        &mut self,
        request: ClientRequest,
        streaming_terminal: Option<TerminalId>,
        deadline: Option<Instant>,
    ) -> Result<ServerResponse, ControlError> {
        let reply_timeout = deadline
            .map(|end| end.saturating_duration_since(Instant::now()))
            .unwrap_or(io_timeout());
        let request_id = self.next_request_id;
        self.next_request_id = self.next_request_id.wrapping_add(1);
        if self.next_request_id == 0 {
            self.next_request_id = 1;
        }
        let envelope = ClientEnvelope {
            version: self.protocol,
            request_id,
            proof: Some(self.proof.clone()),
            request,
        };
        if let Some(deadline) = deadline {
            // Only the holder's acknowledgement can need the longer spawn
            // budget. Sending its request must still use normal I/O.
            let write_deadline = if matches!(envelope.request, ClientRequest::Spawn { .. }) {
                deadline.min(Instant::now() + io_timeout())
            } else {
                deadline
            };
            write_frame_for(
                self.protocol,
                &mut DeadlineWriter::new(&mut self.stream, write_deadline),
                &envelope,
            )?;
        } else {
            write_frame_for(self.protocol, &mut self.stream, &envelope)?;
        }

        loop {
            let envelope = match deadline {
                Some(deadline) => read_server_frame_from(
                    self.protocol,
                    &mut DeadlineReader::new(&mut self.stream, deadline),
                )
                .map_err(|error| reply_error(error, Some(reply_timeout)))?
                .ok_or(ControlError::ConnectionClosed)?,
                None => self.read_envelope()?,
            };
            self.validate_pinned_envelope(&envelope)?;
            match envelope.request_id {
                Some(actual) if actual != request_id => {
                    return Err(ControlError::RequestIdMismatch {
                        expected: request_id,
                        actual: Some(actual),
                    });
                }
                Some(_) => return response_from_message(envelope.message),
                None => match self.absorb(envelope.message) {
                    None => {}
                    Some(message)
                        if streaming_terminal.is_some_and(|id| message_targets(&message, id)) => {}
                    // The daemon's notice that it is dropping this connection,
                    // such as an overflowing delivery queue, says why.
                    Some(ServerMessage::Error(error)) => {
                        return Err(ControlError::ConnectionRejected {
                            code: error.code,
                            message: error.message,
                            retryable: error.retryable,
                        });
                    }
                    Some(message) => {
                        return Err(ControlError::UnexpectedMessage {
                            expected: "a correlated response",
                            actual: message_name(&message),
                        });
                    }
                },
            }
        }
    }

    /// Takes an unsolicited message this connection asked for, or hands it
    /// back.
    ///
    /// Only a connection that subscribed or attached receives these, at any
    /// point between a request and its response, and it must survive the
    /// request they interrupt.
    fn absorb(&mut self, message: ServerMessage) -> Option<ServerMessage> {
        match message {
            ServerMessage::TerminalWorker { .. } => {}
            ServerMessage::MobileChanged { topic } if Some(topic) == self.mobile_watch => {
                self.mobile_changed = true;
            }
            ServerMessage::TerminalCreated { terminal } => self.observed.push_back(terminal),
            ServerMessage::WorkspaceModelEdited {
                sequence,
                edit,
                effects,
            } => {
                self.observed_model.push_back(ModelEdge {
                    sequence,
                    edit,
                    effects,
                });
            }
            ServerMessage::NotificationsChanged => {
                if !self
                    .observed_notifications
                    .contains(&crate::notifications::Update::Changed)
                {
                    self.observed_notifications
                        .push_back(crate::notifications::Update::Changed);
                }
            }
            ServerMessage::NotificationActivated { target } => {
                if self.observed_notifications.len() < 32 {
                    self.observed_notifications
                        .push_back(crate::notifications::Update::Activated(target));
                }
            }
            ServerMessage::AutomationProposalsChanged { repository } => {
                let update = crate::notifications::Update::AutomationProposalsChanged(repository);
                if !self.observed_notifications.contains(&update) {
                    self.observed_notifications.push_back(update);
                }
            }
            ServerMessage::WorkBoard { revision, board } => {
                if self
                    .observed_work
                    .as_ref()
                    .is_none_or(|(observed, _)| *observed < revision)
                {
                    self.observed_work = Some((revision, board));
                }
            }
            ServerMessage::DeviceStats { revision, stats } => {
                if self
                    .observed_device_stats
                    .is_none_or(|(observed, _)| observed < revision)
                {
                    self.observed_device_stats = Some((revision, stats));
                }
            }
            ServerMessage::ConversationPullRequests {
                revision,
                pull_requests,
                ..
            } => {
                if self
                    .observed_conversation
                    .as_ref()
                    .is_none_or(|(observed, _)| *observed < revision)
                {
                    self.observed_conversation = Some((revision, pull_requests));
                }
            }
            ServerMessage::ChatChanged { chat_id }
            | ServerMessage::ChatObserved { chat_id, .. }
            | ServerMessage::ChatActivity { chat_id, .. }
            | ServerMessage::ChatAccountUsage { chat_id, .. }
            | ServerMessage::ChatLimit { chat_id, .. }
            | ServerMessage::ChatAgentAddresses { chat_id, .. }
            | ServerMessage::ChatActiveModel { chat_id, .. }
                if self.attached_chats.contains(&chat_id) => {}
            ServerMessage::ChatQueueEnded { source, .. }
                if self.attached_chats.contains(&source.id) => {}
            ServerMessage::Redraw { terminal_id, .. }
            | ServerMessage::Snapshot { terminal_id, .. }
            | ServerMessage::TerminalObserved { terminal_id, .. }
            | ServerMessage::Event { terminal_id, .. }
            | ServerMessage::Synchronized { terminal_id, .. }
                if self.terminal_streams.contains(&terminal_id) => {}
            message => return Some(message),
        }
        None
    }

    fn read_envelope(&mut self) -> Result<ServerEnvelope, ControlError> {
        let timeout = self.stream.read_timeout().ok().flatten();
        read_server_frame_from(self.protocol, &mut self.stream)
            .map_err(|error| reply_error(error, timeout))?
            .ok_or(ControlError::ConnectionClosed)
    }

    fn validate_pinned_envelope(&self, envelope: &ServerEnvelope) -> Result<(), ControlError> {
        if envelope.version != self.protocol {
            return Err(ControlError::UnsupportedVersion {
                actual: envelope.version,
            });
        }
        if !envelope.proof.is_complete() {
            return Err(ControlError::IncompleteProof);
        }
        if envelope.proof != self.proof {
            return Err(ControlError::ProofMismatch);
        }
        Ok(())
    }

    fn limit_read_timeout(&self, deadline: Instant) -> Result<(), ControlError> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        self.stream
            .set_read_timeout(Some(
                remaining.max(Duration::from_millis(1)).min(io_timeout()),
            ))
            .map_err(ControlError::Configure)
    }

    fn restore_read_timeout(&self) -> Result<(), ControlError> {
        self.stream
            .set_read_timeout(Some(io_timeout()))
            .map_err(ControlError::Configure)
    }
}

/// Writes a request as a daemon of `protocol` reads it, which is older than
/// this one when it is an update source.
fn write_frame_for<T: serde::Serialize>(
    protocol: u16,
    writer: &mut impl std::io::Write,
    value: &T,
) -> Result<(), crate::terminal_ipc::FrameError> {
    crate::terminal_ipc::encoding_for(protocol, || write_frame(writer, value))
}

/// Reads a daemon's message as a daemon of `protocol` encoded it, which is
/// older than this one when it is an update source.
fn read_frame_from<T: serde::de::DeserializeOwned>(
    protocol: u16,
    reader: &mut impl std::io::Read,
) -> Result<Option<T>, crate::terminal_ipc::FrameError> {
    crate::terminal_ipc::decoding_from(protocol, || read_frame(reader))
}

fn read_server_frame_from(
    protocol: u16,
    reader: &mut impl std::io::Read,
) -> Result<Option<ServerEnvelope>, FrameError> {
    let mut envelope: Option<ServerEnvelope> = read_frame_from(protocol, reader)?;
    if let Some(envelope) = &mut envelope
        && envelope.version == protocol
        && let ServerMessage::Error(error) = &mut envelope.message
    {
        error.adapt_legacy_refusal(protocol);
    }
    Ok(envelope)
}

/// Extend a timed-out hello read inside the frame reader, which still holds
/// any prefix or payload bytes already received on this connection.
struct HandshakeReplyReader<'a, F> {
    reader: DeadlineReader<'a>,
    extend: Option<F>,
}

impl<F: FnOnce() -> Instant> Read for HandshakeReplyReader<'_, F> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let result = self.reader.read(buffer);
        if result.as_ref().is_err_and(|error| {
            matches!(
                error.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
            )
        }) && let Some(extend) = self.extend.take()
        {
            let deadline = extend();
            if deadline > self.reader.deadline {
                self.reader.deadline = deadline;
                return self.reader.read(buffer);
            }
        }
        result
    }
}

struct HandshakeClient {
    stream: UnixStream,
    next_request_id: u64,
    protocol: u16,
}

impl HandshakeClient {
    fn handshake(
        &mut self,
        deadline: Instant,
        write_deadline: Instant,
        extend: Option<impl FnOnce() -> Instant>,
    ) -> Result<HostSessionProof, ControlError> {
        let request_id = self.next_request_id;
        self.next_request_id += 1;
        let request = ClientEnvelope {
            version: self.protocol,
            request_id,
            proof: None,
            request: ClientRequest::Connect {
                expected_host: None,
                resume: Vec::new(),
            },
        };
        // Defaults keep the original five-second write budget, including when
        // remote handshakes allow longer reads. Explicit callers retain their
        // own complete operation deadline for both directions.
        write_frame(
            &mut DeadlineWriter::new(&mut self.stream, write_deadline),
            &request,
        )?;
        let started = Instant::now();
        let mut reader = HandshakeReplyReader {
            reader: DeadlineReader::new(&mut self.stream, deadline),
            extend,
        };
        let envelope: ServerEnvelope = read_server_frame_from(self.protocol, &mut reader)
            .map_err(|error| {
                reply_error(
                    error,
                    Some(reader.reader.deadline.saturating_duration_since(started)),
                )
            })?
            .ok_or(ControlError::ConnectionClosed)?;
        validate_handshake(&envelope, self.protocol, request_id)
            .cloned()
            .map_err(|error| match error {
                HandshakeError::InvalidReply(ReplyError::UnsupportedVersion { actual }) => {
                    ControlError::UnsupportedVersion { actual }
                }
                HandshakeError::InvalidReply(ReplyError::RequestIdMismatch {
                    expected,
                    actual,
                }) => ControlError::RequestIdMismatch { expected, actual },
                HandshakeError::InvalidReply(ReplyError::IncompleteProof) => {
                    ControlError::IncompleteProof
                }
                HandshakeError::InvalidReply(ReplyError::ProofMismatch) => {
                    ControlError::ProofMismatch
                }
                HandshakeError::Remote(error) => ControlError::Remote {
                    code: error.code,
                    message: error.message.clone(),
                    retryable: error.retryable,
                },
                HandshakeError::UnexpectedMessage(message) => ControlError::UnexpectedMessage {
                    expected: "the connect response",
                    actual: message_name(message),
                },
            })
    }
}
/// How long a reply was awaited, as a person reads it: whole seconds, or a
/// tenth of a second under one. The budget is often what remained of a
/// deadline, such as 4.999918217 s of five, which reads as "5 s".
pub(crate) fn reply_budget(timeout: Duration) -> String {
    let seconds = timeout.as_secs_f64();
    if seconds >= 0.95 {
        format!("{seconds:.0} s")
    } else {
        format!("{seconds:.1} s")
    }
}

fn reply_error(error: FrameError, timeout: Option<Duration>) -> ControlError {
    if let Some(timeout) = timeout
        && matches!(&error, FrameError::Io(e) if matches!(e.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock))
    {
        ControlError::ReplyTimeout { timeout, error }
    } else {
        ControlError::Frame(error)
    }
}
/// Whether `error` is a read or write that ran out of time, rather than a
/// connection the daemon ended or a reply it gave.
pub fn is_timeout_error(error: &ControlError) -> bool {
    matches!(
        error,
        ControlError::ReplyTimeout { .. } | ControlError::TerminalListTimeout
    ) || matches!(
        error,
        ControlError::Frame(FrameError::Io(error))
            if matches!(error.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock)
    )
}

fn response_from_message(message: ServerMessage) -> Result<ServerResponse, ControlError> {
    match message {
        ServerMessage::Response { response } => Ok(response),
        ServerMessage::Error(error) => Err(ControlError::Remote {
            code: error.code,
            message: error.message,
            retryable: error.retryable,
        }),
        message => Err(ControlError::UnexpectedMessage {
            expected: "a correlated response",
            actual: message_name(&message),
        }),
    }
}

fn message_targets(message: &ServerMessage, expected: TerminalId) -> bool {
    match message {
        ServerMessage::TerminalWorker { terminal_id, .. }
        | ServerMessage::Redraw { terminal_id, .. }
        | ServerMessage::Snapshot { terminal_id, .. }
        | ServerMessage::TerminalObserved { terminal_id, .. }
        | ServerMessage::Event { terminal_id, .. } => *terminal_id == expected,
        ServerMessage::Response { .. }
        | ServerMessage::Synchronized { .. }
        | ServerMessage::HostShuttingDown
        | ServerMessage::ChatChanged { .. }
        | ServerMessage::ChatObserved { .. }
        | ServerMessage::ChatActivity { .. }
        | ServerMessage::ChatQueueEnded { .. }
        | ServerMessage::TerminalCreated { .. }
        | ServerMessage::WorkspaceModelEdited { .. }
        | ServerMessage::ChatAccountUsage { .. }
        | ServerMessage::NotificationsChanged
        | ServerMessage::MobileChanged { .. }
        | ServerMessage::NotificationActivated { .. }
        | ServerMessage::WorkBoard { .. }
        | ServerMessage::DeviceStats { .. }
        | ServerMessage::ConversationPullRequests { .. }
        | ServerMessage::ChatLimit { .. }
        | ServerMessage::ChatAgentAddresses { .. }
        | ServerMessage::AutomationProposalsChanged { .. }
        | ServerMessage::ChatActiveModel { .. }
        | ServerMessage::Error(_) => false,
    }
}

fn message_name(message: &ServerMessage) -> &'static str {
    match message {
        ServerMessage::TerminalWorker { .. } => "terminal_worker",
        ServerMessage::Response { .. } => "response",
        ServerMessage::Redraw { .. } => "redraw",
        ServerMessage::Snapshot { .. } => "snapshot",
        ServerMessage::Event { .. } => "event",
        ServerMessage::Synchronized { .. } => "synchronized",
        ServerMessage::HostShuttingDown => "host_shutting_down",
        ServerMessage::Error(_) => "error",
        ServerMessage::ChatChanged { .. } => "chat_changed",
        ServerMessage::ChatObserved { .. } => "chat_observed",
        ServerMessage::ChatActivity { .. } => "chat_activity",
        ServerMessage::TerminalObserved { .. } => "terminal_observed",
        ServerMessage::TerminalCreated { .. } => "terminal_created",
        ServerMessage::WorkspaceModelEdited { .. } => "workspace_model_edited",
        ServerMessage::ChatAccountUsage { .. } => "chat_account_usage",
        ServerMessage::ChatLimit { .. } => "chat_limit",
        ServerMessage::ChatAgentAddresses { .. } => "chat_agent_addresses",
        ServerMessage::ChatActiveModel { .. } => "chat_active_model",
        ServerMessage::NotificationsChanged => "notifications_changed",
        ServerMessage::MobileChanged { .. } => "mobile_changed",
        ServerMessage::ChatQueueEnded { .. } => "chat_queue_ended",
        ServerMessage::NotificationActivated { .. } => "notification_activated",
        ServerMessage::WorkBoard { .. } => "work_board",
        ServerMessage::DeviceStats { .. } => "device_stats",
        ServerMessage::ConversationPullRequests { .. } => "conversation_pull_requests",
        ServerMessage::AutomationProposalsChanged { .. } => "automation_proposals_changed",
    }
}

fn response_name(response: &ServerResponse) -> &'static str {
    match response {
        ServerResponse::TerminalRemovalBasis(_) => "terminal_removal_basis",
        ServerResponse::Automation(_) => "automation",
        ServerResponse::Agent(_) => "agent",
        ServerResponse::Notifications { .. } => "notifications",
        ServerResponse::NotificationTest { .. } => "notification_test",
        ServerResponse::BuildInfo { .. } => "build_info",
        ServerResponse::Connected { .. } => "connected",
        ServerResponse::Listed { .. } => "listed",
        ServerResponse::ListedPage { .. } => "listed_page",
        ServerResponse::ResidentTerminals { .. } => "resident_terminals",
        ServerResponse::PaneMoved(_) => "pane_moved",
        ServerResponse::Spawned { .. } => "spawned",
        ServerResponse::Attached { .. } => "attached",
        ServerResponse::Detached => "detached",
        ServerResponse::Accepted => "accepted",
        ServerResponse::Snapshot { .. } => "snapshot",
        ServerResponse::ShutdownAccepted => "shutdown_accepted",
        ServerResponse::ShutdownPreflight(_) => "shutdown_preflight",
        ServerResponse::UpgradeImpact(_) => "upgrade_impact",
        ServerResponse::ShutdownOutcome(_) => "shutdown_outcome",
        ServerResponse::ChatAttached { .. } => "chat_attached",
        ServerResponse::ChatSnapshot { .. } => "chat_snapshot",
        ServerResponse::ChatListed { .. } => "chat_listed",
        ServerResponse::ChatListedPage(_) => "chat_listed_page",
        ServerResponse::ChatCapacity { .. } => "chat_capacity",
        ServerResponse::ChatReleaseInspected { .. } => "chat_release_inspected",
        ServerResponse::ChatLostProcesses { .. } => "chat_lost_processes",
        ServerResponse::ChatReleased { .. } => "chat_released",
        ServerResponse::ChatClosed { .. } => "chat_closed",
        ServerResponse::ChatCloseOutcome(_) => "chat_close_outcome",
        ServerResponse::ChatTerminal { .. } => "chat_terminal",
        ServerResponse::ChatPreviewed { .. } => "chat_previewed",
        ServerResponse::ChatCandidates { .. } => "chat_candidates",
        ServerResponse::TerminalCloseChecked { .. } => "terminal_close_checked",
        ServerResponse::AgentActivity { .. } => "agent_activity",
        ServerResponse::UpgradePrepared { .. } => "upgrade_prepared",
        ServerResponse::UpgradeChatResolved { .. } => "upgrade_chat_resolved",
        ServerResponse::WorkspaceModel { .. } => "workspace_model",
        ServerResponse::WorkspaceView { .. } => "workspace_view",
        ServerResponse::WorkspaceSnapshot { .. } => "workspace_snapshot",
        ServerResponse::WorkspaceEdit(_) => "workspace_edit",
        ServerResponse::WorkspaceMetadata(_) => "workspace_metadata",
        ServerResponse::ChatResumePrepared { .. } => "chat_resume_prepared",
        ServerResponse::ChatResumePreparedWithQueue { .. } => "chat_resume_prepared_with_queue",
        ServerResponse::ChatQueueRecipientScope { .. } => "chat_queue_recipient_scope",
        ServerResponse::ChatExitedQueuePage { .. } => "chat_exited_queue_page",
        ServerResponse::ChatExitedQueue { .. } => "chat_exited_queue",
        ServerResponse::DeviceStats { .. } => "device_stats",
        ServerResponse::MobileBridges { .. } => "mobile_bridges",
        ServerResponse::ChatUpdate { .. } => "chat_update",
        ServerResponse::ChatFileChanges { .. } => "chat_file_changes",
        ServerResponse::ChatFileChangePatches { .. } => "chat_file_change_patches",
        ServerResponse::ChatTextCopy { .. } => "chat_text_copy",
        ServerResponse::Work(_) => "work",
        ServerResponse::RetiredChannelWork => "channel_work",
        ServerResponse::StartupState(_) => "startup_state",
        ServerResponse::DeviceOperation { .. } => "device_operation",
        ServerResponse::DeviceTrust(_) => "device_trust",
        ServerResponse::PeerChallenge { .. } => "peer_challenge",
        ServerResponse::PeerAuthenticated { .. } => "peer_authenticated",
        ServerResponse::DeviceProof { .. } => "device_proof",
        ServerResponse::ProviderStatus(_) => "provider_status",
    }
}

fn unexpected_response(expected: &'static str, response: &ServerResponse) -> ControlError {
    ControlError::UnexpectedResponse {
        expected,
        actual: response_name(response),
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct RenderedSnapshot {
    pub terminal_id: TerminalId,
    pub generation: u64,
    pub columns: u16,
    pub rows: u16,
    pub text: String,
    pub lines: Vec<String>,
}

impl RenderedSnapshot {
    /// The CLI always asks for a full repaint (`after_generation: 0`), so the
    /// resolved snapshot never depends on prior state; `apply(None)` therefore
    /// cannot fail for a full payload, and a delta arriving here is a protocol
    /// violation the caller must report rather than silently render blank.
    fn from_snapshot(
        terminal_id: TerminalId,
        snapshot: TerminalSnapshot,
    ) -> Result<Self, ControlError> {
        let generation = snapshot.generation;
        let columns = snapshot.columns;
        let rows = snapshot.rows;
        let resolved = snapshot
            .apply(None)
            .map_err(|_| ControlError::IncrementalSnapshot)?;
        let lines = resolved
            .lines
            .iter()
            .map(|row| {
                row.cells
                    .iter()
                    .map(|cell| cell.text.as_str())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect::<Vec<_>>();
        let text = lines.join("\n");
        Ok(Self {
            terminal_id,
            generation,
            columns,
            rows,
            text,
            lines,
        })
    }
}

struct CommandOutput {
    command: &'static str,
    data: Value,
    human: String,
}

/// Scriptable outcomes shared by commands that wait for work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum WaitOutcome {
    Succeeded,
    Pending,
    TimedOut,
    Failed,
    Waiting,
}

impl WaitOutcome {
    fn exit_code(self) -> u8 {
        match self {
            Self::Succeeded => 0,
            Self::Pending | Self::TimedOut => 3,
            Self::Failed => 4,
            Self::Waiting => 5,
        }
    }
}

impl CommandOutput {
    fn exit_code(&self) -> ExitCode {
        let code = match self.data.get("outcome").and_then(Value::as_str) {
            Some("pending" | "timed_out") => WaitOutcome::TimedOut.exit_code(),
            Some("failed") => WaitOutcome::Failed.exit_code(),
            Some("waiting") => WaitOutcome::Waiting.exit_code(),
            _ => WaitOutcome::Succeeded.exit_code(),
        };
        ExitCode::from(code)
    }
}

#[derive(Debug)]
struct AppError {
    kind: &'static str,
    message: String,
    details: Option<Value>,
}

impl AppError {
    fn new(kind: &'static str, error: impl std::fmt::Display) -> Self {
        Self {
            kind,
            message: error.to_string(),
            details: None,
        }
    }
}

static NO_START: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn daemon_autostart_disabled() -> bool {
    NO_START.load(std::sync::atomic::Ordering::Relaxed)
        || std::env::var("CAGENTS_NO_START")
            .is_ok_and(|value| matches!(value.to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

struct StartPolicy(bool);
impl Drop for StartPolicy {
    fn drop(&mut self) {
        NO_START.store(self.0, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Whether this invocation prints JSON, which human text is not part of.
static JSON_OUTPUT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether the human text a command builds is printed, so a daemon read
/// that only improves that text is worth making.
fn human_output() -> bool {
    !JSON_OUTPUT.load(std::sync::atomic::Ordering::Relaxed)
}

struct OutputPolicy(bool);
impl Drop for OutputPolicy {
    fn drop(&mut self) {
        JSON_OUTPUT.store(self.0, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Only a failed socket connection can mean the daemon is absent. Once the
/// socket connects, a failed handshake is reported as a connection failure.
fn existing_daemon_client(
    socket: &Path,
    connection: Result<ControlClient, ControlError>,
    handshake_error: impl FnOnce(ControlError) -> AppError,
) -> Result<ControlClient, AppError> {
    match connection {
        Err(ControlError::Connect(error)) if daemon_missing(&error) => {
            confirm_daemon_absent(socket)?;
            Err(AppError::new(
                "daemon_not_running",
                "The daemon is not running; omit --no-start to start it",
            ))
        }
        Err(ControlError::Connect(error)) => Err(AppError::new("daemon_connection", error)),
        connection => connection.map_err(handshake_error),
    }
}

/// Connect to the daemon, starting it when allowed and needed.
fn control_daemon_client() -> Result<ControlClient, AppError> {
    if daemon_autostart_disabled() {
        return connect_existing_daemon_client();
    }
    connect_ready_daemon_client()
}

fn connect_existing_daemon_client() -> Result<ControlClient, AppError> {
    let socket = daemon_socket_path().map_err(|error| AppError::new("socket_path", error))?;
    existing_daemon_client(&socket, ControlClient::connect(&socket), |error| {
        AppError::new("daemon_connection", error)
    })
}

/// [`terminal::connect_ready_daemon`], failing as a CLI command reports a
/// daemon that would not start or could not be reached.
fn connect_ready_daemon_client() -> Result<ControlClient, AppError> {
    terminal::connect_ready_daemon()
        .map(|ready| ready.client)
        .map_err(|error| match error {
            terminal::HostedTerminalStartError::Connect(error) => {
                AppError::new("daemon_connection", error)
            }
            error => AppError::new("daemon_start", error),
        })
}

fn daemon_missing(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
    )
}

fn confirm_daemon_absent(socket: &Path) -> Result<(), AppError> {
    match crate::daemon::HostLease::is_held_at(socket) {
        Ok(false) => Ok(()),
        Ok(true) => Err(AppError::new(
            "daemon_busy",
            "The daemon still owns its inventory lease but is not accepting connections; retry after startup or shutdown completes",
        )),
        Err(error) => Err(AppError::new("daemon_connection", error)),
    }
}

fn already_stopped() -> CommandOutput {
    CommandOutput {
        command: "daemon.stop",
        data: json!({"state": "already_stopped"}),
        human: "Daemon already stopped".into(),
    }
}

/// `daemon status` after the read-only bridge checked the device's lease.
fn remote_daemon_not_serving(daemon_present: bool) -> CommandOutput {
    let device = crate::device::selected().map(|device| device.name.as_str());
    let state = if daemon_present {
        "is starting or stopping"
    } else {
        "stopped"
    };
    CommandOutput {
        command: "daemon.status",
        data: json!({
            "instance": instance::NAME,
            "device": device,
            "running": false,
            "daemon_present": daemon_present,
            "socket": null,
            "daemon_version": null,
            "cli_version": crate::version()
        }),
        human: format!(
            "{} daemon on {} {state}; cli {}",
            instance::NAME,
            device.unwrap_or("the selected device"),
            crate::version()
        ),
    }
}

pub fn run_from<I, T>(arguments: I) -> ExitCode
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    run_from_with_staged_lookup(arguments, |executable, recover| {
        #[cfg(target_os = "macos")]
        let mut progress = |message: &str| {
            let _ = writeln!(io::stderr().lock(), "{message}");
        };
        crate::install_guard::staged_owner_bin(
            executable,
            recover,
            #[cfg(target_os = "macos")]
            Some(crate::install_guard::ReadyLaunch::Terminal(&mut progress)),
        )
    })
}

fn run_from_with_staged_lookup<I, T>(
    arguments: I,
    mut staged_lookup: impl FnMut(&Path, bool) -> io::Result<Option<PathBuf>>,
) -> ExitCode
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let arguments = arguments.into_iter().map(Into::into).collect::<Vec<_>>();
    // `--fields` implies `--json`, so its usage errors are JSON too.
    let wants_json = arguments.iter().any(|argument| {
        let argument = argument.as_os_str();
        argument == OsStr::new("--json")
            || argument == OsStr::new("--fields")
            || argument.as_encoded_bytes().starts_with(b"--fields=")
    });
    if let Err(error) = crate::daemon::lease_handoff::initialize_inherited_lease() {
        emit_error(wants_json, &AppError::new("daemon_startup", error));
        return ExitCode::FAILURE;
    }
    let mut cli = match Cli::try_parse_from(arguments.clone()).and_then(Cli::validated) {
        Ok(cli) => cli,
        Err(error)
            if matches!(
                error.kind(),
                ClapErrorKind::DisplayHelp | ClapErrorKind::DisplayVersion
            ) =>
        {
            let _ = error.print();
            return ExitCode::SUCCESS;
        }
        Err(error) => {
            emit_error(wants_json, &AppError::new("usage", error));
            return ExitCode::from(2);
        }
    };
    // As with `gh --json FIELDS`, naming the fields asks for JSON.
    cli.global.json |= cli.command.selects_fields();

    // Grammar-only output must work without device selection, installer routing,
    // daemon startup, or a reachable backend.
    if let TopCommand::Completions { shell } = cli.command {
        emit_success(cli.global.json, completions::execute(shell));
        return ExitCode::SUCCESS;
    }
    if matches!(
        &cli.command,
        TopCommand::Daemon {
            command: DaemonCommand::ProtocolVersion
        }
    ) {
        return match execute_daemon(DaemonCommand::ProtocolVersion) {
            Ok(output) => {
                emit_success(cli.global.json, output);
                ExitCode::SUCCESS
            }
            Err(error) => {
                emit_error(cli.global.json, &error);
                ExitCode::FAILURE
            }
        };
    }

    // These operations govern the whole daemon, not a hosted session's own
    // actors. Refuse before staged-owner routing, SSH preparation, autostart or
    // local installer effects. Presence is enough: malformed/non-Unicode
    // authority must never silently become a User connection.
    let hosted = std::env::var_os(crate::agent_execution::AUTHORITY_ENV).is_some();
    let local = cli
        .global
        .device
        .as_deref()
        .is_none_or(|name| name == "local")
        && !crate::device::is_remote();
    if hosted
        && let TopCommand::Account { command } = &cli.command
        && let Some(error) = accounts::hosted_refusal(command)
    {
        emit_error(cli.global.json, &error);
        return ExitCode::FAILURE;
    }
    let user_only_message: Option<std::borrow::Cow<'static, str>> = match &cli.command {
        // A development daemon with a runtime of its own, such as a runner
        // instance, is the caller's to stop unless it hosts the caller or a
        // session above it. Production builds keep refusing.
        TopCommand::Daemon {
            command: DaemonCommand::StopForRebuild { .. },
        } if hosted && local => {
            crate::daemon::hosting::stop_refusal().map(|refusal| refusal.message().into())
        }
        TopCommand::Daemon {
            command:
                DaemonCommand::Bridge { .. }
                | DaemonCommand::Start
                | DaemonCommand::Stop { .. }
                | DaemonCommand::Preflight
                | DaemonCommand::CaptureUpdateCensus { .. }
                | DaemonCommand::VerifyUpdateCensus { .. }
                | DaemonCommand::InspectUpdateRecovery { .. }
                | DaemonCommand::InspectPendingUpdateRecovery { .. }
                | DaemonCommand::RecoverUpdate { .. }
                | DaemonCommand::ReopenUpdateWindows { .. }
                | DaemonCommand::PrepareUpgrade { .. }
                | DaemonCommand::Upgrade { .. }
                | DaemonCommand::AbandonUpgrade { .. }
                | DaemonCommand::StopForRebuild { .. }
                | DaemonCommand::DowngradeStore { .. },
        } => Some(crate::daemon::hosting::LIFECYCLE_REFUSAL.into()),
        TopCommand::CoordinateInstall { .. }
        | TopCommand::SelectInstall { .. }
        | TopCommand::SettleEditorInstall { .. }
        | TopCommand::RestartWindows { .. } => {
            Some("Installation and window restart commands require your own terminal".into())
        }
        TopCommand::Mobile { .. } => {
            Some("Mobile notification settings require your own terminal".into())
        }
        // An agent must never link a device or grant itself access to one.
        TopCommand::Device { command } if command.changes_access() => {
            Some("Device links, grants and updates require your own terminal".into())
        }
        _ => None,
    };
    let legacy_mobile_caller = matches!(&cli.command, TopCommand::Mobile { .. })
        && ["CAGENTS_AGENT_TOKEN", "CAGENTS_SESSION_TOKEN"]
            .iter()
            .any(|name| std::env::var_os(name).is_some());
    if (hosted || legacy_mobile_caller)
        && let Some(message) = user_only_message
    {
        emit_error(
            cli.global.json,
            &AppError::new(
                "permission_denied",
                format!(
                    "{message}. Cagents terminals are hosted sessions. A person must run this command from a system terminal outside cagents."
                ),
            ),
        );
        return ExitCode::FAILURE;
    }

    // These implementations operate on this installation's files or pidfds.
    // Refuse a remote target before selecting/preparing it or touching local
    // recovery state; the selected remote must never imply local consent.
    if (cli
        .global
        .device
        .as_deref()
        .is_some_and(|name| name != "local")
        || crate::device::is_remote())
        && matches!(
            &cli.command,
            TopCommand::Daemon {
                command: DaemonCommand::Bridge { .. }
                    | DaemonCommand::Upgrade { .. }
                    | DaemonCommand::RecoverUpdate { .. }
                    | DaemonCommand::ReopenUpdateWindows { .. }
                    | DaemonCommand::InspectPendingUpdateRecovery { .. }
                    | DaemonCommand::InspectUpdateRecovery { .. }
                    | DaemonCommand::CaptureUpdateCensus { .. }
                    | DaemonCommand::VerifyUpdateCensus { .. }
                    | DaemonCommand::AbandonUpgrade { .. }
                    | DaemonCommand::StopForRebuild { .. }
                    | DaemonCommand::StoreSchema
                    | DaemonCommand::DowngradeStore { .. },
            } | TopCommand::Mobile { .. }
                | TopCommand::CoordinateInstall { .. }
                | TopCommand::SelectInstall { .. }
                | TopCommand::SettleEditorInstall { .. }
                | TopCommand::RestartWindows { .. }
        )
    {
        emit_error(
            cli.global.json,
            &AppError::new(
                "daemon_local_only",
                "This operation manages the local installation; omit --device or select local",
            ),
        );
        return ExitCode::FAILURE;
    }

    // Physical-device image receipts are user-managed local files. Refuse
    // hosted/remote authority before device preparation, staged-owner routing,
    // daemon recovery, or even opening the image store.
    if let TopCommand::Chat {
        command: ChatCommand::ImageAssets { command },
    } = &cli.command
    {
        let hosted = [
            crate::agent_execution::AUTHORITY_ENV,
            "CAGENTS_AGENT_TOKEN",
            "CAGENTS_SESSION_TOKEN",
        ]
        .iter()
        .any(|name| std::env::var_os(name).is_some());
        return match chat::image_assets::execute(
            command,
            cli.global.device.as_deref(),
            crate::device::is_remote(),
            hosted,
        ) {
            Ok(output) => {
                emit_success(cli.global.json, output);
                ExitCode::SUCCESS
            }
            Err(error) => {
                emit_error(cli.global.json, &error);
                ExitCode::FAILURE
            }
        };
    }

    let stopping_daemon = matches!(
        &cli.command,
        TopCommand::Daemon {
            command: DaemonCommand::Stop { .. }
        }
    );
    // Reading status must observe the daemon, never start it to answer.
    let reading_daemon_status = matches!(
        &cli.command,
        TopCommand::Daemon {
            command: DaemonCommand::Status
        }
    );
    // The policy a staged owner must inherit. Status is left out: an owner
    // that predates `--no-start` (v0.1.x) would refuse to parse it, and the
    // installer reads `--json daemon status` from that owner.
    let inherited_no_start = stopping_daemon
        || cli.global.no_start
        || std::env::var("CAGENTS_NO_START")
            .is_ok_and(|value| matches!(value.to_ascii_lowercase().as_str(), "1" | "true" | "yes"));
    let no_start = inherited_no_start || reading_daemon_status;
    let _start_policy = StartPolicy(NO_START.swap(no_start, std::sync::atomic::Ordering::Relaxed));
    let _output_policy =
        OutputPolicy(JSON_OUTPUT.swap(cli.global.json, std::sync::atomic::Ordering::Relaxed));

    // Local evidence must remain readable when a staged owner, backend, or
    // daemon cannot start. Do not select/prepare a device or follow a route.
    if matches!(cli.command, TopCommand::Diagnostics) {
        if cli.global.device.is_some() {
            emit_error(
                cli.global.json,
                &AppError::new(
                    "diagnostics_local_only",
                    "Diagnostics inspect this device; omit --device",
                ),
            );
            return ExitCode::FAILURE;
        }
        return match execute(TopCommand::Diagnostics) {
            Ok(output) => {
                emit_success(cli.global.json, output);
                ExitCode::SUCCESS
            }
            Err(error) => {
                emit_error(cli.global.json, &error);
                ExitCode::FAILURE
            }
        };
    }

    // This cache belongs to gh's local credential context, not the daemon.
    // Reading it must not prepare a remote backend or recover a staged owner.
    if let TopCommand::Gh { command } = cli.command {
        if cli
            .global
            .device
            .as_deref()
            .is_some_and(|name| name != "local")
            || crate::device::is_remote()
        {
            emit_error(
                cli.global.json,
                &AppError::new(
                    "github_status_local_only",
                    "Run GitHub status on the device containing the gh credentials; --device is not supported",
                ),
            );
            return ExitCode::FAILURE;
        }
        return match gh::execute(command) {
            Ok(output) => {
                let code = output.exit_code();
                emit_success(cli.global.json, output);
                code
            }
            Err(error) => {
                emit_error(cli.global.json, &error);
                ExitCode::FAILURE
            }
        };
    }

    if matches!(&cli.command, TopCommand::Mobile { command } if !command.uses_daemon()) {
        return match execute(cli.command) {
            Ok(output) => {
                emit_success(cli.global.json, output);
                ExitCode::SUCCESS
            }
            Err(error) => {
                emit_error(cli.global.json, &error);
                ExitCode::FAILURE
            }
        };
    }

    // Links are this computer's: the command reaches each device itself.
    if let TopCommand::Device { command } = cli.command {
        if cli
            .global
            .device
            .as_deref()
            .is_some_and(|name| name != "local")
            || crate::device::is_remote()
        {
            emit_error(
                cli.global.json,
                &AppError::new(
                    "device",
                    "Run `cagents device` without --device; it names the device itself",
                ),
            );
            return ExitCode::FAILURE;
        }
        let _device_cleanup = crate::device::Cleanup;
        return match devices::execute(command) {
            Ok(output) => {
                emit_success(cli.global.json, output);
                ExitCode::SUCCESS
            }
            Err(error) => {
                emit_error(cli.global.json, &error);
                ExitCode::FAILURE
            }
        };
    }

    let _device_cleanup = crate::device::Cleanup;
    if let Err(error) = crate::device::select(cli.global.device.as_deref()) {
        emit_error(cli.global.json, &AppError::new("device", error));
        return ExitCode::FAILURE;
    }
    if crate::device::is_remote() && matches!(cli.command, TopCommand::Linear(_)) {
        emit_error(
            cli.global.json,
            &AppError::new(
                "linear_remote_unsupported",
                "Run Linear commands on the device containing the worktree and API key; --device is not supported for Linear",
            ),
        );
        return ExitCode::FAILURE;
    }
    // Validate local list filters before staged routing can recover a daemon.
    let existing_only = match &cli.command {
        TopCommand::Channel { command } => match channel_list_path_error(command) {
            Ok(Some(error)) => {
                let absent = match crate::terminal_ipc::local_daemon_socket_path() {
                    Ok(socket) => {
                        socket
                            .symlink_metadata()
                            .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
                            && confirm_daemon_absent(&socket).is_ok()
                    }
                    Err(error) => error.kind() == io::ErrorKind::NotFound,
                };
                if absent {
                    emit_error(cli.global.json, &error);
                    return ExitCode::FAILURE;
                }
                true
            }
            Ok(None) => false,
            Err(error) => {
                emit_error(cli.global.json, &error);
                return ExitCode::FAILURE;
            }
        },
        _ => false,
    };
    // Retain legacy write scope before installer recovery or an older CLI can
    // handle the command. Legacy reads keep their original routing; a scoped
    // legacy write uses this client's selected host.
    let project_channel_context =
        legacy_model_command_mutates(&cli.command).then(ProjectChannelContext::capture);
    // Preserve the original caller before operational recovery or delegation
    // to a staged CLI whose caller-scoped service transport may predate this policy.
    let service_context = (matches!(
        &cli.command,
        TopCommand::Automation { .. } | TopCommand::Work { .. }
    ) || matches!(
        &cli.command,
        TopCommand::Agent { command } if !matches!(command, AgentCommand::Console { .. })
    ))
    .then(ServiceRequestContext::capture);
    if !crate::device::is_remote()
        && routes_to_staged_owner_as(&cli.command, project_channel_context.as_ref())
    {
        let scoped = service_context
            .as_ref()
            .is_some_and(ServiceRequestContext::scoped);
        let executable = crate::process::current_executable().unwrap_or_default();
        let staged_cli = if !scoped {
            let recover =
                !no_start && !existing_only && staged_command_requires_daemon(&cli.command);
            staged_lookup(&executable, recover)
                .map(|bin| bin.map(|bin| bin.join(crate::companion::Product::Cli.file_name())))
        } else if matches!(
            cli.command,
            TopCommand::Agent {
                command: AgentCommand::List { .. } | AgentCommand::Spawn { .. }
            }
        ) {
            // Use only a live owner whose shipped CLI handles this scoped
            // request. Resolve it before Spawn can read the original stdin.
            let owner = crate::install_guard::staged_agent_owner_cli(&executable)
                .inspect_err(
                    |error| tracing::debug!(%error, "could not verify staged agent routing"),
                )
                .ok()
                .flatten();
            Ok(owner)
        } else {
            Ok(None)
        };
        match staged_cli {
            Ok(Some(executable)) => {
                use std::os::unix::process::CommandExt;
                let mut command = Command::new(executable);
                // Carry implicit stop policy into the matched CLI. Scoped
                // delegation never starts or recovers a missing service.
                if (inherited_no_start || scoped || existing_only) && !cli.global.no_start {
                    command.arg("--no-start");
                }
                command.args(&arguments[1..]);
                crate::install_guard::sanitize_child_environment(&mut command);
                let error = command.exec();
                emit_error(cli.global.json, &AppError::new("deferred_install", error));
                return ExitCode::FAILURE;
            }
            Ok(None) => (),
            Err(error) => {
                emit_error(cli.global.json, &AppError::new("deferred_install", error));
                return ExitCode::FAILURE;
            }
        }
    }
    if let TopCommand::Daemon {
        command: DaemonCommand::Bridge { mobile, pair },
    } = cli.command
    {
        if let Some(directory) = pair {
            return match crate::mobile::pairing::serve_pairing(&directory) {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("cagents daemon bridge --pair: {error}");
                    ExitCode::FAILURE
                }
            };
        }
        let served = if mobile {
            crate::mobile::serve_bridge()
        } else {
            // Before anything that can wait on the daemon, so the computer
            // that started this knows SSH got this far.
            crate::device::report_bridge_started();
            crate::device::serve_stdio()
        };
        return match served {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) if crate::device::daemon_absent(&error) => {
                crate::device::report_absent_bridge();
                ExitCode::from(crate::device::BRIDGE_ABSENT_EXIT)
            }
            Err(error) if crate::device::daemon_transitioning(&error) => {
                eprintln!("cagents daemon bridge: {error}");
                crate::device::report_transitioning_bridge();
                ExitCode::from(crate::device::BRIDGE_TRANSITION_EXIT)
            }
            Err(error) => {
                eprintln!("cagents daemon bridge: {error}");
                ExitCode::FAILURE
            }
        };
    }
    if crate::device::is_remote()
        && !matches!(cli.command, TopCommand::Ui { .. })
        && let Err(error) = crate::device::prepare()
    {
        if crate::device::daemon_absent(&error) {
            if stopping_daemon {
                emit_success(cli.global.json, already_stopped());
                return ExitCode::SUCCESS;
            }
            if reading_daemon_status {
                emit_success(cli.global.json, remote_daemon_not_serving(false));
                return ExitCode::SUCCESS;
            }
            emit_error(cli.global.json, &AppError::new("daemon_not_running", error));
            return ExitCode::FAILURE;
        }
        if reading_daemon_status {
            use crate::device::RemoteStatusRefusal;
            match crate::device::remote_status_refusal() {
                Some(RemoteStatusRefusal::Transitioning) => {
                    emit_success(cli.global.json, remote_daemon_not_serving(true));
                    return ExitCode::SUCCESS;
                }
                Some(RemoteStatusRefusal::OldCli) => {
                    let name = &crate::device::selected()
                        .expect("selected remote device")
                        .name;
                    emit_error(
                        cli.global.json,
                        &AppError::new(
                            "device_cli_too_old",
                            format!(
                                "{name} runs a cagents CLI too old to check daemon status over SSH. Run `cagents device update {name}` to update the device."
                            ),
                        ),
                    );
                    return ExitCode::FAILURE;
                }
                None => {}
            }
        }
        emit_error(cli.global.json, &device_app_error(error));
        return ExitCode::FAILURE;
    }
    match execute_with_model_context(cli.command, project_channel_context, service_context) {
        Ok(output) => {
            let code = output.exit_code();
            emit_success(cli.global.json, output);
            code
        }
        Err(error) => {
            emit_error(cli.global.json, &error);
            ExitCode::from(if error.kind == "timeout" { 3 } else { 1 })
        }
    }
}

fn staged_command_requires_daemon(command: &TopCommand) -> bool {
    match command {
        TopCommand::Mobile { command } => command.uses_daemon(),
        TopCommand::Daemon {
            command: DaemonCommand::Start,
        }
        | TopCommand::Ui { .. }
        | TopCommand::Terminal { .. }
        | TopCommand::Project { .. }
        | TopCommand::Channel { .. }
        | TopCommand::Automation { .. }
        | TopCommand::Work { .. }
        | TopCommand::Account { .. }
        | TopCommand::Provider { .. }
        | TopCommand::Chat { .. }
        | TopCommand::Whoami(_)
        | TopCommand::Sessions(_)
        | TopCommand::Transcript(_)
        | TopCommand::Resume(_)
        | TopCommand::Send(_)
        | TopCommand::Compact(_)
        | TopCommand::Ask(_)
        | TopCommand::Reply(_)
        | TopCommand::Inbox(_) => true,
        TopCommand::Agent { command } => !matches!(
            command,
            AgentCommand::Console { .. } | AgentCommand::Limits { .. }
        ),
        // These paths do not call ensure_daemon_ready. Internal helpers and new
        // commands remain non-recovering until their actual contract requires it.
        _ => false,
    }
}

fn routes_to_staged_owner(command: &TopCommand) -> bool {
    #[cfg(target_os = "linux")]
    if matches!(command, TopCommand::FinishUpdateHandoff) {
        return false;
    }
    // `daemon upgrade` enters the served candidate's updater. An older owner's
    // preflight cannot qualify the panes this candidate knows how to carry.
    !matches!(
        command,
        TopCommand::Completions { .. }
            | TopCommand::Diagnostics
            | TopCommand::Gh { .. }
            | TopCommand::Device { .. }
            // A paired console already has its exact daemon endpoint and
            // opaque execution authority. It starts during daemon restore,
            // while the updater still holds the installation launch fence.
            | TopCommand::Agent {
                command: AgentCommand::Console { .. }
            }
            // The limits are a file in this installation's configuration,
            // written without the daemon; an older owner's CLI has no verb
            // for them.
            | TopCommand::Agent {
                command: AgentCommand::Limits { .. }
            }

            | TopCommand::CoordinateInstall { .. }
            | TopCommand::VerifyInstallGuard { .. }
            | TopCommand::RecordDeferredInstall { .. }
            | TopCommand::SettleEditorInstall { .. }
            | TopCommand::SelectInstall { .. }
            | TopCommand::UpdateWorker { .. }
            | TopCommand::RestartWindows { .. }
            | TopCommand::Daemon {
                command: DaemonCommand::ProtocolVersion
                    | DaemonCommand::VerifyUpdateLease
                    | DaemonCommand::CaptureUpdateCensus { .. }
                    | DaemonCommand::VerifyUpdateCensus { .. }
                    | DaemonCommand::InspectUpdateRecovery { .. }
                    | DaemonCommand::InspectPendingUpdateRecovery { .. }
                    | DaemonCommand::RecoverUpdate { .. }
                | DaemonCommand::ReopenUpdateWindows { .. }
                    | DaemonCommand::StopForRebuild { .. }
                    | DaemonCommand::Upgrade { .. }
                    | DaemonCommand::StoreSchema
                    | DaemonCommand::DowngradeStore { .. }
            }
    )
}

/// Desktop launches need the same matched owner as CLI launches while a staged
/// update is pending. Internal helpers and remote devices do not use this route.
pub fn staged_ui_executable(
    #[cfg(target_os = "macos")] show_progress: &mut dyn FnMut(),
) -> io::Result<Option<PathBuf>> {
    // A CLI launch authenticated its exact image over a close-on-exec socket.
    // Its CLI already handles Ready recovery before selecting which app to open.
    #[cfg(target_os = "macos")]
    let ready_launch = (!crate::instance::ui_launch_handshake_requested())
        .then_some(crate::install_guard::ReadyLaunch::Window(show_progress));
    crate::install_guard::staged_owner_bin(
        &crate::process::current_executable()?,
        true,
        #[cfg(target_os = "macos")]
        ready_launch,
    )
    .map(|bin| bin.map(|bin| bin.join(crate::companion::Product::Ui.file_name())))
}

/// Keep the bundled editor matched to the runtime preserved by staging.
/// The first editor-bearing release can still edit files when the old
/// installation has no editor to open.
pub fn staged_editor_executable() -> io::Result<Option<PathBuf>> {
    let executable = crate::process::current_executable()?;
    let Some(bin) = crate::install_guard::staged_owner_bin(
        &executable,
        false,
        #[cfg(target_os = "macos")]
        None,
    )?
    else {
        return Ok(None);
    };
    let editor = bin.join(crate::companion::Product::Editor.file_name());
    match fs::symlink_metadata(&editor) {
        Ok(metadata)
            if metadata.is_file()
                && metadata.mode() & 0o111 != 0
                && metadata.mode() & 0o022 == 0
                && crate::install_guard::trusted_executable_owner(metadata.uid()) => {}
        Ok(_) => return Err(io::Error::other("invalid staged Ceditor executable")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    }
    match crate::install_guard::staged_owner_bin(
        &executable,
        true,
        #[cfg(target_os = "macos")]
        None,
    )? {
        Some(owner) if owner == bin => Ok(Some(editor)),
        Some(_) => Err(io::Error::other(
            "the staged runtime owner changed; reopen Ceditor",
        )),
        None => Ok(None),
    }
}

fn execute(command: TopCommand) -> Result<CommandOutput, AppError> {
    execute_with_model_context(command, None, None)
}

fn execute_with_model_context(
    command: TopCommand,
    project_channel_context: Option<ProjectChannelContext>,
    service_context: Option<ServiceRequestContext>,
) -> Result<CommandOutput, AppError> {
    match command {
        TopCommand::Completions { shell } => Ok(completions::execute(shell)),
        TopCommand::Diagnostics => {
            let report = crate::diagnostics::inspect().map_err(|_| {
                AppError::new(
                    "diagnostics_unavailable",
                    "Private diagnostics could not be safely read",
                )
            })?;
            let human = report.human();
            Ok(CommandOutput {
                command: "diagnostics",
                data: serde_json::to_value(report).map_err(|_| {
                    AppError::new(
                        "diagnostics_unavailable",
                        "Private diagnostics could not be encoded",
                    )
                })?,
                human,
            })
        }
        TopCommand::Linear(command) => linear::execute(command),
        TopCommand::Gh { command } => gh::execute(command),
        TopCommand::Device { command } => devices::execute(command),
        TopCommand::Automation { command } => match service_context {
            Some(context) => automations::execute_with_context(command, &context),
            None => automations::execute(command),
        },
        TopCommand::Work { command, list } => {
            let command = command.unwrap_or(WorkCommand::List(list));
            match service_context {
                Some(context) => work::execute_with_context(command, &context),
                None => work::execute(command),
            }
        }
        TopCommand::Agent { command } => match service_context {
            Some(context) => agents::execute_with_context(command, &context),
            None => agents::execute(command),
        },
        TopCommand::Whoami(arguments) => sessions::whoami(arguments),
        TopCommand::Account { command } => accounts::execute(command),
        TopCommand::Provider { command } => providers::execute(command),
        TopCommand::Chat { command } => chat::execute(command),
        TopCommand::Sessions(arguments) => sessions::list(arguments),
        TopCommand::Transcript(arguments) => transcript::read(arguments),
        TopCommand::Resume(arguments) => resume::resume(arguments),
        TopCommand::Send(arguments) => messages::send(arguments),
        TopCommand::Compact(arguments) => compact::execute(arguments),
        TopCommand::Ask(arguments) => messages::ask(arguments),
        TopCommand::Reply(arguments) => messages::reply(arguments),
        TopCommand::Inbox(arguments) => messages::inbox(arguments),
        TopCommand::CoordinateInstall {
            prefix,
            installer,
            stage_only,
            publish_only,
            arguments,
        } => {
            use crate::install_guard::InstallMode;
            let mode = if publish_only {
                InstallMode::Publish
            } else if stage_only {
                InstallMode::Stage
            } else {
                InstallMode::Replace
            };
            crate::install_guard::run(&prefix, &installer, &arguments, mode)
                .map_err(|error| AppError::new("install", error))?;
            let selected = stage_only && arguments.iter().any(|argument| argument == "--select");
            Ok(CommandOutput {
                command: "update.coordinate_install",
                data: json!({"reopened": !stage_only && !publish_only, "staged": stage_only, "selected": selected}),
                human: if publish_only {
                    "Installation published"
                } else if selected {
                    "Installed version selected; running windows and daemon preserved"
                } else if stage_only {
                    "Update staged; running windows and daemon preserved"
                } else {
                    "Installer finished; saved windows reopened"
                }
                .into(),
            })
        }
        TopCommand::VerifyInstallGuard {
            stage_only,
            publish_only,
        } => {
            (if publish_only {
                crate::install_guard::verify_publication()
            } else if stage_only {
                instance::validate_stage_guard()
            } else {
                instance::validate_install_guard()
            })
            .map_err(|error| AppError::new("install", error))?;
            Ok(CommandOutput {
                command: "update.verify_install_guard",
                data: json!({"valid": true}),
                human: "Installer owns the application update fence".into(),
            })
        }
        TopCommand::RecordDeferredInstall {
            stage_only,
            prefix,
            version_root,
        } => {
            let stage = if stage_only {
                Some((prefix.as_deref().unwrap(), version_root.as_deref().unwrap()))
            } else {
                None
            };
            crate::install_guard::record_deferred(stage)
                .map_err(|error| AppError::new("install", error))?;
            Ok(CommandOutput {
                command: "update.record_deferred_install",
                data: json!({"deferred":true}),
                human: "Daemon replacement deferred".into(),
            })
        }
        TopCommand::SettleEditorInstall { previous, job } => {
            crate::update::settle_editor_install(&previous, job.as_deref())
                .map_err(|error| AppError::new("install", error))?;
            Ok(CommandOutput {
                command: "update.settle_editor_install",
                data: json!({}),
                human: String::new(),
            })
        }
        TopCommand::SelectInstall {
            prefix,
            version_root,
            expect_current,
        } => {
            crate::install_guard::select_staged(&prefix, &version_root, &expect_current)
                .map_err(|error| AppError::new("install", error))?;
            Ok(CommandOutput {
                command: "update.select_install",
                data: json!({"selected": true}),
                human: "Installed version selected".into(),
            })
        }
        TopCommand::Ui {
            new_window,
            window,
            source,
            caller_reports_startup_failure,
        } => launch_ui(
            new_window,
            window.as_deref(),
            source.as_deref(),
            caller_reports_startup_failure,
        ),
        TopCommand::Mobile { command } => mobile_notify::execute(command, !human_output()),
        TopCommand::Daemon { command } => execute_daemon(command),
        TopCommand::Terminal { command } => match project_channel_context {
            Some(context) => execute_terminal_as(command, &context),
            None => execute_terminal(command),
        },
        TopCommand::Project { command } => match project_channel_context {
            Some(context) => execute_project_as(command, &context),
            None => execute_project(command),
        },
        TopCommand::Channel { command } => match project_channel_context {
            Some(context) => execute_channel_as(command, &context),
            None => execute_channel(command),
        },
        TopCommand::UpdateWorker { job_id } => {
            crate::update::run_worker(&job_id).map_err(|error| AppError::new("update", error))?;
            Ok(CommandOutput {
                command: "update.worker",
                data: json!({ "job_id": job_id, "complete": true }),
                human: "Application update complete".into(),
            })
        }
        #[cfg(target_os = "linux")]
        TopCommand::FinishUpdateHandoff => {
            crate::update::finish_linux_update_handoff()
                .map_err(|error| AppError::new("update", error))?;
            Ok(CommandOutput {
                command: "update.finish_handoff",
                data: json!({}),
                human: String::new(),
            })
        }
        TopCommand::RestartWindows { instance } => {
            crate::update::restart_windows(&instance)
                .map_err(|error| AppError::new("update", error))?;
            Ok(CommandOutput {
                command: "update.restart_windows",
                data: json!({ "instance": instance, "reopened": true }),
                human: "Saved windows reopened with the installed build".into(),
            })
        }
    }
}

fn launch_ui(
    new_window: bool,
    slot: Option<&str>,
    source: Option<&str>,
    caller_reports_startup_failure: bool,
) -> Result<CommandOutput, AppError> {
    let unique_slot = uuid::Uuid::new_v4().to_string();
    let remote_new_window = new_window && crate::device::is_remote();
    let new_window = new_window && !remote_new_window;
    let slot = if remote_new_window {
        Some(unique_slot.as_str())
    } else {
        slot
    };
    // A window switched to a device reopens there, unless this computer was
    // asked for by name, as a switch back to it does. Any window already open
    // comes forward first, as it always has.
    let follow_placement =
        !new_window && !crate::device::is_remote() && !crate::device::local_chosen();
    if follow_placement
        && slot.is_none()
        && instance::activate_running_ui().map_err(|error| AppError::new("launch", error))?
    {
        return Ok(already_running_ui_output());
    }
    let placed = follow_placement
        .then(|| placed_device(slot.unwrap_or(instance::PRIMARY_WINDOW)))
        .flatten();
    let device = placed
        .clone()
        .or_else(|| crate::device::selected().map(|device| device.name.clone()));
    let scoped_slot = match &placed {
        Some(placed) => Some(crate::device::scoped_window_slot(
            placed,
            slot.unwrap_or(instance::PRIMARY_WINDOW),
        )),
        None => crate::device::window_slot(slot).map_err(|error| AppError::new("device", error))?,
    };
    let slot = scoped_slot.as_deref();
    let activate = || match slot {
        Some(slot) => instance::activate_window(slot),
        None => instance::activate_running_ui(),
    };
    if !new_window && activate().map_err(|error| AppError::new("launch", error))? {
        return Ok(already_running_ui_output());
    }
    // A screen already says why this device window did not open, and offers
    // to try again; another attempt beside it would only stack a second one.
    // A caller that explains its own failure, such as the device menu, still
    // tries: should the window open, that screen's Try again just raises it.
    if device.is_some()
        && !caller_reports_startup_failure
        && slot.is_some_and(instance::device_reconnect_showing)
    {
        return Ok(already_running_ui_output());
    }
    let executable = crate::companion::Product::Ui
        .beside_current()
        .map_err(|error| AppError::new("launch", error))?;
    let predecessor_deadline = Instant::now() + UI_PREDECESSOR_EXIT_TIMEOUT;
    loop {
        let mut command = Command::new(&executable);
        if let Some(device) = &device {
            command.args(["--device", device, "--device-window-scoped"]);
        }
        if new_window {
            command.arg("--new-window");
        }
        if let Some(source) = source {
            command.args(["--from-window", source]);
        }
        if caller_reports_startup_failure {
            command.arg(instance::CALLER_REPORTS_STARTUP_FAILURE_ARGUMENT);
        }

        if let Some(slot) = slot {
            command.args(["--window", slot]);
        }
        let Err(error) = spawn_ui_process(&mut command) else {
            break;
        };
        if new_window || !handshake_reports_already_running(&error) {
            return Err(launch_error(error));
        }
        if activate().map_err(|error| AppError::new("launch", error))? {
            return Ok(already_running_ui_output());
        }
        // The window's lease is held, yet nothing takes an activation: its
        // window has closed and the process is finishing its exit. Wait for
        // it to release the lease rather than report a window nobody sees.
        let now = Instant::now();
        if now >= predecessor_deadline {
            return Err(AppError::new("launch", error));
        }
        thread::sleep(UI_PREDECESSOR_EXIT_POLL.min(predecessor_deadline - now));
    }
    Ok(CommandOutput {
        command: "ui",
        data: json!({ "launched": true, "executable": executable }),
        human: "cagents-ui started".to_owned(),
    })
}

/// The saved device that window `slot` of this computer last switched to.
/// A device no longer saved here leaves the window on this computer.
fn placed_device(slot: &str) -> Option<String> {
    let device = crate::device::placement::device(slot)
        .inspect_err(|error| tracing::warn!(%error, "could not read which device a window shows"))
        .ok()??;
    let saved = crate::device::list()
        .inspect_err(|error| tracing::warn!(%error, "could not read the saved devices"))
        .ok()?;
    if saved.iter().any(|saved| saved.name == device) {
        Some(device)
    } else {
        tracing::warn!(
            device,
            slot,
            "the device a window showed is no longer saved"
        );
        None
    }
}

/// The error a command reports when the selected device could not be
/// prepared, with what a caller needs to act on it without reading the
/// sentence: both protocols for a mismatch, and the device for SSH that
/// could not reach it.
fn device_app_error(error: io::Error) -> AppError {
    let mismatch = crate::device::incompatible(&error).map(|mismatch| {
        json!({
            "device": mismatch.device,
            "protocol": mismatch.actual,
            "expected": crate::terminal_ipc::PROTOCOL_VERSION,
        })
    });
    let unreachable = crate::device::unreachable(&error).map(|unreachable| {
        json!({
            "device": unreachable.device,
            "host": unreachable.host,
            "reason": unreachable.reason,
        })
    });
    let unresponsive = crate::device::unresponsive(&error).map(|unresponsive| {
        json!({
            "device": unresponsive.device,
            "host": unresponsive.host,
            "reached": match unresponsive.reached {
                crate::device::Reached::LoggedIn => "logged_in",
                crate::device::Reached::BridgeStarted => "bridge_started",
            },
        })
    });
    let kind = if error.kind() == io::ErrorKind::PermissionDenied {
        "permission_denied"
    } else if mismatch.is_some() {
        "device_incompatible"
    } else if unreachable.is_some() {
        "device_unreachable"
    } else if unresponsive.is_some() {
        "device_unresponsive"
    } else {
        "device"
    };
    AppError {
        details: mismatch.or(unreachable).or(unresponsive),
        ..AppError::new(kind, error)
    }
}

/// A window that did not start. One on a device that SSH could not reach,
/// or reached without an answer, says so in its message, the only thing it
/// passes back; its kind says so too, as for any other command on that
/// device.
fn launch_error(error: io::Error) -> AppError {
    launch_error_on(crate::device::selected(), error)
}

fn launch_error_on(device: Option<&crate::device::Device>, error: io::Error) -> AppError {
    let message = error.to_string();
    let kind = if crate::device::reads_as_unreachable(&message) {
        "device_unreachable"
    } else if crate::device::reads_as_unresponsive(&message) {
        "device_unresponsive"
    } else {
        "launch"
    };
    match device.filter(|_| kind != "launch") {
        Some(device) => AppError {
            details: Some(json!({ "device": device.name, "host": device.host })),
            ..AppError::new(kind, error)
        },
        None => AppError::new("launch", error),
    }
}

/// How long `cagents ui` waits for a device window to start. The window
/// acknowledges only after reaching its device, which may take the whole
/// remote handshake, and then starts as any window does. Giving up sooner
/// would replace the window's own account of a slow or unreachable device
/// with a bare timeout (#4486).
fn remote_ui_launch_timeout() -> Duration {
    REMOTE_HANDSHAKE_TIMEOUT + UI_LAUNCH_HANDSHAKE_TIMEOUT
}

/// Whether `command` starts a window on a device, which every launch of one
/// names with `--device`.
fn opens_device_window(command: &Command) -> bool {
    command.get_args().any(|argument| argument == "--device")
}

/// The development runner's foreground UI writes to this file. Its other
/// windows reopen it in append mode while stdout remains the startup protocol.
fn ui_launch_stderr(command: &Command) -> Stdio {
    let path = command
        .get_envs()
        .find(|(key, _)| *key == instance::DEVELOPMENT_UI_LOG_ENV)
        .map_or_else(
            || std::env::var_os(instance::DEVELOPMENT_UI_LOG_ENV),
            |(_, value)| value.map(OsStr::to_os_string),
        );
    if let Some(path) = path
        && instance::IS_DEVELOPMENT
        && Path::new(&path).is_absolute()
    {
        match std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .custom_flags(libc::O_NONBLOCK)
            .open(&path)
        {
            Ok(file) => return Stdio::from(file),
            Err(error) => eprintln!(
                "cagents: cannot append to UI log {}: {error}",
                Path::new(&path).display()
            ),
        }
    }
    Stdio::null()
}

pub fn spawn_ui_process(command: &mut Command) -> io::Result<Option<String>> {
    crate::install_guard::sanitize_child_environment(command);
    // Capture the budget before spawning: the child can consume the checkpoint
    // while restoring, but the launcher must retain its full startup allowance.
    // Remote windows attach to an already-running device daemon. Its handoff
    // budget is not stored on the client, whose repository filesystem is gated.
    // What the child opens decides, not what this process selected: a device
    // window opened from this computer reaches its device all the same.
    let timeout = ui_launch_timeout(opens_device_window(command))?;
    command
        .env(UI_LAUNCH_HANDSHAKE_ENV, "1")
        .env(instance::UI_LAUNCH_RECOVERY_PROGRESS_ENV, "1")
        .env(UI_LAUNCH_PANE_NOTES_ENV, "1");
    #[cfg(target_os = "macos")]
    if let Some(bundle) = crate::update::stable_ui_bundle(
        Path::new(command.get_program()),
        &crate::process::current_executable()?,
    )
    .map_err(io::Error::other)?
    {
        return darwin_ui::launch(command, &bundle, timeout);
    }
    let stderr = ui_launch_stderr(command);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(stderr)
        .process_group(0);
    // SAFETY: the hook performs only the close_range syscall before exec.
    unsafe {
        command.pre_exec(crate::daemon::seal_inherited_descriptors);
    }
    let mut child = command.spawn()?;
    let mut stdout = child.stdout.take();
    let result = stdout
        .as_mut()
        .ok_or_else(|| io::Error::other("cagents-ui handshake pipe was not created"))
        .and_then(|stdout| read_ui_launch_handshake(stdout, timeout));
    finish_ui_launch(child, result, stdout)
}

pub(crate) fn ui_launch_timeout(device_window: bool) -> io::Result<Duration> {
    // A launcher on a device can't read the local handoff budget.
    if crate::device::is_remote() {
        return Ok(remote_ui_launch_timeout());
    }
    let local = crate::upgrade::handoff::startup_timeout().map_err(io::Error::other)?
        + UI_LAUNCH_HANDSHAKE_TIMEOUT;
    Ok(if device_window {
        local.max(remote_ui_launch_timeout())
    } else {
        local
    })
}

fn finish_ui_launch(
    mut child: std::process::Child,
    result: io::Result<Option<String>>,
    stdout: Option<ChildStdout>,
) -> io::Result<Option<String>> {
    if let Err(error) = result {
        if error
            .to_string()
            .starts_with(UI_LAUNCH_RECOVERY_INCOMPLETE_PREFIX)
        {
            // A visible window can still offer exact-session recovery. Keep its
            // drafts and controls available while the updater reports failure.
            thread::spawn(move || {
                // A late final acknowledgement must not hit BrokenPipe and
                // turn an otherwise usable recovery window into a failed UI.
                if let Some(mut stdout) = stdout {
                    let mut buffer = [0; 256];
                    loop {
                        match stdout.read(&mut buffer) {
                            Ok(0) => break,
                            Ok(_) => {}
                            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                                if crate::descriptor::wait_for_activity(
                                    stdout.as_fd(),
                                    libc::POLLIN,
                                    None,
                                )
                                .is_err()
                                {
                                    break;
                                }
                            }
                            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                            Err(_) => break,
                        }
                    }
                }
                let _ = child.wait();
            });
            return Err(error);
        }
        if child.try_wait().ok().flatten().is_none() {
            let _ = child.kill();
        }
        let _ = child.wait();
        return Err(error);
    }
    thread::spawn(move || {
        let _ = child.wait();
    });
    result
}

fn already_running_ui_output() -> CommandOutput {
    CommandOutput {
        command: "ui",
        data: json!({ "launched": true, "already_running": true }),
        human: "cagents is already running".to_owned(),
    }
}

fn handshake_reports_already_running(error: &io::Error) -> bool {
    error.to_string() == instance::ApplicationLeaseError::AlreadyRunning.to_string()
}

pub(crate) fn ui_recovery_deadline(started: Instant, deadline: Instant, items: u64) -> Instant {
    deadline.max(started + UI_LAUNCH_HANDSHAKE_TIMEOUT + Duration::from_secs(30 * items))
}

pub(crate) fn read_ui_launch_handshake(
    response_stream: &mut (impl Read + AsFd),
    timeout: Duration,
) -> io::Result<Option<String>> {
    crate::descriptor::set_nonblocking(response_stream.as_fd())?;

    let started = Instant::now();
    let mut deadline = started + timeout;
    let mut recovery_announced = false;
    let mut response = Vec::new();
    let mut buffer = [0_u8; 256];
    loop {
        match response_stream.read(&mut buffer) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "cagents-ui exited before acknowledging startup",
                ));
            }
            Ok(read) => {
                response.extend_from_slice(&buffer[..read]);
                if response.len() > MAX_UI_LAUNCH_HANDSHAKE_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "cagents-ui startup response was too large",
                    ));
                }
                while let Some(newline) = response.iter().position(|byte| *byte == b'\n') {
                    let remaining = response.split_off(newline + 1);
                    response.truncate(newline);
                    if let Some(items) = parse_ui_recovery_progress(&response)? {
                        if recovery_announced {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "cagents-ui announced recovery inventory more than once",
                            ));
                        }
                        recovery_announced = true;
                        // The daemon may have consumed the checkpoint before
                        // this window starts. Its saved-pane inventory supplies
                        // one bounded allowance, never an endless keepalive.
                        deadline = ui_recovery_deadline(started, deadline, items);
                        response = remaining;
                        continue;
                    }
                    return parse_ui_launch_handshake(&response);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                if !crate::descriptor::wait_for_activity(
                    response_stream.as_fd(),
                    libc::POLLIN,
                    Some(deadline),
                )? {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        if recovery_announced {
                            format!(
                                "{UI_LAUNCH_RECOVERY_INCOMPLETE_PREFIX}Saved conversations are still recovering. The window was kept open; inspect its recovery notices before retrying the update"
                            )
                        } else {
                            format!(
                                "cagents-ui did not acknowledge initialization within {timeout:?}"
                            )
                        },
                    ));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

fn parse_ui_recovery_progress(response: &[u8]) -> io::Result<Option<u64>> {
    let response = std::str::from_utf8(response)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let Some(count) = response.strip_prefix(UI_LAUNCH_RECOVERY_PROGRESS_PREFIX) else {
        return Ok(None);
    };
    // Use the same inventory bound as the durable handoff.
    let count = count
        .parse::<u64>()
        .ok()
        .filter(|count| *count <= crate::upgrade::handoff::MAX_SESSIONS as u64)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "cagents-ui reported an invalid recovery inventory",
            )
        })?;
    Ok(Some(count))
}

fn parse_ui_launch_handshake(response: &[u8]) -> io::Result<Option<String>> {
    let response = std::str::from_utf8(response)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    if response == UI_LAUNCH_READY {
        return Ok(None);
    }
    if let Some(notes) = response.strip_prefix(UI_LAUNCH_PANE_NOTES_PREFIX) {
        return Ok(Some(notes.to_owned()));
    }
    if let Some(message) = response.strip_prefix(UI_LAUNCH_ERROR_PREFIX) {
        return Err(io::Error::other(message.to_owned()));
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "cagents-ui returned an invalid startup response",
    ))
}

/// Retained native conversations that the last daemon upgrade could not
/// reattach and that have not since been reattached or closed, as structured
/// data and a human warning. `None` when nothing needs attention.
fn upgrade_attention() -> Option<(Value, String)> {
    let (evidence, conversations) = match crate::upgrade::handoff::Store::existing() {
        Ok(None) => return None,
        Ok(Some(store)) => (Some(store.unattached_path()), store.unattached()),
        Err(error) => (None, Err(error)),
    };
    let conversations = match conversations {
        Ok(conversations) if conversations.is_empty() => return None,
        Ok(conversations) => conversations,
        Err(error) => {
            return Some((
                json!({ "evidence": evidence, "error": error }),
                format!(
                    "cannot read retained-conversation upgrade evidence: {}",
                    printable(&error)
                ),
            ));
        }
    };
    Some((
        json!({ "evidence": evidence, "unattached_conversations": conversations }),
        describe_unattached(&conversations, evidence.as_deref()),
    ))
}

fn describe_unattached(
    conversations: &[crate::upgrade::handoff::UnattachedSummary],
    evidence: Option<&Path>,
) -> String {
    use crate::upgrade::handoff::UnattachedDisposition;
    let plural = |count: usize| if count == 1 { "" } else { "s" };
    let mut text = String::new();
    for (disposition, headline) in [
        (
            UnattachedDisposition::Retained,
            "retained native conversation{s} could not be reattached after the daemon update. Nothing was restarted or resent for them and their providers were left as they were; open each in cagents to see why, then recover or close it.",
        ),
        (
            UnattachedDisposition::Stopped,
            "native conversation{s} could not be restarted after the daemon update. Each restart was stopped and nothing was resent; open each in cagents to reopen it.",
        ),
    ] {
        let group = conversations
            .iter()
            .filter(|conversation| conversation.disposition == disposition)
            .collect::<Vec<_>>();
        if group.is_empty() {
            continue;
        }
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&format!(
            "{} {}",
            group.len(),
            headline.replace("{s}", plural(group.len()))
        ));
        for conversation in group {
            text.push_str(&format!(
                "\n  {} {} in {}: {}",
                conversation.provider.label(),
                printable(
                    conversation
                        .conversation
                        .as_deref()
                        .unwrap_or("(unconfirmed conversation)")
                ),
                printable(&conversation.working_directory.to_string_lossy()),
                printable(&conversation.reason),
            ));
        }
    }
    if let Some(evidence) = evidence {
        text.push_str(&format!(
            "\n  evidence: {}",
            printable(&evidence.to_string_lossy())
        ));
    }
    text
}

/// Escapes control characters, such as terminal escape sequences in a
/// provider's error, and bidirectional formatting characters, which can
/// visually reorder what follows them, before text recorded by the daemon
/// reaches a terminal.
fn printable(text: &str) -> String {
    let mut printable = String::with_capacity(text.len());
    for character in text.chars() {
        if character.is_control()
            || matches!(
                character,
                '\u{061C}' | '\u{200E}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
            )
        {
            printable.extend(character.escape_default());
        } else {
            printable.push(character);
        }
    }
    printable
}

fn execute_daemon(command: DaemonCommand) -> Result<CommandOutput, AppError> {
    if crate::device::is_remote()
        && matches!(
            command,
            DaemonCommand::Upgrade { .. } | DaemonCommand::RecoverUpdate { .. }
        )
    {
        return Err(AppError::new(
            "device",
            "run installation upgrades in a terminal on the selected device",
        ));
    }
    if crate::device::is_remote() && matches!(command, DaemonCommand::Boot { .. }) {
        return Err(AppError::new(
            "device",
            "Set up starting at boot in a shell on that device, such as `ssh HOST cagents daemon boot enable`",
        ));
    }
    match command {
        DaemonCommand::Bridge { .. } => Err(AppError::new(
            "bridge",
            "stdio bridge must run before command output",
        )),
        DaemonCommand::Upgrade {
            version,
            yes,
            interrupt,
            require_release,
            require_protocol,
        } => {
            let job = match version {
                Some(version) => crate::update::upgrade_release(
                    &version,
                    yes,
                    interrupt,
                    require_release.as_deref().zip(require_protocol),
                ),
                None => crate::update::upgrade_installed(yes, interrupt),
            }
            .map_err(|error| AppError::new("update", error))?;
            Ok(CommandOutput {
                command: "daemon.upgrade",
                human: job.message.clone(),
                data: serde_json::to_value(job)
                    .map_err(|error| AppError::new("serialization", error))?,
            })
        }
        DaemonCommand::Boot { command } => boot::execute(command),
        DaemonCommand::Start => {
            let socket = if daemon_autostart_disabled() {
                let socket = daemon_socket_path().map_err(|e| AppError::new("socket_path", e))?;
                // Readiness still requires the matched protocol; a listener
                // alone does not prove this daemon can serve CLI requests.
                existing_daemon_client(&socket, ControlClient::connect(&socket), protocol_error)?;
                socket
            } else {
                terminal::ensure_daemon_ready().map_err(|e| AppError::new("daemon_start", e))?
            };
            let mut data = json!({ "instance": instance::NAME, "running": true, "socket": socket });
            // Installers discard a successful start's output, but a daemon that
            // came up without some retained conversations must still say so.
            if let Some((attention, warning)) = upgrade_attention() {
                eprintln!("cagents: {warning}");
                data["upgrade_attention"] = attention;
            }
            Ok(CommandOutput {
                command: "daemon.start",
                data,
                human: format!("{} daemon running ({})", instance::NAME, socket.display()),
            })
        }
        DaemonCommand::CaptureUpdateCensus {
            output,
            candidate_cli,
        } => {
            crate::update::recovery::capture_file_with_candidate(&output, candidate_cli.as_deref())
                .map_err(|e| AppError::new("update_census", e))?;
            Ok(CommandOutput {
                command: "daemon.capture_update_census",
                data: json!({"captured":true}),
                human: "Pre-update service census saved".into(),
            })
        }
        DaemonCommand::VerifyUpdateCensus {
            retire,
            census,
            outcome,
            allow_absent,
            require_original,
            validate_only,
            require_absent,
        } => {
            if validate_only {
                crate::update::recovery::validate_file(&census)
                    .map_err(|e| AppError::new("update_census", e))?;
                return Ok(CommandOutput {
                    command: "daemon.verify_update_census",
                    data: json!({"validated":true,"usable":false}),
                    human: "Private census validated; daemon readiness has not been verified"
                        .into(),
                });
            }
            let receipt = if retire {
                crate::update::recovery::verify_file_retiring(
                    &census,
                    &outcome,
                    allow_absent,
                    require_original,
                    require_absent,
                )
            } else {
                crate::update::recovery::verify_file(
                    &census,
                    &outcome,
                    false,
                    allow_absent,
                    require_original,
                    require_absent,
                )
            }
            .map_err(|e| AppError::new("update_recovery", e))?;
            Ok(CommandOutput {
                command: "daemon.verify_update_census",
                data: serde_json::to_value(&receipt)
                    .map_err(|e| AppError::new("update_recovery", e))?,
                human: match &receipt.outcome {
                    crate::update::recovery::Outcome::NoSource => {
                        "No source daemon was running; staging preserved that state".into()
                    }
                    crate::update::recovery::Outcome::Usable {
                        terminals,
                        chats,
                        paused_terminals,
                        paused_chats,
                        ..
                    } if !paused_terminals.is_empty() || !paused_chats.is_empty() => format!(
                        "Daemon ready; {terminals} terminals and {chats} native chats serving; {} terminals and {} native chats retained as paused panes",
                        paused_terminals.len(),
                        paused_chats.len()
                    ),
                    _ => "Daemon ready; original terminal inventory verified".into(),
                },
            })
        }
        DaemonCommand::InspectUpdateRecovery {
            census,
            outcome,
            candidate_cli,
        } => {
            let receipt = crate::update::recovery::verify_file_with_candidate(
                &census,
                &outcome,
                candidate_cli.as_deref(),
            )
            .map_err(|e| AppError::new("update_recovery", e))?;
            Ok(CommandOutput {
                command: "daemon.inspect_update_recovery",
                data: serde_json::to_value(receipt)
                    .map_err(|e| AppError::new("update_recovery", e))?,
                human: "Checkpoint permits one ordinary startup attempt".into(),
            })
        }
        DaemonCommand::InspectPendingUpdateRecovery {
            candidate_cli,
            census,
        } => {
            crate::update::inspect_pending_recovery(&candidate_cli, census.as_deref())
                .map_err(|error| AppError::new("update_recovery", error))?;
            Ok(CommandOutput {
                command: "daemon.inspect_pending_update_recovery",
                data: json!({"pending":false}),
                human: "No pending update recovery".into(),
            })
        }
        DaemonCommand::RecoverUpdate {
            checkpoint,
            yes,
            census,
        } => {
            let report = crate::update::recover_pending(&checkpoint, yes, census.as_deref())
                .map_err(|error| AppError::new("update_recovery", error))?;
            Ok(CommandOutput {
                command: "daemon.recover_update",
                data: json!({"verified":true,"report":report}),
                human: report,
            })
        }
        DaemonCommand::ReopenUpdateWindows { job } => {
            let notes = crate::update::reopen_update_windows(&job)
                .map_err(|error| AppError::new("update_recovery", error))?;
            let message = "Saved windows reopened with the selected version";
            Ok(CommandOutput {
                command: "daemon.reopen_update_windows",
                data: json!({"reopened":true,"notes":notes}),
                human: notes
                    .map_or_else(|| message.into(), |notes| format!("{message}\n\n{notes}")),
            })
        }
        DaemonCommand::VerifyUpdateLease => {
            let inherited = crate::daemon::lease_handoff::has_inherited_lease()
                .map_err(|error| AppError::new("daemon_lease", error))?;
            if !inherited {
                return Err(AppError::new("daemon_lease", "no inherited update lease"));
            }
            Ok(CommandOutput {
                command: "daemon.verify_update_lease",
                data: json!({ "inherited_lease": true }),
                human: "Update lease verified".into(),
            })
        }
        DaemonCommand::Status => {
            let selected_socket =
                daemon_socket_path().map_err(|error| AppError::new("socket_path", error))?;
            let socket = &selected_socket;
            let mut daemon_version = None;
            let mut startup = None;
            let running = match ControlClient::connect(socket) {
                Ok(mut client) => {
                    daemon_version = Some(client.daemon_version().map_err(protocol_error)?);
                    startup = Some(client.startup_state().map_err(protocol_error)?);
                    true
                }
                Err(ControlError::Connect(error))
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                    ) =>
                {
                    // A reservation can belong to the updater or a probe itself.
                    // Only an authenticated serving handshake establishes running.
                    false
                }
                Err(error) => return Err(AppError::new("protocol", error)),
            };
            let daemon_present = running
                || crate::daemon::daemon_process_alive_at(&crate::daemon::RuntimePaths {
                    directory: socket.parent().unwrap_or(Path::new("/")).to_owned(),
                    lock: socket.with_file_name("cagentsd.lock"),
                    socket: socket.clone(),
                })
                .map_err(|error| AppError::new("daemon_status", error))?;
            let mut data = json!({
                "instance": instance::NAME,
                "device": crate::device::selected().map(|device| device.name.as_str()),
                "running": running,
                "daemon_present": daemon_present,
                "socket": socket,
                "daemon_version": daemon_version,
                "startup": startup,
                "inherited_lease": crate::daemon::lease_handoff::has_inherited_lease()
                    .map_err(|error| AppError::new("daemon_status", error))?,
                "cli_version": crate::version()
            });
            let mut human = if let Some(device) = crate::device::selected().filter(|_| running) {
                format!(
                    "{} daemon {} running on {}; cli {}",
                    instance::NAME,
                    daemon_version.as_deref().unwrap_or("starting"),
                    device.name,
                    crate::version()
                )
            } else if running {
                format!(
                    "{} daemon {} running ({}); cli {}",
                    instance::NAME,
                    daemon_version.as_deref().unwrap_or("starting"),
                    socket.display(),
                    crate::version()
                )
            } else if daemon_present {
                format!(
                    "{} daemon is starting or stopping ({}); cli {}",
                    instance::NAME,
                    socket.display(),
                    crate::version()
                )
            } else {
                format!(
                    "{} daemon stopped; cli {}",
                    instance::NAME,
                    crate::version()
                )
            };
            match &startup {
                Some(terminal::ipc::StartupState::Restoring { awaiting }) => {
                    human.push_str(&format!(
                        "\nstartup: restoring; {awaiting} original owners await their outcome"
                    ))
                }
                Some(terminal::ipc::StartupState::Retained { detail }) => {
                    human.push_str("\nstartup: recovery holds original ownership: ");
                    human.push_str(detail);
                }
                Some(terminal::ipc::StartupState::Ready) | None => {}
            }
            if let Some((attention, warning)) = upgrade_attention() {
                data["upgrade_attention"] = attention;
                human.push_str("\nwarning: ");
                human.push_str(&warning);
            }
            Ok(CommandOutput {
                command: "daemon.status",
                data,
                human,
            })
        }
        DaemonCommand::StoreSchema => {
            let printed = run_store_maintenance(&["--stored-schema"])?;
            let schema = if printed.is_empty() {
                None
            } else {
                Some(printed.parse::<u32>().map_err(|_| {
                    AppError::new(
                        "store",
                        format!("the daemon printed an unreadable store schema: {printed}"),
                    )
                })?)
            };
            Ok(CommandOutput {
                command: "daemon.store_schema",
                data: json!({ "schema": schema }),
                human: schema.map(|schema| schema.to_string()).unwrap_or_default(),
            })
        }
        DaemonCommand::DowngradeStore { schema } => {
            let printed = run_store_maintenance(&["--downgrade-store", &schema.to_string()])?;
            Ok(CommandOutput {
                command: "daemon.downgrade_store",
                data: json!({ "schema": schema, "converted": !printed.is_empty() }),
                human: printed,
            })
        }
        DaemonCommand::ProtocolVersion => Ok(CommandOutput {
            command: "daemon.protocol_version",
            data: json!({ "protocol_version": PROTOCOL_VERSION, "shutdown_version": SHUTDOWN_VERSION }),
            human: PROTOCOL_VERSION.to_string(),
        }),
        DaemonCommand::Stop {
            require_empty,
            expected_generation,
            confirm,
            no_wait,
        } => {
            let socket =
                daemon_socket_path().map_err(|error| AppError::new("socket_path", error))?;
            stop_daemon_at(
                &socket,
                require_empty,
                expected_generation,
                confirm,
                no_wait,
                DAEMON_STOP_TIMEOUT,
            )
        }
        DaemonCommand::Preflight => {
            let socket =
                daemon_socket_path().map_err(|error| AppError::new("socket_path", error))?;
            let mut client = ControlClient::connect(&socket).map_err(protocol_error)?;
            let preflight = client.shutdown_preflight().map_err(protocol_error)?;
            let capability = serde_json::to_string(&preflight.capability)
                .map_err(|error| AppError::new("serialization", error))?;
            Ok(CommandOutput {
                command: "daemon.preflight",
                data: json!({ "capability": preflight.capability }),
                // The human form is the exact argument for `stop --confirm`.
                human: capability,
            })
        }
        DaemonCommand::PrepareUpgrade {
            yes,
            relaunch_agents,
            no_relaunch_agents,
        } => {
            if !yes {
                return Err(AppError::new(
                    "confirmation_required",
                    "full upgrade restarts the daemon: terminals are carried across where supported; other sessions resume in new processes, stopping their active turns and background subagents. Background work will not resume automatically; pass --yes to proceed",
                ));
            }
            let relaunch_agents = if relaunch_agents || no_relaunch_agents {
                relaunch_agents
            } else {
                crate::instance::settings_path()
                    .ok_or_else(|| "no settings directory is available".to_owned())
                    .and_then(|settings| crate::upgrade::relaunch_agents_by_default(&settings))
                    .map_err(|error| {
                        AppError::new(
                            "settings",
                            format!(
                                "{error}; pass --relaunch-agents or --no-relaunch-agents to choose explicitly"
                            ),
                        )
                    })?
            };
            let socket =
                daemon_socket_path().map_err(|error| AppError::new("socket_path", error))?;
            let mut client = ControlClient::connect(&socket).map_err(protocol_error)?;
            let preflight = client.shutdown_preflight().map_err(protocol_error)?;
            let (terminals, chats) = client
                .prepare_upgrade(preflight.capability, relaunch_agents)
                .map_err(protocol_error)?;
            Ok(CommandOutput {
                command: "daemon.prepare_upgrade",
                data: json!({ "terminals": terminals, "chats": chats }),
                human: format!(
                    "Checkpointed {terminals} terminals and {chats} chats; daemon shutdown requested for upgrade"
                ),
            })
        }
        DaemonCommand::AbandonUpgrade { yes } => {
            if !yes {
                return Err(AppError::new(
                    "confirmation_required",
                    "pass --yes to archive the interrupted checkpoint; its conversations will require explicit manual recovery",
                ));
            }
            let abandoned = crate::upgrade::abandon()
                .map_err(|error| AppError::new("upgrade_recovery", error))?;
            let mut human = format!(
                "Archived checkpoint at {}; no processes resumed. Recover exact conversations manually after checking their existing writers",
                abandoned.archive.display()
            );
            match &abandoned.checkpoint_only {
                Some(identities) if identities.is_empty() => {}
                Some(identities) => {
                    human.push_str(&format!(
                        ".\nOnly the checkpoint records the provider conversation of {} chat(s). The next daemon start saves each to the agent and pane still showing it, and logs any it cannot:",
                        identities.len()
                    ));
                    for identity in identities {
                        human.push_str(&format!(
                            "\n  {} {} {} in {}",
                            identity.id,
                            identity.provider.label(),
                            identity.conversation,
                            identity.working_directory.display()
                        ));
                    }
                }
                None => human.push_str(
                    ".\nThe checkpoint could not be read, so conversations only it identified may not reconnect",
                ),
            }
            Ok(CommandOutput {
                command: "daemon.abandon_upgrade",
                data: json!({
                    "archive": abandoned.archive,
                    "resumed": false,
                    "checkpoint_only_identities": abandoned.checkpoint_only,
                }),
                human,
            })
        }
        DaemonCommand::StopForRebuild {
            including_subagents,
        } => {
            if !including_subagents {
                return Err(AppError::new(
                    "confirmation_required",
                    "Rebuilding stops all development terminal/chat jobs and their background subagents; pass --including-subagents to permit this.",
                ));
            }
            // Returns only once the original process has exited, so a caller
            // can start its replacement at once without polling the socket.
            let stopped = crate::daemon::terminate_daemon_from_lock(DAEMON_STOP_TIMEOUT)
                .map_err(rebuild_stop_error)?;
            Ok(CommandOutput {
                command: "daemon.stop_for_rebuild",
                data: json!({ "instance": instance::NAME, "stopped": stopped }),
                human: if stopped {
                    format!("{} daemon stopped", instance::NAME)
                } else {
                    format!("{} daemon was not running", instance::NAME)
                },
            })
        }
    }
}

/// A stop that times out is the same condition as an accepted `daemon stop`
/// that does not finish, so it reports the same kind. Stopping prepares no
/// runtime, so an I/O failure is reported without that platform prefix.
fn rebuild_stop_error(error: crate::daemon::PlatformError) -> AppError {
    match error {
        crate::daemon::PlatformError::Io(io) => AppError {
            kind: if io.kind() == std::io::ErrorKind::TimedOut {
                "shutdown_timeout"
            } else {
                "daemon_process"
            },
            message: io.to_string(),
            details: Some(json!({ "instance": instance::NAME, "stopped": false })),
        },
        error => AppError::new("daemon_process", error),
    }
}

/// Runs the matched daemon's store maintenance flag. The store belongs to
/// the host build, which this command-line build does not link.
fn run_store_maintenance(arguments: &[&str]) -> Result<String, AppError> {
    let daemon = crate::companion::Product::Daemon
        .beside_current()
        .map_err(|error| AppError::new("daemon_executable", error.to_string()))?;
    run_store_maintenance_at(&daemon, arguments)
}

fn run_store_maintenance_at(daemon: &Path, arguments: &[&str]) -> Result<String, AppError> {
    let mut command = Command::new(daemon);
    command.args(arguments).stdin(Stdio::null());
    crate::install_guard::sanitize_child_environment(&mut command);
    // SAFETY: the hook only seals descriptors before explicit forwarding.
    unsafe { command.pre_exec(crate::daemon::seal_inherited_descriptors) };
    crate::instance::inherit_daemon_fence(&mut command)
        .and_then(|()| crate::daemon::lease_handoff::inherit_daemon_lease(&mut command))
        .map_err(|error| AppError::new("daemon_startup", error))?;
    let output = command.output().map_err(|error| {
        AppError::new(
            "daemon_executable",
            format!("cannot run {}: {error}", daemon.display()),
        )
    })?;
    if !output.status.success() {
        let message = String::from_utf8_lossy(&output.stderr);
        let message = message.trim().trim_start_matches("cagentsd: ");
        return Err(AppError::new(
            "store",
            if message.is_empty() {
                format!("{} failed with {}", daemon.display(), output.status)
            } else {
                message.to_owned()
            },
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn stop_daemon_at(
    socket: &Path,
    require_empty: bool,
    expected_generation: Option<u64>,
    confirm: Option<Option<String>>,
    no_wait: bool,
    timeout: Duration,
) -> Result<CommandOutput, AppError> {
    let mut client = match ControlClient::connect(socket) {
        Ok(client) => client,
        Err(ControlError::Connect(error)) if daemon_missing(&error) => {
            confirm_daemon_absent(socket)?;
            return Ok(already_stopped());
        }
        Err(error) => return Err(protocol_error(error)),
    };
    // Try to pin before requesting termination: neither a closed socket nor
    // an unlocked lease proves this exact process exited. Older daemons may
    // not expose a recognizable lease, so inability to wait must not prevent
    // the authenticated shutdown request itself.
    let target = (!no_wait).then(|| crate::daemon::ShutdownTarget::pin(socket, client.proof()));
    let outcome = match confirm {
        // A capability is already a counted, daemon-bound, expiring
        // authority over one observed inventory, so a script that
        // obtained one has confirmed exactly what a prompt would.
        Some(Some(capability)) => {
            let capability: ShutdownCapability = serde_json::from_str(&capability)
                .map_err(|error| {
                    AppError::new(
                        "invalid_capability",
                        format!(
                            "--confirm value is not a capability from `cagents daemon preflight`: {error}"
                        ),
                    )
                })?;
            client
                .confirm_shutdown(capability)
                .map_err(protocol_error)?
        }
        Some(None) => {
            if !io::stdin().is_terminal() {
                return Err(AppError::new(
                    "confirmation_required",
                    "interactive confirmation requires a terminal; pass a capability from `cagents daemon preflight` to --confirm, or use --require-empty",
                ));
            }
            let preflight = client.shutdown_preflight().map_err(protocol_error)?;
            eprint!(
                "Stop daemon and terminate {} hosted terminal/chat sessions and all their background subagents ({} currently running or waiting on their own background work; includes pending spawns and unconfirmed provider work)? Type yes to confirm: ",
                preflight.capability.live_terminals, preflight.capability.background_subagents
            );
            io::stderr()
                .flush()
                .map_err(|error| AppError::new("confirmation_input", error))?;
            let mut answer = String::new();
            io::stdin()
                .read_line(&mut answer)
                .map_err(|error| AppError::new("confirmation_input", error))?;
            if answer.trim() != "yes" {
                return Ok(CommandOutput {
                    command: "daemon.stop",
                    data: json!({ "outcome": "cancelled", "termination_requested": false }),
                    human: "Shutdown cancelled; no termination requested".into(),
                });
            }
            client
                .confirm_shutdown(preflight.capability)
                .map_err(protocol_error)?
        }
        None => client
            .shutdown_with_policy(require_empty, expected_generation)
            .map_err(protocol_error)?,
    };
    drop(client);
    finish_daemon_stop(outcome, target, timeout)
}

fn finish_daemon_stop(
    outcome: ShutdownOutcome,
    target: Option<Result<crate::daemon::ShutdownTarget, crate::daemon::PlatformError>>,
    timeout: Duration,
) -> Result<CommandOutput, AppError> {
    let mut output = shutdown_output(outcome)?;
    if let Some(target) = target {
        let target = match target {
            Ok(target) => target,
            Err(error) => {
                output.data["stopped"] = Value::Null;
                output.human = format!(
                    "Shutdown accepted; could not identify the daemon process to wait for: {error}"
                );
                return Ok(output);
            }
        };
        if io::stderr().is_terminal() {
            eprintln!(
                "Shutdown accepted; waiting up to {} seconds for the daemon to exit…",
                timeout.as_secs()
            );
        }
        let stopped = target
            .wait(timeout)
            .map_err(|error| AppError::new("daemon_process", error))?;
        output.data["stopped"] = json!(stopped);
        if !stopped {
            return Err(AppError {
                kind: "shutdown_timeout",
                message: format!(
                    "Shutdown was accepted, but the daemon did not exit within {} seconds; it may still be draining. Check `cagents daemon status` before restarting.",
                    timeout.as_secs()
                ),
                details: Some(output.data),
            });
        }
        output.human = format!(
            "Daemon stopped: live_terminals_before={}, termination_requested={}",
            output.data["live_terminals_before"], output.data["termination_requested"]
        );
    }
    Ok(output)
}

fn shutdown_output(outcome: ShutdownOutcome) -> Result<CommandOutput, AppError> {
    let data = shutdown_outcome_json(&outcome);
    let human = shutdown_outcome_message(&outcome);
    if matches!(outcome, ShutdownOutcome::Accepted { .. }) {
        Ok(CommandOutput {
            command: "daemon.stop",
            data,
            human,
        })
    } else {
        Err(AppError {
            kind: "shutdown_rejected",
            message: human,
            details: Some(data),
        })
    }
}

pub fn shutdown_outcome_json(outcome: &ShutdownOutcome) -> Value {
    match outcome {
        ShutdownOutcome::Accepted {
            live_terminals_before,
            termination_requested,
        } => json!({
            "outcome": "accepted", "live_terminals_before": live_terminals_before,
            "termination_requested": termination_requested
        }),
        ShutdownOutcome::EmptyRequired { current_count } => {
            json!({ "outcome": "empty_required", "current_count": current_count, "termination_requested": false })
        }
        ShutdownOutcome::InventoryChanged { current_count } => {
            json!({ "outcome": "inventory_changed", "current_count": current_count, "termination_requested": false })
        }
        // Exhaustive by construction: a new rejection reason must be named
        // here rather than collapse into an `unreachable!` catch-all.
        ShutdownOutcome::ConfirmationRequired { current_count } => {
            json!({ "outcome": "confirmation_required", "current_count": current_count, "termination_requested": false })
        }
        ShutdownOutcome::Expired => {
            json!({ "outcome": "expired", "termination_requested": false })
        }
        ShutdownOutcome::DaemonRestarted => {
            json!({ "outcome": "daemon_restarted", "termination_requested": false })
        }
        ShutdownOutcome::InvalidCapability => {
            json!({ "outcome": "invalid_capability", "termination_requested": false })
        }
        ShutdownOutcome::AlreadyShuttingDown => {
            json!({ "outcome": "already_shutting_down", "termination_requested": false })
        }
    }
}

pub fn shutdown_outcome_message(outcome: &ShutdownOutcome) -> String {
    match outcome {
        ShutdownOutcome::Accepted {
            live_terminals_before,
            termination_requested,
        } => format!(
            "Shutdown accepted: live_terminals_before={live_terminals_before}, termination_requested={termination_requested}; termination has not been confirmed complete"
        ),
        ShutdownOutcome::EmptyRequired { current_count } => format!(
            "Shutdown rejected: empty_required, current_count={current_count}, termination_requested=false"
        ),
        ShutdownOutcome::InventoryChanged { current_count } => format!(
            "Shutdown rejected: inventory_changed, current_count={current_count}, termination_requested=false; refresh confirmation"
        ),
        ShutdownOutcome::ConfirmationRequired { current_count } => format!(
            "Shutdown rejected: confirmation_required, current_count={current_count}, termination_requested=false; \
             hosted sessions still own work — re-run with `cagents daemon stop --confirm`, or \
             `cagents daemon stop --confirm \"$(cagents daemon preflight)\"` when no terminal is attached"
        ),
        ShutdownOutcome::Expired => {
            "Shutdown confirmation expired; refresh confirmation (termination_requested=false)"
                .into()
        }
        ShutdownOutcome::DaemonRestarted => {
            "Daemon restarted; refresh confirmation (termination_requested=false)".into()
        }
        ShutdownOutcome::InvalidCapability => {
            "Invalid shutdown confirmation; refresh confirmation (termination_requested=false)"
                .into()
        }
        ShutdownOutcome::AlreadyShuttingDown => {
            "Shutdown already requested; termination is not yet confirmed complete".into()
        }
    }
}

/// What the tray and the stop confirmation say when the daemon refused a
/// stop, or the count before it, because it was busy: nothing was stopped
/// and the same stop may be asked again.
pub const STOP_REFUSED_BUSY: &str = "The cagents daemon was busy finishing another operation, so nothing was stopped. Try again in a moment.";

/// One plain line about a shutdown outcome, for the tray menu and the stop
/// confirmation, which have room for a sentence rather than the CLI's full
/// account of what was and was not requested.
pub fn shutdown_outcome_summary(outcome: &ShutdownOutcome) -> String {
    let sessions = |count: u64| match count {
        1 => "1 hosted session".to_owned(),
        count => format!("{count} hosted sessions"),
    };
    match *outcome {
        ShutdownOutcome::Accepted {
            live_terminals_before: 0,
            ..
        } => "Stopping the daemon…".into(),
        ShutdownOutcome::Accepted {
            live_terminals_before,
            ..
        } => format!("Stopping… {} will close", sessions(live_terminals_before)),
        ShutdownOutcome::EmptyRequired { current_count }
        | ShutdownOutcome::ConfirmationRequired { current_count } => {
            format!("Stop needs confirmation: {} open", sessions(current_count))
        }
        ShutdownOutcome::InventoryChanged { current_count } => format!(
            "Not stopped: hosted sessions or background tasks changed ({} sessions now). Refresh and try again.",
            current_count
        ),
        ShutdownOutcome::Expired => "Not stopped: the confirmation expired. Try again.".into(),
        ShutdownOutcome::DaemonRestarted => "Not stopped: the daemon restarted. Try again.".into(),
        ShutdownOutcome::InvalidCapability => {
            "Not stopped: the confirmation was not accepted. Try again.".into()
        }
        ShutdownOutcome::AlreadyShuttingDown => "The daemon is already stopping…".into(),
    }
}

/// What the stop confirmation reports to the tray that opened it, as one JSON
/// line on its stdout; the tray words it, rather than showing that text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum StopReport {
    Cancelled,
    Finished { outcome: ShutdownOutcome },
    Failed { error: String },
}

fn execute_terminal(command: TerminalCommand) -> Result<CommandOutput, AppError> {
    if terminal_command_mutates(&command) {
        return execute_terminal_as(command, &ProjectChannelContext::capture());
    }
    // Keep the four global read verbs on their existing unauthenticated route.
    terminal_output(command, control_daemon_client()?)
}

fn execute_terminal_as(
    command: TerminalCommand,
    context: &ProjectChannelContext,
) -> Result<CommandOutput, AppError> {
    let client = context.connect(true)?;
    terminal_output(command, client)
}

fn terminal_output(
    command: TerminalCommand,
    mut client: ControlClient,
) -> Result<CommandOutput, AppError> {
    match command {
        TerminalCommand::List { all, exited } => {
            let terminals = client.list().map_err(protocol_error)?;
            Ok(terminal_list::list(&terminals, client.proof(), all, exited))
        }
        TerminalCommand::Show { terminal_id } => {
            let terminals = client.list().map_err(protocol_error)?;
            let terminal = terminals
                .iter()
                .find(|terminal| terminal.session.id == terminal_id)
                .ok_or_else(|| {
                    AppError::new("not_found", format!("Unknown terminal {terminal_id}"))
                })?;
            Ok(terminal_list::show(terminal, client.proof()))
        }
        TerminalCommand::Spawn { cwd, argv } => {
            let cwd = absolute_working_directory(cwd)
                .map_err(|error| AppError::new("working_directory", error))?;
            let recipe = if argv.is_empty() {
                let mut recipe = LaunchRecipe::shell(cwd)
                    .map_err(|error| AppError::new("login_shell", error))?;
                if let Some(shell) = crate::device::shell() {
                    recipe.program = shell.to_owned();
                }
                recipe
            } else {
                LaunchRecipe {
                    unset_environment: Default::default(),
                    program: argv[0].clone(),
                    arguments: argv[1..].to_vec(),
                    working_directory: cwd,
                    environment: BTreeMap::new(),
                }
            };
            let session = TerminalSession {
                owned_codex_listener: None,
                recovery_origin: None,
                predecessor: None,
                id: TerminalId::new(),
                launch: recipe.clone(),
                transcript_path: None,
                resume_hint: None,
                continuity: TerminalContinuity::RelaunchAvailable {
                    recipe,
                    last_exit: None,
                },
            };
            let terminal = client
                .spawn(session, TerminalSpawnOptions::default())
                .map_err(protocol_error)?;
            let human = descriptor_line(&terminal);
            Ok(CommandOutput {
                command: "terminal.spawn",
                data: json!({ "terminal": terminal }),
                human,
            })
        }
        TerminalCommand::Write { terminal_id, text } => {
            let bytes = text.into_bytes();
            client.write(terminal_id, bytes).map_err(protocol_error)?;
            Ok(CommandOutput {
                command: "terminal.write",
                data: json!({ "terminal_id": terminal_id, "written": true }),
                human: format!("wrote to {terminal_id}"),
            })
        }
        TerminalCommand::Close { terminal_id } => {
            client.close_terminal(terminal_id).map_err(protocol_error)?;
            Ok(CommandOutput {
                command: "terminal.close",
                data: json!({ "terminal_id": terminal_id, "closed": true }),
                human: format!("closed {terminal_id}"),
            })
        }
        TerminalCommand::Snapshot { terminal_id } => {
            let snapshot = client.snapshot(terminal_id).map_err(protocol_error)?;
            let human = snapshot.text.clone();
            Ok(CommandOutput {
                command: "terminal.snapshot",
                data: json!({ "snapshot": snapshot }),
                human,
            })
        }
        TerminalCommand::Wait {
            terminal_id,
            text,
            timeout,
        } => {
            let snapshot = client
                .wait_for_text(terminal_id, &text, Duration::from_secs_f64(timeout))
                .map_err(protocol_error)?;
            Ok(CommandOutput {
                command: "terminal.wait",
                data: json!({ "matched": true, "text": text, "snapshot": snapshot }),
                human: format!("text found in {terminal_id}"),
            })
        }
    }
}

fn protocol_error(error: ControlError) -> AppError {
    if let ControlError::Remote {
        code,
        message,
        retryable,
    } = &error
        && let Some(refusal) =
            crate::agent_execution::concurrency::LimitReached::recognize(message, *retryable)
    {
        return limit_reached(*code, message.clone(), &refusal);
    }
    let kind = match &error {
        ControlError::WaitTimeout { .. }
        | ControlError::SnapshotTimeout
        | ControlError::TerminalListTimeout => "timeout",
        ControlError::DeviceAccess(_) => "permission_denied",
        ControlError::Connect(_)
        | ControlError::Configure(_)
        | ControlError::Frame(_)
        | ControlError::ConnectionClosed
        | ControlError::ConnectionRejected { .. } => "connection",
        _ => "protocol",
    };
    let details = match &error {
        ControlError::Remote {
            code, retryable, ..
        }
        | ControlError::ConnectionRejected {
            code, retryable, ..
        } => Some(json!({ "code": code, "retryable": retryable })),
        ControlError::WaitTimeout { terminal_id, text } => {
            Some(json!({ "terminal_id": terminal_id, "text": text }))
        }
        _ => None,
    };
    AppError {
        kind,
        message: match error {
            ControlError::Remote {
                code,
                message,
                retryable,
            } => remote_display(code, &format::daemon_diagnostic(&message), retryable),
            error => error.to_string(),
        },
        details,
    }
}

/// A submission the daemon refused because the runs holding agent slots
/// reach a limit: `limit_reached`, with the counts and holders as details,
/// and retryable, since nothing was accepted.
fn limit_reached(
    code: ProtocolErrorCode,
    message: String,
    refusal: &crate::agent_execution::concurrency::LimitReached,
) -> AppError {
    AppError {
        kind: "limit_reached",
        message,
        details: Some(json!({
            "code": code,
            "retryable": true,
            "scope": refusal.scope,
            "running": refusal.running,
            "limit": refusal.limit,
            "yours": refusal.yours,
            "holders": refusal.holders,
        })),
    }
}

/// Agents, Automation and Workboard share endpoint selection, while
/// retaining their business-envelope and connection-authentication contracts.
#[derive(Clone)]
struct ServiceRequestContext {
    authority: Authority,
}

impl ServiceRequestContext {
    fn capture() -> Self {
        Self {
            authority: Authority::from_environment(),
        }
    }

    fn scoped(&self) -> bool {
        self.authority.token().is_some()
    }

    fn connect(&self) -> Result<ControlClient, AppError> {
        if !self.scoped() {
            return control_daemon_client();
        }
        let socket = daemon_socket_path().map_err(|error| AppError::new("socket_path", error))?;
        ControlClient::connect(&socket).map_err(|error| AppError::new("daemon_connection", error))
    }
}

/// Caller scope for legacy terminal and shared-model CLI mutations.
struct ProjectChannelContext {
    authority: Authority,
    no_start: bool,
}

impl ProjectChannelContext {
    fn capture() -> Self {
        Self {
            authority: Authority::from_environment(),
            no_start: daemon_autostart_disabled(),
        }
    }

    fn connect(&self, mutation: bool) -> Result<ControlClient, AppError> {
        self.connect_with(
            mutation,
            || daemon_socket_path().map_err(|error| AppError::new("socket_path", error)),
            connect_ready_daemon_client,
            ControlClient::connect,
        )
    }

    /// `ready` connects to the daemon on the connection that proved it
    /// ready; `connect` reaches the `existing` one.
    fn connect_with(
        &self,
        mutation: bool,
        existing: impl FnOnce() -> Result<PathBuf, AppError>,
        ready: impl FnOnce() -> Result<ControlClient, AppError>,
        connect: impl FnOnce(&Path) -> Result<ControlClient, ControlError>,
    ) -> Result<ControlClient, AppError> {
        let scoped_mutation = self.authority.token().is_some() && mutation;
        let connection_error = |error| AppError::new("daemon_connection", error);
        let mut client = if scoped_mutation {
            connect(&existing()?).map_err(connection_error)?
        } else if self.no_start {
            let socket = existing()?;
            existing_daemon_client(&socket, connect(&socket), connection_error)?
        } else {
            ready()?
        };
        // Lists are deliberately global reads, including for an invalid or
        // empty inherited capability. Only legacy mutations bind the stream.
        if scoped_mutation {
            client
                .authenticate(self.authority.clone())
                .map_err(protocol_error)?;
        }
        Ok(client)
    }
}

fn legacy_model_command_mutates(command: &TopCommand) -> bool {
    match command {
        TopCommand::Terminal { command } => terminal_command_mutates(command),
        TopCommand::Project { command } => project_command_mutates(command),
        TopCommand::Channel { command } => channel_command_mutates(command),
        _ => false,
    }
}

fn routes_to_staged_owner_as(
    command: &TopCommand,
    context: Option<&ProjectChannelContext>,
) -> bool {
    routes_to_staged_owner(command)
        && !(legacy_model_command_mutates(command)
            && context.is_some_and(|context| context.authority.token().is_some()))
}

fn terminal_command_mutates(command: &TerminalCommand) -> bool {
    match command {
        TerminalCommand::Spawn { .. }
        | TerminalCommand::Write { .. }
        | TerminalCommand::Close { .. } => true,
        TerminalCommand::List { .. }
        | TerminalCommand::Show { .. }
        | TerminalCommand::Snapshot { .. }
        | TerminalCommand::Wait { .. } => false,
    }
}

fn project_command_mutates(command: &ProjectCommand) -> bool {
    match command {
        ProjectCommand::Open { .. } | ProjectCommand::Close { .. } => true,
        ProjectCommand::List => false,
    }
}

fn channel_command_mutates(command: &ChannelCommand) -> bool {
    match command {
        ChannelCommand::Spawn { .. }
        | ChannelCommand::Move { .. }
        | ChannelCommand::Close { .. } => true,
        ChannelCommand::List { .. } => false,
    }
}

/// Runs a shared-project verb against the daemon's registry.
///
/// A project is a registry row rather than a window instruction, exactly as a
/// channel is: the sidebar shows what the registry holds, whether or not a
/// window was running when it was put there. No request of its own was needed
/// for any of this - the shared model travels as `ReadWorkspaceModel` and
/// `EditWorkspaceModel`, which carry whichever [`ModelEdit`] the verb means, so
/// the wire protocol and the daemon's handler are untouched.
fn execute_project(command: ProjectCommand) -> Result<CommandOutput, AppError> {
    let context = ProjectChannelContext::capture();
    execute_project_as(command, &context)
}

fn execute_project_as(
    command: ProjectCommand,
    context: &ProjectChannelContext,
) -> Result<CommandOutput, AppError> {
    execute_project_with(command, |mutation| context.connect(mutation))
}

fn execute_project_with(
    command: ProjectCommand,
    connect: impl FnOnce(bool) -> Result<ControlClient, AppError>,
) -> Result<CommandOutput, AppError> {
    let mutation = project_command_mutates(&command);
    // Reject invalid filesystem paths before starting a daemon. The shared
    // registry then takes precedence over fresh Git discovery for open folders.
    // A close may name a project whose checkout is gone, which only the
    // registry can recognize, so it is only checked for shape here.
    let selected = match &command {
        ProjectCommand::Open { path } => Some(project_directory(path.clone())?),
        ProjectCommand::Close { path, .. } => Some(registered_project_path(path.clone())?),
        ProjectCommand::List => None,
    };
    let mut client = connect(mutation)?;
    let model = selected
        .map(|_| client.read_workspace_model())
        .transpose()
        .map_err(protocol_error)?;
    let command = command.resolved_with_model(model.as_ref())?;
    project_output(&mut client, command)
}

/// A project verb whose repository is already the shared key.
enum ResolvedProject {
    Open {
        repository: PathBuf,
        kind: crate::model::ProjectKind,
    },
    List,
    Close {
        repository: PathBuf,
        confirmed: bool,
    },
}

impl ProjectCommand {
    #[cfg(test)]
    fn resolved(self) -> Result<ResolvedProject, AppError> {
        self.resolved_with_model(None)
    }

    fn resolved_with_model(
        self,
        model: Option<&WorkspaceModel>,
    ) -> Result<ResolvedProject, AppError> {
        Ok(match self {
            Self::Open { path } => {
                let location = resolve_project_location(path, model)?;
                ResolvedProject::Open {
                    repository: location.key,
                    kind: location.kind,
                }
            }
            Self::List => ResolvedProject::List,
            Self::Close { path, yes } => ResolvedProject::Close {
                repository: resolve_registered_repository(path, model)?,
                confirmed: yes,
            },
        })
    }
}

fn project_output(
    client: &mut ControlClient,
    command: ResolvedProject,
) -> Result<CommandOutput, AppError> {
    match command {
        ResolvedProject::Open { repository, kind } => {
            // The same upsert a window publishes when it opens a repository,
            // carrying the name derived from the same key, so a project opened
            // from a shell and one opened in a window are one row that no
            // sidebar can tell apart.
            let model = client
                .edit_workspace_model(ModelEdit::ReopenProject {
                    kind,
                    repository: repository.clone(),
                    name: repository_display_name(&repository),
                })
                .map_err(protocol_error)?;
            let project = model.project(&repository).cloned().ok_or_else(|| {
                AppError::new(
                    "protocol",
                    "the daemon accepted the project but did not report it",
                )
            })?;
            let human = project_line(&project);
            Ok(CommandOutput {
                command: "project.open",
                data: json!({ "project": project, "sequence": model.sequence }),
                human,
            })
        }
        ResolvedProject::List => {
            let model = client.read_workspace_model().map_err(protocol_error)?;
            // The order every window's sidebar lists them in.
            let projects = model.projects_in_order();
            let human = projects
                .iter()
                .map(|project| project_line(project))
                .collect::<Vec<_>>()
                .join("\n");
            Ok(CommandOutput {
                command: "project.list",
                data: json!({ "projects": projects, "sequence": model.sequence }),
                human,
            })
        }
        ResolvedProject::Close {
            repository,
            confirmed,
        } => close_project(client, repository, confirmed),
    }
}

/// Closes a project and reports every row that went with it.
///
/// The read comes first because the answer to the close cannot name what the
/// close destroyed: the registry removes the project's channels through its
/// foreign key's cascade, and every window folds the same edit and retires
/// those channels - tombstoning the cards inside them. That is real work
/// disappearing from windows the caller cannot see, so a project that still
/// holds channels is refused until `--yes` confirms it, and the refusal names
/// the channels rather than counting them. An empty project is not destructive
/// at all and needs no flag: a confirmation demanded where nothing can be lost
/// is a confirmation the user learns to pass without reading.
///
/// The close carries the channels that read found, and the registry refuses it
/// in the deleting transaction if they are no longer exactly those: another
/// window may create a channel between the read and the close. Then the
/// project is read again. Without `--yes`, a channel that appeared is refused
/// and named as if it had been there all along; with it, the close is retried,
/// so the report still names exactly what went.
fn close_project(
    client: &mut ControlClient,
    repository: PathBuf,
    confirmed: bool,
) -> Result<CommandOutput, AppError> {
    let mut attempt = 0;
    let (project, channels) = loop {
        let model = client.read_workspace_model().map_err(protocol_error)?;
        let project = model.project(&repository).cloned();
        let mut channels = model
            .project_channels(&repository)
            .cloned()
            .collect::<Vec<_>>();
        channels.sort_by(|left, right| right.ordinal.cmp(&left.ordinal));
        if !channels.is_empty() && !confirmed {
            let listed = channels
                .iter()
                .map(channel_line)
                .collect::<Vec<_>>()
                .join("\n");
            return Err(AppError {
                kind: "confirmation",
                message: format!(
                    "closing `{}` deletes {} channel(s) in every window; pass --yes to confirm:\n{listed}",
                    repository.display(),
                    channels.len(),
                ),
                details: Some(json!({ "channels": channels })),
            });
        }
        match client.edit_workspace_model(ModelEdit::CloseConfirmedProject {
            repository: repository.clone(),
            channels: channels.iter().map(|channel| channel.id).collect(),
        }) {
            Ok(_) => break (project, channels),
            Err(ControlError::Remote {
                code: ProtocolErrorCode::ViewConflict,
                ..
            }) if attempt < 2 => attempt += 1,
            Err(error) => return Err(protocol_error(error)),
        }
    };
    // Exactly what was removed, in the spellings `project list` and
    // `channel list` print: the project's own line, then one line per channel
    // that went with it. A project the registry did not hold removed nothing
    // and prints nothing.
    let human = project
        .iter()
        .map(project_line)
        .chain(channels.iter().map(channel_line))
        .collect::<Vec<_>>()
        .join("\n");
    Ok(CommandOutput {
        command: "project.close",
        data: json!({
            "repository": repository,
            "closed": project.is_some(),
            "project": project,
            "channels": channels,
        }),
        human,
    })
}

/// One project per line: repository, name.
///
/// The key comes first, following `channel_line`, so the `cut -f1` that names a
/// channel names a project - and names it in the spelling `project close`
/// takes.
fn project_line(project: &ModelProject) -> String {
    format!("{}\t{}", project.repository.display(), project.name)
}

/// Runs a shared-channel verb against the daemon's registry.
///
/// Every verb here is a registry edit or read, never a window instruction: the
/// point of the shared model is that a channel exists whether or not a window
/// is running to show it.
fn execute_channel(command: ChannelCommand) -> Result<CommandOutput, AppError> {
    let context = ProjectChannelContext::capture();
    execute_channel_as(command, &context)
}

fn execute_channel_as(
    command: ChannelCommand,
    context: &ProjectChannelContext,
) -> Result<CommandOutput, AppError> {
    execute_channel_with(command, |mutation, existing_only| {
        if existing_only {
            connect_existing_daemon_client()
        } else {
            context.connect(mutation)
        }
    })
}

fn execute_channel_with(
    command: ChannelCommand,
    connect: impl FnOnce(bool, bool) -> Result<ControlClient, AppError>,
) -> Result<CommandOutput, AppError> {
    let mutation = channel_command_mutates(&command);
    // A missing local filter can name a removed checkout, but only a running
    // registry can distinguish it from a typo. Never start a daemon for one.
    let missing = channel_list_path_error(&command)?;
    let selected = match &command {
        ChannelCommand::Spawn {
            repository,
            checkout,
            ..
        } => Some(project_directory(
            repository.clone().or_else(|| checkout.clone()),
        )?),
        ChannelCommand::List {
            repository: Some(path),
        } => Some(path.clone()),
        _ => None,
    };
    let mut client = connect(mutation, missing.is_some()).map_err(|error| {
        if error.kind == "daemon_not_running" {
            missing.unwrap_or(error)
        } else {
            error
        }
    })?;
    let model = selected
        .map(|_| client.read_workspace_model())
        .transpose()
        .map_err(protocol_error)?;
    let command = command.resolved_with_model(model.as_ref())?;
    channel_output(&mut client, command)
}

/// A channel verb whose repository is already the shared key.
///
/// The output path consumes resolved keys; it never rediscovers a project or
/// changes an open folder's identity.
enum ResolvedChannel {
    Move {
        target: Option<String>,
        to: crate::workspace_model::PaneDestination,
    },
    Spawn {
        repository: PathBuf,
        title: String,
        kind: crate::model::ProjectKind,
        checkout: Option<PathBuf>,
    },
    List {
        repository: Option<PathBuf>,
    },
    Close {
        channel_id: ChannelId,
    },
}

impl ChannelCommand {
    #[cfg(test)]
    fn resolved(self) -> Result<ResolvedChannel, AppError> {
        self.resolved_with_model(None)
    }

    fn resolved_with_model(
        self,
        model: Option<&WorkspaceModel>,
    ) -> Result<ResolvedChannel, AppError> {
        Ok(match self {
            Self::Move { target, to, new } => ResolvedChannel::Move {
                target,
                to: match (to, new) {
                    (Some(channel), _) => crate::workspace_model::PaneDestination::Channel(channel),
                    (None, Some(title)) => crate::workspace_model::PaneDestination::NewChannel {
                        id: ChannelId::new(),
                        title,
                    },
                    (None, None) => {
                        return Err(AppError::new(
                            "invalid_target",
                            "Choose where the pane goes: `--to CHANNEL` or `--new TITLE`",
                        ));
                    }
                },
            },
            Self::Spawn {
                repository,
                title,
                checkout,
            } => {
                // The daemon checks that the checkout is a worktree of the
                // project; here it only becomes the absolute directory the
                // caller meant, which the daemon cannot know.
                let checkout = checkout
                    .map(|checkout| project_directory(Some(checkout)))
                    .transpose()?;
                let location =
                    resolve_project_location(repository.or_else(|| checkout.clone()), model)?;
                ResolvedChannel::Spawn {
                    repository: location.key,
                    kind: location.kind,
                    title,
                    checkout,
                }
            }
            // Only an explicit filter is resolved: no `--repository` means every
            // repository, so defaulting to the one containing the current
            // directory would silently hide channels the user asked to see.
            Self::List { repository } => ResolvedChannel::List {
                repository: repository
                    .map(|path| resolve_registered_repository(Some(path), model))
                    .transpose()?,
            },
            Self::Close { channel_id } => ResolvedChannel::Close { channel_id },
        })
    }
}

fn channel_output(
    client: &mut ControlClient,
    command: ResolvedChannel,
) -> Result<CommandOutput, AppError> {
    match command {
        ResolvedChannel::Move { target, to } => channels::move_pane(client, target.as_deref(), to),
        ResolvedChannel::Spawn {
            repository,
            title,
            kind,
            checkout,
        } => {
            // The project comes first: a channel in a repository no project owns
            // is reachable from no window's sidebar. `OpenProject` is an upsert,
            // so this is a no-op when a window already has the project open.
            client
                .edit_workspace_model(ModelEdit::OpenProject {
                    kind,
                    repository: repository.clone(),
                    name: repository_display_name(&repository),
                })
                .map_err(protocol_error)?;
            // The id is minted here, exactly as `terminal spawn` mints its
            // `TerminalId`, so the caller names what it created without having
            // to correlate a server-assigned identity back to its request.
            let id = ChannelId::new();
            let model = client
                .edit_workspace_model(ModelEdit::CreateChannel {
                    id,
                    repository,
                    title,
                    title_source: Default::default(),
                    checkout,
                })
                .map_err(protocol_error)?;
            let channel = model.channel(id).cloned().ok_or_else(|| {
                AppError::new(
                    "protocol",
                    "the daemon accepted the channel but did not report it",
                )
            })?;
            let human = channel_line(&channel);
            Ok(CommandOutput {
                command: "channel.spawn",
                data: json!({ "channel": channel, "sequence": model.sequence }),
                human,
            })
        }
        ResolvedChannel::List { repository: filter } => {
            let model = client.read_workspace_model().map_err(protocol_error)?;
            // Newest first, which is the order the sidebar renders: a listing
            // that disagreed with the window about which channel is on top would
            // be a second answer to a question with one.
            let mut channels = model
                .channels
                .iter()
                .filter(|channel| {
                    filter.as_ref().is_none_or(|repository| {
                        channel.repository.as_os_str() == repository.as_os_str()
                    })
                })
                .collect::<Vec<_>>();
            channels.sort_by(|left, right| right.ordinal.cmp(&left.ordinal));
            let human = channel_list_human(&channels);
            Ok(CommandOutput {
                command: "channel.list",
                data: json!({ "channels": channels, "sequence": model.sequence }),
                human,
            })
        }
        ResolvedChannel::Close { channel_id } => {
            client
                .edit_workspace_model(ModelEdit::DeleteChannel { id: channel_id })
                .map_err(protocol_error)?;
            Ok(CommandOutput {
                command: "channel.close",
                data: json!({ "channel_id": channel_id, "closed": true }),
                human: format!("closed {channel_id}"),
            })
        }
    }
}

fn channel_list_human(channels: &[&ModelChannel]) -> String {
    // Most channels work in the main checkout, so the column appears only when
    // one does not.
    format::sparse_table(
        ["CHANNEL", "REPOSITORY", "TITLE", "CHECKOUT"],
        channels
            .iter()
            .map(|channel| {
                [
                    channel.id.to_string(),
                    channel.repository.display().to_string(),
                    channel.title.clone(),
                    channel
                        .checkout
                        .as_ref()
                        .map(|checkout| checkout.display().to_string())
                        .unwrap_or_default(),
                ]
            })
            .collect(),
        "No channels",
    )
}

/// One channel per line: id, repository, title.
///
/// Tab separated and in that order, following `descriptor_line`, so the same
/// `cut -f1` that names a terminal names a channel.
fn channel_line(channel: &ModelChannel) -> String {
    format!(
        "{}\t{}\t{}",
        channel.id,
        channel.repository.display(),
        channel.title,
    )
}

/// Resolves the directory a project or channel verb refers to into the shared
/// key.
///
/// Git projects use their common metadata directory; folder projects use their
/// canonical directory. An already-open folder keeps its identity until closed.
fn project_directory(path: Option<PathBuf>) -> Result<PathBuf, AppError> {
    let from =
        absolute_working_directory(path).map_err(|error| AppError::new("repository", error))?;
    if crate::device::is_remote() {
        return match crate::device_service::request(crate::device_service::Operation::Discover {
            path: from,
        }) {
            Ok(crate::device_service::Reply::Project { path, .. }) => Ok(path),
            Ok(_) => Err(AppError::new(
                "repository",
                "unexpected remote project response",
            )),
            Err(error) => Err(AppError::new("repository", error)),
        };
    }
    let canonical = from
        .canonicalize()
        .map_err(|error| AppError::new("repository", error))?;
    if !canonical.is_dir() {
        return Err(AppError::new(
            "repository",
            format!("`{}` is not a directory", canonical.display()),
        ));
    }
    Ok(canonical)
}

/// The absolute path a verb names for a project the registry may hold, before
/// anything about it is known: it may name a checkout that no longer exists.
fn registered_project_path(path: Option<PathBuf>) -> Result<PathBuf, AppError> {
    absolute_working_directory(path).map_err(|error| AppError::new("repository", error))
}

/// Checks a local list filter before connecting. Only an absent directory can
/// still name a removed checkout in the registry.
fn channel_list_path_error(command: &ChannelCommand) -> Result<Option<AppError>, AppError> {
    let ChannelCommand::List {
        repository: Some(path),
    } = command
    else {
        return Ok(None);
    };
    let path = registered_project_path(Some(path.clone()))?;
    if crate::device::is_remote() {
        return Ok(None);
    }
    match std::fs::metadata(&path) {
        Ok(metadata) if metadata.is_dir() => Ok(None),
        Ok(_) => Err(AppError::new(
            "repository",
            format!("`{}` is not a directory", path.display()),
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            Ok(Some(AppError::new("repository", error)))
        }
        Err(error) => Err(AppError::new("repository", error)),
    }
}

/// Resolves a path naming a project the registry may already hold.
///
/// The key `project list` prints names its project as stored, even if that
/// spelling now resolves elsewhere. A missing checkout can also be named by
/// its directory when its main key or Git's worktree registration identifies it.
fn resolve_registered_repository(
    path: Option<PathBuf>,
    model: Option<&WorkspaceModel>,
) -> Result<PathBuf, AppError> {
    let given = registered_project_path(path.clone())?;
    if let Some(model) = model {
        if model
            .projects
            .iter()
            .any(|project| project.repository.as_os_str() == given.as_os_str())
            || model
                .closed_projects
                .iter()
                .any(|closed| closed.as_os_str() == given.as_os_str())
        {
            // A repeated close must still name the same key if a symlink now
            // points from the already-closed key at another open project.
            return Ok(given);
        }
        let registered = if crate::device::is_remote() {
            // The selected device owns discovery for paths that exist.
            model.project(&given)
        } else {
            match given.canonicalize() {
                // Do not fold a `..` after a symlink in an existing path.
                Ok(existing) => model.project(&existing),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    let named = crate::project_location::canonicalize_with_missing_tail(&given)
                        .map_err(|error| AppError::new("repository", error))?;
                    match model
                        .project(&named)
                        .or_else(|| model.project(&named.join(".git")))
                    {
                        Some(project) => Some(project),
                        None => removed_linked_worktree_project(model, &named)?,
                    }
                }
                Err(_) => None,
            }
        };
        if let Some(project) = registered {
            return Ok(project.repository.clone());
        }
        // Discovery also selects a stored key when the caller names the
        // checkout and Git reports its (canonical) common directory.
        let resolved = resolve_repository(path, Some(model))?;
        return Ok(model
            .project(&resolved)
            .map_or(resolved, |project| project.repository.clone()));
    }
    resolve_repository(path, None)
}

fn removed_linked_worktree_project<'a>(
    model: &'a WorkspaceModel,
    checkout: &Path,
) -> Result<Option<&'a ModelProject>, AppError> {
    let mut matches = model.projects.iter().filter(|project| {
        project.kind == crate::model::ProjectKind::Git
            && crate::workspace_model::registered_linked_worktree(&project.repository, checkout)
                .is_some()
    });
    let project = matches.next();
    if matches.next().is_some() {
        return Err(AppError::new(
            "repository",
            format!(
                "`{}` is registered in multiple projects; use the key from `project list`",
                checkout.display()
            ),
        ));
    }
    Ok(project)
}

fn resolve_repository(
    repository: Option<PathBuf>,
    model: Option<&WorkspaceModel>,
) -> Result<PathBuf, AppError> {
    resolve_project_location(repository, model).map(|location| location.key)
}

fn resolve_project_location(
    repository: Option<PathBuf>,
    model: Option<&WorkspaceModel>,
) -> Result<crate::project_location::ProjectLocation, AppError> {
    let from = project_directory(repository)?;
    if crate::device::is_remote() {
        if let Some(project) = model.and_then(|model| model.project(&from)) {
            return Ok(crate::project_location::ProjectLocation {
                key: from,
                kind: project.kind,
            });
        }
        return match crate::device_service::request(crate::device_service::Operation::Discover {
            path: from,
        }) {
            Ok(crate::device_service::Reply::Project { key, kind, .. }) => {
                Ok(crate::project_location::ProjectLocation { key, kind })
            }
            Ok(_) => Err(AppError::new(
                "repository",
                "unexpected remote project response",
            )),
            Err(error) => Err(AppError::new("repository", error)),
        };
    }
    crate::project_location::resolve(&from, model)
        .map_err(|error| AppError::new("repository", error))
}

/// The shared project key for the repository containing `directory`, asked of
/// Git itself.
///
/// `--git-common-dir` and nothing else. A project's identity in the window is
/// `ProjectState.repository`, which the repository loader fills from the same
/// query, so asking Git the same question here makes the two representations
/// coincide by construction rather than by a fixup. The alternatives are both
/// wrong: `--show-toplevel` is the work tree rather than the repository, and
/// `--absolute-git-dir` answers `<root>/.git/worktrees/<name>` inside a linked
/// worktree, so the same project would get one key per worktree the CLI
/// happened to be invoked from. The common directory is the one form that is
/// identical from the work tree root, from a subdirectory, from a linked
/// worktree and from inside the Git directory itself. `repository_git_contract`
/// holds the two derivations to each other, because a key that agrees with the
/// window only by inspection is a key that will drift.
///
/// Public so that contract can be stated against the real `git` rather than
/// against a copy of this logic.
/// The crate's own repository helpers are `ui`-gated - the shipped `cagents`
/// binary has no Git library in its dependency graph at all - and adding one for
/// a single query would be a dependency for a question the `git` on the user's
/// path already answers, with the user's own configuration applied.
pub fn repository_key(directory: &Path) -> Result<PathBuf, String> {
    // Checked before spawning, because `current_dir` on a path that is not
    // there fails as a spawn error and would be reported as a broken `git`
    // install - sending the user to look at the wrong thing entirely.
    if !directory.is_dir() {
        return Err(format!("`{}` is not a directory", directory.display()));
    }
    let output = Command::new("git")
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .current_dir(directory)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|error| format!("could not run git: {error}"))?;
    if !output.status.success() {
        // Named without a hint about which argument to correct: the same
        // derivation serves `channel --repository` and a positional `project`
        // path, and a hint that names the wrong one is worse than none.
        return Err(format!(
            "`{}` is not inside a Git repository",
            directory.display()
        ));
    }
    let key = String::from_utf8(output.stdout)
        .map_err(|_| "git reported a repository path that is not valid UTF-8".to_owned())?;
    let key = key.trim_end();
    if key.is_empty() {
        return Err("git reported an empty repository path".to_owned());
    }
    // Canonicalized here rather than by the caller, so the public derivation is
    // the whole key and nothing is left for a producer to remember to do.
    canonical_repository(Path::new(key))
}

fn descriptor_line(terminal: &TerminalDescriptor) -> String {
    format!(
        "{}\t{}\t{}\t{}",
        terminal.session.id,
        if terminal.attached {
            "attached"
        } else {
            "detached"
        },
        terminal.session.launch.program,
        terminal.session.launch.working_directory.display(),
    )
}

fn absolute_working_directory(cwd: Option<PathBuf>) -> io::Result<PathBuf> {
    if crate::device::is_remote() {
        return match cwd {
            Some(path) if path.is_absolute() => Ok(path),
            Some(_) => Err(io::Error::other(
                "remote working directory must be absolute",
            )),
            None => {
                crate::device::prepare()?;
                crate::device::home()
                    .cloned()
                    .ok_or_else(|| io::Error::other("remote HOME is unavailable"))
            }
        };
    }
    let current = std::env::current_dir()?;
    Ok(match cwd {
        Some(path) if path.is_absolute() => path,
        Some(path) => current.join(path),
        None => current,
    })
}

/// Leaves out the environment of every launch recipe in `value`, for output
/// that leaves this process.
///
/// The daemon's replies carry each recipe whole, because it relaunches and
/// identifies processes from them. A launch environment can hold provider
/// credentials, and callers copy `--json` output into transcripts, logs and
/// pull requests, so no command prints its values. A recipe is an object with
/// the fields [`LaunchRecipe`] serializes; its `unset_environment` names stay.
fn withhold_launch_environments(value: &mut Value) {
    match value {
        Value::Object(object) => {
            if LAUNCH_RECIPE_FIELDS
                .iter()
                .all(|field| object.contains_key(*field))
            {
                object.remove("environment");
            }
            object.values_mut().for_each(withhold_launch_environments);
        }
        Value::Array(values) => values.iter_mut().for_each(withhold_launch_environments),
        _ => {}
    }
}

/// The fields that make a serialized object a [`LaunchRecipe`].
const LAUNCH_RECIPE_FIELDS: [&str; 4] =
    ["program", "arguments", "working_directory", "environment"];

fn emit_success(json_output: bool, mut output: CommandOutput) {
    if json_output {
        withhold_launch_environments(&mut output.data);
        println!(
            "{}",
            json!({ "ok": true, "command": output.command, "data": output.data })
        );
    } else if !output.human.is_empty() {
        println!("{}", output.human);
    }
}

fn emit_error(json_output: bool, error: &AppError) {
    if json_output {
        let mut details = error.details.clone();
        if let Some(details) = &mut details {
            withhold_launch_environments(details);
        }
        eprintln!(
            "{}",
            json!({
                "ok": false,
                "error": {
                    "kind": error.kind,
                    "message": error.message,
                    "details": details,
                }
            })
        );
    } else {
        eprintln!("cagents: {}", error.message);
    }
}

#[cfg(test)]
mod tests {
    use super::ControlError;

    /// A client reads an update source's frames as that source wrote them,
    /// and leaves its decode scope however the read ends.
    #[test]
    fn a_source_frame_is_read_in_its_protocol_and_the_scope_always_ends() {
        use crate::chat::{ChangeKind, FileChange, LineOrigin};
        use crate::terminal_ipc::{PATCH_LINE_ORIGIN, decoding_before, write_frame};
        let older = PATCH_LINE_ORIGIN - 1;
        let mut frame = Vec::new();
        write_frame(&mut frame, &("a.rs", ChangeKind::Updated, "+b\n")).unwrap();
        let read = super::read_frame_from::<FileChange>(older, &mut frame.as_slice())
            .unwrap()
            .unwrap();
        assert_eq!(read.lines, LineOrigin::Excerpt);
        assert!(!decoding_before(PATCH_LINE_ORIGIN));
        // A frame cut short fails partway through decoding it.
        let cut = &frame[..frame.len() - 1];
        assert!(super::read_frame_from::<FileChange>(older, &mut &cut[..]).is_err());
        assert!(!decoding_before(PATCH_LINE_ORIGIN));
        let mut garbage = Vec::new();
        write_frame(&mut garbage, &[0xffu8; 3]).unwrap();
        assert!(super::read_frame_from::<FileChange>(older, &mut garbage.as_slice()).is_err());
        assert!(!decoding_before(PATCH_LINE_ORIGIN));
    }

    /// A client writes its requests to an update source as that source reads
    /// them, and to a current daemon in full.
    #[test]
    fn a_request_is_written_in_the_sources_protocol() {
        use crate::chat::Launch;
        use crate::terminal_ipc::{DRAFT_MODEL_IN_LAUNCH, PROTOCOL_VERSION, read_frame};
        let launch = Launch {
            provider: crate::agent::Provider::Codex,
            recipe: crate::model::LaunchRecipe {
                program: "codex".into(),
                arguments: Vec::new(),
                working_directory: "/work".into(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            session_id: None,
            draft_model: Some(Box::new(crate::model::ChatDraftModel {
                session: crate::model::TerminalId::new(),
                provider: crate::agent::Provider::Codex,
                model: Some("gpt".into()),
                reasoning: None,
            })),
        };
        let older = DRAFT_MODEL_IN_LAUNCH - 1;
        let mut frame = Vec::new();
        super::write_frame_for(older, &mut frame, &launch).unwrap();
        let read: Launch = super::read_frame_from(older, &mut frame.as_slice())
            .unwrap()
            .unwrap();
        assert_eq!(read.draft_model, None);
        assert_eq!(read.recipe, launch.recipe);
        let mut frame = Vec::new();
        super::write_frame_for(PROTOCOL_VERSION, &mut frame, &launch).unwrap();
        let read: Launch = read_frame(&mut frame.as_slice()).unwrap().unwrap();
        assert_eq!(read, launch);
    }

    #[test]
    fn a_reply_timeout_reads_as_the_budget_it_was_given() {
        use std::time::Duration;
        let timeout = |budget| ControlError::ReplyTimeout {
            timeout: budget,
            error: super::FrameError::Io(std::io::ErrorKind::TimedOut.into()),
        };
        // What remained of a five second deadline.
        assert_eq!(
            timeout(Duration::from_nanos(4_999_918_217)).to_string(),
            "the daemon did not answer within 5 s"
        );
        assert_eq!(
            timeout(Duration::from_secs(30)).to_string(),
            "the daemon did not answer within 30 s"
        );
        assert_eq!(
            timeout(Duration::from_millis(250)).to_string(),
            "the daemon did not answer within 0.2 s"
        );
    }

    #[cfg(feature = "host")]
    #[test]
    fn inherited_store_maintenance_forwards_reservation_to_matched_daemon() {
        use std::os::{
            fd::AsRawFd,
            unix::{fs::OpenOptionsExt, process::CommandExt},
        };
        use std::process::Command;

        const CHILD: &str = "CAGENTS_TEST_INHERITED_STORE_MAINTENANCE";
        if std::env::var_os(CHILD).is_some() {
            crate::daemon::lease_handoff::initialize_inherited_lease().unwrap();
            let daemon = std::env::var_os("CAGENTS_TEST_RETAINED_ACTOR_HELPER").unwrap();
            let paths = crate::daemon::RuntimePaths::discover().unwrap();
            let metadata = std::fs::read(&paths.lock).unwrap();
            for args in [&["--stored-schema"][..], &["--downgrade-store", "22"][..]] {
                assert_eq!(
                    super::run_store_maintenance_at(daemon.as_ref(), args).unwrap(),
                    ""
                );
                assert_eq!(std::fs::read(&paths.lock).unwrap(), metadata);
                assert!(crate::daemon::HostLease::is_held(&paths).unwrap());
            }
            let proof = crate::model::HostSessionProof {
                host_session_id: "maintenance-successor".into(),
                boot_id: crate::daemon::read_boot_id().unwrap(),
                host_incarnation: "maintenance-successor".into(),
            };
            let _successor = crate::daemon::HostLease::acquire_with_handoff(
                &paths,
                &proof,
                crate::daemon::lease_handoff::clone_inherited_lease().unwrap(),
            )
            .unwrap();
            let error =
                super::run_store_maintenance_at(daemon.as_ref(), &["--stored-schema"]).unwrap_err();
            assert!(
                error.message.contains("a cagents daemon is running"),
                "{}",
                error.message
            );
            return;
        }
        if !crate::daemon::isolated_handoff_coordinator() {
            return;
        }
        // A reaped source supplies genuine exit evidence before any descriptor
        // is opened; no unrelated fixture can inherit the reservation.
        let mut source = Command::new("true").spawn().unwrap();
        let source_pid = source.id();
        source.wait().unwrap();
        let root = tempfile::tempdir().unwrap();
        let runtime = root.path().join("runtime");
        let directory = runtime.join(crate::instance::runtime_subdirectory());
        std::fs::create_dir_all(&directory).unwrap();
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(directory.join("cagentsd.lock"))
            .unwrap();
        assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) }, 0);
        std::fs::write(
            directory.join("cagentsd.lock"),
            format!("{{\"pid\":{source_pid}}}"),
        )
        .unwrap();
        for descriptor in [3, 199] {
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .args(["--exact", "control::tests::inherited_store_maintenance_forwards_reservation_to_matched_daemon", "--nocapture", "--test-threads=1"])
                .env(CHILD, "1")
                .env("XDG_RUNTIME_DIR", &runtime)
                .env("XDG_DATA_HOME", root.path().join("data"))
                .env("XDG_CONFIG_HOME", root.path().join("config"))
                .env(crate::daemon::lease_handoff::DAEMON_LEASE_ENV, descriptor.to_string());
            let source = lock.as_raw_fd();
            // SAFETY: only descriptor syscalls run in the forked child.
            unsafe {
                command.pre_exec(move || {
                    crate::daemon::seal_inherited_descriptors()?;
                    if libc::dup2(source, descriptor) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    if libc::fcntl(descriptor, libc::F_SETFD, 0) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            let output = command.output().unwrap();
            assert!(output.status.success(), "{output:?}");
            std::fs::write(
                directory.join("cagentsd.lock"),
                format!("{{\"pid\":{source_pid}}}"),
            )
            .unwrap();
        }
    }

    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "self-update is Linux-only: it relies on memfd seals and /proc"
    )]
    fn inherited_daemon_lease_is_not_a_serving_daemon() {
        #[cfg(target_os = "linux")]
        if crate::retained_fixture::run_isolated() {
            return;
        }
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

        const CHILD: &str = "CAGENTS_TEST_INHERITED_STATUS";
        if let Ok(descriptor) = std::env::var(CHILD) {
            use std::os::fd::{AsRawFd, FromRawFd};
            let descriptor: i32 = descriptor.parse().unwrap();
            crate::daemon::lease_handoff::initialize_inherited_lease().unwrap();
            let output = super::execute_daemon(super::DaemonCommand::Status).unwrap();
            assert_eq!(output.data["running"], false);
            assert_eq!(output.data["inherited_lease"], true);
            assert!(output.data["daemon_version"].is_null());
            assert!(!output.human.contains("running"));
            let verified = super::execute_daemon(super::DaemonCommand::VerifyUpdateLease).unwrap();
            assert_eq!(verified.data["inherited_lease"], true);
            // Startup seals either transport even without a child sealing hook.
            assert_ne!(
                unsafe { libc::fcntl(descriptor, libc::F_GETFD) } & libc::FD_CLOEXEC,
                0
            );
            assert!(
                std::process::Command::new("/bin/sh")
                    .args([
                        "-c",
                        "test ! -e /proc/self/fd/199 && test ! -e /proc/self/fd/3"
                    ])
                    .status()
                    .unwrap()
                    .success()
            );
            if descriptor == 3 {
                // The installer's low slot grants no authority to overwrite a
                // different resource already present in the daemon's slot.
                assert_eq!(unsafe { libc::fcntl(199, libc::F_GETFD) }, -1);
                let unrelated = std::fs::File::open("/dev/null").unwrap();
                assert_eq!(unsafe { libc::dup2(unrelated.as_raw_fd(), 199) }, 199);
                let reserved = unsafe { std::fs::File::from_raw_fd(199) };
                let error = crate::daemon::lease_handoff::inherit_daemon_lease(
                    &mut std::process::Command::new("true"),
                )
                .unwrap_err();
                assert_eq!(error.raw_os_error(), Some(libc::EBUSY));
                drop(reserved);
            }
            // Repeated queries use the startup result, not fd/path inspection.
            let paths = crate::daemon::RuntimePaths::discover().unwrap();
            std::fs::rename(&paths.lock, paths.lock.with_extension("saved")).unwrap();
            assert!(crate::daemon::lease_handoff::has_inherited_lease().unwrap());
            return;
        }
        for descriptor in [3, 199] {
            let runtime = tempfile::tempdir().unwrap();
            let directory = runtime.path().join(crate::instance::runtime_subdirectory());
            std::fs::create_dir(&directory).unwrap();
            std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
            let paths = crate::daemon::RuntimePaths {
                socket: directory.join(crate::terminal_ipc::SOCKET_FILE_NAME),
                lock: directory.join("cagentsd.lock"),
                directory,
            };
            let mut lock = std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(&paths.lock)
                .unwrap();
            use std::io::Write;
            write!(lock, "{{\"pid\":{}}}", std::process::id()).unwrap();
            drop(lock);
            let handoff =
                crate::daemon::lease_handoff::LeaseHandoff::wait(&paths, std::process::id())
                    .unwrap();
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "control::tests::inherited_daemon_lease_is_not_a_serving_daemon",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env(CHILD, descriptor.to_string())
                .env("XDG_RUNTIME_DIR", runtime.path())
                .env("XDG_CONFIG_HOME", runtime.path().join("config"))
                .env("XDG_STATE_HOME", runtime.path().join("state"))
                .env("HOME", runtime.path());
            if descriptor == 3 {
                handoff.inherit_for_installer(&mut command).unwrap();
            } else {
                handoff.inherit(&mut command).unwrap();
            }
            let output = command.output().unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        }
    }

    #[test]
    fn a_daemon_refusal_reaches_a_person_as_its_own_sentence() {
        let refusal = ControlError::Remote {
            code: crate::terminal_ipc::ProtocolErrorCode::InvalidRequest,
            message: "This run's details are no longer available.".into(),
            retryable: false,
        };
        assert_eq!(
            refusal.reason(),
            "This run's details are no longer available."
        );
        let other = ControlError::Connect(std::io::Error::other("refused"));
        assert_eq!(other.reason(), "could not connect to the daemon: refused");
    }

    /// Every caller that formats a refusal (CLI, tray, stop dialog, update)
    /// shows a busy daemon as busy, not as a rejected request with an
    /// internal-error code. Anything else keeps its code.
    #[test]
    fn a_busy_refusal_displays_as_the_daemons_wait_and_retry_sentence() {
        use crate::terminal_ipc::{DAEMON_BUSY, ProtocolErrorCode};
        let remote = |code, message: &str, retryable| ControlError::Remote {
            code,
            message: message.into(),
            retryable,
        };
        let busy = remote(ProtocolErrorCode::DaemonBusy, DAEMON_BUSY, true);
        assert!(busy.is_daemon_busy());
        assert_eq!(busy.to_string(), DAEMON_BUSY);
        assert_eq!(
            RequestError::from(busy),
            RequestError::Refused(Refusal::Busy)
        );
        for other in [
            remote(ProtocolErrorCode::Internal, DAEMON_BUSY, false),
            remote(ProtocolErrorCode::Internal, DAEMON_BUSY, true),
            remote(ProtocolErrorCode::Internal, "registry is unavailable", true),
        ] {
            assert!(!other.is_daemon_busy());

            assert!(
                other
                    .to_string()
                    .starts_with("daemon rejected the request (Internal): "),
                "{other}"
            );
            let shown = other.to_string();
            assert_eq!(RequestError::from(other), RequestError::Failed(shown));
        }
    }

    /// A daemon that found the account list held refused before it changed
    /// anything, in its own words, which are neither a busy daemon nor a
    /// rejected request.
    #[test]
    fn a_held_account_list_is_a_refusal_in_its_own_words() {
        use crate::{account::remote::ListHeld, terminal_ipc::ProtocolErrorCode};
        let remote = |code, message: String, retryable| ControlError::Remote {
            code,
            message,
            retryable,
        };
        for (held, code) in [
            (ListHeld::Registry, ProtocolErrorCode::AccountRegistryBusy),
            (ListHeld::Lifecycle, ProtocolErrorCode::AccountLifecycleBusy),
        ] {
            let refusal = remote(code, held.to_string(), true);
            assert!(!refusal.is_daemon_busy());
            assert_eq!(refusal.refusal(), Some(Refusal::AccountList(held)));
            assert_eq!(refusal.to_string(), held.to_string());
            let error = RequestError::from(refusal);
            assert_eq!(error, RequestError::Refused(Refusal::AccountList(held)));
            assert_eq!(error.to_string(), held.to_string());
            // Only a retryable refusal says nothing was done.
            let final_answer = remote(code, held.to_string(), false);
            assert_eq!(final_answer.refusal(), None);
            assert!(matches!(
                RequestError::from(final_answer),
                RequestError::Failed(_)
            ));
        }
        assert_eq!(
            Refusal::Busy.cause(),
            "The cagents daemon was busy finishing another operation"
        );
    }

    /// The installed coordinator, not an older owner's updater, chooses who
    /// performs the update: an older updater would apply its own preflight.
    /// Daemon lifecycle verbs still reach the owner's matched CLI.
    #[test]
    fn upgrade_is_never_handed_to_an_older_owner_cli() {
        use clap::Parser;
        let routed = |argv: &[&str]| {
            super::routes_to_staged_owner(&super::Cli::try_parse_from(argv).unwrap().command)
        };
        assert!(!routed(&["cagents", "daemon", "upgrade", "--yes"]));
        assert!(!routed(&[
            "cagents",
            "daemon",
            "upgrade",
            "--yes",
            "--interrupt"
        ]));
        assert!(routed(&["cagents", "daemon", "prepare-upgrade", "--yes"]));
        assert!(routed(&["cagents", "daemon", "abandon-upgrade", "--yes"]));
        assert!(routed(&["cagents", "daemon", "start"]));
        // The installer asks the replacement it names, never a staged owner.
        assert!(!routed(&["cagents", "daemon", "store-schema"]));
        assert!(!routed(&["cagents", "daemon", "downgrade-store", "22"]));
    }

    #[test]
    fn final_recovery_retirement_uses_the_explicit_verifier_and_never_validation_only() {
        use clap::Parser;
        let argv = [
            "cagents",
            "--no-start",
            "daemon",
            "verify-update-census",
            "--census",
            "/private/original-census.json",
            "--outcome",
            "/private/outcome.json",
            "--retire",
        ];
        let parsed = super::Cli::try_parse_from(argv).unwrap();
        assert!(matches!(
            &parsed.command,
            super::TopCommand::Daemon {
                command: super::DaemonCommand::VerifyUpdateCensus { retire: true, .. }
            }
        ));
        assert!(!super::routes_to_staged_owner(&parsed.command));
        assert!(!super::staged_command_requires_daemon(&parsed.command));
        let mut contradictory = argv.to_vec();
        contradictory.push("--validate-only");
        assert!(super::Cli::try_parse_from(contradictory).is_err());
    }

    #[test]
    fn every_listing_that_selects_fields_implies_json() {
        use clap::Parser;
        let parsed = |argv: &[&str]| {
            super::Cli::try_parse_from(std::iter::once("cagents").chain(argv.iter().copied()))
                .and_then(super::Cli::validated)
        };
        for argv in [
            &["ls", "--fields", "id,state"][..],
            &["ls", "--channel", "--fields=channel"],
            &["whoami", "--fields", "id"],
            &["transcript", "abc", "--fields", "kind,text"],
            &["work", "--fields", "card"],
            &["work", "ls", "--all", "--fields", "card,column"],
            &["agent", "list", "--fields", "id,state"],
        ] {
            assert!(parsed(argv).unwrap().command.selects_fields(), "{argv:?}");
        }
        for argv in [
            &["ls"][..],
            &["work"],
            &["agent", "list"],
            &["transcript", "abc"],
        ] {
            assert!(!parsed(argv).unwrap().command.selects_fields(), "{argv:?}");
        }
        // A field a listing does not report is refused, naming those it does.
        let error = parsed(&["ls", "--fields", "id,bogus"]).unwrap_err();
        assert_eq!(error.kind(), clap::error::ErrorKind::InvalidValue);
        assert!(error.to_string().contains("active_at"), "{error}");
        // Only the board's listing takes fields.
        assert!(parsed(&["work", "--fields", "card", "ls"]).is_err());
    }

    #[test]
    fn pending_recovery_uses_the_exact_candidate_without_autostart_or_owner_routing() {
        use clap::Parser;
        for argv in [
            vec![
                "cagents",
                "--no-start",
                "daemon",
                "recover-update",
                "--checkpoint",
                "abcd",
                "--yes",
            ],
            vec![
                "cagents",
                "daemon",
                "inspect-pending-update-recovery",
                "--candidate-cli",
                "/private/candidate/bin/cagents",
            ],
        ] {
            let command = super::Cli::try_parse_from(argv).unwrap().command;
            assert!(!super::routes_to_staged_owner(&command));
            assert!(!super::staged_command_requires_daemon(&command));
        }
        // Confirmation and the exact hash are checked before installation or
        // daemon state can be opened, even when a person omits --no-start.
        let error = super::execute_daemon(super::DaemonCommand::RecoverUpdate {
            checkpoint: "abcd".into(),
            yes: true,
            census: None,
        })
        .err()
        .expect("an incomplete hash cannot authorize recovery");
        assert_eq!(error.kind, "update_recovery");
        assert!(error.message.contains("--checkpoint SHA256 --yes"));
    }

    #[test]
    fn paired_console_attaches_without_staged_install_routing_or_daemon_recovery() {
        use clap::Parser;
        const CHILD: &str = "CAGENTS_TEST_CONSOLE_ENTRY_ROUTE";
        let name = thread::current().name().unwrap().to_owned();
        if std::env::var(CHILD).as_deref() != Ok(name.as_str()) {
            let root = tempfile::tempdir().unwrap();
            for leaf in ["home", "runtime", "config", "data", "cache"] {
                std::fs::create_dir(root.path().join(leaf)).unwrap();
            }
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &name, "--nocapture", "--test-threads=1"])
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", root.path().join("home"))
                .env("XDG_RUNTIME_DIR", root.path().join("runtime"))
                .env("XDG_CONFIG_HOME", root.path().join("config"))
                .env("XDG_DATA_HOME", root.path().join("data"))
                .env("XDG_CACHE_HOME", root.path().join("cache"))
                .env(CHILD, &name)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "console entry child failed: {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                String::from_utf8_lossy(&output.stderr)
                    .contains("Open consoles through agent spawn --surface terminal")
            );
            return;
        }
        // Model the installed updater's exclusive launch fence at the actual
        // entry-point hook. Reaching it would reject this console before its
        // existing-only capability check, exactly as the installed build did.
        assert_eq!(
            run_from_with_staged_lookup(
                [
                    "cagents",
                    "--json",
                    "--no-start",
                    "agent",
                    "console",
                    "abcdef00-0000-4000-8000-000000000001",
                ],
                |_, _| panic!("paired console consulted the staged installation launch fence"),
            ),
            ExitCode::FAILURE
        );
        let console = super::Cli::try_parse_from([
            "cagents",
            "agent",
            "console",
            "abcdef00-0000-4000-8000-000000000001",
        ])
        .unwrap()
        .command;
        assert!(!super::routes_to_staged_owner(&console));
        assert!(!super::staged_command_requires_daemon(&console));
        let user = super::Cli::try_parse_from(["cagents", "agent", "list"])
            .unwrap()
            .command;
        assert!(super::routes_to_staged_owner(&user));
        assert!(super::staged_command_requires_daemon(&user));
    }

    #[test]
    fn release_upgrade_preserves_the_selected_version_and_review_options() {
        use clap::Parser;
        let command = super::Cli::try_parse_from([
            "cagents",
            "daemon",
            "upgrade",
            "--version",
            "0.2.3",
            "--yes",
            "--interrupt",
        ])
        .unwrap()
        .command;
        assert!(!super::routes_to_staged_owner(&command));
        assert!(
            matches!(command, super::TopCommand::Daemon { command: super::DaemonCommand::Upgrade {
            version: Some(version), yes: true, interrupt: true, ..
        }} if version == "0.2.3")
        );
    }

    /// A hosted session stops a development daemon with a runtime of its own,
    /// as `scripts/run-development --stop-instance` does, unless that daemon
    /// hosts it. The daemon here is a process holding the instance's lock.
    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "the fixture holds its lock with util-linux flock(1)"
    )]
    fn hosted_stop_for_rebuild_ends_only_a_development_daemon_that_does_not_host_it() {
        use std::os::unix::{fs::PermissionsExt, process::ExitStatusExt};
        const CHILD: &str = "CAGENTS_TEST_HOSTED_STOP_FOR_REBUILD";
        let name = thread::current().name().unwrap().to_owned();
        // A production build refuses every hosted stop; see the test above.
        if !crate::instance::IS_DEVELOPMENT {
            return;
        }
        struct Daemon(std::process::Child);
        impl Drop for Daemon {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let Some(host) = std::env::var_os(CHILD) else {
            for host in ["elsewhere", "itself"] {
                let directory = tempfile::Builder::new().prefix("hs-").tempdir().unwrap();
                for leaf in ["home", "runtime"] {
                    let path = directory.path().join(leaf);
                    std::fs::create_dir(&path).unwrap();
                    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
                        .unwrap();
                }
                let runtime = directory.path().join("runtime/cagents-development");
                std::fs::create_dir(&runtime).unwrap();
                let lock = runtime.join("cagentsd.lock");
                std::fs::write(&lock, "").unwrap();
                let mut daemon = Daemon(
                    Command::new("/bin/sh")
                        .args(["-c", "exec 9>>\"$1\" && flock -x 9 && exec sleep 60", "sh"])
                        .arg(&lock)
                        .spawn()
                        .unwrap(),
                );
                let deadline = Instant::now() + Duration::from_secs(10);
                while Command::new("flock")
                    .args(["-n", "-x"])
                    .arg(&lock)
                    .arg("true")
                    .status()
                    .unwrap()
                    .success()
                {
                    assert!(
                        Instant::now() < deadline,
                        "fixture daemon never took its lock"
                    );
                    thread::sleep(Duration::from_millis(5));
                }
                std::fs::write(&lock, format!("{{\"pid\":{}}}", daemon.0.id())).unwrap();
                let out = directory.path().join("stdout");
                let err = directory.path().join("stderr");
                let status = Command::new(std::env::current_exe().unwrap())
                    .env_clear()
                    .args(["--exact", &name, "--nocapture", "--test-threads=1"])
                    .current_dir(directory.path())
                    .env(CHILD, host)
                    .env("PATH", "/usr/bin:/bin")
                    .env("HOME", directory.path().join("home"))
                    .env("XDG_RUNTIME_DIR", directory.path().join("runtime"))
                    .env(crate::agent_execution::AUTHORITY_ENV, "inert-fixture-role")
                    .stdin(Stdio::null())
                    .stdout(std::fs::File::create(&out).unwrap())
                    .stderr(std::fs::File::create(&err).unwrap())
                    .status()
                    .unwrap();
                let stdout = std::fs::read_to_string(out).unwrap();
                let stderr = std::fs::read_to_string(err).unwrap();
                assert!(status.success(), "{host}: {stdout}\n{stderr}");
                assert!(stdout.contains("1 passed; 0 failed; 0 ignored;"));
                assert_eq!(
                    stderr.contains("This development daemon hosts this session"),
                    host == "itself",
                    "{stderr}"
                );
                assert!(
                    !stdout.contains("inert-fixture-role")
                        && !stderr.contains("inert-fixture-role")
                );
                let deadline = Instant::now() + Duration::from_secs(10);
                let ended = loop {
                    if let Some(status) = daemon.0.try_wait().unwrap() {
                        break Some(status);
                    }
                    if host == "itself" || Instant::now() >= deadline {
                        break None;
                    }
                    thread::sleep(Duration::from_millis(5));
                };
                if host == "elsewhere" {
                    assert_eq!(
                        ended.and_then(|status| status.signal()),
                        Some(libc::SIGTERM)
                    );
                } else {
                    assert!(ended.is_none(), "the hosting daemon was stopped");
                }
            }
            return;
        };
        let runtime = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap());
        let tree = std::env::current_dir().unwrap().join("proc");
        let host_runtime = if host == "itself" {
            runtime
        } else {
            PathBuf::from("/fixture/production-runtime")
        };
        crate::daemon::hosting::fake_process_tree(&tree, &host_runtime, None);
        *crate::daemon::hosting::TEST_PROC_ROOT.lock().unwrap() = Some(tree);
        let argv = [
            "cagents",
            "--json",
            "daemon",
            "stop-for-rebuild",
            "--including-subagents",
        ];
        if host == "itself" {
            assert_eq!(run_from(argv), ExitCode::FAILURE);
        } else {
            assert_eq!(run_from(argv), ExitCode::SUCCESS);
        }
    }

    #[test]
    fn hosted_daemon_lifecycle_refuses_before_routing_and_user_framing_stays_usable() {
        use std::os::unix::{
            ffi::OsStringExt,
            fs::{MetadataExt, PermissionsExt},
            net::UnixListener,
        };
        const CHILD: &str = "CAGENTS_TEST_DAEMON_LIFECYCLE_ORIGIN";
        let name = thread::current().name().unwrap().to_owned();
        let Some(case) = std::env::var_os(CHILD) else {
            for case in ["hosted", "empty", "non-unicode", "user"] {
                let directory = tempfile::Builder::new().prefix("da-").tempdir().unwrap();
                for leaf in ["home", "runtime", "config", "data", "cache"] {
                    let path = directory.path().join(leaf);
                    std::fs::create_dir(&path).unwrap();
                    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
                        .unwrap();
                }
                let out = directory.path().join("stdout");
                let err = directory.path().join("stderr");
                let mut command = Command::new(std::env::current_exe().unwrap());
                // Predetermined roles against a fake peer only. Never inspect
                // or copy the invoking session's real opaque capability.
                command
                    .env_clear()
                    .args(["--exact", &name, "--nocapture", "--test-threads=1"])
                    .current_dir(directory.path())
                    .env(CHILD, case)
                    .env("PATH", "/usr/bin:/bin")
                    .env("HOME", directory.path().join("home"))
                    .env("XDG_RUNTIME_DIR", directory.path().join("runtime"))
                    .env("XDG_CONFIG_HOME", directory.path().join("config"))
                    .env("XDG_DATA_HOME", directory.path().join("data"))
                    .env("XDG_CACHE_HOME", directory.path().join("cache"))
                    .stdin(Stdio::null())
                    .stdout(std::fs::File::create(&out).unwrap())
                    .stderr(std::fs::File::create(&err).unwrap());
                match case {
                    "hosted" => {
                        command.env(crate::agent_execution::AUTHORITY_ENV, "inert-fixture-role");
                    }
                    "empty" => {
                        command.env(crate::agent_execution::AUTHORITY_ENV, "");
                    }
                    "non-unicode" => {
                        command.env(
                            crate::agent_execution::AUTHORITY_ENV,
                            OsString::from_vec(vec![0xff]),
                        );
                    }
                    "user" => {}
                    _ => unreachable!(),
                }
                let mut child = command.spawn().unwrap();
                let deadline = Instant::now() + Duration::from_secs(30);
                let status = loop {
                    if let Some(status) = child.try_wait().unwrap() {
                        break status;
                    }
                    if Instant::now() >= deadline {
                        child.kill().unwrap();
                        child.wait().unwrap();
                        panic!("isolated daemon-origin fixture timed out: {case}");
                    }
                    thread::sleep(Duration::from_millis(5));
                };
                let stdout = std::fs::read_to_string(out).unwrap();
                let stderr = std::fs::read_to_string(err).unwrap();
                assert!(status.success(), "{case}: {stdout}\n{stderr}");
                assert!(stdout.contains(&format!("test {name} ...")));
                assert!(stdout.contains("1 passed; 0 failed; 0 ignored;"));
                assert!(!stdout.contains("inert-fixture-role"));
                assert!(!stderr.contains("inert-fixture-role"));
                let errors = stderr
                    .lines()
                    .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                    .collect::<Vec<_>>();
                assert_eq!(errors.len(), if case == "user" { 6 } else { 28 });
                assert!(errors.iter().all(|error| {
                    error["ok"] == false
                        && error["error"]["kind"]
                            == if case == "user" {
                                "daemon_local_only"
                            } else {
                                "permission_denied"
                            }
                }));
                if case != "user" {
                    assert!(errors.iter().all(|error| {
                        let message = error["error"]["message"].as_str().unwrap();
                        message.contains("Cagents terminals are hosted sessions.")
                            && message.contains(
                                "A person must run this command from a system terminal outside cagents.",
                            )
                    }));
                }
            }
            return;
        };
        let case = case.to_str().unwrap();
        // This fixture's own daemon hosts it, so a development build refuses
        // to stop it as it does any lifecycle command.
        if case != "user" {
            let tree = std::env::current_dir().unwrap().join("proc");
            crate::daemon::hosting::fake_process_tree(
                &tree,
                &PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap()),
                None,
            );
            *crate::daemon::hosting::TEST_PROC_ROOT.lock().unwrap() = Some(tree);
        }
        let socket = daemon_socket_path().unwrap();
        std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
        let listener = crate::descriptor::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let before = std::fs::symlink_metadata(&socket).unwrap();
        let pinned = proof("fixture-host", "fixture-boot", "fixture-incarnation");
        for no_start in [false, true] {
            let mut argv = vec![
                "cagents",
                "--json",
                "--device",
                "unknown-must-not-be-selected",
            ];
            if no_start {
                argv.push("--no-start");
            }
            argv.extend(["daemon", "protocol-version"]);
            assert_eq!(
                run_from_with_staged_lookup(argv, |_, _| panic!("local protocol query routed")),
                ExitCode::SUCCESS
            );
        }

        fn accept(listener: &UnixListener) -> UnixStream {
            let mut event = libc::pollfd {
                fd: listener.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            assert_eq!(unsafe { libc::poll(&mut event, 1, 5000) }, 1);
            let (mut stream, _) = crate::descriptor::accept(listener).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let request: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
            assert_eq!(request.version, PROTOCOL_VERSION);
            assert_eq!(request.request_id, 1);
            assert_eq!(request.proof, None);
            assert!(matches!(request.request, ClientRequest::Connect { .. }));
            stream
        }
        fn response(
            stream: &mut UnixStream,
            pinned: &HostSessionProof,
            request_id: u64,
            response: ServerResponse,
        ) {
            write_frame(
                stream,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(request_id),
                    proof: pinned.clone(),
                    message: ServerMessage::Response { response },
                },
            )
            .unwrap();
        }

        if case != "user" {
            let commands: [&[&str]; 14] = [
                &["daemon", "start"],
                &["daemon", "downgrade-store", "22"],
                &["daemon", "stop", "--require-empty"],
                &["daemon", "preflight"],
                &["daemon", "prepare-upgrade", "--yes", "--no-relaunch-agents"],
                &["daemon", "upgrade", "--yes"],
                &["daemon", "abandon-upgrade", "--yes"],
                &["daemon", "stop-for-rebuild", "--including-subagents"],
                &["daemon", "bridge"],
                &[
                    "coordinate-install",
                    "--prefix",
                    "/missing-prefix",
                    "--installer",
                    "/missing-installer",
                ],
                &["restart-windows", "--instance", "missing-instance"],
                &["account", "default", "claude", "automatic"],
                &["account", "link", "codex", "/missing-home"],
                &["account", "remove", "claude/system", "--yes"],
            ];
            for device in ["local", "fixture-device-must-not-be-selected"] {
                for command in commands {
                    let mut argv = vec!["cagents", "--json", "--device", device];
                    argv.extend_from_slice(command);
                    assert_eq!(
                        run_from_with_staged_lookup(argv, |_, _| panic!(
                            "scoped initiator reached staged routing"
                        )),
                        ExitCode::FAILURE
                    );
                }
            }
            // Test the bridge's own admission as well as public CLI dispatch.
            // The private EOF peer keeps a missing guard a bounded failure;
            // no-start prevents even a broken entry from spawning a daemon.
            {
                let _policy =
                    StartPolicy(NO_START.swap(true, std::sync::atomic::Ordering::Relaxed));
                let stopped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                let stop = stopped.clone();
                let observed = listener.try_clone().unwrap();
                let peer = thread::spawn(move || {
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                        match crate::descriptor::accept(&observed) {
                            Ok((stream, _)) => {
                                drop(stream);
                                return true;
                            }
                            Err(error) if error.kind() == io::ErrorKind::WouldBlock => (),
                            Err(error) => panic!("private bridge peer: {error}"),
                        }
                        assert!(Instant::now() < deadline);
                        thread::sleep(Duration::from_millis(1));
                    }
                    false
                });
                let result = crate::device::serve_stdio();
                stopped.store(true, std::sync::atomic::Ordering::Relaxed);
                assert!(!peer.join().unwrap(), "scoped bridge connected");
                assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
            }
            assert!(
                matches!(crate::descriptor::accept(&listener), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
            );
            let after = std::fs::symlink_metadata(&socket).unwrap();
            assert_eq!((after.dev(), after.ino()), (before.dev(), before.ino()));
            for variable in ["XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME"] {
                assert_eq!(
                    std::fs::read_dir(std::env::var_os(variable).unwrap())
                        .unwrap()
                        .count(),
                    0
                );
            }
            assert_eq!(
                run_from(["cagents", "--json", "daemon", "protocol-version"]),
                ExitCode::SUCCESS
            );
            // Reads remain available to hosted callers through the same real
            // CLI and framed connection; this fake peer never owns a process.
            let server = thread::spawn(move || {
                let mut stream = accept(&listener);
                write_frame(
                    &mut stream,
                    &connected_envelope(1, pinned.clone(), pinned.clone()),
                )
                .unwrap();
                let request: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
                assert!(matches!(request.request, ClientRequest::BuildInfo));
                assert_eq!(request.proof, Some(pinned.clone()));
                response(
                    &mut stream,
                    &pinned,
                    request.request_id,
                    ServerResponse::BuildInfo {
                        version: "fixture".into(),
                    },
                );
                // Status also reports whether startup recovery holds owners.
                let request: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
                assert!(matches!(request.request, ClientRequest::StartupState));
                response(
                    &mut stream,
                    &pinned,
                    request.request_id,
                    ServerResponse::StartupState(terminal::ipc::StartupState::Ready),
                );
                assert!(read_frame::<ClientEnvelope>(&mut stream).unwrap().is_none());
            });
            assert_eq!(
                run_from(["cagents", "--json", "--no-start", "daemon", "status"]),
                ExitCode::SUCCESS
            );
            server.join().unwrap();
            return;
        }

        let server = thread::spawn(move || {
            for operation in ["preflight", "prepare", "stop"] {
                let mut stream = accept(&listener);
                write_frame(
                    &mut stream,
                    &connected_envelope(1, pinned.clone(), pinned.clone()),
                )
                .unwrap();
                let capability = ShutdownCapability {
                    proof: pinned.clone(),
                    token: "fake-counted-consent".into(),
                    inventory_generation: 7,
                    live_terminals: 0,
                    background_subagents: 0,
                    background_identity: "fixture-empty".into(),
                    expires_at_unix_ms: i64::MAX,
                };
                let request: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
                assert_eq!(request.proof, Some(pinned.clone()));
                if operation == "stop" {
                    assert!(matches!(
                        request.request,
                        ClientRequest::ShutdownV1 {
                            version: SHUTDOWN_VERSION,
                            operation: ShutdownOperation::Stop {
                                require_empty: true,
                                expected_generation: None
                            }
                        }
                    ));
                    response(
                        &mut stream,
                        &pinned,
                        request.request_id,
                        ServerResponse::ShutdownOutcome(ShutdownOutcome::Accepted {
                            live_terminals_before: 0,
                            termination_requested: true,
                        }),
                    );
                } else {
                    assert!(matches!(
                        request.request,
                        ClientRequest::ShutdownV1 {
                            version: SHUTDOWN_VERSION,
                            operation: ShutdownOperation::Preflight
                        }
                    ));
                    response(
                        &mut stream,
                        &pinned,
                        request.request_id,
                        ServerResponse::ShutdownPreflight(ShutdownPreflight {
                            capability: capability.clone(),
                        }),
                    );
                    if operation == "prepare" {
                        let request: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
                        assert_eq!(request.proof, Some(pinned.clone()));
                        assert!(
                            matches!(request.request, ClientRequest::PrepareUpgrade { capability: actual, relaunch_agents: false } if actual == capability)
                        );
                        response(
                            &mut stream,
                            &pinned,
                            request.request_id,
                            ServerResponse::UpgradePrepared {
                                terminals: 0,
                                chats: 0,
                            },
                        );
                    }
                }
                assert!(read_frame::<ClientEnvelope>(&mut stream).unwrap().is_none());
            }
        });
        for command in [
            vec!["preflight"],
            vec!["prepare-upgrade", "--yes", "--no-relaunch-agents"],
            vec!["stop", "--require-empty", "--no-wait"],
        ] {
            let mut argv = vec!["cagents", "--json", "--no-start", "daemon"];
            argv.extend(command);
            assert_eq!(run_from(argv), ExitCode::SUCCESS);
        }
        server.join().unwrap();
        for command in [
            vec!["daemon", "upgrade", "--yes"],
            vec!["daemon", "abandon-upgrade", "--yes"],
            vec!["daemon", "stop-for-rebuild", "--including-subagents"],
            vec!["daemon", "bridge"],
            vec![
                "coordinate-install",
                "--prefix",
                "/missing-prefix",
                "--installer",
                "/missing-installer",
            ],
            vec!["restart-windows", "--instance", "missing-instance"],
        ] {
            let mut argv = vec![
                "cagents",
                "--json",
                "--device",
                "unknown-must-not-be-selected",
            ];
            argv.extend(command);
            assert_eq!(
                run_from_with_staged_lookup(argv, |_, _| panic!("local-only operation routed")),
                ExitCode::FAILURE
            );
        }
    }

    #[test]
    fn readable_channel_list_has_headers_and_a_plain_empty_state() {
        assert_eq!(channel_list_human(&[]), "No channels");
        let channel = ModelChannel {
            id: ChannelId::new(),
            repository: "/repo/.git".into(),
            title: "Build\nlogs".into(),
            title_source: Default::default(),
            ordinal: 1,
            checkout: None,
        };
        let human = channel_list_human(&[&channel]);
        assert_eq!(human.lines().count(), 2);
        assert_eq!(
            human
                .lines()
                .next()
                .unwrap()
                .split_whitespace()
                .collect::<Vec<_>>(),
            ["CHANNEL", "REPOSITORY", "TITLE"]
        );
        assert!(human.ends_with("Build logs"));
        assert!(human.contains(&channel.id.to_string()));
        // Channel repository identity is retained; it is not asserted to be a checkout path.
        assert!(human.contains("/repo/.git"));
        let linked = ModelChannel {
            checkout: Some("/repo/worktrees/feature".into()),
            ..channel.clone()
        };
        let human = channel_list_human(&[&channel, &linked]);
        assert_eq!(
            human
                .lines()
                .next()
                .unwrap()
                .split_whitespace()
                .collect::<Vec<_>>(),
            ["CHANNEL", "REPOSITORY", "TITLE", "CHECKOUT"]
        );
        assert!(human.ends_with("/repo/worktrees/feature"));
    }

    #[test]
    fn a_rebuild_stop_timeout_reports_an_unfinished_stop() {
        let message = "the daemon (process 7) did not exit within 30 seconds of SIGTERM";
        let timeout = rebuild_stop_error(io::Error::new(io::ErrorKind::TimedOut, message).into());
        assert_eq!(timeout.kind, "shutdown_timeout");
        assert_eq!(timeout.message, message, "no runtime-preparation prefix");
        assert_eq!(timeout.details.unwrap()["stopped"], json!(false));
        let other = rebuild_stop_error(io::Error::other("refused").into());
        assert_eq!(other.kind, "daemon_process");
        assert_eq!(other.message, "refused");
    }

    #[test]
    fn rebuild_stop_requires_explicit_permission_before_touching_a_daemon() {
        let error = execute_daemon(DaemonCommand::StopForRebuild {
            including_subagents: false,
        })
        .err()
        .expect("unconfirmed rebuild must refuse before process lookup");
        assert_eq!(error.kind, "confirmation_required");
        assert!(error.message.contains("--including-subagents"));
        let cli = Cli::try_parse_from([
            "cagents",
            "daemon",
            "stop-for-rebuild",
            "--including-subagents",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            TopCommand::Daemon {
                command: DaemonCommand::StopForRebuild {
                    including_subagents: true
                }
            }
        ));
    }

    #[cfg(feature = "ui")]
    #[test]
    fn remote_ui_launch_does_not_read_a_local_daemon_handoff() {
        const CHILD: &str = "CAGENTS_TEST_REMOTE_UI_LAUNCH";
        const TEST: &str = "control::tests::remote_ui_launch_does_not_read_a_local_daemon_handoff";
        if std::env::var_os(CHILD).is_none() {
            let root = tempfile::tempdir().unwrap();
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture"])
                .env(CHILD, "1")
                .env("XDG_CONFIG_HOME", root.path().join("config"))
                .env("XDG_DATA_HOME", root.path().join("data"))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return;
        }
        crate::device::save(crate::device::Device {
            name: "launch-test".into(),
            host: "build-host".into(),
            executable: "cagents".into(),
        })
        .unwrap();
        crate::device::select(Some("launch-test")).unwrap();
        let mut command = Command::new("sh");
        command.args([
            "-c",
            "printf '%s\\n' \"$1\"",
            "launch-test",
            UI_LAUNCH_READY,
        ]);
        spawn_ui_process(&mut command).unwrap();
    }
    #[test]
    fn a_device_ssh_cannot_reach_is_reported_by_kind_with_what_ssh_said() {
        let error = io::Error::new(
            io::ErrorKind::HostUnreachable,
            crate::device::Unreachable {
                device: "build-host".into(),
                host: "me@build-host".into(),
                reason: "connect to host build-host port 22: Connection timed out".into(),
            },
        );
        let error = device_app_error(error);
        assert_eq!(error.kind, "device_unreachable");
        assert_eq!(
            error.details,
            Some(json!({
                "device": "build-host",
                "host": "me@build-host",
                "reason": "connect to host build-host port 22: Connection timed out",
            }))
        );
        assert_eq!(device_app_error(io::Error::other("lost")).kind, "device");
    }

    /// A device SSH reached that said nothing in time is reported as slow,
    /// not unreachable, by a command and by a window that didn't start
    /// (#4486).
    #[test]
    fn a_slow_device_is_reported_apart_from_an_unreachable_one() {
        let slow = || {
            io::Error::new(
                io::ErrorKind::TimedOut,
                crate::device::Unresponsive {
                    device: "build-host".into(),
                    host: "me@build-host".into(),
                    executable: "cagents".into(),
                    reached: crate::device::Reached::BridgeStarted,
                },
            )
        };
        // The window reaches its device before it acknowledges, so its
        // launcher outwaits that handshake rather than reporting a timeout
        // of its own over the window's reason.
        assert!(remote_ui_launch_timeout() > REMOTE_HANDSHAKE_TIMEOUT);
        // Whichever device this launcher selected: the window it starts
        // decides (#4505).
        let mut window = Command::new("cagents-ui");
        window.args(["--device", "build-host", "--device-window-scoped"]);
        assert!(opens_device_window(&window));
        let mut local = Command::new("cagents-ui");
        local.args(["--new-window", "--window", "device-build-host"]);
        assert!(!opens_device_window(&local));
        let error = device_app_error(slow());
        assert_eq!(error.kind, "device_unresponsive");
        assert_eq!(
            error.details,
            Some(json!({
                "device": "build-host",
                "host": "me@build-host",
                "reached": "bridge_started",
            }))
        );
        let device = crate::device::Device {
            name: "build-host".into(),
            host: "me@build-host".into(),
            executable: "cagents".into(),
        };
        // A window passes its failure back as text.
        let window = |error: &io::Error| io::Error::other(format!("cagents: {error}"));
        assert_eq!(
            launch_error_on(Some(&device), window(&slow())).kind,
            "device_unresponsive"
        );
        let unreachable = io::Error::new(
            io::ErrorKind::HostUnreachable,
            crate::device::Unreachable {
                device: "build-host".into(),
                host: "me@build-host".into(),
                reason: "it did not answer within 30 seconds".into(),
            },
        );
        let launched = launch_error_on(Some(&device), window(&unreachable));
        assert_eq!(launched.kind, "device_unreachable");
        assert_eq!(
            launched.details,
            Some(json!({ "device": "build-host", "host": "me@build-host" }))
        );
        assert_eq!(launch_error_on(None, window(&unreachable)).kind, "launch");
        assert_eq!(
            launch_error_on(Some(&device), io::Error::other("no display")).kind,
            "launch"
        );
    }

    use std::{os::unix::net::UnixStream, thread};

    use clap::CommandFactory;

    use crate::{
        model::{BootId, HostIncarnation, HostSessionId},
        terminal::ipc::ProtocolError,
    };

    use super::*;

    #[test]
    fn printable_escapes_terminal_and_bidirectional_controls() {
        assert_eq!(
            printable("a\u{1b}[2Jb\u{202E}c\u{2066}d\u{061C}e\u{200F}f"),
            "a\\u{1b}[2Jb\\u{202e}c\\u{2066}d\\u{61c}e\\u{200f}f"
        );
        assert_eq!(printable("plain é 日本"), "plain é 日本");
    }

    #[test]
    fn unattached_upgrade_conversations_are_named_with_their_reasons() {
        let conversation = |reason: &str| crate::upgrade::handoff::UnattachedSummary {
            id: TerminalId::new(),
            provider: crate::agent::Provider::Codex,
            conversation: Some("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".into()),
            working_directory: "/work/project".into(),
            reason: reason.into(),
            disposition: crate::upgrade::handoff::UnattachedDisposition::Retained,
        };
        let one = describe_unattached(
            &[conversation("no rollout found for thread id")],
            Some(Path::new("/data/daemon-upgrade.unattached.json")),
        );
        assert!(
            one.starts_with("1 retained native conversation could not be reattached"),
            "{one}"
        );
        assert!(one.contains("Nothing was restarted or resent"), "{one}");
        assert!(
            one.contains(
                "\n  Codex aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa in /work/project: no rollout found for thread id"
            ),
            "{one}"
        );
        assert!(
            one.ends_with("\n  evidence: /data/daemon-upgrade.unattached.json"),
            "{one}"
        );
        let mut unconfirmed = conversation("The durable native holder is unavailable");
        unconfirmed.conversation = None;
        let two = describe_unattached(&[conversation("unavailable"), unconfirmed], None);
        assert!(two.starts_with("2 retained native conversations"), "{two}");
        assert!(two.contains("(unconfirmed conversation)"), "{two}");
        assert!(!two.contains("evidence:"), "{two}");
        let hostile =
            describe_unattached(&[conversation("refused\u{1b}]52;c;x\u{7}\nforged")], None);
        assert!(
            hostile.contains("refused\\u{1b}]52;c;x\\u{7}\\nforged"),
            "{hostile}"
        );
        assert!(
            !hostile.chars().any(|c| c.is_control() && c != '\n'),
            "{hostile}"
        );
        assert_eq!(hostile.lines().count(), 2, "{hostile}");

        // A restart the update stopped is described as stopped, never as a
        // provider that was left running, and is grouped apart from those.
        let mut stopped =
            conversation("Codex server did not open its local socket within 15 seconds");
        stopped.disposition = crate::upgrade::handoff::UnattachedDisposition::Stopped;
        let mixed = describe_unattached(&[conversation("unavailable"), stopped], None);
        let lines = mixed.lines().collect::<Vec<_>>();
        assert!(
            lines[0].starts_with("1 retained native conversation could not be reattached"),
            "{mixed}"
        );
        assert!(lines[1].ends_with(": unavailable"), "{mixed}");
        assert!(
            lines[2].starts_with("1 native conversation could not be restarted"),
            "{mixed}"
        );
        assert!(lines[2].contains("Each restart was stopped"), "{mixed}");
        assert!(lines[3].ends_with("within 15 seconds"), "{mixed}");
    }

    #[test]
    fn require_empty_is_one_guarded_request_and_never_a_list_then_force() {
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let peer_proof = proof("session", "boot", "incarnation");
        let server = thread::spawn(move || {
            let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &connected_envelope(1, peer_proof.clone(), peer_proof.clone()),
            )
            .unwrap();
            let request: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert_eq!(
                request.request,
                ClientRequest::ShutdownV1 {
                    version: SHUTDOWN_VERSION,
                    operation: ShutdownOperation::Stop {
                        require_empty: true,
                        expected_generation: Some(9)
                    },
                }
            );
            write_frame(
                &mut server_stream,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(request.request_id),
                    proof: peer_proof,
                    message: ServerMessage::Response {
                        response: ServerResponse::ShutdownOutcome(ShutdownOutcome::EmptyRequired {
                            current_count: 1,
                        }),
                    },
                },
            )
            .unwrap();
            assert!(
                read_frame::<ClientEnvelope>(&mut server_stream)
                    .unwrap()
                    .is_none()
            );
        });
        let mut client = ControlClient::from_stream(client_stream).unwrap();
        assert_eq!(
            client.shutdown_with_policy(true, Some(9)).unwrap(),
            ShutdownOutcome::EmptyRequired { current_count: 1 }
        );
        drop(client);
        server.join().unwrap();
    }

    #[test]
    fn update_source_confirm_preserves_every_shutdown_outcome() {
        for protocol in crate::update::source::protocols() {
            let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
            let pinned = proof("source", "boot", "incarnation");
            let capability = ShutdownCapability {
                proof: pinned.clone(),
                token: "reviewed-inventory".into(),
                inventory_generation: 9,
                live_terminals: 2,
                background_subagents: 0,
                background_identity: String::new(),
                expires_at_unix_ms: i64::MAX,
            };
            let outcomes = vec![
                ShutdownOutcome::InventoryChanged { current_count: 3 },
                ShutdownOutcome::Expired,
                ShutdownOutcome::InvalidCapability,
                ShutdownOutcome::AlreadyShuttingDown,
                ShutdownOutcome::DaemonRestarted,
                ShutdownOutcome::EmptyRequired { current_count: 2 },
                ShutdownOutcome::ConfirmationRequired { current_count: 2 },
                ShutdownOutcome::Accepted {
                    live_terminals_before: 2,
                    termination_requested: true,
                },
            ];
            let responses = outcomes.clone();
            let expected_capability = capability.clone();
            let server = thread::spawn(move || {
                let connect: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                assert_eq!(connect.version, protocol);
                let mut connected = connected_envelope(1, pinned.clone(), pinned.clone());
                connected.version = protocol;
                write_frame(&mut server_stream, &connected).unwrap();
                for outcome in responses {
                    let request: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                    assert_eq!(request.version, protocol);
                    assert_eq!(
                        request.request,
                        ClientRequest::ShutdownV1 {
                            version: SHUTDOWN_VERSION,
                            operation: ShutdownOperation::Confirm {
                                capability: expected_capability.clone(),
                            },
                        }
                    );
                    write_frame(
                        &mut server_stream,
                        &ServerEnvelope {
                            version: protocol,
                            request_id: Some(request.request_id),
                            proof: pinned.clone(),
                            message: ServerMessage::Response {
                                response: ServerResponse::ShutdownOutcome(outcome),
                            },
                        },
                    )
                    .unwrap();
                }
            });
            let mut client = ControlClient::from_stream_at_source_protocol(
                client_stream,
                Instant::now() + Duration::from_secs(5),
                protocol,
            )
            .unwrap();
            for outcome in outcomes {
                assert_eq!(
                    client.confirm_shutdown(capability.clone()).unwrap(),
                    outcome
                );
            }
            server.join().unwrap();
        }
    }

    fn parsed_confirm<const N: usize>(arguments: [&str; N]) -> Option<Option<String>> {
        match Cli::try_parse_from(arguments).unwrap().command {
            TopCommand::Daemon {
                command: DaemonCommand::Stop { confirm, .. },
            } => confirm,
            other => panic!("expected a daemon stop command, got {other:?}"),
        }
    }

    #[test]
    fn upgrade_relaunch_choice_is_explicit_either_way_or_left_to_settings() {
        let parsed = |arguments: &[&str]| {
            let arguments = ["cagents", "daemon", "prepare-upgrade", "--yes"]
                .into_iter()
                .chain(arguments.iter().copied());
            match Cli::try_parse_from(arguments).map(|cli| cli.command) {
                Ok(TopCommand::Daemon {
                    command:
                        DaemonCommand::PrepareUpgrade {
                            relaunch_agents,
                            no_relaunch_agents,
                            ..
                        },
                }) => Some((relaunch_agents, no_relaunch_agents)),
                Ok(other) => panic!("expected an upgrade command, got {other:?}"),
                Err(_) => None,
            }
        };
        assert_eq!(parsed(&[]), Some((false, false)));
        assert_eq!(parsed(&["--relaunch-agents"]), Some((true, false)));
        assert_eq!(parsed(&["--no-relaunch-agents"]), Some((false, true)));
        assert_eq!(parsed(&["--relaunch-agents", "--no-relaunch-agents"]), None);
    }

    #[test]
    fn shutdown_cli_policies_and_no_wait_results_preserve_acceptance_not_completion() {
        let cli = Cli::try_parse_from([
            "cagents",
            "daemon",
            "stop",
            "--require-empty",
            "--expected-generation",
            "9",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            TopCommand::Daemon {
                command: DaemonCommand::Stop {
                    require_empty: true,
                    expected_generation: Some(9),
                    confirm: None,
                    no_wait: false,
                }
            }
        ));
        assert!(
            Cli::try_parse_from(["cagents", "daemon", "stop", "--require-empty", "--confirm"])
                .is_err()
        );
        // A service unit has no terminal, so `--confirm` must also accept the
        // counted capability that replaces the prompt.
        assert_eq!(
            parsed_confirm(["cagents", "daemon", "stop", "--confirm", "{\"token\":1}"]),
            Some(Some("{\"token\":1}".to_owned()))
        );
        assert_eq!(
            parsed_confirm(["cagents", "daemon", "stop", "--confirm"]),
            Some(None)
        );
        assert_eq!(parsed_confirm(["cagents", "daemon", "stop"]), None);
        let cli = Cli::try_parse_from(["cagents", "daemon", "stop", "--no-wait"]).unwrap();
        assert!(matches!(
            cli.command,
            TopCommand::Daemon {
                command: DaemonCommand::Stop { no_wait: true, .. }
            }
        ));
        let output = shutdown_output(ShutdownOutcome::Accepted {
            live_terminals_before: 7,
            termination_requested: true,
        })
        .unwrap();
        assert_eq!(
            output.data,
            json!({ "outcome": "accepted", "live_terminals_before": 7, "termination_requested": true })
        );
        assert!(output.data.get("stopped").is_none());
        let error = shutdown_output(ShutdownOutcome::InventoryChanged { current_count: 1 })
            .err()
            .unwrap();
        assert_eq!(error.details.unwrap()["outcome"], "inventory_changed");
    }

    mod handshake_deadline_tests {
        include!("control/handshake_deadline_tests.rs");
    }

    fn saturated_control_listener(
        path: &Path,
    ) -> (std::os::unix::net::UnixListener, Vec<UnixStream>) {
        let listener = crate::descriptor::bind(path).unwrap();
        assert_eq!(
            unsafe { libc::listen(listener.as_raw_fd(), crate::descriptor::ONE_PENDING_BACKLOG) },
            0
        );
        let pending = vec![connect_control_socket(path, Duration::from_millis(100)).unwrap()];
        (listener, pending)
    }

    #[test]
    fn control_socket_backlog_pressure_times_out_without_replacing_the_endpoint() {
        use std::os::unix::fs::MetadataExt;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("daemon.sock");
        let (_listener, _pending) = saturated_control_listener(&path);
        let before = std::fs::symlink_metadata(&path).unwrap();
        let start = Instant::now();
        let error = connect_control_socket(&path, Duration::from_millis(50)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(start.elapsed() >= Duration::from_millis(50));
        assert!(start.elapsed() < Duration::from_secs(2));
        let after = std::fs::symlink_metadata(&path).unwrap();
        assert_eq!((after.dev(), after.ino()), (before.dev(), before.ino()));
    }

    #[test]
    fn control_socket_retry_connects_and_handshakes_when_the_backlog_drains() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("daemon.sock");
        let (listener, pending) = saturated_control_listener(&path);
        let expected = proof("backlog-session", "backlog-boot", "backlog-incarnation");
        let response_proof = expected.clone();
        let server = thread::spawn(move || {
            thread::sleep(Duration::from_millis(40));
            let accept = || {
                let mut poll = libc::pollfd {
                    fd: listener.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                assert_eq!(
                    unsafe { libc::poll(&mut poll, 1, 2000) },
                    1,
                    "owned fixture connection must arrive"
                );
                crate::descriptor::accept(&listener).unwrap()
            };
            for _ in 0..pending.len() {
                drop(accept());
            }
            let (mut stream, _) = accept();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let request: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
            assert!(matches!(request.request, ClientRequest::Connect { .. }));
            write_frame(
                &mut stream,
                &connected_envelope(request.request_id, response_proof.clone(), response_proof),
            )
            .unwrap();
        });
        let client = ControlClient::connect(&path).unwrap();
        assert_eq!(client.proof(), &expected);
        assert_eq!(client.stream.read_timeout().unwrap(), Some(IO_TIMEOUT));
        assert_eq!(client.stream.write_timeout().unwrap(), Some(IO_TIMEOUT));
        drop(client);
        server.join().unwrap();
    }

    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "Darwin cannot shut down a listener another descriptor still holds"
    )]
    fn control_socket_connection_preserves_missing_and_refused_error_classification() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("daemon.sock");
        assert_eq!(
            connect_control_socket(&path, Duration::from_secs(1))
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
        let listener = crate::descriptor::bind(&path).unwrap();
        // A forked child can retain this socket description until it execs.
        // Keep that interleaving present while checking the refused endpoint.
        let inherited_listener = listener.try_clone().unwrap();
        crate::daemon::shut_down_test_listener(listener);
        assert_eq!(
            connect_control_socket(&path, Duration::from_secs(1))
                .unwrap_err()
                .kind(),
            io::ErrorKind::ConnectionRefused
        );
        drop(inherited_listener);
    }

    fn proof(session: &str, boot: &str, incarnation: &str) -> HostSessionProof {
        HostSessionProof {
            host_session_id: HostSessionId::new(session),
            boot_id: BootId::new(boot),
            host_incarnation: HostIncarnation::new(incarnation),
        }
    }

    fn connected_envelope(
        request_id: u64,
        envelope_proof: HostSessionProof,
        response_proof: HostSessionProof,
    ) -> ServerEnvelope {
        ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(request_id),
            proof: envelope_proof,
            message: ServerMessage::Response {
                response: ServerResponse::Connected {
                    proof: response_proof,
                    resumed: Vec::new(),
                },
            },
        }
    }

    #[test]
    fn warm_startup_handshake_skips_deadline_estimation() {
        let (client, mut server) = UnixStream::pair().unwrap();
        let pinned = proof("session", "boot", "incarnation");
        write_frame(
            &mut server,
            &connected_envelope(1, pinned.clone(), pinned.clone()),
        )
        .unwrap();

        let client = ControlClient::from_stream_with_startup_deadline(client, || {
            panic!("a warm hello must not read the upgrade checkpoint")
        })
        .unwrap();
        assert_eq!(client.proof(), &pinned);
        let request: ClientEnvelope = read_frame(&mut server).unwrap().unwrap();
        assert!(matches!(request.request, ClientRequest::Connect { .. }));
    }

    /// `channel spawn` opens the project before creating the channel in it,
    /// mints the id itself, and reports the created channel under the
    /// `channel.spawn` envelope every automation keys on.
    ///
    /// The fixture is a real repository because the key is whatever `git`
    /// resolves, not the path the user named: a fixture that never ran `git`
    /// could not tell the two apart, which is how a key no window could match
    /// shipped.
    #[test]
    fn channel_spawn_opens_the_project_then_creates_the_channel_it_minted() {
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let peer_proof = proof("session", "boot", "incarnation");
        // No usable `git` means there is no key to derive and nothing this test
        // can assert. Every lane that runs it has one.
        let Some(checkout) = git_checkout() else {
            return;
        };
        let repository = checkout.path().to_path_buf();
        // The common Git directory, which is what a window stores for a project
        // and therefore what the channel has to be keyed on.
        let expected =
            crate::workspace_model::canonical_repository(&repository.join(".git")).unwrap();
        let server_repository = expected.clone();
        // Derived the same way the CLI derives it, from the checkout the key's
        // Git directory belongs to.
        let expected_name = checkout
            .path()
            .file_name()
            .expect("the fixture checkout is named")
            .to_string_lossy()
            .into_owned();
        let server = thread::spawn(move || {
            let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &connected_envelope(1, peer_proof.clone(), peer_proof.clone()),
            )
            .unwrap();
            let opened: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert_eq!(
                opened.request,
                ClientRequest::EditWorkspaceModel {
                    edit: ModelEdit::OpenProject {
                        kind: Default::default(),
                        repository: server_repository.clone(),
                        // The checkout's name, never the key's own last
                        // component, which is `.git` and names nothing.
                        name: expected_name.clone(),
                    },
                },
                "the project a channel needs is opened first"
            );
            write_frame(
                &mut server_stream,
                &model_envelope(
                    opened.request_id,
                    peer_proof.clone(),
                    WorkspaceModel::default(),
                ),
            )
            .unwrap();
            let created: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            let ClientRequest::EditWorkspaceModel {
                edit:
                    ModelEdit::CreateChannel {
                        id,
                        repository: asked,
                        title,
                        ..
                    },
            } = created.request
            else {
                panic!("expected a channel creation, got {:?}", created.request);
            };
            assert_eq!(asked, server_repository);
            assert_eq!(title, "probe");
            let model = WorkspaceModel {
                project_order: Vec::new(),
                navigation_orders: Vec::new(),
                identity: uuid::Uuid::new_v4(),
                sequence: 2,
                projects: Vec::new(),
                channels: vec![ModelChannel {
                    title_source: Default::default(),
                    id,
                    repository: server_repository,
                    title,
                    ordinal: 4,
                    checkout: None,
                }],
                closed_projects: Vec::new(),
                views: Vec::new(),
                agents: Vec::new(),
            };
            write_frame(
                &mut server_stream,
                &model_envelope(created.request_id, peer_proof, model),
            )
            .unwrap();
            id
        });
        let mut client = ControlClient::from_stream(client_stream).unwrap();
        // Through the real resolution, so the test proves the key the CLI sends
        // is the one `git` derives rather than the one the test hands it.
        let resolved = ChannelCommand::Spawn {
            repository: Some(repository),
            title: "probe".into(),
            checkout: None,
        }
        .resolved()
        .unwrap();
        let output = channel_output(&mut client, resolved).unwrap();
        let id = server.join().unwrap();
        assert_eq!(output.command, "channel.spawn");
        assert_eq!(output.data["channel"]["id"], json!(id.to_string()));
        assert_eq!(output.data["channel"]["ordinal"], json!(4));
        assert_eq!(output.data["sequence"], json!(2));
        assert_eq!(
            output.human,
            format!("{id}\t{}\tprobe", expected.display()),
            "one tab-separated line: id, repository, title"
        );
    }

    fn model_envelope(
        request_id: u64,
        envelope_proof: HostSessionProof,
        model: WorkspaceModel,
    ) -> ServerEnvelope {
        ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(request_id),
            proof: envelope_proof,
            message: ServerMessage::Response {
                response: ServerResponse::WorkspaceModel { model },
            },
        }
    }

    /// A real repository, because every key here is whatever `git` resolves
    /// rather than the path the test names. `None` when there is no usable
    /// `git`, so the suite skips instead of failing on a machine without one.
    fn git_checkout() -> Option<tempfile::TempDir> {
        let checkout = tempfile::tempdir().unwrap();
        let initialized = Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(checkout.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        initialized
            .is_ok_and(|status| status.success())
            .then_some(checkout)
    }

    fn git(checkout: &Path, arguments: &[&str]) {
        let status = Command::new("git")
            .args(arguments)
            .current_dir(checkout)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_AUTHOR_NAME", "Cagents")
            .env("GIT_AUTHOR_EMAIL", "cagents@example.invalid")
            .env("GIT_COMMITTER_NAME", "Cagents")
            .env("GIT_COMMITTER_EMAIL", "cagents@example.invalid")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("git runs");
        assert!(status.success(), "git {arguments:?}");
    }

    /// The project a shell opens is the project a window opens, from wherever
    /// the shell happened to be standing.
    ///
    /// A linked worktree is the case that discriminates: its own Git directory
    /// is `<common>/worktrees/<name>`, so keying on that would give one
    /// checkout one project per worktree the user ever ran the verb from, and
    /// the sidebar would fill with duplicates of the same repository.
    #[test]
    fn project_open_keys_one_project_from_every_worktree_of_one_checkout() {
        let Some(checkout) = git_checkout() else {
            return;
        };
        std::fs::write(checkout.path().join("file"), b"one\n").unwrap();
        git(checkout.path(), &["add", "-A"]);
        git(checkout.path(), &["commit", "--quiet", "-m", "initial"]);
        let linked = checkout.path().join("linked");
        git(
            checkout.path(),
            &["worktree", "add", "-b", "linked", linked.to_str().unwrap()],
        );

        let key = |path: &Path| {
            let ResolvedProject::Open { repository, .. } = ProjectCommand::Open {
                path: Some(path.to_path_buf()),
            }
            .resolved()
            .unwrap_or_else(|error| panic!("{} resolves: {}", path.display(), error.message)) else {
                panic!("`project open` resolves to an open");
            };
            repository
        };

        let expected = canonical_repository(&checkout.path().join(".git")).unwrap();
        assert_eq!(key(checkout.path()), expected);
        assert_eq!(
            key(&linked),
            expected,
            "a linked worktree is the same project as the checkout it belongs to"
        );
    }

    /// Both argument errors are settled by the argument alone, so they answer
    /// without a daemon: starting one for a command that cannot succeed leaves
    /// a process behind that the user never asked for and did not get a result
    /// from. `ResolvedProject` is the proof this ordering cannot drift -
    /// `project_output` takes nothing else, and only `resolved` makes one.
    #[test]
    fn open_folder_identity_survives_git_initialization_for_projects_and_channels() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let mut model = WorkspaceModel::default();
        model.projects.push(ModelProject {
            kind: crate::model::ProjectKind::Folder,
            repository: root.clone(),
            name: "Folder".into(),
            ordinal: 0,
        });
        // Broken metadata deliberately proves the existing key is consulted
        // before attempting Git rediscovery, not only corrected afterwards.
        std::fs::create_dir(root.join(".git")).unwrap();
        std::fs::write(root.join(".git/HEAD"), "invalid ref\n").unwrap();
        let ResolvedProject::Open { repository, .. } = (ProjectCommand::Open {
            path: Some(root.clone()),
        })
        .resolved_with_model(Some(&model))
        .unwrap() else {
            panic!("expected open");
        };
        assert_eq!(repository, root);
        assert_eq!(
            resolve_project_location(Some(root.clone()), Some(&model))
                .unwrap()
                .kind,
            crate::model::ProjectKind::Folder
        );
        let ResolvedChannel::Spawn { repository, .. } = (ChannelCommand::Spawn {
            repository: Some(root.clone()),
            title: "Work".into(),
            checkout: None,
        })
        .resolved_with_model(Some(&model))
        .unwrap() else {
            panic!("expected channel");
        };
        assert_eq!(repository, root);
        model.projects.clear();
        assert!(resolve_repository(Some(root), Some(&model)).is_err());
    }

    #[test]
    fn project_resolution_rejects_files_and_accepts_plain_folders() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("file");
        std::fs::write(&file, b"not a directory\n").unwrap();

        let Err(error) = (ProjectCommand::Open {
            path: Some(file.clone()),
        })
        .resolved() else {
            panic!("a file is not a repository");
        };
        assert_eq!(error.kind, "repository");
        assert_eq!(
            error.message,
            format!(
                "`{}` is not a directory",
                std::fs::canonicalize(&file).unwrap().display()
            )
        );

        if Command::new("git").arg("--version").output().is_err() {
            return;
        }
        let ResolvedProject::Close { repository, .. } = (ProjectCommand::Close {
            path: Some(directory.path().to_path_buf()),
            yes: true,
        })
        .resolved()
        .unwrap() else {
            panic!("expected a resolved close");
        };
        assert_eq!(repository, directory.path().canonicalize().unwrap());
    }

    /// `project open` is the upsert a window publishes, with the key `git`
    /// resolves and the name the checkout carries, and it reports the project
    /// the registry ended up holding - including the rank, which only the
    /// registry knows.
    #[test]
    fn project_open_publishes_the_upsert_a_window_would_and_reports_the_row() {
        let Some(checkout) = git_checkout() else {
            return;
        };
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let peer_proof = proof("session", "boot", "incarnation");
        let expected = canonical_repository(&checkout.path().join(".git")).unwrap();
        let name = checkout
            .path()
            .file_name()
            .expect("the fixture checkout is named")
            .to_string_lossy()
            .into_owned();
        let served = expected.clone();
        let served_name = name.clone();
        let server = thread::spawn(move || {
            let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &connected_envelope(1, peer_proof.clone(), peer_proof.clone()),
            )
            .unwrap();
            let opened: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert_eq!(
                opened.request,
                ClientRequest::EditWorkspaceModel {
                    edit: ModelEdit::ReopenProject {
                        kind: Default::default(),
                        repository: served.clone(),
                        // The checkout's name, never the key's own last
                        // component, which is `.git` and names nothing.
                        name: served_name.clone(),
                    },
                },
                "the CLI opens a project exactly as a window publishes one"
            );
            let model = WorkspaceModel {
                project_order: Vec::new(),
                navigation_orders: Vec::new(),
                identity: uuid::Uuid::new_v4(),
                sequence: 4,
                projects: vec![ModelProject {
                    kind: Default::default(),
                    repository: served,
                    name: served_name,
                    ordinal: 2,
                }],
                channels: Vec::new(),
                closed_projects: Vec::new(),
                views: Vec::new(),
                agents: Vec::new(),
            };
            write_frame(
                &mut server_stream,
                &model_envelope(opened.request_id, peer_proof, model),
            )
            .unwrap();
        });
        let mut client = ControlClient::from_stream(client_stream).unwrap();
        let resolved = ProjectCommand::Open {
            path: Some(checkout.path().to_path_buf()),
        }
        .resolved()
        .unwrap();
        let output = project_output(&mut client, resolved).unwrap();
        server.join().unwrap();
        assert_eq!(output.command, "project.open");
        assert_eq!(output.data["project"]["ordinal"], json!(2));
        assert_eq!(output.data["sequence"], json!(4));
        assert_eq!(
            output.human,
            format!("{}\t{name}", expected.display()),
            "one tab-separated line: repository, name"
        );
    }

    /// A listing is of the registry, which records no source: a project a
    /// window opened and one a shell opened are the same row, listed in the
    /// order every sidebar shows: the arranged projects first, then the rest
    /// by path.
    #[test]
    fn project_list_answers_in_sidebar_order_and_tells_no_source_apart() {
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let peer_proof = proof("session", "boot", "incarnation");
        let project = |repository: &str, name: &str, ordinal| ModelProject {
            kind: Default::default(),
            repository: PathBuf::from(repository),
            name: name.into(),
            ordinal,
        };
        let window_opened = project("/window/.git", "window", 1);
        let cli_opened = project("/shell/.git", "shell", 2);
        let newest = project("/alpha/.git", "alpha", 3);
        let served = vec![window_opened.clone(), cli_opened.clone(), newest.clone()];
        let server = thread::spawn(move || {
            let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &connected_envelope(1, peer_proof.clone(), peer_proof.clone()),
            )
            .unwrap();
            let listed: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert_eq!(listed.request, ClientRequest::ReadWorkspaceModel);
            let model = WorkspaceModel {
                navigation_orders: Vec::new(),
                identity: uuid::Uuid::new_v4(),
                sequence: 7,
                projects: served,
                channels: Vec::new(),
                closed_projects: Vec::new(),
                views: Vec::new(),
                agents: Vec::new(),
                project_order: vec![PathBuf::from("/window/.git")],
            };
            write_frame(
                &mut server_stream,
                &model_envelope(listed.request_id, peer_proof, model),
            )
            .unwrap();
        });
        let mut client = ControlClient::from_stream(client_stream).unwrap();
        let output = project_output(&mut client, ProjectCommand::List.resolved().unwrap()).unwrap();
        server.join().unwrap();
        assert_eq!(output.command, "project.list");
        assert_eq!(
            output.human, "/window/.git\twindow\n/alpha/.git\talpha\n/shell/.git\tshell",
            "the arranged project, then the rest by path, one tab-separated line each, whoever \
             opened them"
        );
        assert_eq!(
            output.data["projects"],
            json!([window_opened, newest, cli_opened])
        );
    }

    /// Closing a project deletes every channel in it, in every window, and the
    /// shell it was asked from has no sidebar to see them in. So a project that
    /// still holds channels is refused until `--yes`, the refusal names them,
    /// and no edit is sent - the daemon never hears about a close the user did
    /// not confirm.
    #[test]
    fn project_close_refuses_to_take_channels_with_it_unconfirmed() {
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let peer_proof = proof("session", "boot", "incarnation");
        let repository = PathBuf::from("/repo/.git");
        let doomed = ChannelId::new();
        let served = model_with_channels(&repository, &[(doomed, "review", 3)]);
        let server = thread::spawn(move || {
            let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &connected_envelope(1, peer_proof.clone(), peer_proof.clone()),
            )
            .unwrap();
            let read: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert_eq!(read.request, ClientRequest::ReadWorkspaceModel);
            write_frame(
                &mut server_stream,
                &model_envelope(read.request_id, peer_proof, served),
            )
            .unwrap();
            // Nothing else may arrive: the client drops the connection without
            // ever sending an edit.
            read_frame::<ClientEnvelope>(&mut server_stream).unwrap()
        });
        let mut client = ControlClient::from_stream(client_stream).unwrap();
        let Err(error) = project_output(
            &mut client,
            ResolvedProject::Close {
                repository,
                confirmed: false,
            },
        ) else {
            panic!("an unconfirmed close of a project with channels is refused");
        };
        drop(client);
        assert_eq!(
            server.join().unwrap(),
            None,
            "a refused close sends the daemon no edit at all"
        );
        assert_eq!(error.kind, "confirmation");
        assert!(
            error.message.contains(&doomed.to_string()),
            "the refusal names the channels rather than counting them: {}",
            error.message
        );
        assert_eq!(error.details.unwrap()["channels"][0]["title"], "review");
    }

    /// Confirmed, the close reports exactly what it removed: the project and
    /// every channel that went with it, in the spellings `project list` and
    /// `channel list` print. The registry's answer cannot say - the cascade has
    /// already taken them - so the report is read first.
    #[test]
    fn a_confirmed_project_close_reports_the_channels_it_took() {
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let peer_proof = proof("session", "boot", "incarnation");
        let repository = PathBuf::from("/repo/.git");
        let older = ChannelId::new();
        let newer = ChannelId::new();
        let served = model_with_channels(&repository, &[(older, "older", 1), (newer, "newer", 5)]);
        let closed = repository.clone();
        let server = thread::spawn(move || {
            let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &connected_envelope(1, peer_proof.clone(), peer_proof.clone()),
            )
            .unwrap();
            let read: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &model_envelope(read.request_id, peer_proof.clone(), served),
            )
            .unwrap();
            let edit: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert_eq!(
                edit.request,
                ClientRequest::EditWorkspaceModel {
                    edit: ModelEdit::CloseConfirmedProject {
                        repository: closed.clone(),
                        channels: [older, newer].into(),
                    },
                },
                "the close carries exactly the channels it will report"
            );
            // What the registry is left with: the project and its channels are
            // gone together, through the store's own cascade.
            write_frame(
                &mut server_stream,
                &model_envelope(
                    edit.request_id,
                    peer_proof,
                    WorkspaceModel {
                        project_order: Vec::new(),
                        navigation_orders: Vec::new(),
                        identity: uuid::Uuid::new_v4(),
                        sequence: 9,
                        projects: Vec::new(),
                        channels: Vec::new(),
                        closed_projects: Vec::new(),
                        views: Vec::new(),
                        agents: Vec::new(),
                    },
                ),
            )
            .unwrap();
        });
        let mut client = ControlClient::from_stream(client_stream).unwrap();
        let output = project_output(
            &mut client,
            ResolvedProject::Close {
                repository: repository.clone(),
                confirmed: true,
            },
        )
        .unwrap();
        server.join().unwrap();
        assert_eq!(output.command, "project.close");
        assert_eq!(output.data["closed"], json!(true));
        assert_eq!(
            output.human,
            format!("/repo/.git\trepo\n{newer}\t/repo/.git\tnewer\n{older}\t/repo/.git\tolder"),
            "the project's line, then every channel it took, newest first"
        );
        let channels = output.data["channels"].as_array().unwrap();
        assert_eq!(
            channels
                .iter()
                .map(|channel| channel["id"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>(),
            vec![newer.to_string(), older.to_string()],
            "and names them under the field name `channel list` uses"
        );
    }

    /// Another window can create a channel between the read `project close`
    /// confirms and the close itself. The daemon refuses a close whose channels
    /// changed; the CLI reads the project again, then either refuses and names
    /// the new channel, or with `--yes` closes again and reports it.
    #[test]
    fn a_channel_created_during_project_close_is_never_taken_unreported() {
        for confirmed in [false, true] {
            let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
            let peer_proof = proof("session", "boot", "incarnation");
            let repository = PathBuf::from("/repo/.git");
            let late = ChannelId::new();
            let empty = model_with_channels(&repository, &[]);
            let raced = model_with_channels(&repository, &[(late, "late", 2)]);
            let closed = repository.clone();
            let server = thread::spawn(move || {
                let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                write_frame(
                    &mut server_stream,
                    &connected_envelope(1, peer_proof.clone(), peer_proof.clone()),
                )
                .unwrap();
                let read: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                assert_eq!(read.request, ClientRequest::ReadWorkspaceModel);
                write_frame(
                    &mut server_stream,
                    &model_envelope(read.request_id, peer_proof.clone(), empty.clone()),
                )
                .unwrap();
                let edit: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                assert_eq!(
                    edit.request,
                    ClientRequest::EditWorkspaceModel {
                        edit: ModelEdit::CloseConfirmedProject {
                            repository: closed.clone(),
                            channels: Default::default(),
                        },
                    },
                    "an empty project is closed only while it is still empty"
                );
                // The window's channel landed first, so the registry refuses.
                write_frame(
                    &mut server_stream,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: Some(edit.request_id),
                        proof: peer_proof.clone(),
                        message: ServerMessage::Error(crate::terminal_ipc::ProtocolError::new(
                            ProtocolErrorCode::ViewConflict,
                            "The project's channels changed since they were confirmed",
                            true,
                        )),
                    },
                )
                .unwrap();
                let read: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                assert_eq!(read.request, ClientRequest::ReadWorkspaceModel);
                write_frame(
                    &mut server_stream,
                    &model_envelope(read.request_id, peer_proof.clone(), raced),
                )
                .unwrap();
                if confirmed {
                    let edit: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                    assert_eq!(
                        edit.request,
                        ClientRequest::EditWorkspaceModel {
                            edit: ModelEdit::CloseConfirmedProject {
                                repository: closed,
                                channels: [late].into(),
                            },
                        },
                    );
                    write_frame(
                        &mut server_stream,
                        &model_envelope(edit.request_id, peer_proof, WorkspaceModel::default()),
                    )
                    .unwrap();
                }
                read_frame::<ClientEnvelope>(&mut server_stream).unwrap()
            });
            let mut client = ControlClient::from_stream(client_stream).unwrap();
            let result = project_output(
                &mut client,
                ResolvedProject::Close {
                    repository: repository.clone(),
                    confirmed,
                },
            );
            drop(client);
            assert_eq!(server.join().unwrap(), None, "nothing else is sent");
            if confirmed {
                let output = result.unwrap();
                assert_eq!(
                    output.human,
                    format!("/repo/.git\trepo\n{late}\t/repo/.git\tlate"),
                    "the report names the channel the close actually took"
                );
            } else {
                let Err(error) = result else {
                    panic!("a channel nobody confirmed is not closed");
                };
                assert_eq!(error.kind, "confirmation");
                assert!(
                    error.message.contains(&late.to_string()),
                    "{}",
                    error.message
                );
            }
        }
    }

    /// A project whose channels keep changing is not chased forever: after the
    /// third refused close the command fails, having closed nothing.
    #[test]
    fn a_project_close_gives_up_while_its_channels_keep_changing() {
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let peer_proof = proof("session", "boot", "incarnation");
        let repository = PathBuf::from("/repo/.git");
        let empty = model_with_channels(&repository, &[]);
        let server = thread::spawn(move || {
            let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &connected_envelope(1, peer_proof.clone(), peer_proof.clone()),
            )
            .unwrap();
            for _ in 0..3 {
                let read: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                assert_eq!(read.request, ClientRequest::ReadWorkspaceModel);
                write_frame(
                    &mut server_stream,
                    &model_envelope(read.request_id, peer_proof.clone(), empty.clone()),
                )
                .unwrap();
                let edit: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                assert!(matches!(
                    edit.request,
                    ClientRequest::EditWorkspaceModel {
                        edit: ModelEdit::CloseConfirmedProject { .. }
                    }
                ));
                write_frame(
                    &mut server_stream,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: Some(edit.request_id),
                        proof: peer_proof.clone(),
                        message: ServerMessage::Error(crate::terminal_ipc::ProtocolError::new(
                            ProtocolErrorCode::ViewConflict,
                            "The project's channels changed since they were confirmed",
                            true,
                        )),
                    },
                )
                .unwrap();
            }
            read_frame::<ClientEnvelope>(&mut server_stream).unwrap()
        });
        let mut client = ControlClient::from_stream(client_stream).unwrap();
        let result = project_output(
            &mut client,
            ResolvedProject::Close {
                repository,
                confirmed: true,
            },
        );
        drop(client);
        assert_eq!(server.join().unwrap(), None, "three attempts, then none");
        let Err(error) = result else {
            panic!("a close that never held is not reported as done");
        };
        assert_eq!(
            error.details.unwrap(),
            json!({"code": ProtocolErrorCode::ViewConflict, "retryable": true})
        );
    }

    /// A project whose checkout was removed is still closed, and its channels
    /// still listed, by the key `project list` printed for it, or by the
    /// checkout directory that held its `.git`. Nothing on disk has to exist.
    #[test]
    fn a_removed_checkout_is_named_by_its_registered_key() {
        let directory = tempfile::tempdir().unwrap();
        let checkout = directory.path().canonicalize().unwrap().join("removed");
        let repository = checkout.join(".git");
        let folder = directory
            .path()
            .canonicalize()
            .unwrap()
            .join("removed-folder");
        let mut model = model_with_channels(&repository, &[]);
        model.projects.push(ModelProject {
            kind: crate::model::ProjectKind::Folder,
            repository: folder.clone(),
            name: "removed-folder".into(),
            ordinal: 2,
        });
        for (named, expected) in [
            (repository.clone(), &repository),
            // `project list` output pasted with a trailing slash still names
            // the row, and the registry's own spelling is what is sent.
            (
                PathBuf::from(format!("{}/", repository.display())),
                &repository,
            ),
            (checkout.clone(), &repository),
            (checkout.join("../removed"), &repository),
            (folder.clone(), &folder),
        ] {
            let ResolvedProject::Close { repository, .. } = (ProjectCommand::Close {
                path: Some(named.clone()),
                yes: false,
            })
            .resolved_with_model(Some(&model))
            .unwrap_or_else(|error| panic!("{}: {}", named.display(), error.message)) else {
                panic!("expected a resolved close");
            };
            assert_eq!(&repository, expected, "{}", named.display());
            assert_eq!(repository.as_os_str(), expected.as_os_str());
            let ResolvedChannel::List {
                repository: Some(repository),
            } = (ChannelCommand::List {
                repository: Some(named.clone()),
            })
            .resolved_with_model(Some(&model))
            .unwrap()
            else {
                panic!("expected a filtered channel list");
            };
            assert_eq!(&repository, expected);
        }
        // A path the registry does not hold is still discovered, and a missing
        // one is still refused as one.
        let Err(error) = (ProjectCommand::Close {
            path: Some(directory.path().join("never-registered")),
            yes: true,
        })
        .resolved_with_model(Some(&model)) else {
            panic!("an unknown missing path names no project");
        };
        assert_eq!(error.kind, "repository");
    }

    #[test]
    fn project_close_resolves_a_stored_alias_before_its_symlink_target() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let stored = root.join("old");
        let target = root.join("other");
        std::fs::create_dir(&target).unwrap();
        std::os::unix::fs::symlink(&target, &stored).unwrap();
        let mut model = model_with_channels(&stored, &[]);
        model
            .projects
            .extend(model_with_channels(&target, &[]).projects);

        for (path, was_closed) in [(&stored, false), (&target, false), (&stored, true)] {
            if was_closed {
                model
                    .projects
                    .retain(|project| project.repository != stored);
                model.closed_projects.push(stored.clone());
            }
            let ResolvedProject::Close { repository, .. } = (ProjectCommand::Close {
                path: Some(path.clone()),
                yes: true,
            })
            .resolved_with_model(Some(&model))
            .unwrap() else {
                panic!("expected a resolved close");
            };
            assert_eq!(repository.as_os_str(), path.as_os_str());
        }
    }

    #[test]
    fn project_close_and_channel_list_can_name_a_missing_linked_checkout() {
        let (Some(left_checkout), Some(right_checkout)) = (git_checkout(), git_checkout()) else {
            return;
        };
        let left = left_checkout.path().canonicalize().unwrap();
        let right = right_checkout.path().canonicalize().unwrap();
        let mut model = WorkspaceModel::default();
        for repository in [&left, &right] {
            git(repository, &["commit", "--allow-empty", "-m", "initial"]);
            let linked = repository.join("removed");
            git(
                repository,
                &["worktree", "add", "--detach", linked.to_str().unwrap()],
            );
            std::fs::remove_dir_all(&linked).unwrap();
            model.projects.push(ModelProject {
                repository: repository.join(".git"),
                kind: crate::model::ProjectKind::Git,
                name: "Repository".into(),
                ordinal: 1,
            });
        }
        let child = right.join("child");
        std::fs::create_dir(&child).unwrap();
        std::os::unix::fs::symlink(child, left.join("link")).unwrap();
        let named = left.join("link/../removed");
        let key = right.join(".git");

        let ResolvedProject::Close { repository, .. } = (ProjectCommand::Close {
            path: Some(named.clone()),
            yes: true,
        })
        .resolved_with_model(Some(&model))
        .unwrap() else {
            panic!("expected a resolved close");
        };
        assert_eq!(repository, key);
        let ResolvedChannel::List { repository } = (ChannelCommand::List {
            repository: Some(named.clone()),
        })
        .resolved_with_model(Some(&model))
        .unwrap() else {
            panic!("expected a filtered channel list");
        };
        assert_eq!(repository, Some(key));
        git(&right, &["worktree", "prune", "--expire", "now"]);
        assert!(resolve_registered_repository(Some(named), Some(&model)).is_err());
    }

    #[test]
    fn channel_list_validates_its_filter_without_starting_a_daemon_for_a_missing_path() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("file");
        std::fs::write(&file, "").unwrap();
        let list = |path| ChannelCommand::List {
            repository: Some(path),
        };
        let error = execute_channel_with(list(file), |_, _| panic!("file reaches the connector"))
            .err()
            .unwrap();
        assert_eq!(error.kind, "repository");

        let error = execute_channel_with(
            list(directory.path().join("missing")),
            |mutation, existing_only| {
                assert!(!mutation);
                assert!(existing_only);
                Err(AppError::new("daemon_not_running", "daemon absent"))
            },
        )
        .err()
        .unwrap();
        assert_eq!(error.kind, "repository");
    }

    /// A `..` after a symbolic link in a path that exists climbs out of the
    /// link's target, as the filesystem resolves it, so the registered project
    /// the folded spelling would name is not the one closed.
    #[test]
    fn an_existing_path_through_a_link_names_the_project_it_resolves_to() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("real/target")).unwrap();
        std::fs::create_dir_all(root.join("real/sibling")).unwrap();
        std::os::unix::fs::symlink(root.join("real/target"), root.join("link")).unwrap();
        let mut model = model_with_channels(&root.join("unrelated/.git"), &[]);
        // `folded` is what `link/../sibling` would name if its `..` were
        // folded lexically; `resolved` is the directory it names.
        let folded = root.join("sibling");
        let resolved = root.join("real/sibling");
        for (ordinal, repository) in [(2, &folded), (3, &resolved)] {
            model.projects.push(ModelProject {
                kind: crate::model::ProjectKind::Folder,
                repository: repository.clone(),
                name: "sibling".into(),
                ordinal,
            });
        }
        let named = root.join("link/../sibling");
        let ResolvedProject::Close { repository, .. } = (ProjectCommand::Close {
            path: Some(named.clone()),
            yes: false,
        })
        .resolved_with_model(Some(&model))
        .unwrap_or_else(|error| panic!("{}: {}", named.display(), error.message)) else {
            panic!("expected a resolved close");
        };
        assert_eq!(repository, resolved, "{}", named.display());
    }

    /// A registry holding one project and the channels named in it.
    fn model_with_channels(
        repository: &Path,
        channels: &[(ChannelId, &str, u32)],
    ) -> WorkspaceModel {
        WorkspaceModel {
            project_order: Vec::new(),
            navigation_orders: Vec::new(),
            identity: uuid::Uuid::new_v4(),
            sequence: 8,
            projects: vec![ModelProject {
                kind: Default::default(),
                repository: repository.to_path_buf(),
                name: repository_display_name(repository),
                ordinal: 1,
            }],
            channels: channels
                .iter()
                .map(|(id, title, ordinal)| ModelChannel {
                    title_source: Default::default(),
                    id: *id,
                    repository: repository.to_path_buf(),
                    title: (*title).to_owned(),
                    ordinal: *ordinal,
                    checkout: None,
                })
                .collect(),
            closed_projects: Vec::new(),
            views: Vec::new(),
            agents: Vec::new(),
        }
    }

    #[test]
    fn parses_the_complete_terminal_surface_and_trailing_argv() {
        let cli = Cli::try_parse_from([
            "cagents",
            "--json",
            "terminal",
            "spawn",
            "--cwd",
            "/tmp",
            "--",
            "bash",
            "-lc",
            "printf ok",
        ])
        .unwrap();
        assert!(cli.global.json);
        let TopCommand::Terminal {
            command: TerminalCommand::Spawn { cwd, argv },
        } = cli.command
        else {
            panic!("expected terminal spawn");
        };
        assert_eq!(cwd, Some(PathBuf::from("/tmp")));
        assert_eq!(argv, ["bash", "-lc", "printf ok"]);

        let wait = Cli::try_parse_from([
            "cagents",
            "terminal",
            "wait",
            "00000000-0000-0000-0000-000000000001",
            "--text",
            "ready",
            "--timeout",
            "0.5",
        ])
        .unwrap();
        assert!(matches!(
            wait.command,
            TopCommand::Terminal {
                command: TerminalCommand::Wait { timeout, .. }
            } if timeout == 0.5
        ));
        Cli::command().debug_assert();
    }

    /// The global options are listed in `cagents --help` alone, yet every
    /// command still takes them in any position and they reach `Cli`.
    #[test]
    fn global_options_parse_anywhere_but_are_listed_only_at_the_top() {
        let parse = |arguments: &[&str]| {
            Cli::try_parse_from(std::iter::once("cagents").chain(arguments.iter().copied()))
                .unwrap()
                .global
        };
        for arguments in [
            &["--json", "--device", "work-box", "--no-start", "ls"][..],
            &["ls", "--json", "--device", "work-box", "--no-start"],
            &[
                "agent",
                "--json",
                "spawn",
                "--device",
                "work-box",
                "--no-start",
                "Hi",
            ],
            &[
                "agent",
                "spawn",
                "Hi",
                "--json",
                "--device=work-box",
                "--no-start",
            ],
            &[
                "linear",
                "team",
                "list",
                "--json",
                "--device",
                "work-box",
                "--no-start",
            ],
            &[
                "chat",
                "image-assets",
                "list",
                "--no-start",
                "--json",
                "--device",
                "work-box",
            ],
        ] {
            let global = parse(arguments);
            assert!(global.json && global.no_start, "{arguments:?}");
            assert_eq!(global.device.as_deref(), Some("work-box"), "{arguments:?}");
        }
        assert!(!parse(&["agent", "list"]).json);

        let help = |arguments: &[&str]| {
            Cli::try_parse_from(
                std::iter::once("cagents")
                    .chain(arguments.iter().copied())
                    .chain(["--help"]),
            )
            .unwrap_err()
            .to_string()
        };
        let top = help(&[]);
        assert!(
            top.contains("Global options:\n      --device <DEVICE>"),
            "{top}"
        );
        for arguments in [
            &["ls"][..],
            &["agent"],
            &["agent", "spawn"],
            &["linear", "team", "list"],
        ] {
            let page = help(arguments);
            for option in ["--device <DEVICE>", "--json", "--no-start"] {
                assert!(
                    !page.contains(&format!("\n      {option}")),
                    "{arguments:?}: {page}"
                );
            }
            assert!(
                page.trim_end().ends_with(GLOBAL_OPTIONS_NOTE),
                "{arguments:?}: {page}"
            );
        }

        // A mistyped global option is still recognized wherever it goes.
        for arguments in [
            &["agent", "list", "--jsno"][..],
            &["--jsno", "ls"],
            &["agent", "--devic", "x", "list"],
        ] {
            let error =
                Cli::try_parse_from(std::iter::once("cagents").chain(arguments.iter().copied()))
                    .unwrap_err()
                    .to_string();
            assert!(
                error.contains("a similar argument exists: '--"),
                "{arguments:?}: {error}"
            );
        }
    }

    /// A connection kept across a wait stops reading as quiet once its daemon
    /// announces its shutdown or closes it, without asking it anything.
    #[test]
    fn a_kept_connection_is_quiet_only_while_its_daemon_serves_it() {
        fn handshaken() -> (ControlClient, UnixStream) {
            let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
            let server = thread::spawn(move || {
                let connect: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                let proof = proof("session", "boot", "incarnation");
                write_frame(
                    &mut server_stream,
                    &connected_envelope(connect.request_id, proof.clone(), proof),
                )
                .unwrap();
                server_stream
            });
            let client = ControlClient::from_stream(client_stream).unwrap();
            (client, server.join().unwrap())
        }

        // An ordinary exit queues its shutdown notice and closes only once
        // that is delivered, so the connection is still open meanwhile.
        let (client, mut server_stream) = handshaken();
        assert!(client.is_quiet(), "a serving daemon keeps it quiet");
        write_frame(
            &mut server_stream,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: None,
                proof: proof("session", "boot", "incarnation"),
                message: ServerMessage::HostShuttingDown,
            },
        )
        .unwrap();
        assert!(!client.is_quiet(), "a shutting-down daemon");
        server_stream.shutdown(std::net::Shutdown::Both).unwrap();
        assert!(!client.is_quiet(), "a daemon that exited after its notice");

        // A crash closes the connection with nothing said. Shut the socket
        // itself down: a test process forking concurrently can briefly hold
        // a duplicate of the descriptor, which would keep a bare drop from
        // closing the connection.
        let (client, server_stream) = handshaken();
        assert!(client.is_quiet());
        server_stream.shutdown(std::net::Shutdown::Both).unwrap();
        drop(server_stream);
        assert!(!client.is_quiet(), "a crashed daemon");
    }

    #[test]
    fn handshake_pins_complete_matching_proof_and_correlates_requests() {
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let expected = proof("session", "boot", "incarnation");
        let server_proof = expected.clone();
        let server = thread::spawn(move || {
            let connect: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert_eq!(connect.version, PROTOCOL_VERSION);
            assert_eq!(connect.request_id, 1);
            assert_eq!(connect.proof, None);
            assert!(matches!(
                connect.request,
                ClientRequest::Connect {
                    expected_host: None,
                    ref resume
                } if resume.is_empty()
            ));
            write_frame(
                &mut server_stream,
                &connected_envelope(1, server_proof.clone(), server_proof.clone()),
            )
            .unwrap();

            let list: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert_eq!(list.request_id, 2);
            assert_eq!(list.proof.as_ref(), Some(&server_proof));
            assert_eq!(list.request, ClientRequest::ListPage { after: None });
            write_frame(
                &mut server_stream,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(2),
                    proof: server_proof,
                    message: ServerMessage::Response {
                        response: ServerResponse::ListedPage {
                            terminals: Vec::new(),
                            complete: true,
                        },
                    },
                },
            )
            .unwrap();
        });

        let mut client = ControlClient::from_stream(client_stream).unwrap();
        assert_eq!(client.proof(), &expected);
        assert!(client.list().unwrap().is_empty());
        server.join().unwrap();
    }

    #[test]
    fn listing_reads_each_page_after_the_last_and_refuses_one_that_does_not_advance() {
        let recipe = || LaunchRecipe {
            program: "/bin/sh".into(),
            arguments: Vec::new(),
            working_directory: "/".into(),
            environment: BTreeMap::new(),
            unset_environment: Default::default(),
        };
        let mut terminals = (0..3)
            .map(|_| TerminalDescriptor::relaunchable(TerminalId::new(), recipe(), None))
            .collect::<Vec<_>>();
        terminals.sort_by_key(|terminal| terminal.session.id);
        let id = |index: usize| terminals[index].session.id;
        // Each case: the pages the daemon answers with, the `after` it must be
        // asked for each, and what the listing then returns.
        let cases = [
            (
                vec![
                    (vec![terminals[0].clone(), terminals[1].clone()], false),
                    (vec![terminals[2].clone()], true),
                ],
                vec![None, Some(id(1))],
                Some(terminals.clone()),
            ),
            // An empty page that claims more follows would never end.
            (
                vec![(vec![terminals[0].clone()], false), (Vec::new(), false)],
                vec![None, Some(id(0))],
                None,
            ),
            // So would a page that goes back to an identity already read.
            (
                vec![
                    (vec![terminals[1].clone()], false),
                    (vec![terminals[0].clone()], true),
                ],
                vec![None, Some(id(1))],
                None,
            ),
        ];
        for (pages, expected_after, listed) in cases {
            let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
            let pinned = proof("session", "boot", "incarnation");
            let server_proof = pinned.clone();
            let server = thread::spawn(move || {
                let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                write_frame(
                    &mut server_stream,
                    &connected_envelope(1, server_proof.clone(), server_proof.clone()),
                )
                .unwrap();
                let mut asked = Vec::new();
                for (terminals, complete) in pages {
                    let page: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                    let ClientRequest::ListPage { after } = page.request else {
                        panic!("expected a page request, got {:?}", page.request);
                    };
                    asked.push(after);
                    write_frame(
                        &mut server_stream,
                        &ServerEnvelope {
                            version: PROTOCOL_VERSION,
                            request_id: Some(page.request_id),
                            proof: server_proof.clone(),
                            message: ServerMessage::Response {
                                response: ServerResponse::ListedPage {
                                    terminals,
                                    complete,
                                },
                            },
                        },
                    )
                    .unwrap();
                }
                asked
            });
            let mut client = ControlClient::from_stream(client_stream).unwrap();
            match (client.list(), listed) {
                (Ok(inventory), Some(expected)) => assert_eq!(inventory, expected),
                (Err(ControlError::StalledListPage), None) => {}
                (result, expected) => panic!("listed {result:?}, expected {expected:?}"),
            }
            assert_eq!(server.join().unwrap(), expected_after);
        }
    }

    #[test]
    fn listing_restarts_after_an_inventory_change_and_discards_partial_rows() {
        let id = TerminalId::new();
        let terminal =
            TerminalDescriptor::relaunchable(id, LaunchRecipe::shell("/".into()).unwrap(), None);
        for recovers in [true, false] {
            let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
            let pinned = proof("session", "boot", "incarnation");
            let terminal = terminal.clone();
            thread::scope(|scope| {
                scope.spawn(move || {
                    let handshake: ClientEnvelope =
                        read_frame(&mut server_stream).unwrap().unwrap();
                    write_frame(
                        &mut server_stream,
                        &connected_envelope(handshake.request_id, pinned.clone(), pinned.clone()),
                    )
                    .unwrap();
                    let answer = |stream: &mut UnixStream, after, message| {
                        let request: ClientEnvelope = read_frame(stream).unwrap().unwrap();
                        assert_eq!(request.request, ClientRequest::ListPage { after });
                        write_frame(
                            stream,
                            &ServerEnvelope {
                                version: PROTOCOL_VERSION,
                                request_id: Some(request.request_id),
                                proof: pinned.clone(),
                                message,
                            },
                        )
                        .unwrap();
                    };
                    for _ in 0..if recovers { 1 } else { 3 } {
                        answer(
                            &mut server_stream,
                            None,
                            ServerMessage::Response {
                                response: ServerResponse::ListedPage {
                                    terminals: vec![terminal.clone()],
                                    complete: false,
                                },
                            },
                        );
                        answer(
                            &mut server_stream,
                            Some(id),
                            ServerMessage::Error(ProtocolError::new(
                                ProtocolErrorCode::NotAdmitted,
                                crate::terminal_ipc::TERMINAL_INVENTORY_CHANGED,
                                true,
                            )),
                        );
                    }
                    if recovers {
                        answer(
                            &mut server_stream,
                            None,
                            ServerMessage::Response {
                                response: ServerResponse::ListedPage {
                                    terminals: Vec::new(),
                                    complete: true,
                                },
                            },
                        );
                    }
                });
                let mut client = ControlClient::from_stream(client_stream).unwrap();
                if recovers {
                    assert!(client.list().unwrap().is_empty());
                } else {
                    assert!(matches!(
                        client.list(),
                        Err(ControlError::Remote {
                            code: ProtocolErrorCode::NotAdmitted,
                            ..
                        }),
                    ));
                }
            });
        }
    }

    #[test]
    fn listing_spends_the_same_deadline_across_a_restart() {
        let (client, mut server) = UnixStream::pair().unwrap();
        let pinned = proof("session", "boot", "incarnation");
        let root = tempfile::tempdir().unwrap();
        let terminal_id = TerminalId::new();
        let terminal = TerminalDescriptor::relaunchable(
            terminal_id,
            LaunchRecipe::shell(root.path().canonicalize().unwrap()).unwrap(),
            None,
        );
        thread::scope(|scope| {
            let (result_sent, result_observed) = std::sync::mpsc::channel();
            let peer = scope.spawn(move || {
                let request: ClientEnvelope = read_frame(&mut server).unwrap().unwrap();
                write_frame(
                    &mut server,
                    &connected_envelope(request.request_id, pinned.clone(), pinned.clone()),
                )
                .unwrap();
                let page: ClientEnvelope = read_frame(&mut server).unwrap().unwrap();
                assert_eq!(page.request, ClientRequest::ListPage { after: None });
                write_frame(
                    &mut server,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: Some(page.request_id),
                        proof: pinned.clone(),
                        message: ServerMessage::Response {
                            response: ServerResponse::ListedPage {
                                terminals: vec![terminal],
                                complete: false,
                            },
                        },
                    },
                )
                .unwrap();
                let page: ClientEnvelope = read_frame(&mut server).unwrap().unwrap();
                assert_eq!(
                    page.request,
                    ClientRequest::ListPage {
                        after: Some(terminal_id)
                    }
                );
                write_frame(
                    &mut server,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: Some(page.request_id),
                        proof: pinned,
                        message: ServerMessage::Error(ProtocolError::new(
                            ProtocolErrorCode::NotAdmitted,
                            crate::terminal_ipc::TERMINAL_INVENTORY_CHANGED,
                            true,
                        )),
                    },
                )
                .unwrap();
                let restarted: ClientEnvelope = read_frame(&mut server).unwrap().unwrap();
                assert_eq!(restarted.request, ClientRequest::ListPage { after: None });
                // The retry spends what remains of the original budget.
                result_observed
                    .recv_timeout(Duration::from_secs(4))
                    .unwrap();
            });
            let mut client = ControlClient::from_stream(client).unwrap();
            let budget = Duration::from_secs(2);
            let result = client.list_until(Instant::now() + budget);
            result_sent.send(()).unwrap();
            drop(client);
            peer.join().unwrap();
            assert!(
                matches!(result, Err(ControlError::TerminalListTimeout)),
                "{result:?}"
            );
        });
    }

    #[test]
    fn update_source_client_speaks_and_requires_the_sources_own_protocol() {
        for source in crate::update::source::protocols() {
            if source == PROTOCOL_VERSION {
                continue;
            }
            for answered in [source, PROTOCOL_VERSION] {
                let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
                let expected = proof("session", "boot", "incarnation");
                let server_proof = expected.clone();
                let server = thread::spawn(move || {
                    let connect: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                    assert_eq!(connect.version, source);
                    let mut connected =
                        connected_envelope(1, server_proof.clone(), server_proof.clone());
                    connected.version = answered;
                    write_frame(&mut server_stream, &connected).unwrap();
                    if answered != source {
                        return;
                    }
                    let list: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                    assert_eq!(list.version, source);
                    // A source from protocol 190 on lists in pages.
                    let paged = source >= crate::terminal_ipc::LIST_PAGES_PROTOCOL;
                    assert_eq!(
                        list.request,
                        if paged {
                            ClientRequest::ListPage { after: None }
                        } else {
                            ClientRequest::List
                        }
                    );
                    for version in [source, PROTOCOL_VERSION] {
                        let response = if paged {
                            ServerResponse::ListedPage {
                                terminals: Vec::new(),
                                complete: true,
                            }
                        } else {
                            ServerResponse::Listed {
                                terminals: Vec::new(),
                            }
                        };
                        write_frame(
                            &mut server_stream,
                            &ServerEnvelope {
                                version,
                                request_id: Some(list.request_id),
                                proof: server_proof.clone(),
                                message: ServerMessage::Response { response },
                            },
                        )
                        .unwrap();
                        if version == source {
                            let _: ClientEnvelope =
                                read_frame(&mut server_stream).unwrap().unwrap();
                        }
                    }
                });
                let deadline = Instant::now() + Duration::from_secs(5);
                let client =
                    ControlClient::from_stream_at_source_protocol(client_stream, deadline, source);
                if answered != source {
                    // A source that answers in another number is not the source
                    // the update authenticated.
                    assert!(matches!(
                        client,
                        Err(ControlError::UnsupportedVersion { actual }) if actual == answered
                    ));
                } else {
                    let mut client = client.unwrap();
                    assert_eq!(client.protocol(), source);
                    assert_eq!(client.proof(), &expected);
                    assert!(client.list().unwrap().is_empty());
                    assert!(matches!(
                        client.list(),
                        Err(ControlError::UnsupportedVersion { actual }) if actual == PROTOCOL_VERSION
                    ));
                }
                server.join().unwrap();
            }
        }
    }

    #[test]
    fn update_source_client_refuses_unlisted_protocols_before_handshake() {
        for protocol in [0, 77, 119, 127, PROTOCOL_VERSION + 1, u16::MAX] {
            let (client, _server) = UnixStream::pair().unwrap();
            assert!(matches!(ControlClient::from_stream_at_source_protocol(
                client, Instant::now() + Duration::from_secs(5), protocol),
                Err(ControlError::UnsupportedVersion { actual }) if actual == protocol));
        }
    }

    #[test]
    fn handshake_rejects_versions_incomplete_proofs_mismatches_and_streaming() {
        let cases = [
            connected_envelope(
                1,
                proof("session", "boot", "incarnation"),
                proof("session", "boot", "incarnation"),
            ),
            connected_envelope(
                1,
                proof("", "boot", "incarnation"),
                proof("", "boot", "incarnation"),
            ),
            connected_envelope(
                1,
                proof("session", "boot", "incarnation"),
                proof("other", "boot", "incarnation"),
            ),
            ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(1),
                proof: proof("session", "boot", "incarnation"),
                message: ServerMessage::HostShuttingDown,
            },
        ];

        for (index, mut response) in cases.into_iter().enumerate() {
            if index == 0 {
                response.version = PROTOCOL_VERSION + 1;
            }
            let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
            let server = thread::spawn(move || {
                let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                write_frame(&mut server_stream, &response).unwrap();
            });
            let error = ControlClient::from_stream(client_stream).err().unwrap();
            assert!(matches!(
                (index, error),
                (0, ControlError::UnsupportedVersion { .. })
                    | (1, ControlError::IncompleteProof)
                    | (2, ControlError::ProofMismatch)
                    | (3, ControlError::UnexpectedMessage { .. })
            ));
            server.join().unwrap();
        }
    }

    #[test]
    fn handshake_rejects_missing_and_incorrect_request_ids() {
        for actual in [None, Some(0), Some(2)] {
            let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
            let server = thread::spawn(move || {
                let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                let peer_proof = proof("session", "boot", "incarnation");
                let mut response = connected_envelope(1, peer_proof.clone(), peer_proof);
                response.request_id = actual;
                write_frame(&mut server_stream, &response).unwrap();
            });
            assert!(matches!(
                ControlClient::from_stream(client_stream),
                Err(ControlError::RequestIdMismatch { expected: 1, actual: received })
                    if received == actual
            ));
            server.join().unwrap();
        }
    }

    #[test]
    fn handshake_rejects_each_incomplete_body_proof_field() {
        for incomplete in [
            proof("", "boot", "incarnation"),
            proof("session", "", "incarnation"),
            proof("session", "boot", ""),
        ] {
            let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
            let server = thread::spawn(move || {
                let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                write_frame(
                    &mut server_stream,
                    &connected_envelope(1, proof("session", "boot", "incarnation"), incomplete),
                )
                .unwrap();
            });
            assert!(matches!(
                ControlClient::from_stream(client_stream),
                Err(ControlError::IncompleteProof)
            ));
            server.join().unwrap();
        }
    }

    #[test]
    fn handshake_preserves_remote_and_unexpected_response_errors() {
        for remote_error in [false, true] {
            let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
            let server = thread::spawn(move || {
                let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                let peer_proof = proof("session", "boot", "incarnation");
                let mut response = connected_envelope(1, peer_proof.clone(), peer_proof);
                response.message = if remote_error {
                    ServerMessage::Error(ProtocolError::new(
                        ProtocolErrorCode::InvalidRequest,
                        "refused",
                        true,
                    ))
                } else {
                    ServerMessage::Response {
                        response: ServerResponse::Accepted,
                    }
                };
                write_frame(&mut server_stream, &response).unwrap();
            });
            let error = ControlClient::from_stream(client_stream).unwrap_err();
            if remote_error {
                assert!(matches!(
                    error,
                    ControlError::Remote {
                        code: ProtocolErrorCode::InvalidRequest,
                        ref message,
                        retryable: true,
                    } if message == "refused"
                ));
            } else {
                assert!(matches!(
                    error,
                    ControlError::UnexpectedMessage {
                        expected: "the connect response",
                        actual: "response",
                    }
                ));
            }
            server.join().unwrap();
        }
    }

    #[test]
    fn pre_image_reference_daemon_revision_is_rejected_before_snapshot_or_prompt() {
        const {
            assert!(
                PROTOCOL_VERSION > 104,
                "image reference fields require matched positional peers"
            )
        };
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let server = thread::spawn(move || {
            let hello: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert!(matches!(hello.request, ClientRequest::Connect { .. }));
            let mut response = connected_envelope(
                1,
                proof("session", "boot", "incarnation"),
                proof("session", "boot", "incarnation"),
            );
            response.version = 104;
            write_frame(&mut server_stream, &response).unwrap();
        });
        assert!(matches!(
            ControlClient::from_stream(client_stream),
            Err(ControlError::UnsupportedVersion { actual: 104 })
        ));
        server.join().unwrap();
    }

    #[test]
    fn request_ids_and_remote_errors_fail_closed() {
        for remote_error in [false, true] {
            let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
            let server_proof = proof("session", "boot", "incarnation");
            let peer_proof = server_proof.clone();
            let server = thread::spawn(move || {
                let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                write_frame(
                    &mut server_stream,
                    &connected_envelope(1, peer_proof.clone(), peer_proof.clone()),
                )
                .unwrap();
                let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                let message = if remote_error {
                    ServerMessage::Error(ProtocolError::new(
                        ProtocolErrorCode::InvalidRequest,
                        "no",
                        false,
                    ))
                } else {
                    ServerMessage::Response {
                        response: ServerResponse::ListedPage {
                            terminals: Vec::new(),
                            complete: true,
                        },
                    }
                };
                write_frame(
                    &mut server_stream,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: Some(if remote_error { 2 } else { 99 }),
                        proof: peer_proof,
                        message,
                    },
                )
                .unwrap();
            });
            let mut client = ControlClient::from_stream(client_stream).unwrap();
            let error = client.list().unwrap_err();
            assert!(matches!(
                (remote_error, error),
                (false, ControlError::RequestIdMismatch { .. })
                    | (true, ControlError::Remote { .. })
            ));
            server.join().unwrap();
        }
    }

    #[test]
    fn post_handshake_proof_changes_and_unsolicited_streams_fail_closed() {
        for malformed in 0..2 {
            let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
            let pinned = proof("session", "boot", "incarnation");
            let peer_proof = pinned.clone();
            let server = thread::spawn(move || {
                let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                write_frame(
                    &mut server_stream,
                    &connected_envelope(1, peer_proof.clone(), peer_proof.clone()),
                )
                .unwrap();
                let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                let response = if malformed == 0 {
                    ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: Some(2),
                        proof: proof("different", "boot", "incarnation"),
                        message: ServerMessage::Response {
                            response: ServerResponse::ListedPage {
                                terminals: Vec::new(),
                                complete: true,
                            },
                        },
                    }
                } else {
                    ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: None,
                        proof: peer_proof,
                        message: ServerMessage::Redraw {
                            terminal_id: TerminalId::new(),
                            generation: 1,
                        },
                    }
                };
                write_frame(&mut server_stream, &response).unwrap();
            });
            let mut client = ControlClient::from_stream(client_stream).unwrap();
            let error = client.list().unwrap_err();
            assert!(matches!(
                (malformed, error),
                (0, ControlError::ProofMismatch)
                    | (
                        1,
                        ControlError::UnexpectedMessage {
                            actual: "redraw",
                            ..
                        }
                    )
            ));
            server.join().unwrap();
        }
    }

    #[test]
    fn a_slow_spawn_returns_its_original_descriptor_and_keeps_inventory_edges() {
        check_spawn_replies(false);
    }

    #[test]
    fn a_spawn_reads_queued_acknowledgement_and_replay_after_peer_shutdown() {
        check_spawn_replies(true);
    }

    fn check_spawn_replies(close_after_reply: bool) {
        let _budget = ordinary_budget::quick();
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let pinned = proof("session", "boot", "incarnation");
        let recipe = LaunchRecipe {
            unset_environment: Default::default(),
            program: "/bin/sh".into(),
            arguments: Vec::new(),
            working_directory: PathBuf::from("/tmp"),
            environment: BTreeMap::new(),
        };
        let session = TerminalSession {
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            id: TerminalId::new(),
            launch: recipe.clone(),
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::RelaunchAvailable {
                recipe: recipe.clone(),
                last_exit: None,
            },
        };
        let spawned = session.id;
        let elsewhere = TerminalId::new();
        let peer_proof = pinned.clone();
        let peer_recipe = recipe.clone();
        let peer_session = session.clone();
        let server = thread::spawn(move || {
            let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &connected_envelope(1, peer_proof.clone(), peer_proof.clone()),
            )
            .unwrap();
            let watch: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert!(matches!(watch.request, ClientRequest::WatchTerminals));
            write_frame(
                &mut server_stream,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(watch.request_id),
                    proof: peer_proof.clone(),
                    message: ServerMessage::Response {
                        response: ServerResponse::Accepted,
                    },
                },
            )
            .unwrap();
            let spawn: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert_eq!(
                spawn.request,
                ClientRequest::Spawn {
                    session: peer_session,
                    options: TerminalSpawnOptions::default(),
                }
            );
            assert_eq!(spawn.proof, Some(peer_proof.clone()));
            if !close_after_reply {
                // The holder can take longer than the ordinary RPC budget.
                thread::sleep(ordinary_budget::QUICK + Duration::from_millis(100));
            }
            let mut replies = Vec::new();
            for message in [
                ServerMessage::TerminalCreated {
                    terminal: TerminalDescriptor::relaunchable(
                        elsewhere,
                        peer_recipe.clone(),
                        None,
                    ),
                },
                ServerMessage::Response {
                    response: ServerResponse::Spawned {
                        terminal: TerminalDescriptor::relaunchable(spawned, peer_recipe, None),
                    },
                },
                ServerMessage::Synchronized {
                    terminal_id: spawned,
                    generation: 0,
                    event_sequence: 0,
                },
            ] {
                let request_id =
                    matches!(message, ServerMessage::Response { .. }).then_some(spawn.request_id);
                write_frame(
                    &mut replies,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id,
                        proof: peer_proof.clone(),
                        message,
                    },
                )
                .unwrap();
            }
            // Queue the acknowledgement and replay in the same write before
            // closing, as a daemon can do at the end of an exchange.
            server_stream.write_all(&replies).unwrap();
            if close_after_reply {
                server_stream.shutdown(std::net::Shutdown::Both).unwrap();
                drop(server_stream);
            } else {
                assert!(
                    read_frame::<ClientEnvelope>(&mut server_stream)
                        .unwrap()
                        .is_none()
                );
            }
        });

        let mut client = ControlClient::from_stream(client_stream).unwrap();
        client.watch_terminals().unwrap();
        let descriptor = client
            .spawn(session, TerminalSpawnOptions::default())
            .unwrap();
        assert_eq!(descriptor.session.id, spawned);
        assert_eq!(descriptor.session.launch, recipe);
        assert_eq!(
            client.next_created_terminal().unwrap().session.id,
            elsewhere
        );
        if close_after_reply {
            assert!(matches!(
                client.read_envelope(),
                Err(ControlError::ConnectionClosed)
            ));
        } else {
            assert_eq!(
                client.stream.read_timeout().unwrap(),
                Some(ordinary_budget::QUICK)
            );
            assert_eq!(
                client.stream.write_timeout().unwrap(),
                Some(ordinary_budget::QUICK)
            );
        }
        drop(client);
        server.join().unwrap();
    }
    #[test]
    fn pending_save_failure_keeps_its_stream_legal_during_recovery_reads() {
        for foreign in [false, true] {
            let (stream, mut peer) = UnixStream::pair().unwrap();
            let pinned = proof("pending-save-stream", "boot", "incarnation");
            let terminal = TerminalId::new();
            let server = thread::spawn(move || {
                let connect: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
                write_frame(
                    &mut peer,
                    &connected_envelope(connect.request_id, pinned.clone(), pinned.clone()),
                )
                .unwrap();
                let complete: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
                assert!(
                    matches!(complete.request, ClientRequest::CompletePendingTerminal { terminal_id, .. } if terminal_id == terminal)
                );
                write_frame(
                    &mut peer,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: Some(complete.request_id),
                        proof: pinned.clone(),
                        message: ServerMessage::Error(ProtocolError::new(
                            ProtocolErrorCode::Internal,
                            "fixture refused completion save",
                            false,
                        )),
                    },
                )
                .unwrap();
                let list: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
                assert!(matches!(
                    list.request,
                    ClientRequest::ListPage { after: None }
                ));
                // Publication succeeded before persistence failed. Its output
                // still arrives during the fallback's view/inventory reads.
                write_frame(
                    &mut peer,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: None,
                        proof: pinned.clone(),
                        message: ServerMessage::Redraw {
                            terminal_id: if foreign { TerminalId::new() } else { terminal },
                            generation: 1,
                        },
                    },
                )
                .unwrap();
                write_frame(
                    &mut peer,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: Some(list.request_id),
                        proof: pinned,
                        message: ServerMessage::Response {
                            response: ServerResponse::ListedPage {
                                terminals: vec![],
                                complete: true,
                            },
                        },
                    },
                )
                .unwrap();
            });
            let mut client = ControlClient::from_stream(stream).unwrap();
            assert!(matches!(
                client.complete_pending_terminal(
                    crate::model::CardId::new(),
                    terminal,
                    TerminalSpawnOptions::default()
                ),
                Err(ControlError::Remote {
                    code: ProtocolErrorCode::Internal,
                    ..
                })
            ));
            let result = client.list();
            if foreign {
                assert!(matches!(
                    result,
                    Err(ControlError::UnexpectedMessage { .. })
                ));
            } else {
                assert!(
                    result.is_ok(),
                    "published worker output interrupted its recovery read: {result:?}"
                );
            }
            server.join().unwrap();
        }
    }

    #[test]
    fn requested_terminal_streams_do_not_break_later_rpc_or_accept_foreign_frames() {
        for invalid in ["unknown", "proof", "request-id"] {
            let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
            server_stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            server_stream
                .set_write_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let pinned = proof("terminal-stream", "boot", "incarnation");
            let recipe = LaunchRecipe {
                program: "/bin/sh".into(),
                arguments: Vec::new(),
                working_directory: "/".into(),
                environment: BTreeMap::new(),
                unset_environment: Default::default(),
            };
            let terminal = TerminalDescriptor::relaunchable(TerminalId::new(), recipe, None);
            let session = terminal.session.clone();
            let expected = session.id;
            let server = thread::spawn(move || {
                let connect: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                write_frame(
                    &mut server_stream,
                    &connected_envelope(connect.request_id, pinned.clone(), pinned.clone()),
                )
                .unwrap();
                let spawn: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                assert!(
                    matches!(spawn.request, ClientRequest::Spawn { session, .. } if session.id == expected)
                );
                for (request_id, message) in [
                    (
                        Some(spawn.request_id),
                        ServerMessage::Response {
                            response: ServerResponse::Spawned {
                                terminal: terminal.clone(),
                            },
                        },
                    ),
                    (
                        None,
                        ServerMessage::Synchronized {
                            terminal_id: expected,
                            generation: 0,
                            event_sequence: 0,
                        },
                    ),
                ] {
                    write_frame(
                        &mut server_stream,
                        &ServerEnvelope {
                            version: PROTOCOL_VERSION,
                            request_id,
                            proof: pinned.clone(),
                            message,
                        },
                    )
                    .unwrap();
                }
                let list: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                assert!(matches!(
                    list.request,
                    ClientRequest::ListPage { after: None }
                ));
                // These genuine terminal-stream message kinds remain legal
                // after the first attachment replay and during a later RPC.
                for message in [
                    ServerMessage::Redraw {
                        terminal_id: expected,
                        generation: 1,
                    },
                    ServerMessage::Snapshot {
                        terminal_id: expected,
                        snapshot: TerminalSnapshot::full(&crate::terminal::RenderSnapshot::empty()),
                    },
                    ServerMessage::TerminalObserved {
                        terminal_id: expected,
                        epoch: 1,
                    },
                    ServerMessage::Event {
                        terminal_id: expected,
                        sequence: 1,
                        event: crate::terminal::ipc::WireTerminalEvent::Bell,
                    },
                    ServerMessage::Synchronized {
                        terminal_id: expected,
                        generation: 1,
                        event_sequence: 1,
                    },
                    ServerMessage::Response {
                        response: ServerResponse::ListedPage {
                            terminals: vec![terminal],
                            complete: true,
                        },
                    },
                ] {
                    let request_id = matches!(message, ServerMessage::Response { .. })
                        .then_some(list.request_id);
                    write_frame(
                        &mut server_stream,
                        &ServerEnvelope {
                            version: PROTOCOL_VERSION,
                            request_id,
                            proof: pinned.clone(),
                            message,
                        },
                    )
                    .unwrap();
                }
                let list: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                assert!(matches!(
                    list.request,
                    ClientRequest::ListPage { after: None }
                ));
                let mut envelope = ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: None,
                    proof: pinned,
                    message: ServerMessage::Snapshot {
                        terminal_id: if invalid == "unknown" {
                            TerminalId::new()
                        } else {
                            expected
                        },
                        snapshot: TerminalSnapshot::full(&crate::terminal::RenderSnapshot::empty()),
                    },
                };
                if invalid == "proof" {
                    envelope.proof = proof("different", "boot", "incarnation");
                }
                if invalid == "request-id" {
                    envelope.request_id = Some(list.request_id + 1);
                }
                write_frame(&mut server_stream, &envelope).unwrap();
            });
            let mut client = ControlClient::from_stream(client_stream).unwrap();
            assert_eq!(
                client
                    .spawn(session, Default::default())
                    .unwrap()
                    .session
                    .id,
                expected
            );
            assert_eq!(client.list().unwrap()[0].session.id, expected);
            let result = client.list();
            assert!(match invalid {
                "unknown" => matches!(
                    result,
                    Err(ControlError::UnexpectedMessage {
                        actual: "snapshot",
                        ..
                    })
                ),
                "proof" => matches!(result, Err(ControlError::ProofMismatch)),
                "request-id" => matches!(result, Err(ControlError::RequestIdMismatch { .. })),
                _ => unreachable!(),
            });
            drop(client);
            server.join().unwrap();
        }
    }

    #[test]
    fn update_captures_chat_history_once_and_detaches_before_the_stop() {
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let pinned = proof("session", "boot", "incarnation");
        let session = crate::chat::Session {
            id: TerminalId::new(),
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Codex,
                recipe: LaunchRecipe {
                    program: "codex".into(),
                    arguments: vec![],
                    working_directory: "/work".into(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                session_id: Some("recorded".into()),
                draft_model: None,
            },
            proof: Some(pinned.clone()),
            terminal: None,
            owned_codex_listener: None,
            native_continuity: Default::default(),
        };
        let peer_session = session.clone();
        let server = thread::spawn(move || {
            let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &connected_envelope(1, pinned.clone(), pinned.clone()),
            )
            .unwrap();
            let respond = |stream: &mut UnixStream, request_id, response| {
                write_frame(
                    stream,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: Some(request_id),
                        proof: pinned.clone(),
                        message: ServerMessage::Response { response },
                    },
                )
                .unwrap();
            };
            {
                let attach: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                assert_eq!(
                    attach.request,
                    ClientRequest::ChatAttach {
                        session: peer_session.clone()
                    }
                );
                respond(
                    &mut server_stream,
                    attach.request_id,
                    ServerResponse::ChatAttached {
                        session: peer_session.clone(),
                        snapshot: crate::chat::Snapshot {
                            ready: true,
                            busy: true,
                            ..Default::default()
                        },
                    },
                );
                let detach: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                assert_eq!(
                    detach.request,
                    ClientRequest::ChatDetach {
                        chat_id: peer_session.id
                    }
                );
                respond(
                    &mut server_stream,
                    detach.request_id,
                    ServerResponse::Detached,
                );
            }
        });
        let mut client = ControlClient::from_stream(client_stream).unwrap();
        let snapshot = client.capture_chat_snapshot(session.clone()).unwrap();
        assert!(snapshot.ready);
        assert!(snapshot.busy);
        assert!(!client.attached_chats.contains(&session.id));
        server.join().unwrap();
    }

    #[test]
    fn update_never_closes_a_replaced_chat_descriptor() {
        for exact_review in [false, true] {
            let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
            let pinned = proof("session", "boot", "incarnation");
            let source = crate::chat::Session {
                id: TerminalId::new(),
                launch: crate::chat::Launch {
                    provider: crate::agent::Provider::Claude,
                    recipe: LaunchRecipe {
                        program: "fake-claude".into(),
                        arguments: vec![],
                        working_directory: "/work".into(),
                        environment: Default::default(),
                        unset_environment: Default::default(),
                    },
                    session_id: Some("reviewed".into()),
                    draft_model: None,
                },
                proof: Some(pinned.clone()),
                terminal: None,
                owned_codex_listener: None,
                native_continuity: Default::default(),
            };
            let mut replaced = source.clone();
            replaced.launch.session_id = Some("replacement".into());
            let chat_id = source.id;
            let server = thread::spawn(move || {
                let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                write_frame(
                    &mut server_stream,
                    &connected_envelope(1, pinned.clone(), pinned.clone()),
                )
                .unwrap();
                let attach: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                assert!(matches!(attach.request, ClientRequest::ChatAttach { .. }));
                write_frame(
                    &mut server_stream,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: Some(attach.request_id),
                        proof: pinned.clone(),
                        message: ServerMessage::Response {
                            response: ServerResponse::ChatAttached {
                                session: replaced,
                                snapshot: Default::default(),
                            },
                        },
                    },
                )
                .unwrap();
                let detach: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                assert_eq!(
                    detach.request,
                    if exact_review {
                        ClientRequest::ChatDetach { chat_id }
                    } else {
                        ClientRequest::ChatClose { chat_id }
                    }
                );
                write_frame(
                    &mut server_stream,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: Some(detach.request_id),
                        proof: pinned,
                        message: ServerMessage::Response {
                            response: if exact_review {
                                ServerResponse::Detached
                            } else {
                                ServerResponse::ChatClosed {
                                    chat_id,
                                    snapshot: Default::default(),
                                }
                            },
                        },
                    },
                )
                .unwrap();
                assert!(
                    read_frame::<ClientEnvelope>(&mut server_stream)
                        .unwrap()
                        .is_none()
                );
            });
            let mut client = ControlClient::from_stream(client_stream).unwrap();
            if exact_review {
                assert!(matches!(
                    client.close_chat_with_snapshot(source),
                    Err(ControlError::UnexpectedResponse { .. })
                ));
            } else {
                client
                    .close_chat(source)
                    .expect("ordinary pane close accepts an authenticated resolved alias");
            }
            assert!(client.attached_chats.is_empty());
            drop(client);
            server.join().unwrap();
        }
    }

    /// Closing a chat attaches this connection to it, and the interrupt the
    /// close delivers is reported to every attached client before the answer.
    /// Neither the close nor the requests after it may mistake that report for
    /// a stray response; a chat this connection never attached still may not
    /// interleave.
    #[test]
    fn closing_a_chat_survives_its_own_notifications_but_no_one_elses() {
        use crate::agent::ActivityState;

        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let pinned = proof("session", "boot", "incarnation");
        let recipe = LaunchRecipe {
            unset_environment: Default::default(),
            program: "/bin/sh".into(),
            arguments: Vec::new(),
            working_directory: PathBuf::from("/tmp"),
            environment: BTreeMap::new(),
        };
        let session = |id| crate::chat::Session {
            native_continuity: Default::default(),
            owned_codex_listener: None,
            id,
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Codex,
                recipe: recipe.clone(),
                session_id: None,
                draft_model: None,
            },
            proof: Some(pinned.clone()),
            terminal: None,
        };
        let [closed, refused, elsewhere] =
            [TerminalId::new(), TerminalId::new(), TerminalId::new()];
        let peer_proof = pinned.clone();
        let server = thread::spawn(move || {
            let send = |stream: &mut UnixStream, request_id, message| {
                write_frame(
                    stream,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id,
                        proof: peer_proof.clone(),
                        message,
                    },
                )
                .unwrap();
            };
            let respond = |stream: &mut UnixStream, request_id, response| {
                send(
                    stream,
                    Some(request_id),
                    ServerMessage::Response { response },
                );
            };
            let activity = |chat_id, state: ActivityState| ServerMessage::ChatActivity {
                chat_id,
                state,
                generation: 1,
            };
            let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &connected_envelope(1, peer_proof.clone(), peer_proof.clone()),
            )
            .unwrap();

            // A close the daemon carries out.
            let attach: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            let ClientRequest::ChatAttach { session } = attach.request else {
                panic!("expected an attachment, got {:?}", attach.request);
            };
            assert_eq!(session.id, closed);
            // Subscribed before the answer is queued, a working chat can
            // report ahead of it.
            send(
                &mut server_stream,
                None,
                activity(closed, ActivityState::Working),
            );
            send(
                &mut server_stream,
                None,
                ServerMessage::ChatQueueEnded {
                    source: session.clone(),
                    execution: uuid::Uuid::new_v4(),
                    current: true,
                },
            );
            respond(
                &mut server_stream,
                attach.request_id,
                ServerResponse::ChatAttached {
                    session,
                    snapshot: crate::chat::Snapshot::default(),
                },
            );
            send(
                &mut server_stream,
                None,
                ServerMessage::ChatObserved {
                    chat_id: closed,
                    epoch: 1,
                },
            );
            let close: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert_eq!(close.request, ClientRequest::ChatClose { chat_id: closed });
            send(
                &mut server_stream,
                None,
                activity(closed, ActivityState::Idle),
            );
            send(
                &mut server_stream,
                None,
                ServerMessage::ChatChanged { chat_id: closed },
            );
            respond(
                &mut server_stream,
                close.request_id,
                ServerResponse::ChatClosed {
                    chat_id: closed,
                    snapshot: crate::chat::Snapshot::default(),
                },
            );

            // A close the daemon refuses: the connection detaches instead.
            let attach: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            let ClientRequest::ChatAttach { session } = attach.request else {
                panic!("expected an attachment, got {:?}", attach.request);
            };
            respond(
                &mut server_stream,
                attach.request_id,
                ServerResponse::ChatAttached {
                    session,
                    snapshot: crate::chat::Snapshot::default(),
                },
            );
            let close: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            send(
                &mut server_stream,
                None,
                activity(refused, ActivityState::Working),
            );
            send(
                &mut server_stream,
                Some(close.request_id),
                ServerMessage::Error(ProtocolError::new(
                    ProtocolErrorCode::TerminalUnavailable,
                    "The thread changed while its previous actor was closing.",
                    false,
                )),
            );
            let detach: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert_eq!(
                detach.request,
                ClientRequest::ChatDetach { chat_id: refused }
            );
            send(
                &mut server_stream,
                None,
                activity(refused, ActivityState::Idle),
            );
            respond(
                &mut server_stream,
                detach.request_id,
                ServerResponse::Detached,
            );

            // A refused attachment subscribes nothing, so nothing is detached.
            let attach: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            send(
                &mut server_stream,
                Some(attach.request_id),
                ServerMessage::Error(ProtocolError::new(
                    ProtocolErrorCode::TerminalUnavailable,
                    "Exact native chat not found; no replacement process was spawned",
                    false,
                )),
            );

            // The connection stays in step for the next request, and a chat it
            // never attached cannot answer for it.
            let list: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert_eq!(list.request, ClientRequest::ChatList);
            respond(
                &mut server_stream,
                list.request_id,
                ServerResponse::ChatListed {
                    sessions: Vec::new(),
                },
            );
            let list: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            send(
                &mut server_stream,
                None,
                activity(elsewhere, ActivityState::Idle),
            );
            respond(
                &mut server_stream,
                list.request_id,
                ServerResponse::ChatListed {
                    sessions: Vec::new(),
                },
            );
        });

        let mut client = ControlClient::from_stream(client_stream).unwrap();
        client.close_chat(session(closed)).unwrap();
        assert_eq!(client.stream.read_timeout().unwrap(), Some(IO_TIMEOUT));
        assert!(matches!(
            client.close_chat(session(refused)),
            Err(ControlError::Remote {
                code: ProtocolErrorCode::TerminalUnavailable,
                ..
            })
        ));
        assert_eq!(client.stream.read_timeout().unwrap(), Some(IO_TIMEOUT));
        assert!(matches!(
            client.close_chat(session(elsewhere)),
            Err(ControlError::Remote {
                code: ProtocolErrorCode::TerminalUnavailable,
                ..
            })
        ));
        assert!(client.attached_chats.is_empty());
        let foreign_queue = ServerMessage::ChatQueueEnded {
            source: session(elsewhere),
            execution: uuid::Uuid::new_v4(),
            current: true,
        };
        assert_eq!(client.absorb(foreign_queue.clone()), Some(foreign_queue));
        assert!(client.list_chats().unwrap().is_empty());
        assert!(matches!(
            client.list_chats(),
            Err(ControlError::UnexpectedMessage {
                actual: "chat_activity",
                ..
            })
        ));
        server.join().unwrap();
    }

    // Exercise the actual public client over framed sockets. A following List
    // proves whether retirement incorrectly sent another Detach, without a
    // timeout-based negative or accepting TerminalNotFound as success.
    fn public_terminal_close_exchange(
        checked: bool,
        case: &str,
    ) -> Result<terminal::ipc::TerminalCloseResult, ControlError> {
        public_terminal_close_exchange_source(checked, case, false)
    }

    fn public_terminal_close_exchange_source(
        checked: bool,
        case: &str,
        source_checked: bool,
    ) -> Result<terminal::ipc::TerminalCloseResult, ControlError> {
        use terminal::ipc::TerminalCloseResult;
        // "late-closed" answers after the ordinary budget; keep that one short.
        let _budget = (case == "late-closed").then(ordinary_budget::quick);
        fn reply(
            stream: &mut UnixStream,
            pinned: &HostSessionProof,
            request_id: Option<u64>,
            message: ServerMessage,
        ) {
            write_frame(
                stream,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id,
                    proof: pinned.clone(),
                    message,
                },
            )
            .unwrap();
        }
        fn request(
            stream: &mut UnixStream,
            pinned: &HostSessionProof,
            expected_id: u64,
        ) -> ClientRequest {
            let envelope: ClientEnvelope = read_frame(stream).unwrap().unwrap();
            assert_eq!(envelope.version, PROTOCOL_VERSION);
            assert_eq!(envelope.request_id, expected_id);
            assert_eq!(envelope.proof.as_ref(), Some(pinned));
            envelope.request
        }
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        server_stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        server_stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let pinned = proof("close-owner", "boot", "incarnation");
        let terminal = TerminalDescriptor::relaunchable(
            TerminalId::new(),
            LaunchRecipe {
                program: "/bin/sh".into(),
                arguments: Vec::new(),
                working_directory: "/fixture".into(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            None,
        );
        let id = terminal.session.id;
        let source = terminal.session.clone();
        let basis = crate::workspace_model::views::TerminalRemovalBasis::Worker {
            owner: pinned.clone(),
            instance: uuid::Uuid::new_v4(),
        };
        let peer_source = source.clone();
        let peer_basis = basis.clone();
        let case = case.to_owned();
        let peer_case = case.clone();
        let server = thread::spawn(move || {
            let connect: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert!(matches!(connect.request, ClientRequest::Connect { .. }));
            assert_eq!(connect.request_id, 1);
            assert_eq!(connect.proof, None);
            write_frame(
                &mut server_stream,
                &connected_envelope(1, pinned.clone(), pinned.clone()),
            )
            .unwrap();
            assert!(matches!(
                request(&mut server_stream, &pinned, 2),
                ClientRequest::Attach {
                    terminal_id,
                    after_generation: 0,
                    after_event_sequence: 0,
                } if terminal_id == id
            ));
            if peer_case == "attach-missing" {
                reply(
                    &mut server_stream,
                    &pinned,
                    Some(2),
                    ServerMessage::Error(ProtocolError::new(
                        ProtocolErrorCode::TerminalNotFound,
                        "fixture terminal disappeared before Attach",
                        false,
                    )),
                );
                assert_eq!(
                    request(&mut server_stream, &pinned, 3),
                    ClientRequest::ListPage { after: None }
                );
                reply(
                    &mut server_stream,
                    &pinned,
                    Some(3),
                    ServerMessage::Response {
                        response: ServerResponse::ListedPage {
                            terminals: vec![],
                            complete: true,
                        },
                    },
                );
                return;
            }
            reply(
                &mut server_stream,
                &pinned,
                Some(2),
                ServerMessage::Response {
                    response: ServerResponse::Attached { terminal },
                },
            );
            reply(
                &mut server_stream,
                &pinned,
                None,
                ServerMessage::Synchronized {
                    terminal_id: id,
                    generation: 0,
                    event_sequence: 0,
                },
            );
            let close = request(&mut server_stream, &pinned, 3);
            assert_eq!(
                close,
                if source_checked {
                    ClientRequest::CloseTerminalSource {
                        session: peer_source,
                        basis: peer_basis,
                        completed_only: false,
                        allow_active: false,
                        capture: None,
                    }
                } else if checked {
                    ClientRequest::CloseTerminalChecked {
                        terminal_id: id,
                        allow_active: false,
                    }
                } else {
                    ClientRequest::ShutdownTerminal { terminal_id: id }
                }
            );
            if peer_case == "disconnect" {
                return;
            }
            if peer_case == "late-closed" {
                thread::sleep(ordinary_budget::QUICK + Duration::from_millis(500));
            }
            let message = match peer_case.as_str() {
                "remote-error" => ServerMessage::Error(ProtocolError::new(
                    ProtocolErrorCode::TerminalUnavailable,
                    "original cleanup remains unconfirmed",
                    true,
                )),
                _ if checked => ServerMessage::Response {
                    response: ServerResponse::TerminalCloseChecked {
                        terminal_id: if peer_case == "wrong-terminal" {
                            TerminalId::new()
                        } else {
                            id
                        },
                        outcome: match peer_case.as_str() {
                            "active" => TerminalCloseResult::Active,
                            "unknown" => TerminalCloseResult::Unknown("original retained".into()),
                            _ => TerminalCloseResult::Closed,
                        },
                    },
                },
                _ => ServerMessage::Response {
                    response: ServerResponse::Accepted,
                },
            };
            let mut envelope = ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(3),
                proof: pinned.clone(),
                message,
            };
            match peer_case.as_str() {
                "wrong-proof" => envelope.proof = proof("foreign", "boot", "incarnation"),
                "wrong-version" => envelope.version += 1,
                "wrong-request" => envelope.request_id = Some(999),
                _ => {}
            }
            if source_checked {
                reply(
                    &mut server_stream,
                    &pinned,
                    None,
                    ServerMessage::Redraw {
                        terminal_id: id,
                        generation: 1,
                    },
                );
            }
            write_frame(&mut server_stream, &envelope).unwrap();
            let mut next = 4;
            if !matches!(peer_case.as_str(), "closed" | "late-closed") {
                assert_eq!(
                    request(&mut server_stream, &pinned, next),
                    ClientRequest::Detach { terminal_id: id },
                    "nonretired/failed close must still balance its attachment"
                );
                reply(
                    &mut server_stream,
                    &pinned,
                    Some(next),
                    if peer_case == "remote-error" {
                        // This second error must not replace the action error.
                        ServerMessage::Error(ProtocolError::new(
                            ProtocolErrorCode::TerminalNotFound,
                            "detach found no terminal",
                            false,
                        ))
                    } else {
                        ServerMessage::Response {
                            response: ServerResponse::Detached,
                        }
                    },
                );
                next += 1;
            }
            assert_eq!(
                request(&mut server_stream, &pinned, next),
                ClientRequest::ListPage { after: None },
                "confirmed retirement must be followed by List, never Detach"
            );
            reply(
                &mut server_stream,
                &pinned,
                Some(next),
                ServerMessage::Response {
                    response: ServerResponse::ListedPage {
                        terminals: Vec::new(),
                        complete: true,
                    },
                },
            );
        });
        let mut client = ControlClient::from_stream(client_stream).unwrap();
        let result = if source_checked {
            client.close_terminal_source(source, basis, false, false)
        } else if checked {
            client.close_terminal_checked(id, false)
        } else {
            client
                .close_terminal(id)
                .map(|()| TerminalCloseResult::Closed)
        };
        if case != "disconnect" {
            assert!(client.list().unwrap().is_empty());
        }
        server.join().unwrap();
        result
    }

    #[test]
    fn source_checked_terminal_close_accepts_streaming_before_its_reply() {
        for case in ["closed", "active", "unknown", "remote-error"] {
            let result = public_terminal_close_exchange_source(true, case, true);
            assert_eq!(result.is_ok(), case != "remote-error", "{case}: {result:?}");
        }
        assert!(
            matches!(public_terminal_close_exchange_source(true, "attach-missing", true),
            Err(ControlError::Remote { code: ProtocolErrorCode::TerminalCloseSourceAbsent, message, retryable: false })
                if message == crate::terminal_ipc::TERMINAL_CLOSE_SOURCE_ABSENT)
        );
    }

    #[test]
    fn confirmed_public_terminal_closes_do_not_detach_the_retired_id() {
        for checked in [false, true] {
            assert_eq!(
                public_terminal_close_exchange(checked, "closed").unwrap(),
                terminal::ipc::TerminalCloseResult::Closed
            );
        }
    }

    #[test]
    fn window_claims_outlast_the_ordinary_reply_timeout() {
        let _budget = ordinary_budget::quick();
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let pinned = proof("presence-owner", "boot", "incarnation");
        let server = thread::spawn(move || {
            let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &connected_envelope(1, pinned.clone(), pinned.clone()),
            )
            .unwrap();
            let claim: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert!(matches!(
                claim.request,
                ClientRequest::NotificationPresence { .. }
            ));
            thread::sleep(ordinary_budget::QUICK + Duration::from_millis(500));
            write_frame(
                &mut server_stream,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(claim.request_id),
                    proof: pinned,
                    message: ServerMessage::Response {
                        response: ServerResponse::Accepted,
                    },
                },
            )
            .unwrap();
        });
        let mut client = ControlClient::from_stream(client_stream).unwrap();
        client
            .notification_presence(crate::notifications::Presence {
                window: "window".into(),
                application: Default::default(),
                focused_target: None,
                sessions: Vec::new(),
                focused: None,
            })
            .unwrap();
        server.join().unwrap();
    }

    #[test]
    fn live_terminal_closes_outlast_the_ordinary_reply_timeout() {
        for checked in [false, true] {
            assert_eq!(
                public_terminal_close_exchange(checked, "late-closed").unwrap(),
                terminal::ipc::TerminalCloseResult::Closed
            );
        }
    }

    #[test]
    fn nonretired_public_terminal_closes_detach_and_preserve_the_original_outcome() {
        use terminal::ipc::TerminalCloseResult;
        assert_eq!(
            public_terminal_close_exchange(true, "active").unwrap(),
            TerminalCloseResult::Active
        );
        assert_eq!(
            public_terminal_close_exchange(true, "unknown").unwrap(),
            TerminalCloseResult::Unknown("original retained".into())
        );
        for checked in [false, true] {
            assert!(matches!(
                public_terminal_close_exchange(checked, "remote-error"),
                Err(ControlError::Remote { code: ProtocolErrorCode::TerminalUnavailable, message, retryable: true })
                    if message == "original cleanup remains unconfirmed"
            ));
        }
    }

    #[test]
    fn public_terminal_close_correlation_and_transport_errors_never_confirm_retirement() {
        for checked in [false, true] {
            for case in [
                "wrong-proof",
                "wrong-version",
                "wrong-request",
                "disconnect",
            ] {
                assert!(public_terminal_close_exchange(checked, case).is_err());
            }
        }
        assert!(matches!(
            public_terminal_close_exchange(true, "wrong-terminal"),
            Err(ControlError::UnexpectedResponse { .. })
        ));
    }

    #[test]
    fn retained_chat_close_sends_exact_source_without_attaching_and_requires_receipt() {
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let pinned = proof("session", "boot", "incarnation");
        let session = crate::chat::Session {
            id: TerminalId::new(),
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Codex,
                recipe: LaunchRecipe {
                    program: "codex".into(),
                    arguments: Vec::new(),
                    working_directory: "/fixture".into(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                session_id: Some("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".into()),
                draft_model: None,
            },
            proof: Some(pinned.clone()),
            terminal: None,
            owned_codex_listener: None,
            native_continuity: crate::chat::NativeContinuity::Durable {
                provider_version: "0.157.1".into(),
            },
        };
        let expected = session.clone();
        let server = thread::spawn(move || {
            let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &connected_envelope(1, pinned.clone(), pinned.clone()),
            )
            .unwrap();
            for accepted in [false, true] {
                let request: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                assert_eq!(
                    request.request,
                    ClientRequest::ChatCloseRetained {
                        session: expected.clone()
                    }
                );
                thread::sleep(Duration::from_millis(50));
                let message = if accepted {
                    ServerMessage::Response {
                        response: ServerResponse::Accepted,
                    }
                } else {
                    ServerMessage::Error(ProtocolError::new(
                        ProtocolErrorCode::TerminalUnavailable,
                        "Owner teardown is unconfirmed",
                        true,
                    ))
                };
                write_frame(
                    &mut server_stream,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: Some(request.request_id),
                        proof: pinned.clone(),
                        message,
                    },
                )
                .unwrap();
            }
        });
        let mut client = ControlClient::from_stream(client_stream).unwrap();
        client
            .stream
            .set_read_timeout(Some(Duration::from_millis(10)))
            .unwrap();
        assert!(matches!(
            client.close_retained_chat(session.clone()),
            Err(ControlError::Remote { .. })
        ));
        assert_eq!(client.stream.read_timeout().unwrap(), Some(IO_TIMEOUT));
        client.close_retained_chat(session).unwrap();
        assert!(client.attached_chats.is_empty());
        assert_eq!(client.stream.read_timeout().unwrap(), Some(IO_TIMEOUT));
        server.join().unwrap();
    }

    #[test]
    fn terminal_close_keeps_confirmed_completion_when_the_connection_ends() {
        for checked in [false, true] {
            for ending in ["detached", "shutdown", "eof", "closed-write"] {
                let (result, reusable) =
                    terminal_close_completion_fixture(checked, "closed", ending);
                assert!(result.is_ok(), "{checked}/{ending}: {result:?}");
                assert_eq!(reusable, ending == "detached");
            }
        }
    }

    #[test]
    fn terminal_close_preserves_unconfirmed_outcomes_and_other_detach_errors() {
        for outcome in ["active", "unknown", "refused"] {
            let (result, _) = terminal_close_completion_fixture(true, outcome, "eof");
            if outcome == "refused" {
                assert!(matches!(
                    result,
                    Err(ControlError::Remote {
                        code: ProtocolErrorCode::TerminalUnavailable,
                        ..
                    })
                ));
            } else {
                assert!(result.is_err(), "{outcome} must not become confirmed Close");
            }
        }
        for ending in [
            "proof",
            "version",
            "request-id",
            "unexpected",
            "refused",
            "timeout",
            "malformed",
        ] {
            let (result, _) = terminal_close_completion_fixture(true, "active", ending);
            match ending {
                "proof" => assert!(matches!(result, Err(ControlError::ProofMismatch))),
                "version" => assert!(matches!(
                    result,
                    Err(ControlError::UnsupportedVersion { .. })
                )),
                "request-id" => assert!(matches!(
                    result,
                    Err(ControlError::RequestIdMismatch { .. })
                )),
                "unexpected" => assert!(matches!(
                    result,
                    Err(ControlError::UnexpectedResponse { .. })
                )),
                "refused" => assert!(matches!(
                    result,
                    Err(ControlError::Remote {
                        code: ProtocolErrorCode::QueueFull,
                        ..
                    })
                )),
                "timeout" => assert!(matches!(result, Err(ControlError::ReplyTimeout { .. }))),
                "malformed" => assert!(matches!(
                    result,
                    Err(ControlError::Frame(FrameError::InvalidPayload(_)))
                )),
                _ => unreachable!(),
            }
        }
        let (result, _) = terminal_close_completion_fixture(false, "refused", "eof");
        assert!(matches!(
            result,
            Err(ControlError::Remote {
                code: ProtocolErrorCode::TerminalUnavailable,
                ..
            })
        ));
        let (result, _) = terminal_close_completion_fixture(false, "write", "eof");
        assert!(
            result.is_err(),
            "ordinary writes still require successful Detach"
        );
        for outcome in ["active", "unknown"] {
            let (result, _) = terminal_close_completion_fixture(true, outcome, "detached");
            assert!(result.is_ok(), "unchanged non-Closed result: {result:?}");
        }
    }

    /// A private framed peer exercises the public client, including attachment
    /// replay and correlation. It starts no daemon, terminal or provider.
    fn terminal_close_completion_fixture(
        checked: bool,
        outcome: &'static str,
        ending: &'static str,
    ) -> (Result<(), ControlError>, bool) {
        // The "timeout" ending waits out the ordinary budget; keep that short.
        let _budget = (ending == "timeout").then(ordinary_budget::quick);
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        server_stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        server_stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let pinned = proof("close-completion", "boot", "incarnation");
        let terminal = TerminalDescriptor::relaunchable(
            TerminalId::new(),
            LaunchRecipe::shell("/fixture".into()).unwrap(),
            None,
        );
        let id = terminal.session.id;
        let (release, wait) = std::sync::mpsc::channel();
        let server = thread::spawn(move || {
            let connect: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &connected_envelope(connect.request_id, pinned.clone(), pinned.clone()),
            )
            .unwrap();
            let attach: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert!(
                matches!(attach.request, ClientRequest::Attach { terminal_id, .. } if terminal_id == id)
            );
            let send = |stream: &mut UnixStream, request_id, message| {
                write_frame(
                    stream,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id,
                        proof: pinned.clone(),
                        message,
                    },
                )
                .unwrap();
            };
            send(
                &mut server_stream,
                Some(attach.request_id),
                ServerMessage::Response {
                    response: ServerResponse::Attached { terminal },
                },
            );
            send(
                &mut server_stream,
                None,
                ServerMessage::Synchronized {
                    terminal_id: id,
                    generation: 0,
                    event_sequence: 0,
                },
            );
            let answer_list = |stream: &mut UnixStream| {
                let list: ClientEnvelope = read_frame(stream).unwrap().unwrap();
                assert_eq!(list.request, ClientRequest::ListPage { after: None });
                send(
                    stream,
                    Some(list.request_id),
                    ServerMessage::Response {
                        response: ServerResponse::ListedPage {
                            terminals: Vec::new(),
                            complete: true,
                        },
                    },
                );
            };
            let close: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert!(if outcome == "write" {
                matches!(close.request, ClientRequest::Input { terminal_id, ref bytes } if terminal_id == id && bytes == b"fixture")
            } else if checked {
                matches!(close.request, ClientRequest::CloseTerminalChecked { terminal_id, allow_active: true } if terminal_id == id)
            } else {
                matches!(close.request, ClientRequest::ShutdownTerminal { terminal_id } if terminal_id == id)
            });
            let message = if outcome == "refused" {
                ServerMessage::Error(ProtocolError::new(
                    ProtocolErrorCode::TerminalUnavailable,
                    "original close refused",
                    true,
                ))
            } else if checked {
                ServerMessage::Response {
                    response: ServerResponse::TerminalCloseChecked {
                        terminal_id: id,
                        outcome: match outcome {
                            "closed" => terminal::ipc::TerminalCloseResult::Closed,
                            "active" => terminal::ipc::TerminalCloseResult::Active,
                            "unknown" => terminal::ipc::TerminalCloseResult::Unknown(
                                "original custody remains".into(),
                            ),
                            _ => unreachable!(),
                        },
                    },
                }
            } else {
                ServerMessage::Response {
                    response: ServerResponse::Accepted,
                }
            };
            if ending == "closed-write" {
                // Retire the peer's read direction before the client can
                // receive success and attempt Detach; keep writing that reply.
                server_stream.shutdown(std::net::Shutdown::Read).unwrap();
            }
            send(&mut server_stream, Some(close.request_id), message);
            if outcome == "closed" {
                // Confirmed retirement already removed this subscription, so
                // the client must not send Detach however the connection ends.
                match ending {
                    "shutdown" => send(&mut server_stream, None, ServerMessage::HostShuttingDown),
                    "detached" => answer_list(&mut server_stream),
                    _ => {}
                }
                return;
            }
            let detach: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert_eq!(detach.request, ClientRequest::Detach { terminal_id: id });
            if ending == "eof" {
                return;
            }
            if ending == "timeout" {
                // A close's own deadline restores the ordinary budget before
                // this Detach.
                wait.recv_timeout(ordinary_budget::QUICK + Duration::from_secs(3))
                    .unwrap();
                return;
            }
            if ending == "malformed" {
                server_stream.write_all(&[0, 0, 0, 1, 255]).unwrap();
                return;
            }
            let mut reply = ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(detach.request_id),
                proof: pinned.clone(),
                message: ServerMessage::Response {
                    response: ServerResponse::Detached,
                },
            };
            match ending {
                "shutdown" => {
                    reply.request_id = None;
                    reply.message = ServerMessage::HostShuttingDown;
                }
                "proof" => reply.proof = proof("replacement", "boot", "incarnation"),
                "version" => reply.version += 1,
                "request-id" => reply.request_id = Some(detach.request_id + 1),
                "unexpected" => {
                    reply.message = ServerMessage::Response {
                        response: ServerResponse::Accepted,
                    }
                }
                "refused" => {
                    reply.message = ServerMessage::Error(ProtocolError::new(
                        ProtocolErrorCode::QueueFull,
                        "detach refused",
                        true,
                    ))
                }
                "detached" => {}
                _ => unreachable!(),
            }
            write_frame(&mut server_stream, &reply).unwrap();
            if ending == "detached" {
                answer_list(&mut server_stream);
            }
        });
        let mut client = ControlClient::from_stream(client_stream).unwrap();
        if ending == "timeout" {
            client
                .stream
                .set_read_timeout(Some(Duration::from_millis(200)))
                .unwrap();
        }
        let result = if checked {
            client.close_terminal_checked(id, true).map(|actual| {
                assert_eq!(
                    actual,
                    match outcome {
                        "closed" => terminal::ipc::TerminalCloseResult::Closed,
                        "active" => terminal::ipc::TerminalCloseResult::Active,
                        "unknown" => terminal::ipc::TerminalCloseResult::Unknown(
                            "original custody remains".into()
                        ),
                        _ => unreachable!(),
                    }
                );
            })
        } else if outcome == "write" {
            client.write(id, b"fixture".to_vec())
        } else {
            client.close_terminal(id)
        };
        if ending == "timeout" {
            release.send(()).unwrap();
        }
        let reusable = ending == "detached" && client.list().unwrap().is_empty();
        server.join().unwrap();
        (result, reusable)
    }

    #[test]
    fn completed_terminal_release_allows_paired_actor_teardown() {
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let pinned = proof("session", "boot", "incarnation");
        let session = TerminalSession {
            id: TerminalId::new(),
            launch: LaunchRecipe::shell("/".into()).unwrap(),
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::Exited {
                last_exit: crate::model::TerminalExit {
                    code: Some(0),
                    signal: None,
                    occurred_at_unix_ms: 1,
                },
            },
        };
        let expected = session.clone();
        let server = thread::spawn(move || {
            let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &connected_envelope(1, pinned.clone(), pinned.clone()),
            )
            .unwrap();
            let close: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert_eq!(
                close.request,
                ClientRequest::ReleaseCompletedTerminal {
                    session: expected.clone(),
                    allow_active: true,
                }
            );
            thread::sleep(Duration::from_millis(50));
            write_frame(
                &mut server_stream,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(close.request_id),
                    proof: pinned,
                    message: ServerMessage::Response {
                        response: ServerResponse::TerminalCloseChecked {
                            terminal_id: expected.id,
                            outcome: terminal::ipc::TerminalCloseResult::Closed,
                        },
                    },
                },
            )
            .unwrap();
        });
        let mut client = ControlClient::from_stream(client_stream).unwrap();
        client
            .stream
            .set_read_timeout(Some(Duration::from_millis(10)))
            .unwrap();
        assert_eq!(
            client.release_completed_terminal(session, true).unwrap(),
            terminal::ipc::TerminalCloseResult::Closed,
        );
        assert_eq!(client.stream.read_timeout().unwrap(), Some(IO_TIMEOUT));
        server.join().unwrap();
    }

    #[test]
    fn chat_close_deadline_bounds_notifications_and_restores_read_timeout() {
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let pinned = proof("session", "boot", "incarnation");
        let chat_id = TerminalId::new();
        let server = thread::spawn(move || {
            let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &connected_envelope(1, pinned.clone(), pinned.clone()),
            )
            .unwrap();
            let close: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert_eq!(close.request, ClientRequest::ChatClose { chat_id });
            // Traffic continues longer than the complete request's budget.
            for _ in 0..100 {
                if write_frame(
                    &mut server_stream,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: None,
                        proof: pinned.clone(),
                        message: ServerMessage::ChatChanged { chat_id },
                    },
                )
                .is_err()
                {
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
        });
        let mut client = ControlClient::from_stream(client_stream).unwrap();
        client.attached_chats.insert(chat_id);
        let started = Instant::now();
        let error = client
            .request_with_deadline(
                ClientRequest::ChatClose { chat_id },
                started + Duration::from_millis(100),
            )
            .unwrap_err();
        assert!(
            matches!(error, ControlError::ReplyTimeout { timeout, .. } if timeout <= Duration::from_millis(100))
        );
        // Sooner than the connection's own I/O timeout, which a request that
        // ignored its deadline would fall back to.
        assert!(started.elapsed() < IO_TIMEOUT);
        assert_eq!(client.stream.read_timeout().unwrap(), Some(IO_TIMEOUT));
        assert_eq!(client.stream.write_timeout().unwrap(), Some(IO_TIMEOUT));
        drop(client);
        server.join().unwrap();
    }

    fn preview_impact(pinned: HostSessionProof) -> crate::update::impact::DaemonImpact {
        crate::update::impact::DaemonImpact {
            capability: crate::terminal_ipc::ShutdownCapability {
                proof: pinned,
                token: "preview-only".into(),
                inventory_generation: 1,
                live_terminals: 0,
                background_subagents: 0,
                background_identity: String::new(),
                expires_at_unix_ms: 1,
            },
            policy: crate::update::impact::Policy::WhenIdle,
            sessions: Vec::new(),
            blockers: Vec::new(),
        }
    }

    #[test]
    fn upgrade_impact_accepts_slow_preview_without_changing_normal_rpc_timeout() {
        let _budget = ordinary_budget::quick();
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let pinned = proof("session", "boot", "incarnation");
        let expected = preview_impact(pinned.clone());
        let response = expected.clone();
        let server = thread::spawn(move || {
            let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &connected_envelope(1, pinned.clone(), pinned.clone()),
            )
            .unwrap();
            let request: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert_eq!(
                request.request,
                ClientRequest::UpgradeImpact {
                    policy: crate::update::impact::Policy::WhenIdle
                }
            );
            assert_eq!(request.proof, Some(pinned.clone()));
            // This is deliberately beyond the ordinary RPC budget.
            thread::sleep(ordinary_budget::QUICK + Duration::from_millis(100));
            write_frame(
                &mut server_stream,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(request.request_id),
                    proof: pinned,
                    message: ServerMessage::Response {
                        response: ServerResponse::UpgradeImpact(response),
                    },
                },
            )
            .unwrap();
            // A preview never causes a checkpoint, replay or other operation.
            assert!(
                read_frame::<ClientEnvelope>(&mut server_stream)
                    .unwrap()
                    .is_none()
            );
        });
        let mut client = ControlClient::from_stream(client_stream).unwrap();
        assert_eq!(
            client
                .upgrade_impact(crate::update::impact::Policy::WhenIdle)
                .unwrap(),
            expected
        );
        assert_eq!(
            client.stream.read_timeout().unwrap(),
            Some(ordinary_budget::QUICK)
        );
        assert_eq!(
            client.stream.write_timeout().unwrap(),
            Some(ordinary_budget::QUICK)
        );
        drop(client);
        server.join().unwrap();
    }

    #[test]
    fn upgrade_preview_total_deadline_and_exact_reply_fences_are_preserved() {
        for case in 0..5 {
            let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
            let pinned = proof("session", "boot", "incarnation");
            let server = thread::spawn(move || {
                let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                write_frame(
                    &mut server_stream,
                    &connected_envelope(1, pinned.clone(), pinned.clone()),
                )
                .unwrap();
                let request: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                let mut envelope = ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(request.request_id),
                    proof: pinned.clone(),
                    message: ServerMessage::Response {
                        response: ServerResponse::UpgradeImpact(preview_impact(pinned)),
                    },
                };
                match case {
                    0 => {
                        // Repeated valid unsolicited traffic cannot renew the operation.
                        envelope.request_id = None;
                        envelope.message = ServerMessage::NotificationsChanged;
                        for _ in 0..50 {
                            if write_frame(&mut server_stream, &envelope).is_err() {
                                break;
                            }
                            thread::sleep(Duration::from_millis(10));
                        }
                    }
                    1 => {
                        let bytes = postcard::to_stdvec(&envelope).unwrap();
                        server_stream
                            .write_all(&(bytes.len() as u32).to_be_bytes())
                            .unwrap();
                        for byte in bytes {
                            if server_stream.write_all(&[byte]).is_err() {
                                break;
                            }
                            thread::sleep(Duration::from_millis(10));
                        }
                    }
                    2 => {
                        envelope.request_id = Some(request.request_id + 1);
                        let _ = write_frame(&mut server_stream, &envelope);
                    }
                    3 => {
                        envelope.proof.host_incarnation = HostIncarnation::new("replacement");
                        let _ = write_frame(&mut server_stream, &envelope);
                    }
                    _ => return,
                }
                // Timing out with unread response bytes can reset a Unix
                // socket when the client closes it. Inspect the first byte
                // directly: even an incomplete replay must fail this guard,
                // rather than being hidden by a frame reader's later reset.
                let mut replay = [0];
                match server_stream.read(&mut replay) {
                    Ok(0) => {}
                    Err(error) if error.kind() == io::ErrorKind::ConnectionReset => {}
                    result => panic!("no automatic request replay (case {case}): {result:?}"),
                }
            });
            let mut client = ControlClient::from_stream(client_stream).unwrap();
            let started = Instant::now();
            let error = client
                .upgrade_impact_with_deadline(
                    crate::update::impact::Policy::WhenIdle,
                    started + Duration::from_millis(80),
                )
                .unwrap_err();
            match case {
                0 | 1 => assert!(matches!(error, ControlError::ReplyTimeout { .. })),
                2 => assert!(matches!(error, ControlError::RequestIdMismatch { .. })),
                3 => assert!(matches!(error, ControlError::ProofMismatch)),
                _ => assert!(matches!(error, ControlError::ConnectionClosed)),
            }
            // Sooner than the connection's own I/O timeout, which a request that
            // ignored its deadline would fall back to.
            assert!(started.elapsed() < IO_TIMEOUT);
            assert_eq!(client.stream.read_timeout().unwrap(), Some(IO_TIMEOUT));
            assert_eq!(client.stream.write_timeout().unwrap(), Some(IO_TIMEOUT));
            drop(client);
            server.join().unwrap();
        }
    }

    #[test]
    fn a_long_reply_deadline_reports_the_actual_budget() {
        // The deadline outlasts one ordinary budget but not two.
        const BUDGET: Duration = ordinary_budget::QUICK;
        const DEADLINE: Duration = Duration::from_millis(2100);
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let pinned = proof("session", "boot", "incarnation");
        let server = thread::spawn(move || {
            let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &connected_envelope(1, pinned.clone(), pinned),
            )
            .unwrap();
            let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            // No response: the client must enforce its complete deadline.
            assert!(
                read_frame::<ClientEnvelope>(&mut server_stream)
                    .unwrap()
                    .is_none()
            );
        });
        // The reported budget tells the full deadline apart from a single
        // read's ordinary budget; a client that enforced neither never returns.
        let error = crate::test_timing::returns("a request with a long deadline", move || {
            let _budget = ordinary_budget::quick();
            let mut client = ControlClient::from_stream(client_stream).unwrap();
            client
                .request_with_deadline(
                    ClientRequest::ListPage { after: None },
                    Instant::now() + DEADLINE,
                )
                .unwrap_err()
        });
        assert!(
            matches!(&error, ControlError::ReplyTimeout { timeout, .. } if *timeout > BUDGET && *timeout <= DEADLINE),
            "{error}"
        );
        assert!(
            error
                .to_string()
                .contains("the daemon did not answer within 2 s"),
            "{error}"
        );
        server.join().unwrap();
    }

    #[test]
    fn request_deadline_bounds_a_full_socket_write_buffer() {
        let (mut client_stream, _held_server) = UnixStream::pair().unwrap();
        client_stream.set_nonblocking(true).unwrap();
        loop {
            match client_stream.write(&[0; 8192]) {
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => panic!("fill socket: {error}"),
            }
        }
        client_stream.set_nonblocking(false).unwrap();
        let started = Instant::now();
        let error = write_frame(
            &mut DeadlineWriter::new(&mut client_stream, started + Duration::from_millis(20)),
            &ClientRequest::Agent {
                authority: crate::agent_execution::Authority::default(),
                operation: crate::agent_execution::Operation::PeekInbox(
                    crate::agent_execution::mailbox::Inbox {
                        all: false,
                        replies_to: None,
                    },
                ),
            },
        )
        .unwrap_err();
        assert!(matches!(error, FrameError::Io(error)
            if matches!(error.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock)));
        // Sooner than the connection's own I/O timeout, which a request that
        // ignored its deadline would fall back to.
        assert!(started.elapsed() < IO_TIMEOUT);
    }

    #[test]
    fn response_deadline_bounds_partial_frame_reads() {
        let (mut client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let server = thread::spawn(move || {
            for byte in 100_u32.to_be_bytes().into_iter().chain([0; 100]) {
                if server_stream.write_all(&[byte]).is_err() {
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
        });
        let started = Instant::now();
        let error = read_frame::<ServerEnvelope>(&mut DeadlineReader::new(
            &mut client_stream,
            started + Duration::from_millis(100),
        ))
        .unwrap_err();
        assert!(matches!(error, FrameError::Io(error)
            if matches!(error.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock)));
        // Sooner than the connection's own I/O timeout, which a request that
        // ignored its deadline would fall back to.
        assert!(started.elapsed() < IO_TIMEOUT);
        drop(client_stream);
        server.join().unwrap();
    }

    /// The daemon says why it is dropping a connection in an untagged error;
    /// the request that error interrupts reports it rather than a stray frame.
    #[test]
    fn an_untagged_daemon_error_fails_the_pending_request_with_its_reason() {
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let pinned = proof("session", "boot", "incarnation");
        let peer_proof = pinned.clone();
        let server = thread::spawn(move || {
            let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &connected_envelope(1, peer_proof.clone(), peer_proof.clone()),
            )
            .unwrap();
            let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: None,
                    proof: peer_proof,
                    message: ServerMessage::Error(ProtocolError::new(
                        ProtocolErrorCode::QueueFull,
                        "client delivery queue overflowed",
                        true,
                    )),
                },
            )
            .unwrap();
        });

        let mut client = ControlClient::from_stream(client_stream).unwrap();
        assert!(matches!(
            client.list_chats(),
            Err(ControlError::ConnectionRejected {
                code: ProtocolErrorCode::QueueFull,
                retryable: true,
                ..
            })
        ));
        server.join().unwrap();
    }

    #[test]
    fn ui_launcher_advertises_recovery_progress_support() {
        let mut command = Command::new("sh");
        command
            .args([
                "-c",
                "test \"$CAGENTS_UI_LAUNCH_RECOVERY_PROGRESS\" = 1 || exit 94; printf 'ready\\n'",
            ])
            .env_remove("CAGENTS_UI_LAUNCH_RECOVERY_PROGRESS");
        spawn_ui_process(&mut command).unwrap();
    }

    #[test]
    fn ui_launcher_appends_diagnostics_without_mixing_them_into_the_handshake() {
        let directory = tempfile::tempdir().unwrap();
        let log = directory.path().join("UI diagnostics.log");
        std::fs::write(&log, "original window\n").unwrap();

        for text in ["switched device", "second window"] {
            let mut command = Command::new("sh");
            command
                .args([
                    "-c",
                    r#"printf '%s\n' "$1" >&2; printf 'ready\n'"#,
                    "ui",
                    text,
                ])
                .env(instance::DEVELOPMENT_UI_LOG_ENV, &log);
            assert_eq!(spawn_ui_process(&mut command).unwrap(), None);
        }

        assert_eq!(
            std::fs::read_to_string(log).unwrap(),
            "original window\nswitched device\nsecond window\n"
        );
    }

    #[test]
    fn ui_launcher_accepts_pane_notes_as_a_successful_launch() {
        let mut command = Command::new("sh");
        command.args([
            "-c",
            "test \"$CAGENTS_UI_LAUNCH_PANE_NOTES\" = 1 || exit 94; printf 'recovering: 2\\nready-with-pane-notes: One pane could not reconnect. Another is still reconnecting.\\n'",
        ]);
        assert_eq!(
            spawn_ui_process(&mut command).unwrap().as_deref(),
            Some("One pane could not reconnect. Another is still reconnecting.")
        );
    }

    #[test]
    fn ui_launch_handshake_keeps_buffered_readiness_after_socket_close() {
        let (mut parent, mut window) = UnixStream::pair().unwrap();
        window
            .write_all(b"recovering: 1\nready-with-pane-notes: Exact pane kept.\n")
            .unwrap();
        drop(window);
        assert_eq!(
            read_ui_launch_handshake(&mut parent, Duration::from_secs(5)).unwrap(),
            Some("Exact pane kept.".into())
        );
    }

    #[test]
    fn ui_launch_handshake_waits_for_saved_pane_recovery() {
        // The announcement is already in the pipe when the base window starts,
        // and `ready` is released only after that window has passed, so only
        // the recovery allowance can admit it.
        let window = Duration::from_millis(20);
        let directory = tempfile::tempdir().unwrap();
        let announced = directory.path().join("announced");
        let mut child = Command::new("sh")
            .args([
                "-c",
                "printf 'recovering: 1\\n'; : > \"$1\"; read -r _; printf 'ready\\n'",
                "fixture",
            ])
            .arg(&announced)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let mut release = child.stdin.take().unwrap();
        let hang_guard = Instant::now() + Duration::from_secs(60);
        while !announced.exists() {
            assert!(
                Instant::now() < hang_guard,
                "fixture never announced recovery"
            );
            thread::sleep(Duration::from_millis(5));
        }
        // Start the clock before the releaser so a descheduled test thread
        // cannot shorten the measured interval below the release delay.
        let started = Instant::now();
        let releaser = thread::spawn(move || {
            thread::sleep(window * 2);
            release.write_all(b"\n").unwrap();
        });
        let result = read_ui_launch_handshake(&mut stdout, window);
        assert!(
            started.elapsed() > window,
            "ready arrived inside the base window"
        );
        releaser.join().unwrap();
        child.wait().unwrap();
        result.unwrap();
    }

    #[test]
    fn ui_launch_recovery_inventory_is_bounded_and_announced_once() {
        assert_eq!(
            parse_ui_recovery_progress(b"recovering: 5120").unwrap(),
            Some(5120)
        );
        assert_eq!(parse_ui_recovery_progress(b"ready").unwrap(), None);
        for invalid in ["recovering: 5121", "recovering: -1", "recovering: unknown"] {
            assert_eq!(
                parse_ui_recovery_progress(invalid.as_bytes())
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidData
            );
        }
        for (response, valid) in [
            ("recovering: 0\\nready\\n", true),
            ("recovering: 0\\nrecovering: 0\\nready\\n", false),
        ] {
            let mut child = Command::new("printf")
                .arg(response)
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut stdout = child.stdout.take().unwrap();
            // A hang guard: each response is complete before EOF, so only
            // its content decides the result.
            let result = read_ui_launch_handshake(&mut stdout, Duration::from_secs(60));
            child.wait().unwrap();
            assert_eq!(result.is_ok(), valid);
        }
    }

    #[test]
    fn ui_launch_recovery_keeps_the_pipe_for_a_late_acknowledgement() {
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("late-ready-written");
        let mut child = Command::new("sh")
            .args(["-c", "printf 'recovering: 1\\nerror: recovery-incomplete: still reconnecting\\n'; sleep 0.1; printf 'ready\\n' || exit 44; printf usable > \"$1\"", "fixture"])
            .arg(&marker)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout = child.stdout.take().unwrap();
        // Hang guards: the incomplete-recovery line ends the read, and the
        // late acknowledgement follows it on its own.
        let result = read_ui_launch_handshake(&mut stdout, Duration::from_secs(60));
        assert!(
            result
                .as_ref()
                .unwrap_err()
                .to_string()
                .starts_with(UI_LAUNCH_RECOVERY_INCOMPLETE_PREFIX)
        );
        finish_ui_launch(child, result, Some(stdout)).unwrap_err();
        let deadline = Instant::now() + Duration::from_secs(60);
        while !marker.is_file() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            marker.is_file(),
            "the late final receipt must retain a reader"
        );
    }

    #[test]
    fn incomplete_pane_recovery_keeps_the_window_alive() {
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("window-still-usable");
        let child = Command::new("sh")
            .args(["-c", "sleep 0.1; printf usable > \"$1\"", "fixture"])
            .arg(&marker)
            .spawn()
            .unwrap();
        let error = finish_ui_launch(
            child,
            Err(io::Error::other(format!(
                "{UI_LAUNCH_RECOVERY_INCOMPLETE_PREFIX}one pane unavailable"
            ))),
            None,
        )
        .unwrap_err();
        assert!(error.to_string().contains("one pane unavailable"));
        let deadline = Instant::now() + Duration::from_secs(5);
        while !marker.is_file() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            marker.is_file(),
            "the recovery window must survive the launcher's error"
        );

        let failed_marker = directory.path().join("initialization-failed");
        let child = Command::new("sh")
            .args(["-c", "sleep 0.1; printf invalid > \"$1\"", "fixture"])
            .arg(&failed_marker)
            .spawn()
            .unwrap();
        finish_ui_launch(child, Err(io::Error::other("initialization failed")), None).unwrap_err();
        thread::sleep(Duration::from_millis(200));
        assert!(
            !failed_marker.exists(),
            "ordinary failed initialization still terminates its child"
        );
    }

    #[test]
    fn ui_launch_handshake_surfaces_child_startup_errors() {
        parse_ui_launch_handshake(UI_LAUNCH_READY.as_bytes()).unwrap();

        let error = parse_ui_launch_handshake(
            format!("{UI_LAUNCH_ERROR_PREFIX}upgrade the peer package").as_bytes(),
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "upgrade the peer package");
        assert_eq!(
            parse_ui_launch_handshake(b"unknown").unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        let already_running = parse_ui_launch_handshake(
            format!(
                "{UI_LAUNCH_ERROR_PREFIX}{}",
                instance::ApplicationLeaseError::AlreadyRunning
            )
            .as_bytes(),
        )
        .unwrap_err();
        assert!(handshake_reports_already_running(&already_running));
    }

    /// A launch recipe carrying a credential in its environment.
    fn credential_recipe(program: &str) -> crate::model::LaunchRecipe {
        crate::model::LaunchRecipe {
            program: program.into(),
            arguments: vec!["--model".into(), "haiku".into()],
            working_directory: "/repo".into(),
            environment: [("PROVIDER_TOKEN".into(), "ENVIRONMENT_SECRET_VALUE".into())].into(),
            unset_environment: ["CLAUDE_CONFIG_DIR".into()].into(),
        }
    }

    /// An open agent whose chat, its terminal and its console each carry a
    /// recipe with a credential, as the daemon's replies hold them.
    pub(super) fn agent_with_credentials() -> crate::agent_execution::Agent {
        use crate::model::{TerminalContinuity, TerminalId, TerminalSession};
        let terminal = |program: &str| TerminalSession {
            id: TerminalId::new(),
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            launch: credential_recipe(program),
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::RelaunchAvailable {
                recipe: credential_recipe(program),
                last_exit: None,
            },
        };
        let mut agent =
            crate::agent_execution::Agent::fixture_placed_in(crate::model::ChannelId::new());
        agent.session = Some(crate::agent_execution::HostedSession::Chat(
            crate::chat::Session {
                id: TerminalId::new(),
                launch: crate::chat::Launch {
                    provider: crate::agent::Provider::Claude,
                    recipe: credential_recipe("claude"),
                    session_id: None,
                    draft_model: None,
                },
                proof: None,
                terminal: Some(Box::new(terminal("claude"))),
                owned_codex_listener: None,
                native_continuity: Default::default(),
            },
        ));
        agent.console = Some(terminal("cagents"));
        agent
    }

    #[test]
    fn json_output_names_no_launch_environment_values() {
        let agent = agent_with_credentials();
        let mut data = serde_json::json!({
            "agent": agent,
            "agents": [{"agent": agent, "state": "Running"}],
        });
        assert!(data.to_string().contains("ENVIRONMENT_SECRET_VALUE"));
        super::withhold_launch_environments(&mut data);
        let printed = data.to_string();
        assert!(!printed.contains("ENVIRONMENT_SECRET_VALUE"), "{printed}");
        assert!(!printed.contains("\"environment\""), "{printed}");
        // Everything else about each launch is still stated.
        assert!(printed.contains("CLAUDE_CONFIG_DIR"), "{printed}");
        let chat = &data["agent"]["session"]["Chat"];
        assert_eq!(chat["launch"]["recipe"]["program"], "claude");
        assert_eq!(chat["terminal"]["launch"]["arguments"][1], "haiku");
        assert_eq!(
            data["agents"][0]["agent"]["console"]["launch"]["program"],
            "cagents"
        );
    }

    /// The filter recognizes a recipe by the fields `LaunchRecipe`
    /// serializes, so a renamed field must be renamed there too.
    #[test]
    fn launch_recipe_fields_identify_a_serialized_recipe() {
        let recipe = serde_json::to_value(credential_recipe("claude")).unwrap();
        let mut fields = recipe.as_object().unwrap().keys().collect::<Vec<_>>();
        fields.retain(|field| *field != "unset_environment");
        fields.sort_unstable();
        let mut expected = super::LAUNCH_RECIPE_FIELDS.to_vec();
        expected.sort_unstable();
        assert_eq!(fields, expected.iter().collect::<Vec<_>>());
    }
}
