#[cfg(any(test, feature = "ui", feature = "test-support"))]
use super::standard_input;
use super::{PathBuf, Subcommand};
use crate::automations::BotRef;
use uuid::Uuid;

/// What `add-trigger` and `edit-trigger` take, the JSON of which the CLI's
/// tests read, followed by what a change means for the bot.
macro_rules! trigger_help {
    () => {
        r#"A trigger, one of:

{"schedule": {"pattern": {"daily": {"hour": 9, "minute": 0}}, "timezone": "America/Vancouver"}}
{"external": {"label": "CI"}}
{"shell_command": {"command": "gh run list --limit 1", "interval_seconds": 300, "timeout_seconds": 30}}
{"pull_request_merged": {"scope": "project"}}
{"permission_prompt": {"scope": "everywhere"}}
{"steward_queue": {"scope": "project", "at_once": 2}}

The other triggers stay as they are: when each is next due, and what each waits for. A run under way goes on, though one that hasn't begun is called off. The bot is then paused until you turn it on, since it would start on its own in another way than you agreed to."#
    };
}

/// A definition with only what `create` and `propose` can't fill in, the
/// JSON of which the CLI's tests read, followed by what else it takes.
macro_rules! definition_help {
    () => {
        r#"A definition:

{
  "name": "Daily review",
  "prompt": "Review the changes and summarize risks.",
  "agent": { "provider": "claude" },
  "schedule": {
    "pattern": { "daily": { "hour": 9, "minute": 0 } },
    "timezone": "America/Vancouver"
  }
}

Its agent works in the current folder, in a new chat for each run, unless you say otherwise. Name a "target" with --device, or if this folder is a worktree that won't last.
- "agent" also takes "account", "model", "permission_mode", "reasoning_effort", "surface" ("chat" or "terminal") and "target" ({"repository": ABSOLUTE_PATH, "directory": ABSOLUTE_PATH}).
- "session_mode" is "fresh" or "reuse", which keeps to one chat.
- "pattern" is also {"hourly": {"minute": 0}}, {"weekdays": {"hour": 9, "minute": 0}}, {"weekly": {"weekday": 1, "hour": 9, "minute": 0}} or {"cron": {"expression": "0 9 * * 1-5"}}.
- Replace "schedule" with "external": {"label": "source"} (for `cagents bot trigger`) or "shell_command": {"command": "...", "interval_seconds": 60, "timeout_seconds": 30}.
- Bot options: "pinned": true, "project_agnostic": true (runs in its own workspace without a project), and "extra_triggers": [...] for additional triggers, of any kinds, up to 16. On a saved bot, `cagents bot add-trigger` adds one.
- Attach images to the instructions with --image, which adds them after the text. cagents keeps copies and gives them to the agent with the instructions. They are "images" in what `show` prints."#
    };
}

#[derive(Debug, Subcommand)]
#[command(defer = true)]
pub enum AutomationCommand {
    /// Propose launch settings for approval in cagents.
    #[command(after_help = concat!(
        "Saves the exact settings for approval without creating a schedule.\n\n",
        definition_help!()
    ))]
    Propose {
        #[arg(long)]
        #[arg(help = "Reuse this ID if you retry a proposal.")]
        request_id: Option<Uuid>,
        #[arg(long)]
        #[arg(help = "JSON definition file; use - for standard input.")]
        definition: PathBuf,
        /// Attach a PNG, JPEG, GIF or WebP image to the instructions. Repeat for more.
        #[arg(long = "image", value_name = "FILE")]
        images: Vec<PathBuf>,
        /// Wait for the decision. Exit: 0 approved, 3 timeout, 4 declined.
        #[arg(long)]
        wait: bool,
        #[arg(long, alias = "timeout", default_value_t = 600, value_parser = clap::value_parser!(u64).range(1..=3600))]
        #[arg(help = "Maximum seconds to wait (1 through 3600).")]
        wait_seconds: u64,
    },
    /// Read an approval request this chat proposed.
    #[command(after_help = "Requests are immutable, and only the proposing chat can read one.")]
    Proposal {
        #[arg(help = "The stable resource ID.")]
        id: Uuid,
        #[arg(long)]
        #[arg(help = "Wait for the user decision before returning.")]
        wait: bool,
        #[arg(long, alias = "timeout", default_value_t = 600, value_parser = clap::value_parser!(u64).range(1..=3600))]
        #[arg(help = "Maximum seconds to wait (1 through 3600).")]
        wait_seconds: u64,
    },
    /// List what agents ask to schedule, or show all that one request would run.
    #[command(after_help = "Lists the unanswered requests of every open project.")]
    Proposals {
        /// Show this request.
        id: Option<Uuid>,
    },
    /// Approve a request to schedule work, and turn its schedule on.
    Approve {
        /// Request UUID from bot proposals.
        id: Uuid,
        /// Exact revision from bot proposals.
        #[arg(long)]
        revision: u64,
    },
    /// Decline a request to schedule work.
    #[command(alias = "reject")]
    Decline {
        /// Request UUID from bot proposals.
        id: Uuid,
        /// Exact revision from bot proposals.
        #[arg(long)]
        revision: u64,
    },
    /// Create a disabled bot from a JSON definition.
    #[command(after_help = definition_help!())]
    Create {
        #[arg(long)]
        #[arg(help = "JSON definition file; use - for standard input.")]
        definition: PathBuf,
        /// Attach a PNG, JPEG, GIF or WebP image to the instructions. Repeat for more.
        #[arg(long = "image", value_name = "FILE")]
        images: Vec<PathBuf>,
    },
    /// Copy a bot as a new, paused one.
    #[command(
        after_help = "The copy does what the original does. It isn't pinned, has no runs yet and starts a chat of its own. A copy of a built-in is an ordinary bot."
    )]
    Duplicate {
        /// The bot: its name, or its ID or the start of it.
        #[arg(value_name = "BOT")]
        id: BotRef,
    },
    /// Write bots to a file that `import` reads, here or on another computer.
    #[command(
        after_help = "The file names their projects and Git remotes, with the path of one on a server of your own, and has their instructions and commands as written: read it before you share it. It has no account, history or folder of this computer."
    )]
    Export {
        /// The bots to export. Omit to export all of them.
        #[arg(value_name = "BOT")]
        ids: Vec<BotRef>,
        /// Write to this file, replacing it. Omit, or use -, for standard output.
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Add the bots in a file that `export` wrote, all of them paused.
    #[command(
        after_help = "Shows everything each would run, and turns none of them on. Each works in the open project with its Git remote, or else in the only one of its name. Importing a file again adds its bots again."
    )]
    Import {
        /// The file to import; use - for standard input.
        file: PathBuf,
        /// The project folder for bots whose Git remote no open project has.
        #[arg(long, value_name = "FOLDER")]
        project: Option<PathBuf>,
        #[arg(long)]
        #[arg(help = "Reuse this ID to retry an import without adding anything twice.")]
        request_id: Option<Uuid>,
    },
    /// List definitions, ordered by ID.
    #[command(alias = "ls")]
    List {
        #[arg(long)]
        #[arg(help = "Continue after the last bot UUID in the previous page.")]
        after: Option<Uuid>,
        #[arg(long, value_parser = parse_page_limit)]
        #[arg(help = super::PAGE_HELP)]
        limit: Option<usize>,
    },
    /// Read the current saved definition and its revisions.
    Show {
        /// The bot: its name, or its ID or the start of it.
        #[arg(value_name = "BOT")]
        id: BotRef,
    },
    /// Replace a definition at the exact revision shown by `show`, or save it unchanged.
    #[command(
        after_help = "Without --definition, saves the bot as it is with the folder now at its path, which confirms that folder. If the folder is not the one saved before, the bot is paused until you turn it on.\n\nA definition replaces the saved one: start from the one `show` prints with --json. Its \"images\" are those of the instructions: leave them out to keep the saved ones, or make them [] to remove them."
    )]
    Edit {
        /// The bot: its name, or its ID or the start of it.
        #[arg(value_name = "BOT")]
        id: BotRef,
        #[arg(long)]
        #[arg(help = "Exact revision returned by show; stale edits are refused.")]
        revision: u64,
        #[arg(long)]
        #[arg(
            help = "JSON definition file; use - for standard input. Omit to keep the saved one."
        )]
        definition: Option<PathBuf>,
        /// Add a PNG, JPEG, GIF or WebP image to those of the instructions. Repeat for more.
        #[arg(long = "image", value_name = "FILE")]
        images: Vec<PathBuf>,
    },
    /// List a bot's triggers with their IDs.
    #[command(
        after_help = "A trigger keeps its ID when it or another one changes. A run says which of several started it."
    )]
    Triggers {
        /// The bot: its name, or its ID or the start of it.
        #[arg(value_name = "BOT")]
        id: BotRef,
    },
    /// Give a bot another trigger, whether you made it or it came with cagents.
    #[command(after_help = trigger_help!())]
    AddTrigger {
        /// The bot: its name, or its ID or the start of it.
        #[arg(value_name = "BOT")]
        id: BotRef,
        /// Exact revision returned by triggers or show; stale edits are refused.
        #[arg(long)]
        revision: u64,
        /// JSON trigger file; use - for standard input.
        #[arg(long)]
        definition: PathBuf,
    },
    /// Change one of a bot's triggers, which keeps its ID.
    #[command(after_help = trigger_help!())]
    EditTrigger {
        /// The bot: its name, or its ID or the start of it.
        #[arg(value_name = "BOT")]
        id: BotRef,
        /// The trigger's ID, as triggers lists it.
        trigger: u32,
        /// Exact revision returned by triggers or show; stale edits are refused.
        #[arg(long)]
        revision: u64,
        /// JSON trigger file; use - for standard input.
        #[arg(long)]
        definition: PathBuf,
    },
    /// Remove one of a bot's triggers.
    #[command(
        after_help = "The other triggers stay as they are. A run under way goes on, though one that hasn't begun is called off. The bot is then paused until you turn it on. A bot's only trigger can't be removed: edit it, or pause the bot."
    )]
    RemoveTrigger {
        /// The bot: its name, or its ID or the start of it.
        #[arg(value_name = "BOT")]
        id: BotRef,
        /// The trigger's ID, as triggers lists it.
        trigger: u32,
        /// Exact revision returned by triggers or show; stale edits are refused.
        #[arg(long)]
        revision: u64,
    },
    /// Enable a bot at its exact revision.
    #[command(after_help = "Confirms unattended execution of the displayed definition revision.")]
    Enable {
        /// The bot: its name, or its ID or the start of it.
        #[arg(value_name = "BOT")]
        id: BotRef,
        #[arg(long)]
        #[arg(help = "Exact revision returned by show; stale edits are refused.")]
        revision: u64,
        #[arg(long)]
        #[arg(help = "Confirm unattended execution of the displayed settings.")]
        confirm: bool,
        #[arg(long, value_name = "REVISION")]
        #[arg(
            help = "For a bot that runs a saved command: the command's revision, as show gave it."
        )]
        command_revision: Option<u64>,
    },
    /// Disable a bot at its exact revision.
    Disable {
        /// The bot: its name, or its ID or the start of it.
        #[arg(value_name = "BOT")]
        id: BotRef,
        #[arg(long)]
        #[arg(help = "Exact revision returned by show; stale edits are refused.")]
        revision: u64,
    },
    /// Remove a definition.
    #[command(alias = "rm", after_help = "Past runs remain in history.")]
    Remove {
        /// The bot: its name, or its ID or the start of it.
        #[arg(value_name = "BOT")]
        id: BotRef,
        #[arg(long)]
        #[arg(help = "Exact revision returned by show; stale edits are refused.")]
        revision: u64,
    },
    /// Run a bot once, now.
    #[command(
        after_help = "Runs the exact execution revision. Reuse --request-id to retry safely. Returns once the run is accepted, without waiting for it to end; exits 4 only if it could not start, or a retry finds it already failed, cancelled or interrupted. `bot run FIRING_ID` shows how it ended. One that answers permission prompts answers those waiting now, and has to be on."
    )]
    RunNow {
        /// The bot: its name, or its ID or the start of it.
        #[arg(value_name = "BOT")]
        id: BotRef,
        #[arg(long, value_name = "REVISION")]
        #[arg(help = "Exact approved execution revision to run.")]
        execution_revision: u64,
        #[arg(long)]
        #[arg(help = "Stable retry UUID; reuse it when retrying the same request.")]
        request_id: Uuid,
        #[arg(long)]
        #[arg(help = "Confirm unattended execution of the displayed settings.")]
        confirm: bool,
        #[arg(long, value_name = "REVISION")]
        #[arg(
            help = "For a bot that runs a saved command: the command's revision, as show gave it."
        )]
        command_revision: Option<u64>,
    },
    /// Request cancellation of one firing.
    Cancel {
        /// The bot: its name, or its ID or the start of it.
        #[arg(value_name = "BOT")]
        id: BotRef,
        #[arg(long)]
        #[arg(help = "The firing ID reported by history.")]
        firing: Uuid,
    },
    /// List immutable past firings, newest first.
    History {
        /// The bot: its name, or its ID or the start of it. One that was removed goes by its
        /// whole ID. Omit to include every bot, or from a chat every one of its project.
        #[arg(value_name = "BOT")]
        id: Option<BotRef>,
        #[arg(long, requires = "before_id")]
        #[arg(help = "Creation time from the last history row; pair with --before-id.")]
        before_ms: Option<u64>,
        #[arg(long, requires = "before_ms")]
        #[arg(help = "ID from the last history row; pair with --before-ms.")]
        before_id: Option<Uuid>,
        #[arg(long, value_parser = parse_page_limit)]
        #[arg(help = super::PAGE_HELP)]
        limit: Option<usize>,
    },
    /// List a bot's lifecycle receipts.
    #[command(
        after_help = "Receipts record enables, disables, edits and system pauses, a bounded page at a time."
    )]
    Audit {
        /// The bot: its name, or its ID or the start of it. One that was removed goes by its whole ID.
        #[arg(value_name = "BOT")]
        id: BotRef,
        /// Continue before the sequence returned as next by the previous page.
        #[arg(long)]
        before: Option<u64>,
        #[arg(long, value_parser = parse_page_limit, help = super::PAGE_HELP)]
        limit: Option<usize>,
    },
    /// Read one firing and its execution result.
    #[command(after_help = "Firings are immutable; the execution result is bounded.")]
    Run {
        #[arg(help = "The firing ID reported by history.")]
        firing: Uuid,
    },
    /// Let bots answer one chat's or terminal's permission prompts, or stop them.
    #[command(
        after_help = "Applies to every bot that starts when an agent asks for permission, and to whatever resumes this one."
    )]
    Session {
        /// The full session ID from `cagents sessions --json --fields id`.
        session: super::TerminalId,
        /// Use `on` to let bots answer its prompts again or `off` to stop them.
        #[arg(value_parser = ["on", "off"])]
        state: String,
    },
    /// Read or choose the linked devices whose permission prompts a bot answers.
    #[command(
        after_help = "Only for one that answers every project's. Shows the devices if you name none. What already waits on a device you add stays yours to answer."
    )]
    Devices {
        /// The bot: its name, or its ID or the start of it.
        #[arg(value_name = "BOT")]
        id: BotRef,
        /// Answer exactly these linked devices, by the names `cagents device list` gives.
        /// With --every, those it was stopped on that it answers again.
        #[arg(conflicts_with = "none")]
        devices: Vec<String>,
        /// Answer every linked device, and each you link later.
        #[arg(long, conflicts_with = "none")]
        every: bool,
        /// Answer no other device.
        #[arg(long)]
        none: bool,
    },
    /// List what bots decided about permission prompts, newest first.
    Decisions {
        /// Only show this bot's decisions.
        #[arg(long, alias = "automation", value_name = "BOT")]
        bot: Option<BotRef>,
        /// Only show decisions for this full session ID.
        #[arg(long)]
        session: Option<super::TerminalId>,
        /// Maximum number of decisions to show (1 through 200).
        #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u64).range(1..=200))]
        limit: u64,
    },
    /// Trigger an enabled bot externally with optional input or stdin payload.
    #[command(
        after_help = "Fires an enabled bot immediately. Only a bot with an external trigger takes input or a source.\nExample:\n  echo \"Build 214 failed on main\" | cagents bot trigger <BOT> --source \"CI\" --stdin"
    )]
    Trigger {
        /// The bot: its name, or its ID or the start of it.
        #[arg(value_name = "BOT")]
        id: BotRef,
        /// Inline trigger payload passed to the bot.
        #[arg(long, conflicts_with = "stdin")]
        input: Option<String>,
        /// Read trigger payload from standard input.
        #[arg(long)]
        stdin: bool,
        /// Human-readable trigger source label (e.g. "WhatsApp · Alex").
        #[arg(long)]
        source: Option<String>,
        /// Stable retry UUID; reuse it when retrying the same trigger.
        #[arg(long)]
        request_id: Option<Uuid>,
    },
}

fn parse_page_limit(value: &str) -> Result<usize, String> {
    value
        .parse::<usize>()
        .ok()
        .filter(|value| (1..=100).contains(value))
        .ok_or_else(|| "Choose a page size from 1 through 100".into())
}

impl AutomationCommand {
    /// Whether the command reads its definition from standard input, as
    /// the CLI does for `--definition -`.
    #[cfg(any(test, feature = "ui", feature = "test-support"))]
    pub fn reads_stdin(&self) -> bool {
        match self {
            Self::Propose { definition, .. }
            | Self::Create { definition, .. }
            | Self::AddTrigger { definition, .. }
            | Self::EditTrigger { definition, .. }
            | Self::Edit {
                definition: Some(definition),
                ..
            } => standard_input(definition),
            Self::Import { file, .. } => standard_input(file),
            Self::Trigger { stdin: true, .. } => true,
            _ => false,
        }
    }
}
