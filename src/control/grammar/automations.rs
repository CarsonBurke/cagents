#[cfg(any(test, feature = "ui", feature = "test-support"))]
use super::standard_input;
use super::{PathBuf, Subcommand};
use uuid::Uuid;

#[derive(Debug, Subcommand)]
pub enum AutomationCommand {
    /// Propose launch settings for approval in cagents.
    #[command(after_help = "Saves the exact settings for approval without creating a schedule.")]
    Propose {
        #[arg(long)]
        #[arg(help = "Stable retry UUID; reuse it when retrying the same request.")]
        request_id: Uuid,
        #[arg(long)]
        #[arg(help = "JSON definition file; use - for standard input.")]
        definition: PathBuf,
        /// Wait for the decision. Exit: 0 approved, 3 timeout, 4 declined.
        #[arg(long)]
        wait: bool,
        #[arg(long, default_value_t = 600, value_parser = clap::value_parser!(u64).range(1..=3600))]
        #[arg(help = "Maximum seconds to wait (1 through 3600).")]
        wait_seconds: u64,
    },
    /// Read an approval request this conversation proposed.
    #[command(
        after_help = "Requests are immutable, and only the proposing conversation can read one."
    )]
    Proposal {
        #[arg(help = "The stable resource ID.")]
        id: Uuid,
        #[arg(long)]
        #[arg(help = "Wait for the user decision before returning.")]
        wait: bool,
        #[arg(long, default_value_t = 600, value_parser = clap::value_parser!(u64).range(1..=3600))]
        #[arg(help = "Maximum seconds to wait (1 through 3600).")]
        wait_seconds: u64,
    },
    /// Create a disabled automation from a JSON definition.
    Create {
        #[arg(long)]
        #[arg(help = "JSON definition file; use - for standard input.")]
        definition: PathBuf,
    },
    /// List definitions, ordered by ID.
    List {
        #[arg(long)]
        #[arg(help = "Continue after the last automation UUID in the previous page.")]
        after: Option<Uuid>,
        #[arg(long, value_parser = parse_page_limit)]
        #[arg(help = PAGE_HELP)]
        limit: Option<usize>,
    },
    /// Read the current saved definition and its revision.
    Show {
        #[arg(help = "The stable resource ID.")]
        id: Uuid,
    },
    /// Replace a definition at the exact revision shown by `show`.
    Edit {
        #[arg(help = "The stable resource ID.")]
        id: Uuid,
        #[arg(long)]
        #[arg(help = "Exact revision returned by show; stale edits are refused.")]
        revision: u64,
        #[arg(long)]
        #[arg(help = "JSON definition file; use - for standard input.")]
        definition: PathBuf,
    },
    /// Enable an automation at its exact revision.
    #[command(after_help = "Confirms unattended execution of the displayed definition revision.")]
    Enable {
        #[arg(help = "The stable resource ID.")]
        id: Uuid,
        #[arg(long)]
        #[arg(help = "Exact revision returned by show; stale edits are refused.")]
        revision: u64,
        #[arg(long)]
        #[arg(help = "Confirm unattended execution of the displayed settings.")]
        confirm: bool,
    },
    /// Disable an automation at its exact revision.
    Disable {
        #[arg(help = "The stable resource ID.")]
        id: Uuid,
        #[arg(long)]
        #[arg(help = "Exact revision returned by show; stale edits are refused.")]
        revision: u64,
    },
    /// Remove a definition.
    #[command(after_help = "Past runs remain in history.")]
    Remove {
        #[arg(help = "The stable resource ID.")]
        id: Uuid,
        #[arg(long)]
        #[arg(help = "Exact revision returned by show; stale edits are refused.")]
        revision: u64,
    },
    /// Run an automation once, now.
    #[command(
        after_help = "Runs the exact execution revision. Reuse --request-id to retry safely."
    )]
    RunNow {
        #[arg(help = "The stable resource ID.")]
        id: Uuid,
        #[arg(long, value_name = "REVISION")]
        #[arg(help = "Exact approved execution revision to run.")]
        execution_revision: u64,
        #[arg(long)]
        #[arg(help = "Stable retry UUID; reuse it when retrying the same request.")]
        request_id: Uuid,
        #[arg(long)]
        #[arg(help = "Confirm unattended execution of the displayed settings.")]
        confirm: bool,
    },
    /// Request cancellation of one firing.
    Cancel {
        #[arg(help = "The stable resource ID.")]
        id: Uuid,
        #[arg(long)]
        #[arg(help = "The firing ID reported by history.")]
        firing: Uuid,
    },
    /// List immutable past firings, newest first.
    History {
        /// Omit to include all automations, including removed definitions.
        id: Option<Uuid>,
        #[arg(long, requires = "before_id")]
        #[arg(help = "Creation time from the last history row; pair with --before-id.")]
        before_ms: Option<u64>,
        #[arg(long, requires = "before_ms")]
        #[arg(help = "ID from the last history row; pair with --before-ms.")]
        before_id: Option<Uuid>,
        #[arg(long, value_parser = parse_page_limit)]
        #[arg(help = PAGE_HELP)]
        limit: Option<usize>,
    },
    /// List an automation's lifecycle receipts.
    #[command(
        after_help = "Receipts record enables, disables, edits and system pauses, a bounded page at a time."
    )]
    Audit {
        /// Automation ID, including a removed definition's retained audit.
        id: Uuid,
        /// Continue before the sequence returned as next by the previous page.
        #[arg(long)]
        before: Option<u64>,
        #[arg(long, value_parser = parse_page_limit, help = PAGE_HELP)]
        limit: Option<usize>,
    },
    /// Read one firing and its execution result.
    #[command(after_help = "Firings are immutable; the execution result is bounded.")]
    Run {
        #[arg(help = "The firing ID reported by history.")]
        firing: Uuid,
    },
}

/// The page a listing reads unless given `--limit`: [`super::DEFAULT_ROWS`]
/// for a person or agent to read, and more for a script, which reads
/// `--json`.
pub const JSON_PAGE: usize = 50;

const PAGE_HELP: &str = "Maximum page size, 1 through 100 [default: 20, or 50 with --json]";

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
            | Self::Create { definition }
            | Self::Edit { definition, .. } => standard_input(definition),
            _ => false,
        }
    }
}
