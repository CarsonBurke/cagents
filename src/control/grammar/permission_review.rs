use super::{Subcommand, TerminalId};
use crate::agent::Provider;

#[derive(Debug, Subcommand)]
#[command(defer = true)]
pub enum PermissionReviewerCommand {
    /// Show whether it is on, its settings, and its latest decisions.
    Status,
    /// Turn it on: an agent answers the prompts your sessions stop on, as you would.
    #[command(
        after_help = "It approves what a session's task clearly needs, denies destructive or irreversible actions the task doesn't call for, and leaves a prompt for you when it can't tell. A prompt it hasn't decided within a minute stays for you. Each decision is noted in the session's transcript."
    )]
    Enable,
    /// Turn it off everywhere.
    Disable,
    /// Turn it off, or back on, for one session and the sessions that resume it.
    Session {
        /// The full session ID from `cagents sessions --json --fields id`.
        session: TerminalId,
        /// Use `on` to allow reviews for this session again or `off` to stop them.
        #[arg(value_parser = ["on", "off"])]
        state: String,
    },
    /// Choose the reviewer's provider and how long one reviewer session is reused.
    Configure {
        #[arg(long, value_parser = super::agents::parse_provider)]
        #[arg(help = "codex, the only provider that can review unattended for now.")]
        provider: Option<Provider>,
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..=1440))]
        #[arg(
            help = "Minutes after its last decision that a reviewer session is reused (1 through 1440)."
        )]
        reuse_minutes: Option<u64>,
    },
    /// List its decisions, newest first.
    History {
        #[arg(long)]
        /// Only show decisions for this full session ID.
        session: Option<TerminalId>,
        /// Maximum number of decisions to show (1 through 200).
        #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u64).range(1..=200))]
        limit: u64,
    },
}
