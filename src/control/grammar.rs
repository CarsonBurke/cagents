//! The command line syntax and argument validation, shared with transcript parsing.
use crate::instance;
use std::{ffi::OsString, path::PathBuf};

use clap::{Parser, Subcommand, error::ErrorKind as ClapErrorKind};

pub mod accounts;
pub mod agents;
pub mod automations;
pub mod boot;
pub mod candidates;
pub mod chat;
pub mod commands;
pub mod compact;
pub mod devices;
pub mod gh;
mod handle;
pub mod linear;
pub mod messages;
pub mod mobile_notify;
pub mod models;
pub mod providers;
pub mod resume;
pub mod sessions;
mod tips;
pub mod transcript;
pub mod usage;
pub mod work;

pub use accounts::{AccountCommand, DefaultChoice};
pub use agents::AgentCommand;
pub use automations::AutomationCommand;
pub use boot::BootCommand;
pub use candidates::CandidateCommand;
pub use chat::ChatCommand;
pub use commands::CommandCommand;
pub use gh::GhCommand;
pub use handle::{Handle, starts_an_id};
pub use linear::LinearCommand;
pub use messages::{AskArgs, InboxArgs, ReplyArgs, SendArgs, SendCommandArgs};
pub use models::ModelsArgs;
pub use providers::ProviderCommand;
pub use resume::ResumeArgs;
pub use sessions::SessionsArgs;
pub use transcript::TranscriptArgs;
pub use usage::UsageArgs;
pub use work::{
    WorkCommand, WorkCommentsCommand, WorkListArgs, WorkSetupCommand, WorkStewardCommand,
};

use crate::model::{ChannelId, TerminalId};

/// Whether a command's text, file or definition argument names standard
/// input: a lone `-`, wherever a command reads one.
pub fn standard_input(word: impl AsRef<std::ffi::OsStr>) -> bool {
    word.as_ref() == "-"
}
const MAX_WAIT_SECONDS: f64 = 24.0 * 60.0 * 60.0;

/// The rows a listing's text shows unless `--limit` says otherwise, as
/// [`LIMIT_HELP`] says.
pub const DEFAULT_ROWS: usize = 20;

/// Help shared by listings whose text shows a page of rows.
pub const LIMIT_HELP: &str = "Show at most this many, or 0 for all [default: 20]";

/// The page a paged listing reads under `--json` unless given `--limit`:
/// more than [`DEFAULT_ROWS`], since a script rather than a reader takes it.
pub const JSON_PAGE: usize = 50;

/// Help shared by listings the daemon or a service reads a page at a time,
/// as [`DEFAULT_ROWS`] and [`JSON_PAGE`] say.
pub const PAGE_HELP: &str = "Maximum page size, 1 through 100 [default: 20, or 50 with --json]";

/// Help shared by listings that support projecting fields.
pub const FIELDS_HELP: &str =
    "Print only these comma-separated fields of each row as JSON; implies --json";

// The `cagents` command line. Its commands are deferred: parse it with
// `Cli::parse_arguments`, which shows each command's whole help, and read it
// whole through `Cli::grammar`. (Not a doc comment: it would be its help.)
#[derive(Debug, Parser)]
#[command(
    name = "cagents",
    version = crate::version(),
    about = "Manage cagents agents, chats, commands, bots, projects, channels, terminals, messaging, Linear and accounts",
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
    /// Connect to a running background service without starting one (also
    /// CAGENTS_NO_START=1).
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
/// value given to one still reaches [`GlobalOptions`]. Shell completions
/// exclude hidden commands and options via `public_grammar()`, which strips
/// these hidden copies so clap propagates the visible root globals there.
fn quiet_global_options(command: clap::Command) -> clap::Command {
    use clap::Args;
    let options = GlobalOptions::augment_args(clap::Command::new("cagents"));
    let hidden = options
        .get_arguments()
        .map(|argument| argument.clone().hide(true));
    command.args(hidden)
}

/// Gives each `help` subcommand that building `command` generated the whole
/// tree of the commands beside it, as clap does for a grammar that defers
/// nothing. A deferred command is built after its parent's `help`, which
/// then copies only the names of the commands it explains, not theirs.
///
/// The copies are what clap's own are: name, summary and visibility, with no
/// help or version options of their own.
fn explain_whole_tree(command: clap::Command) -> clap::Command {
    fn explained(command: &clap::Command) -> impl Iterator<Item = &clap::Command> {
        command
            .get_subcommands()
            .filter(|subcommand| subcommand.get_name() != "help")
    }
    fn copy(command: &clap::Command, parent: &str) -> clap::Command {
        let bin_name = format!("{parent} {}", command.get_name());
        let mut copy = clap::Command::new(command.get_name().to_owned())
            .hide(command.is_hide_set())
            .disable_help_flag(true)
            .disable_version_flag(true)
            .disable_help_subcommand(true)
            .subcommands(explained(command).map(|child| copy(child, &bin_name)))
            .bin_name(bin_name);
        if let Some(about) = command.get_about() {
            copy = copy.about(about.clone());
        }
        copy
    }
    let Some(help) = command.find_subcommand("help") else {
        return command;
    };
    let help = help.get_bin_name().unwrap_or(help.get_name()).to_owned();
    // What `help` lacks under each command it names: that command's own.
    let missing = explained(&command)
        .map(|sibling| {
            let parent = format!("{help} {}", sibling.get_name());
            let children = explained(sibling)
                .map(|child| copy(child, &parent))
                .collect::<Vec<_>>();
            (sibling.get_name().to_owned(), children)
        })
        .collect::<Vec<_>>();
    command
        .mut_subcommands(|subcommand| {
            if subcommand.get_name() == "help" {
                subcommand
            } else {
                explain_whole_tree(subcommand)
            }
        })
        .mut_subcommand("help", |help| {
            missing.into_iter().fold(help, |help, (name, children)| {
                help.mut_subcommand(name, |shallow| shallow.subcommands(children))
            })
        })
}

/// Ends `command`'s help, and its subcommands', with [`GLOBAL_OPTIONS_NOTE`].
/// It runs on a built grammar, whose deferred commands exist, and leaves out
/// the `help` subcommands clap generates while building.
fn note_global_options(command: clap::Command) -> clap::Command {
    if command.get_name() == "help" {
        return command;
    }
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
    pub fn selects_fields(&self) -> bool {
        match self {
            Self::Sessions(arguments) => arguments.selects_fields(),
            Self::Whoami(fields) => fields.selected(),
            Self::Transcript(arguments) => arguments.selects_fields(),
            Self::Agent {
                command: AgentCommand::List { fields, .. },
            } => !fields.is_empty(),
            Self::Models(arguments) => arguments.selects_fields(),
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
    /// Parses a command line as `cagents` does, then refuses what the
    /// grammar alone cannot ([`Cli::validated`]).
    ///
    /// The grammar defers each command's arguments and subcommands until a
    /// parse reaches it, so a command builds only the part of the grammar it
    /// names rather than all of it. Help is rendered from [`Cli::help_command`]
    /// instead, the whole grammar with each subcommand's note.
    pub fn parse_arguments<I, T>(arguments: I) -> Result<Self, clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<OsString> + Clone,
    {
        use clap::{CommandFactory, FromArgMatches};
        let arguments = arguments.into_iter().map(Into::into).collect::<Vec<_>>();
        let mut matches = match Self::command().try_get_matches_from(&arguments) {
            Ok(matches) => matches,
            Err(error)
                if matches!(
                    error.kind(),
                    ClapErrorKind::DisplayHelp
                        | ClapErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
                ) =>
            {
                Self::help_command().try_get_matches_from(&arguments)?
            }
            Err(error) => return Err(tips::with_tip(error, &Self::grammar(), &arguments)),
        };
        Self::from_arg_matches_mut(&mut matches)
            .map_err(|error| error.format(&mut Self::command()))
            .and_then(Self::validated)
    }

    /// The whole grammar, built, as `cagents --help` and every subcommand's
    /// help show it: each subcommand's help ends with
    /// [`GLOBAL_OPTIONS_NOTE`].
    pub fn help_command() -> clap::Command {
        Self::grammar().mut_subcommands(note_global_options)
    }

    /// The whole grammar, built, with every command and argument a parse can
    /// reach, including hidden ones. Shell completions derive the public tree
    /// from this via `public_grammar()`, excluding hidden commands and options.
    pub fn grammar() -> clap::Command {
        use clap::CommandFactory;
        let mut command = Self::command();
        command.build();
        explain_whole_tree(command)
    }

    /// What the grammar alone cannot refuse. `work`'s list options sit beside
    /// its subcommands so `cagents work` lists, but mean nothing to one.
    /// Clap's own conflict would also refuse the global options there.
    pub fn validated(self) -> Result<Self, clap::Error> {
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
#[command(defer = true)]
pub enum TopCommand {
    // Help lists them in this order: what a person starts with, agents and what
    // they do, then accounts, connections and upkeep.
    /// Open cagents, or show the window that is already open.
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
    /// Manage the projects every window shares.
    #[command(alias = "projects")]
    Project {
        #[command(subcommand)]
        command: ProjectCommand,
    },
    /// Manage the channels every window shares.
    #[command(alias = "channels")]
    Channel {
        #[command(subcommand)]
        command: ChannelCommand,
    },
    /// List live chats and agents in terminals in this project, or your
    /// channel's with --channel.
    #[command(
        visible_alias = "ls",
        aliases = ["list", "session", "ps"],
        after_help = "Shows at most 20, one line each: those that need attention first, then the most recently active, and counts the rest. --limit 0 shows them all. Use --fields id,context to see context tokens, the compaction budget and the fraction used."
    )]
    Sessions(SessionsArgs),
    /// Show this chat or terminal and the ones related to it.
    #[command(after_help = "Lists its parent and agents, and peers in its channel or worktree.")]
    Whoami(sessions::FieldsArgs),
    /// Read a chat, newest last.
    #[command(
        visible_alias = "history",
        after_help = "Shows its messages, tool calls and compactions."
    )]
    Transcript(TranscriptArgs),
    /// Start, message, inspect, wait for, and close provider agents.
    #[command(alias = "agents")]
    Agent {
        #[command(subcommand)]
        command: AgentCommand,
    },
    /// List available models across providers and accounts.
    #[command(
        alias = "model",
        after_help = "Reads what the background service last observed from each provider without spending usage; pass --refresh to ask the installed CLIs. `cagents agent spawn --model` accepts any listed ID, <provider>/<id>, or short family name such as `neon` or `astra`."
    )]
    Models(ModelsArgs),
    /// Message another agent.
    #[command(
        aliases = ["message", "tell"],
        after_help = "A chat whose agent can take messages while it works gets the message during its turn. Other chats get it once they are idle. An agent in a terminal may have to read it with `cagents inbox`."
    )]
    Send(SendCommandArgs),
    /// Message another agent and wait for its reply.
    Ask(AskArgs),
    /// Answer a message you received.
    Reply(ReplyArgs),
    /// Read the messages left for you.
    Inbox(InboxArgs),
    /// Reopen chats whose agent stopped.
    #[command(
        after_help = "With no SESSION or scope, or with --list, lists what can be resumed and why each stopped, without resuming anything. Each resumes as its pane's Resume would in the app: the exact saved chat, in its original directory and on its original account. It then waits idle for its next message. With --device, resumes that computer's chats, as after a reboot with no one logged in."
    )]
    Resume(ResumeArgs),
    /// Compact one or more live chats.
    #[command(
        after_help = "A busy chat compacts after its turn and any queued follow-ups. Submitted means the background service handed off the command. Use --wait to report provider-confirmed outcomes. A wait timeout leaves requests queued or running."
    )]
    Compact(compact::CompactArgs),
    /// See who holds a pull request; list, pin, comment on, merge or remove this project's worktrees and branches in progress.
    #[command(
        after_help = "`cagents work show 123` says how pull request 123 stands and which chat holds it. Alone, `cagents work` lists this project's cards, newest activity first, and takes the list options above."
    )]
    Work {
        #[command(subcommand)]
        command: Option<WorkCommand>,
        #[command(flatten)]
        list: WorkListArgs,
    },
    /// File and review candidates for pull requests.
    #[command(alias = "candidate")]
    Candidates {
        #[command(subcommand)]
        command: CandidateCommand,
    },
    /// Manage bots: what starts each, what it runs, and its history.
    #[command(
        name = "bot",
        alias = "bots",
        alias = "automation",
        alias = "automations"
    )]
    Automation {
        #[command(subcommand)]
        command: AutomationCommand,
    },
    /// Save reusable agent actions and run them on demand.
    #[command(
        alias = "commands",
        after_help = "Use commands only when the user asks you to."
    )]
    Command {
        #[command(subcommand)]
        command: CommandCommand,
    },
    /// Manage terminals the background service runs.
    #[command(alias = "terminals")]
    Terminal {
        #[command(subcommand)]
        command: TerminalCommand,
    },
    /// List, name, arrange and open the panes every window shares.
    #[command(
        alias = "panes",
        after_help = "From an agent a name is the agent's: it shows unless the person names the pane, and never replaces the person's name. Clearing it shows the pane's automatic title, unless the person has named it. From the person's own shell, name the pane, or the chat it shows, with --pane; `cagents pane list` lists them."
    )]
    Pane {
        #[command(subcommand)]
        command: PaneCommand,
    },
    /// Open, list and close browser panes beside an agent's pane.
    #[command(
        alias = "browsers",
        after_help = "An agent no sandbox confines opens panes beside its own; each lineage has at most 8 open, and agents 24 together. The person can take a pane over, and its agent's closing leaves it with them."
    )]
    Browser {
        #[command(subcommand)]
        command: BrowserCommand,
    },
    /// Show pages you made, such as a report, in this chat.
    #[command(
        alias = "artifacts",
        after_help = "The person sees each page as a card in the chat, and opens it in a browser. A page suits numbers, comparisons, charts and before/after results; Markdown suits prose, lists and small tables."
    )]
    Artifact {
        #[command(subcommand)]
        command: ArtifactCommand,
    },
    /// See each account’s plan and remaining usage, and the calling agent’s context.
    #[command(alias = "accounts")]
    Account {
        #[command(subcommand)]
        command: AccountCommand,
    },
    /// Show what agents used, by project or by model.
    #[command(
        after_help = "Counts every chat, agent in a terminal and helper this computer has records of, open or not, also those run outside cagents. A share weighs each response by what its tokens cost at API prices, so agents and models can be compared. Costs a provider reported are apart from those estimated from API prices, which a subscription isn't charged. A turn of an open Claude chat is counted once it ends. What has no figures is listed below the table. For what is left of each account's limits, use `cagents account list`."
    )]
    Usage(UsageArgs),
    /// Inspect and update the provider CLIs the background service uses.
    #[command(alias = "providers")]
    Provider {
        #[command(subcommand)]
        command: ProviderCommand,
    },
    /// Read and update Linear tickets, or link a ticket to this Git worktree.
    Linear(LinearCommand),
    /// Read GitHub status through a shared local cache.
    Gh {
        #[command(subcommand)]
        command: GhCommand,
    },
    /// Link this computer to saved devices and choose whether agents here may use them.
    #[command(alias = "devices")]
    Device {
        #[command(subcommand)]
        command: devices::DeviceCommand,
    },
    /// Manage paired phones and optional phone notifications.
    Mobile {
        #[command(subcommand)]
        command: mobile_notify::MobileCommand,
    },
    /// Inspect native resident capacity and explicitly release completed handles.
    Chat {
        #[command(subcommand)]
        command: ChatCommand,
    },
    /// Update cagents to its newest release.
    #[command(
        after_help = "Your chats, agents and terminals carry on. Windows close and open again. If the new version doesn't start, the one you have comes back."
    )]
    Update {
        /// Update to this release instead of the newest.
        version: Option<String>,
        /// Go back to the version you had before.
        #[arg(long, conflicts_with = "version")]
        back: bool,
    },
    /// Manage the background service, which keeps chats and terminals running.
    Daemon {
        #[command(subcommand)]
        command: DaemonCommand,
    },
    /// Read bounded private diagnostics without starting services.
    Diagnostics,
    /// Generate a shell completion script without contacting services.
    Completions {
        /// Shell whose completion script should be generated.
        #[arg(value_enum)]
        shell: clap_complete::Shell,
    },
    /// Run the detached updater started by an explicit application Update action.
    #[command(hide = true)]
    UpdateWorker {
        #[arg(help = "Detached update job ID.")]
        job_id: String,
    },
    /// Finish an update begun by an older version, whose updater waits for the
    /// installer that runs this.
    #[cfg(target_os = "linux")]
    #[command(hide = true)]
    TakeOverUpdate {
        #[arg(help = "Detached update job ID.")]
        job_id: String,
    },
    /// Go on with this version where a package manager put it over a running
    /// one.
    #[cfg(target_os = "linux")]
    #[command(hide = true)]
    FinishPackageUpgrade,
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
    /// Answer another computer's questions about updating cagents here, one
    /// JSON object per line (used by SSH).
    #[command(hide = true)]
    Network,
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
#[command(defer = true)]
pub enum DaemonCommand {
    /// Forward a framed daemon connection over stdin/stdout (used by SSH).
    #[command(hide = true)]
    Bridge {
        /// Serve the stable mobile API instead, as JSON lines (docs/mobile-api.md).
        #[arg(long, conflicts_with = "pair")]
        mobile: bool,
        /// The phone this serves, by its key's fingerprint, for which the
        /// daemon has what the person allowed. Pairing writes it into the
        /// phone's forced command (docs/mobile-api.md).
        // Clap takes a requirement that conflicts with a given flag as met,
        // so the other modes are refused outright.
        #[arg(
            long,
            value_name = "FINGERPRINT",
            requires = "mobile",
            conflicts_with_all = ["start_work", "pair", "multiplex"]
        )]
        phone: Option<String>,
        /// Serve a phone whose line doesn't name it, and let it start work
        /// if the person allowed that: new channels, worktrees and agents.
        #[arg(long, requires = "mobile", conflicts_with_all = ["pair", "multiplex"])]
        start_work: bool,
        /// Take one phone's pairing request for the pairing in this directory:
        /// the forced command of a one-time pairing key (docs/mobile-api.md).
        #[arg(long, value_name = "DIRECTORY")]
        pair: Option<PathBuf>,
        /// Carry every daemon connection of the computer that started this
        /// over this one session, in cagents' own frames.
        #[arg(long, conflicts_with_all = ["mobile", "pair"])]
        multiplex: bool,
        /// Go on with a session that another version of cagents served, which
        /// this descriptor tells of.
        #[arg(long, hide = true, value_name = "DESCRIPTOR", requires = "multiplex", value_parser = clap::value_parser!(i32).range(2..))]
        carry: Option<i32>,
    },
    /// Start the background service if it is not already running.
    #[cfg_attr(
        target_os = "linux",
        command(after_help = crate::install_guard::INSTALL_CANDIDATE_DAEMON_HELP)
    )]
    Start,
    /// Start the background service when this computer boots, before anyone logs in.
    #[command(
        after_help = "Installs a systemd user unit that runs `cagents daemon start` at boot, beside the graphical-login autostart; whichever runs first starts the background service. The user manager starts at boot only with lingering on (`loginctl enable-linger`), which `status` reports."
    )]
    Boot {
        #[command(subcommand)]
        command: BootCommand,
    },
    /// Report whether the background service is running.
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
    /// Ask in the terminal whether to set an interrupted update aside, for an
    /// installer that hasn't changed anything yet.
    #[command(hide = true)]
    SettleInterruptedUpdate {
        /// The installation to replace.
        #[arg(long)]
        prefix: PathBuf,
        /// Set it aside without asking, also if this version would finish it
        /// itself. Ending the background service that still holds it after a
        /// restart of the computer is asked about all the same.
        #[arg(long)]
        yes: bool,
        /// After a restart of this computer, go on past programs that may be
        /// agents in a chat and past a check for them that failed, but never
        /// past an agent known to be in one.
        #[arg(long, requires = "yes")]
        ignore_running_agents: bool,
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
        /// Wait for active native turns to finish instead of interrupting
        /// them. By default they stop and resume after the update; new turns
        /// are held either way and start once it is installed.
        #[arg(long)]
        wait_for_idle: bool,
        /// Interrupt active native turns and their background subagents; the
        /// turns resume after the update. This is the default.
        #[arg(long, hide = true, conflicts_with = "wait_for_idle")]
        interrupt: bool,
        /// Require the signed release approved by the computer controlling this Mac.
        #[arg(long, value_name = "SHA256", requires_all = ["version", "require_protocol"])]
        require_release: Option<String>,
        /// Require this background service protocol in the signed release and the downloaded Mac build.
        #[arg(long, value_name = "PROTOCOL", requires = "require_release")]
        require_protocol: Option<u16>,
    },
    /// Stop the background service.
    #[command(
        after_help = "Waits up to 30 seconds for the background service to exit. Without a value, --confirm prompts on the terminal. \
            A service unit or script has no terminal, so it may pass a capability from \
            `daemon preflight` instead, the same counted authority \
            `cagents-ui --confirm-daemon-stop` uses."
    )]
    Stop {
        #[arg(long, conflicts_with = "confirm")]
        #[arg(help = "Refuse to stop while chats or terminals are open.")]
        require_empty: bool,
        #[arg(long, conflicts_with = "confirm", value_name = "N")]
        #[arg(
            help = "Refuse to stop if the open chats and terminals changed since this inventory generation."
        )]
        expected_generation: Option<u64>,
        /// Confirm ending the counted chats and terminals, as described below.
        #[arg(long, value_name = "CAPABILITY_JSON", num_args = 0..=1)]
        confirm: Option<Option<String>>,
        /// Return when shutdown is accepted, before the background service has exited.
        #[arg(long)]
        no_wait: bool,
    },
    /// Stop the background service and start it again, even when it doesn't answer.
    #[command(
        after_help = "Says what closes and asks first. The service gets five seconds to exit before that same process is killed. \
            A script passes the `daemon` that --check names to --confirm; one that changed since is left alone."
    )]
    Restart {
        /// Report what a restart would stop, and change nothing.
        #[arg(long, conflicts_with = "confirm")]
        check: bool,
        /// Restart the service --check named, without asking.
        #[arg(long, value_name = "DAEMON")]
        confirm: Option<String>,
    },
    /// Print a short-lived shutdown capability for `daemon stop --confirm`.
    Preflight,
    /// Save resumable chats and terminals and stop for a full application upgrade.
    PrepareUpgrade {
        /// Restart chats and terminals, stopping their turns and background subagents.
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
    /// Set an interrupted update aside, so that cagents starts without it.
    ///
    /// Its checkpoint is archived, and opening a chat continues it. Changes nothing
    /// while it finds an agent in a chat that the next service can't take over, and
    /// names it.
    AbandonUpgrade {
        /// Confirm that the update's chats and terminals aren't reopened for you.
        #[arg(long)]
        yes: bool,
        /// Go on while agents from before are still running. Two agents can then
        /// work in one chat.
        #[arg(long)]
        ignore_running_agents: bool,
    },
    /// Print this executable's wire protocol version.
    #[command(after_help = "Contacts no background service.")]
    ProtocolVersion,
    /// Print this installation's latest update and how it is going, for the
    /// computer that started it.
    #[command(hide = true)]
    LatestUpdate,
    /// Print the schema of the shared-model store on disk.
    #[command(
        after_help = "Prints nothing if there is no store. Refuses while a background service runs."
    )]
    StoreSchema,
    /// Convert the shared-model store back to an older schema.
    #[command(
        after_help = "Lets an older release's background service open it. Refuses while a background service runs."
    )]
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
#[command(defer = true)]
pub enum TerminalCommand {
    /// List running terminals with their observed state and title.
    #[command(alias = "ls")]
    List {
        /// Include retained terminals that are not running.
        #[arg(long, conflicts_with = "exited")]
        all: bool,
        /// Show only terminals with a recorded process exit.
        #[arg(long)]
        exited: bool,
        #[arg(long, value_name = "N", help = LIMIT_HELP)]
        limit: Option<usize>,
    },
    /// Read one terminal's full descriptor, including launch and recovery details.
    Show {
        /// The terminal's ID, or at least four characters of it.
        terminal_id: Handle<TerminalId>,
    },
    /// Spawn a terminal with an optional argv-based command.
    #[command(aliases = ["start", "create", "new"])]
    Spawn {
        /// Working directory for the terminal (defaults to the current directory).
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// Program and arguments after `--`. Omit to launch the user's standard shell.
        #[arg(last = true, num_args = 1.., value_name = "COMMAND")]
        argv: Vec<String>,
    },
    /// Type text into a terminal. Only --enter, or a line break in the text,
    /// submits it.
    Write {
        #[arg(help = "The terminal's ID, or at least four characters of it.")]
        terminal_id: Handle<TerminalId>,
        #[arg(
            required_unless_present_any = ["file", "enter"],
            help = "The text; pass `--` before text beginning with `-`, or a lone `-` to read standard input."
        )]
        text: Option<String>,
        /// Read the text from this file, or from standard input for `-`.
        #[arg(long, value_name = "FILE", conflicts_with = "text")]
        file: Option<PathBuf>,
        /// Press Enter after the text, or alone without any.
        #[arg(long)]
        enter: bool,
    },
    /// Explicitly terminate a terminal.
    Close {
        /// The terminal's ID, or at least four characters of it.
        terminal_id: Handle<TerminalId>,
    },
    /// Read a current immutable terminal snapshot.
    #[command(alias = "read")]
    Snapshot {
        /// The terminal's ID, or at least four characters of it.
        terminal_id: Handle<TerminalId>,
    },
    /// Wait until a current terminal snapshot contains text.
    Wait {
        #[arg(help = "The terminal's ID, or at least four characters of it.")]
        terminal_id: Handle<TerminalId>,
        #[arg(long)]
        #[arg(help = "Text that must appear in the terminal snapshot.")]
        text: String,
        /// Maximum time to wait, in seconds.
        #[arg(long, default_value_t = 30.0, value_parser = parse_positive_seconds)]
        timeout: f64,
    },
}

#[derive(Debug, Subcommand)]
#[command(defer = true)]
pub enum ProjectCommand {
    /// Open a project in every window's sidebar, with or without a window
    /// running.
    Open {
        /// A folder or path inside a Git repository (defaults to the current directory).
        path: Option<PathBuf>,
    },
    /// List shared projects in the order the sidebar shows them.
    #[command(alias = "ls")]
    List,
    /// Move a project in every window's sidebar: before or after another
    /// open project, or to the top or bottom. A person's later drag replaces
    /// it.
    #[command(group(clap::ArgGroup::new("place").required(true).args(["before", "after", "first", "last"])))]
    Order {
        /// A folder or path inside the project, or a key `project list`
        /// prints.
        path: PathBuf,
        /// Put it just above this project, named the same ways.
        #[arg(long, value_name = "PROJECT")]
        before: Option<PathBuf>,
        /// Put it just below this project, named the same ways.
        #[arg(long, value_name = "PROJECT")]
        after: Option<PathBuf>,
        /// Put it at the top of the sidebar.
        #[arg(long)]
        first: bool,
        /// Put it at the bottom of the sidebar.
        #[arg(long)]
        last: bool,
    },
    /// Close a project: stop its chats and terminals, and delete every channel
    /// in it.
    Close {
        /// A folder or path inside a Git repository, or a key `project list`
        /// prints, which still names a project whose folder was removed
        /// (defaults to the current directory).
        path: Option<PathBuf>,
        /// Confirm deleting the channels the project still holds and stopping
        /// what still runs in it. Closing a project takes its channels with it
        /// in every window, and a shell has no sidebar to see them in first.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Debug, Subcommand)]
#[command(defer = true)]
pub enum ChannelCommand {
    /// Move a live pane, chat or agent into another channel of any
    /// open project, or into a new channel made for it. The pane keeps
    /// working in its own folder; only where it is shown changes. From a
    /// cagents terminal, with no pane named, this moves that terminal's own
    /// pane.
    #[command(group(clap::ArgGroup::new("destination").required(true).args(["to", "new"])))]
    Move {
        /// Pane ID or unique prefix, session or agent ID or unique prefix, or
        /// unique agent name. A cagents terminal leaves it out to move its own
        /// pane.
        target: Option<String>,
        /// Destination channel, in any open project: its title, its ID or at
        /// least four characters of that (`channel list` shows them).
        #[arg(long)]
        to: Option<Handle<ChannelId>>,
        /// Make a channel with this title and move the pane into it: in the
        /// project the pane is shown in, or the one `--project` names.
        #[arg(long, value_name = "TITLE")]
        new: Option<String>,
        /// Open project, or folder in one, to make the `--new` channel in.
        #[arg(long, alias = "repository", conflicts_with = "to", value_name = "PATH")]
        project: Option<PathBuf>,
    },
    /// Create a channel in a project, with or without a window running.
    #[command(aliases = ["create", "new"])]
    Spawn {
        /// Folder or Git repository the channel belongs to (defaults to the
        /// current directory).
        #[arg(long)]
        repository: Option<PathBuf>,
        /// Channel title. Empty - the default - leaves the channel awaiting its
        /// chat's first title, exactly as one created in a window does.
        #[arg(long, default_value = "")]
        title: String,
        /// Worktree of the project the channel works in, where its new panes
        /// start (defaults to the main checkout). The project defaults to
        /// this worktree's.
        #[arg(long)]
        checkout: Option<PathBuf>,
    },
    /// List shared channels, newest first.
    #[command(alias = "ls")]
    List {
        /// Only list channels in this repository, or in the project named by
        /// a key `project list` prints.
        #[arg(long)]
        repository: Option<PathBuf>,
        #[arg(long, value_name = "N", help = LIMIT_HELP)]
        limit: Option<usize>,
    },
    /// Stop a channel's chats and terminals, then delete it in every window.
    /// A session shown in another channel too keeps running.
    Close {
        /// The channel's title, its ID or at least four characters of that.
        channel_id: Handle<ChannelId>,
        /// Confirm stopping what still runs in the channel. Without this, the
        /// close is refused and names it. Idle chats need no confirmation; a
        /// terminal always does, since it can't be opened again.
        #[arg(long)]
        yes: bool,
    },
    /// Move a channel within its project's list in every window's sidebar:
    /// before or after another channel of the project, or to the top or
    /// bottom. From a cagents terminal with no channel named, this moves the
    /// channel that shows that terminal's own pane. A person's later drag
    /// replaces it.
    #[command(group(clap::ArgGroup::new("place").required(true).args(["before", "after", "first", "last"])))]
    Order {
        /// The channel's title, its ID or at least four characters of that
        /// (`channel list` shows them). A cagents terminal leaves it out to
        /// move the channel showing its own pane.
        #[arg(long)]
        channel: Option<Handle<ChannelId>>,
        /// Put it just above this channel, named the same ways.
        #[arg(long, value_name = "CHANNEL")]
        before: Option<Handle<ChannelId>>,
        /// Put it just below this channel, named the same ways.
        #[arg(long, value_name = "CHANNEL")]
        after: Option<Handle<ChannelId>>,
        /// Put it at the top of the project's list.
        #[arg(long)]
        first: bool,
        /// Put it at the bottom of the project's list.
        #[arg(long)]
        last: bool,
    },
    /// Name a channel in every window. From an agent the name is the
    /// agent's: it shows unless the person names the channel, and never
    /// replaces the person's name. From a cagents terminal with no channel
    /// named, this names the channel that shows that terminal's own pane.
    Rename {
        /// The new name. Leave it out with `--clear`.
        #[arg(
            required_unless_present = "clear",
            conflicts_with = "clear",
            value_parser = parse_given_name
        )]
        name: Option<String>,
        /// The channel's title, its ID or at least four characters of that
        /// (`channel list` shows them).
        #[arg(long)]
        channel: Option<Handle<ChannelId>>,
        /// Remove the name you gave. The channel then shows any other name
        /// it was given, or else its automatic title.
        #[arg(long)]
        clear: bool,
        /// With `--clear`, remove the name an agent gave the channel instead
        /// of yours. Only the person can; name the channel with `--channel`.
        #[arg(long, requires_all = ["clear", "channel"])]
        agent_name: bool,
    },
}

#[derive(Debug, Subcommand)]
#[command(defer = true)]
pub enum PaneCommand {
    /// List shared panes across channels and worktrees, in strip order.
    #[command(alias = "ls")]
    List {
        /// Only list panes in this channel, by its title, its ID or at least
        /// four characters of that (`channel list` shows them).
        #[arg(long, conflicts_with = "all")]
        channel: Option<Handle<ChannelId>>,
        /// Include panes in the channels bots keep for themselves as well.
        #[arg(long)]
        all: bool,
        #[arg(long, value_name = "N", help = LIMIT_HELP)]
        limit: Option<usize>,
    },
    /// Name a pane in every window. From a cagents terminal with no pane
    /// named, this names that terminal's own pane.
    Rename {
        /// The new name. Leave it out with `--clear`.
        #[arg(
            required_unless_present = "clear",
            conflicts_with = "clear",
            value_parser = parse_given_name
        )]
        name: Option<String>,
        /// Pane ID or unique prefix, session or agent ID or unique prefix, or
        /// unique agent name. A cagents terminal leaves it out to name its own
        /// pane.
        #[arg(long)]
        pane: Option<String>,
        /// Remove the name you gave. The pane then shows any other name it
        /// was given, or else its automatic title.
        #[arg(long)]
        clear: bool,
        /// With `--clear`, remove the name an agent gave the pane instead of
        /// yours. Only the person can; name the pane with `--pane`.
        #[arg(long, requires_all = ["clear", "pane"])]
        agent_name: bool,
    },
    /// Move a pane within its channel's strip in every window: before or
    /// after another pane there, or to the start or end. From a cagents
    /// terminal with no pane named, this moves that terminal's own pane. A
    /// person's later drag replaces it.
    #[command(group(clap::ArgGroup::new("place").required(true).args(["before", "after", "first", "last"])))]
    Order {
        /// Pane ID or unique prefix, session or agent ID or unique prefix, or
        /// unique agent name. A cagents terminal leaves it out to move its own
        /// pane.
        #[arg(long)]
        pane: Option<String>,
        /// Put it just before this pane, named the same ways.
        #[arg(long, value_name = "PANE")]
        before: Option<String>,
        /// Put it just after this pane, named the same ways.
        #[arg(long, value_name = "PANE")]
        after: Option<String>,
        /// Put it at the start of the strip.
        #[arg(long)]
        first: bool,
        /// Put it at the end of the strip.
        #[arg(long)]
        last: bool,
    },
    /// Set a pane's width in every window, as a share of the strip: `0.5`,
    /// `50%` or `1/2`, from a third to the whole strip. From a cagents
    /// terminal with no pane named, this sizes that terminal's own pane. A
    /// person's later resize replaces it.
    Width {
        /// The share of the strip: `0.5`, `50%` or `1/2`.
        #[arg(value_parser = crate::workspace_model::arrange::parse_width)]
        width: f32,
        /// Pane ID or unique prefix, session or agent ID or unique prefix, or
        /// unique agent name. A cagents terminal leaves it out to size its own
        /// pane.
        #[arg(long)]
        pane: Option<String>,
    },
    /// Open a file in an editor pane right of your own pane, without
    /// focusing it, scrolled to LINE. A file already open in an editor pane
    /// of the channel shows the line there instead.
    #[command(
        after_help = "The file must be in the channel's project: its main checkout or one of its worktrees. An agent whose own pane is in no channel, or in several, opens it in the channel it last belonged to, or else in that of the directory it was started in: a linked worktree's oldest, or the main checkout's only one. Where neither says which, and from the person's own shell outside a cagents terminal, name the channel with --channel; `cagents channel list` lists them."
    )]
    Open {
        /// The file, relative to the current directory, with an optional
        /// line: `src/main.rs`, `src/main.rs:120` or `src/main.rs:120:5`,
        /// whose column is ignored.
        #[arg(value_parser = parse_file_target)]
        target: FileTarget,
        /// Open it in this channel, by title or ID, rather than your own.
        #[arg(long)]
        channel: Option<Handle<ChannelId>>,
    },
}

/// A file and the line `pane open` shows in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileTarget {
    pub path: PathBuf,
    pub line: Option<std::num::NonZeroU32>,
}

/// `PATH`, `PATH:LINE` or `PATH:LINE:COLUMN`, as compilers and searches
/// print a place; the column is dropped. A path that itself ends in a colon
/// and digits is read as the file when it exists.
fn parse_file_target(value: &str) -> Result<FileTarget, String> {
    if value.trim().is_empty() {
        return Err("name a file to open".to_owned());
    }
    let whole = FileTarget {
        path: PathBuf::from(value),
        line: None,
    };
    let number = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    let Some((path, line)) = value.rsplit_once(':') else {
        return Ok(whole);
    };
    if path.is_empty() || !number(line) {
        return Ok(whole);
    }
    if std::path::Path::new(value).exists() {
        return Ok(whole);
    }
    // `PATH:LINE:COLUMN`, unless `PATH:LINE` names a file.
    let (path, line) = match path.rsplit_once(':') {
        Some((file, row))
            if !file.is_empty() && number(row) && !std::path::Path::new(path).exists() =>
        {
            (file, row)
        }
        _ => (path, line),
    };
    let line = line
        .parse::<std::num::NonZeroU32>()
        .map_err(|_| match line.parse::<u32>() {
            Ok(0) => format!("line {line} doesn't exist; lines count from 1"),
            _ => format!("line {line} is too large to be a line of a file"),
        })?;
    Ok(FileTarget {
        path: PathBuf::from(path),
        line: Some(line),
    })
}

#[derive(Debug, Subcommand)]
#[command(defer = true)]
pub enum BrowserCommand {
    /// Open a browser pane right of your own pane and the browser
    /// panes it already opened there, without focusing it. Refused to an
    /// agent a sandbox may confine.
    Open {
        /// An http or https address, a host such as `localhost:3000`, or a
        /// local file such as `./report.html` (defaults to a blank page).
        url: Option<String>,
    },
    /// List the browser panes you control: your own, and those of the
    /// terminals and agents you started. Says who controls each.
    #[command(visible_alias = "ls")]
    List,
    /// Close a browser pane you control or, for an agent with Full approvals,
    /// any pane, by its whole ID. Refused to an agent a sandbox may confine.
    Close {
        /// Browser ID or unique prefix, as `browser list` prints it.
        id: String,
    },
    /// Print a one-use Chrome DevTools Protocol WebSocket URL reaching the
    /// browser panes you control, for a CDP client such as
    /// browser-harness: `BU_CDP_WS=$(cagents browser endpoint) browser-harness`.
    /// The URL admits one connection within a minute; mint a new one for
    /// each run rather than saving it. Refused to an agent a sandbox may
    /// confine.
    Endpoint,
}

#[derive(Debug, Subcommand)]
#[command(defer = true)]
pub enum ArtifactCommand {
    /// Show an HTML page in this chat. The background service keeps a copy,
    /// so later edits to the file don't change what was shown; show it again
    /// to share a new version.
    Show {
        /// A self-contained .html file, at most 1 MiB: keep its styles,
        /// scripts and data inline, since it may be opened without a network.
        #[arg(value_name = "FILE")]
        file: PathBuf,
        /// The card's title [default: the page's <title>, else its file name]
        #[arg(long)]
        title: Option<String>,
    },
    /// Remove a kept page that no chat needs anymore.
    #[command(alias = "rm")]
    Remove {
        /// The full ID printed by artifact show.
        id: uuid::Uuid,
    },
}

/// A pane or channel name: removing one is `--clear`, so a blank name is a
/// mistake rather than a quiet clear.
fn parse_given_name(value: &str) -> Result<String, String> {
    if value.trim().is_empty() {
        return Err("the name is blank; pass --clear to remove the name you gave".to_owned());
    }
    Ok(value.to_owned())
}

/// A `--project` value: a path, made absolute, or the name of an open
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

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;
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

    /// Listings show a plain shell by a short ID, so whatever takes one takes
    /// that.
    #[test]
    fn every_terminal_command_takes_a_short_id() {
        for (verb, rest) in [
            ("show", &[][..]),
            ("write", &["ls"][..]),
            ("close", &[][..]),
            ("snapshot", &[][..]),
            ("wait", &["--text", "ready"][..]),
        ] {
            let cli =
                Cli::try_parse_from(["cagents", "terminal", verb, "9f005968"].iter().chain(rest))
                    .unwrap();
            let TopCommand::Terminal {
                command:
                    TerminalCommand::Show { terminal_id }
                    | TerminalCommand::Write { terminal_id, .. }
                    | TerminalCommand::Close { terminal_id }
                    | TerminalCommand::Snapshot { terminal_id }
                    | TerminalCommand::Wait { terminal_id, .. },
            } = cli.command
            else {
                panic!("{verb} names no terminal");
            };
            assert_eq!(terminal_id, Handle::Named("9f005968".into()), "{verb}");
        }
    }

    /// Every later version is started this way by this one, so it stays.
    #[test]
    fn a_bridge_is_told_which_session_to_go_on_with() {
        let bridge = |arguments: &[&str]| {
            Cli::try_parse_from(["cagents", "daemon", "bridge"].iter().chain(arguments)).map(
                |cli| match cli.command {
                    TopCommand::Daemon {
                        command: DaemonCommand::Bridge { carry, .. },
                    } => carry,
                    _ => panic!("expected a bridge"),
                },
            )
        };
        assert_eq!(bridge(&["--multiplex"]).unwrap(), None);
        assert_eq!(bridge(&["--multiplex", "--carry", "2"]).unwrap(), Some(2));
        for refused in [
            &["--carry", "7"][..],
            &["--multiplex", "--carry", "1"],
            &["--multiplex", "--carry", "-1"],
            &["--multiplex", "--carry"],
        ] {
            assert!(bridge(refused).is_err(), "{refused:?}");
        }
    }

    #[test]
    fn parses_the_browser_commands() {
        let parse = |arguments: &[&str]| match Cli::try_parse_from(
            std::iter::once("cagents").chain(arguments.iter().copied()),
        )
        .unwrap()
        .command
        {
            TopCommand::Browser { command } => command,
            command => panic!("expected a browser command, not {command:?}"),
        };
        assert!(matches!(
            parse(&["browser", "open", "localhost:3000"]),
            BrowserCommand::Open { url: Some(url) } if url == "localhost:3000"
        ));
        assert!(matches!(
            parse(&["browser", "open"]),
            BrowserCommand::Open { url: None }
        ));
        assert!(matches!(parse(&["browser", "list"]), BrowserCommand::List));
        assert!(matches!(parse(&["browser", "ls"]), BrowserCommand::List));
        assert!(matches!(
            parse(&["browser", "close", "3f2a"]),
            BrowserCommand::Close { id } if id == "3f2a"
        ));
        assert!(Cli::try_parse_from(["cagents", "browser", "close"]).is_err());
    }

    #[test]
    fn a_bridge_serves_one_phone_and_starts_work_only_for_a_phone() {
        let parse = |arguments: &[&str]| {
            Cli::try_parse_from(
                ["cagents", "daemon", "bridge"]
                    .into_iter()
                    .chain(arguments.iter().copied()),
            )
            .map(|cli| match cli.command {
                TopCommand::Daemon {
                    command:
                        DaemonCommand::Bridge {
                            mobile, start_work, ..
                        },
                } => (mobile, start_work),
                command => panic!("expected a bridge, not {command:?}"),
            })
        };
        assert_eq!(parse(&["--mobile"]).unwrap(), (true, false));
        assert_eq!(parse(&["--mobile", "--start-work"]).unwrap(), (true, true));
        assert!(parse(&["--start-work"]).is_err());
        assert!(parse(&["--multiplex", "--start-work"]).is_err());
        assert!(parse(&["--pair", "/run/pairing", "--start-work"]).is_err());
        assert_eq!(
            parse(&["--mobile", "--phone", "SHA256:a"]).unwrap(),
            (true, false)
        );
        for refused in [
            &["--phone", "SHA256:a"][..],
            &["--mobile", "--phone"],
            &["--mobile", "--phone", "SHA256:a", "--start-work"],
            &["--multiplex", "--phone", "SHA256:a"],
            &["--pair", "/run/pairing", "--phone", "SHA256:a"],
        ] {
            assert!(parse(refused).is_err(), "{refused:?}");
        }
    }

    /// `ls` and `list` mean the same wherever something is listed.
    #[test]
    fn every_listing_takes_both_verbs() {
        fn check(command: &clap::Command, path: &str) {
            let answers = |verb: &str| {
                command.get_subcommands().find(|subcommand| {
                    subcommand.get_name() == verb
                        || subcommand.get_all_aliases().any(|alias| alias == verb)
                })
            };
            assert_eq!(
                answers("list").map(clap::Command::get_name),
                answers("ls").map(clap::Command::get_name),
                "{path}"
            );
            // Clap's own `help` copies the commands without their aliases.
            for subcommand in command
                .get_subcommands()
                .filter(|subcommand| subcommand.get_name() != "help")
            {
                check(subcommand, &format!("{path} {}", subcommand.get_name()));
            }
        }
        check(&Cli::grammar(), "cagents");

        for group in ["provider", "device"] {
            for verb in ["list", "ls"] {
                assert!(
                    Cli::try_parse_from(["cagents", group, verb]).is_ok(),
                    "{group} {verb}"
                );
            }
        }
        assert!(matches!(
            Cli::try_parse_from(["cagents", "mobile", "ls"]),
            Ok(Cli {
                command: TopCommand::Mobile {
                    command: mobile_notify::MobileCommand::Phones
                },
                ..
            })
        ));
    }

    /// A deferred command applies its arguments' own metadata once it is
    /// built, after its summary is set, so a documented `Args` struct it
    /// flattens would replace the summary its variant documents.
    #[test]
    fn deferred_commands_keep_their_own_summaries() {
        use clap::CommandFactory;
        // A parse builds only the commands it passes through, so the command
        // at `path` comes back built while its subcommands are still the
        // summaries their variants set.
        fn reached(path: &[String]) -> clap::Command {
            let mut grammar = Cli::command();
            let _ = grammar.try_get_matches_from_mut(
                std::iter::once("cagents")
                    .chain(path.iter().map(String::as_str))
                    .chain(["--help"]),
            );
            path.iter().fold(grammar, |command, name| {
                command.find_subcommand(name).unwrap().clone()
            })
        }
        fn summary(command: &clap::Command) -> [Option<String>; 2] {
            [
                command.get_about().map(ToString::to_string),
                command.get_long_about().map(ToString::to_string),
            ]
        }
        let mut pending = vec![Vec::new()];
        let mut checked = 0;
        while let Some(path) = pending.pop() {
            for stub in reached(&path).get_subcommands() {
                let mut path = path.clone();
                path.push(stub.get_name().to_owned());
                let built = summary(&reached(&path));
                for (set, built) in summary(stub).into_iter().zip(built) {
                    if set.is_some() {
                        assert_eq!(built, set, "`cagents {}`", path.join(" "));
                    }
                }
                checked += 1;
                pending.push(path);
            }
        }
        assert!(checked > 100, "only {checked} commands were reached");
    }

    /// Clap writes a required argument group before the positional arguments,
    /// even one that holds the last of them.
    #[test]
    fn what_a_message_is_about_comes_before_it_in_usage() {
        for (command, usage) in [
            ("work comments add", "[OPTIONS] <ITEM> [MESSAGE]"),
            ("work comments edit", "[OPTIONS] <ID> [MESSAGE]"),
            ("candidates comment", "[OPTIONS] <ID> [MESSAGE]"),
            (
                "candidates feedback",
                "[OPTIONS] <--author|--new-session> <ID> [MESSAGE]",
            ),
        ] {
            let arguments = ["cagents"].into_iter().chain(command.split(' '));
            let help = Cli::try_parse_from(arguments.chain(["--help"])).unwrap_err();
            let usage = format!("Usage: cagents {command} {usage}\n");
            assert!(help.to_string().contains(&usage), "{help}");
        }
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
            Cli::parse_arguments(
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
            // `cagents help PATH` shows the same page.
            let asked = Cli::parse_arguments(
                ["cagents", "help"]
                    .into_iter()
                    .chain(arguments.iter().copied()),
            )
            .unwrap_err()
            .to_string();
            assert_eq!(asked, page, "{arguments:?}");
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

    #[test]
    fn unknown_flags_are_refused_and_leading_dash_text_uses_double_dash_or_input_sources() {
        const TERMINAL: &str = "00000000-0000-0000-0000-000000000001";
        for refused in [
            &["agent", "spawn", "--provider", "claude", "--fake-flag"][..],
            &["agent", "spawn", "-z"],
            &["agent", "send", "1a2b", "--bogus-flag"],
            &["agent", "send", "1a2b", "-z"],
            &["send", "1a2b", "--wait"],
            &["send", "1a2b", "-z"],
            &["ask", "1a2b", "--timeout", "1", "--bogus-flag"],
            &["ask", "1a2b", "-z"],
            &["reply", "7f3e", "--bogus-flag"],
            &["reply", "7f3e", "-z"],
            &["terminal", "write", TERMINAL, "--newline"],
            &["terminal", "write", TERMINAL, "--enter", "-y"],
            &["candidates", "comment", "1111", "--bogus-flag"],
            &["candidates", "feedback", "1111", "--author", "--bogus-flag"],
            &["work", "comments", "add", "fix/login", "--bogus-flag"],
            &["work", "comments", "edit", "3f2a", "--bogus-flag"],
            &["candidates", "create", "Title", "--fake-flag"],
        ] {
            let Err(error) =
                Cli::parse_arguments(std::iter::once("cagents").chain(refused.iter().copied()))
            else {
                panic!("expected unknown flag refusal for {refused:?}");
            };
            assert_eq!(
                error.kind(),
                ClapErrorKind::UnknownArgument,
                "{refused:?}: {error}"
            );
            assert_eq!(error.exit_code(), 2, "{refused:?}: {error}");
        }

        let parse = |arguments: &[&str]| {
            Cli::parse_arguments(std::iter::once("cagents").chain(arguments.iter().copied()))
                .unwrap_or_else(|error| panic!("{arguments:?}: {error}"))
                .command
        };

        // Text starting with `-` still parses after `--`.
        for value in ["--not-a-flag", "- bullet"] {
            assert!(matches!(
                parse(&["agent", "spawn", "--provider", "claude", "--", value]),
                TopCommand::Agent {
                    command: AgentCommand::Spawn { prompt, .. }
                } if prompt.text.as_deref() == Some(value) && !prompt.reads_stdin()
            ));
            assert!(matches!(
                parse(&["agent", "send", "1a2b", "--", value]),
                TopCommand::Agent {
                    command: AgentCommand::Send { prompt, .. }
                } if prompt.text.as_deref() == Some(value) && !prompt.reads_stdin()
            ));
            assert!(matches!(
                parse(&["send", "1a2b", "--", value]),
                TopCommand::Send(SendCommandArgs { send, anyway: false })
                    if send.message.text.as_deref() == Some(value) && !send.message.reads_stdin()
            ));
            assert!(matches!(
                parse(&["ask", "1a2b", "--timeout", "1", "--", value]),
                TopCommand::Ask(ask)
                    if ask.send.message.text.as_deref() == Some(value)
                        && !ask.send.message.reads_stdin()
            ));
            assert!(matches!(
                parse(&["reply", "7f3e", "--", value]),
                TopCommand::Reply(reply)
                    if reply.message.text.as_deref() == Some(value)
                        && !reply.message.reads_stdin()
            ));
            assert!(matches!(
                parse(&["terminal", "write", TERMINAL, "--", value]),
                TopCommand::Terminal {
                    command: TerminalCommand::Write { text, .. }
                } if text.as_deref() == Some(value)
            ));
            assert!(matches!(
                parse(&["candidates", "comment", "1111", "--", value]),
                TopCommand::Candidates {
                    command: CandidateCommand::Comment { message, .. }
                } if message.text.as_deref() == Some(value)
            ));
            assert!(matches!(
                parse(&["candidates", "feedback", "1111", "--author", "--", value]),
                TopCommand::Candidates {
                    command: CandidateCommand::Feedback(feedback)
                } if feedback.message.text.as_deref() == Some(value)
            ));
            assert!(matches!(
                parse(&["work", "comments", "add", "fix/login", "--", value]),
                TopCommand::Work {
                    command: Some(WorkCommand::Comments {
                        command: Some(WorkCommentsCommand::Add { message, .. }),
                    }),
                    ..
                } if message.text.as_deref() == Some(value)
            ));
            assert!(matches!(
                parse(&["work", "comments", "edit", "3f2a", "--", value]),
                TopCommand::Work {
                    command: Some(WorkCommand::Comments {
                        command: Some(WorkCommentsCommand::Edit { message, .. }),
                    }),
                    ..
                } if message.text.as_deref() == Some(value)
            ));
        }

        // Standard input (`-` or `--file -`) and `--file` still parse cleanly.
        for arguments in [
            &["agent", "spawn", "-"][..],
            &["agent", "spawn", "--file", "-"],
            &["agent", "spawn", "--prompt-file", "-"],
            &["agent", "send", "1a2b", "-"],
            &["agent", "send", "1a2b", "--file", "-"],
        ] {
            assert!(
                matches!(
                    parse(arguments),
                    TopCommand::Agent {
                        command: AgentCommand::Spawn { prompt, .. }
                            | AgentCommand::Send { prompt, .. }
                    } if prompt.reads_stdin()
                ),
                "{arguments:?}"
            );
        }
        assert!(matches!(
            parse(&["agent", "spawn", "--file", "prompt.md"]),
            TopCommand::Agent {
                command: AgentCommand::Spawn { prompt, .. }
            } if prompt.prompt_file.as_deref() == Some(std::path::Path::new("prompt.md"))
                && !prompt.reads_stdin()
        ));
        for arguments in [
            &["send", "1a2b", "-"][..],
            &["send", "1a2b", "--file", "-"],
            &["ask", "1a2b", "-", "--timeout", "30"],
            &["ask", "1a2b", "--file", "-"],
            &["reply", "7f3e", "-"],
            &["reply", "7f3e", "--file", "-"],
        ] {
            assert!(
                matches!(
                    parse(arguments),
                    TopCommand::Send(SendCommandArgs {
                        send: SendArgs { message, .. },
                        ..
                    })
                        | TopCommand::Ask(AskArgs {
                            send: SendArgs { message, .. },
                            ..
                        })
                        | TopCommand::Reply(ReplyArgs { message, .. })
                        if message.reads_stdin()
                ),
                "{arguments:?}"
            );
        }
        assert!(matches!(
            parse(&["send", "1a2b", "--file", "body.md"]),
            TopCommand::Send(SendCommandArgs { send, .. })
                if send.message.file.as_deref() == Some(std::path::Path::new("body.md"))
                    && !send.message.reads_stdin()
        ));
        for arguments in [
            &["terminal", "write", TERMINAL, "-"][..],
            &["terminal", "write", TERMINAL, "--file", "-"],
        ] {
            assert!(
                matches!(
                    parse(arguments),
                    TopCommand::Terminal {
                        command: TerminalCommand::Write { text, file, .. }
                    } if text.as_deref().is_some_and(standard_input)
                        || file.as_deref().is_some_and(standard_input)
                ),
                "{arguments:?}"
            );
        }
        // `--description` is a named option taking Markdown, not a positional argument.
        assert!(matches!(
            parse(&["candidates", "create", "Title", "--description", "- item"]),
            TopCommand::Candidates {
                command: CandidateCommand::Create { description, .. }
            } if description.description.as_deref() == Some("- item")
        ));
    }
    #[test]
    fn agent_spawn_help_describes_directory_and_channel_defaults() {
        let error = Cli::parse_arguments(["cagents", "agent", "spawn", "--help"]).unwrap_err();
        assert_eq!(error.kind(), ClapErrorKind::DisplayHelp);
        let help = error
            .to_string()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        for expected in [
            "defaults to the one containing the agent's directory, or --channel's project when --directory is omitted outside any open project",
            "defaults to --worktree or --channel's bound worktree (unless --project names another project), else the current directory when inside the chosen project, else the --project path or the chosen project's main checkout",
            "Without --directory, a channel bound to a worktree starts there unless --project names another project; without --project either, an unbound channel starts in its project's main checkout from outside any open project",
        ] {
            assert!(help.contains(expected), "missing {expected:?} in: {help}");
        }
    }

    #[test]
    fn work_rm_landed_accepts_fetch_and_still_rejects_single_item_flags() {
        let parse = |arguments: &[&str]| {
            Cli::parse_arguments(std::iter::once("cagents").chain(arguments.iter().copied()))
        };
        let parsed = parse(&["work", "rm", "--landed", "--fetch", "--dry-run"])
            .expect("--landed --fetch --dry-run parses");
        assert!(matches!(
            parsed.command,
            TopCommand::Work {
                command: Some(WorkCommand::Rm(work::RemoveArgs {
                    item: None,
                    landed: true,
                    fetch: true,
                    dry_run: true,
                    yes: false,
                    ..
                })),
                ..
            }
        ));
        let confirmed = parse(&["work", "rm", "--landed", "--fetch", "--yes"])
            .expect("--landed --fetch --yes parses");
        assert!(matches!(
            confirmed.command,
            TopCommand::Work {
                command: Some(WorkCommand::Rm(work::RemoveArgs {
                    item: None,
                    landed: true,
                    fetch: true,
                    dry_run: false,
                    yes: true,
                    ..
                })),
                ..
            }
        ));
        for refused in ["fix/login", "--snapshot", "--discard", "--token=abc"] {
            assert!(
                parse(&["work", "rm", "--landed", refused]).is_err(),
                "--landed must still conflict with {refused}"
            );
        }
    }

    #[test]
    fn work_help_and_parser_cover_started_column_alias() {
        use crate::work::Column;

        let help_text = |arguments: &[&str]| {
            let error = Cli::parse_arguments(
                std::iter::once("cagents")
                    .chain(arguments.iter().copied())
                    .chain(["--help"]),
            )
            .unwrap_err();
            assert_eq!(error.kind(), ClapErrorKind::DisplayHelp);
            error
                .to_string()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        };

        for command in [&["work"][..], &["work", "pin"][..]] {
            let help = help_text(command);
            assert!(
                help.contains("active, started (or in-progress), in-review, landed or stale"),
                "{command:?}: {help}"
            );
        }

        for (raw, expected) in [
            ("active", Column::Active),
            ("started", Column::InProgress),
            ("in-progress", Column::InProgress),
            ("in_progress", Column::InProgress),
            ("in-review", Column::InReview),
            ("in_review", Column::InReview),
            ("landed", Column::Landed),
            ("stale", Column::Stale),
        ] {
            let listed = Cli::parse_arguments(["cagents", "work", "--column", raw])
                .unwrap_or_else(|error| panic!("--column {raw}: {error}"));
            assert!(
                matches!(
                    listed.command,
                    TopCommand::Work {
                        command: None,
                        list: work::WorkListArgs {
                            column: Some(column),
                            ..
                        },
                    } if column == expected
                ),
                "--column {raw}"
            );

            let pinned = Cli::parse_arguments(["cagents", "work", "pin", "fix/login", raw])
                .unwrap_or_else(|error| panic!("pin {raw}: {error}"));
            assert!(
                matches!(
                    pinned.command,
                    TopCommand::Work {
                        command: Some(WorkCommand::Pin { column, .. }),
                        ..
                    } if column == expected
                ),
                "pin {raw}"
            );
        }

        let invalid = Cli::parse_arguments(["cagents", "work", "--column", "bogus"])
            .unwrap_err()
            .to_string();
        assert!(
            invalid.contains("active, started (or in-progress), in-review, landed, stale"),
            "{invalid}"
        );
    }

    #[test]
    fn mobile_and_pane_help_and_agent_list_limit_parse_cleanly() {
        let top_help = Cli::parse_arguments(["cagents", "--help"])
            .unwrap_err()
            .to_string();
        assert!(
            top_help.contains("Manage paired phones and optional phone notifications"),
            "{top_help}"
        );
        let pane_help = Cli::parse_arguments(["cagents", "pane", "--help"])
            .unwrap_err()
            .to_string();
        assert!(
            pane_help.contains("`cagents pane list` lists them"),
            "{pane_help}"
        );
        assert!(
            !pane_help.contains("`cagents ls` lists them"),
            "{pane_help}"
        );
        let agent_ls = Cli::parse_arguments(["cagents", "agent", "ls", "--limit", "5"]).unwrap();
        assert!(matches!(
            agent_ls.command,
            TopCommand::Agent {
                command: AgentCommand::List { limit: Some(5), .. }
            }
        ));
    }
}
