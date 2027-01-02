use super::{FIELDS_HELP, PathBuf};

#[derive(Debug, Clone, clap::Args)]
pub struct SessionsArgs {
    /// List every open project, the chats and terminals on linked devices
    /// that agents here may use (also included by --attention, and counted by
    /// a plain listing), and the agents of bots that answer permission
    /// prompts, which plain listings leave out. With --channel, list that
    /// channel, those agents included.
    #[arg(long, conflicts_with = "project")]
    pub all: bool,
    /// List only the open project with this name, or containing this path.
    #[arg(long, conflicts_with = "channel")]
    pub project: Option<PathBuf>,
    /// List what is in this channel, by its title, its ID or at least four
    /// characters of that, or in yours when none is given, with how recently
    /// each was active. Includes chats whose agent exited.
    #[arg(long, value_name = "CHANNEL", num_args = 0..=1, default_missing_value = "")]
    pub channel: Option<String>,
    /// Show at most this many, those that need attention first, or
    /// 0 for all of them. [default: 20; with --json or --fields, all]
    #[arg(long, value_name = "N")]
    pub limit: Option<usize>,
    /// Show each beneath the one that started it, as a tree.
    #[arg(long, conflicts_with_all = ["rollup", "fields", "channel", "limit"])]
    pub tree: bool,
    /// Show the count and context usage of each project and worktree.
    #[arg(long, conflicts_with_all = ["tree", "fields", "channel", "limit"])]
    pub rollup: bool,
    /// Show only this provider (e.g., claude, codex, agy, muse, opencode, vibe, omp).
    #[arg(long, value_parser = super::agents::parse_provider)]
    pub provider: Option<crate::agent::Provider>,
    /// Show only what is live and needs attention (pending approval or question,
    /// failed, rate-limited, or running an agent that is waiting or failed).
    /// Includes linked devices that agents here may use unless narrowed with
    /// --project, --channel, --tree, --rollup, or --device.
    #[arg(long)]
    pub attention: bool,
    /// Re-run the listing every N seconds and refresh when it changes
    /// (defaults to 2 seconds when no interval is given).
    #[arg(
        long,
        value_name = "SECONDS",
        num_args = 0..=1,
        default_missing_value = "2",
        value_parser = clap::value_parser!(u64).range(1..)
    )]
    pub watch: Option<u64>,
    #[command(flatten)]
    pub fields: FieldsArgs,
}

impl SessionsArgs {
    pub fn selects_fields(&self) -> bool {
        self.fields.selected()
    }
}

// `--fields` on a listing of sessions.
// Not a doc comment: it would become the summary of every command that
// flattens these options (see `deferred_commands_keep_their_own_summaries`).
#[derive(Debug, Clone, Default, PartialEq, Eq, clap::Args)]
pub struct FieldsArgs {
    #[arg(long, value_name = "FIELDS", value_delimiter = ',', help = FIELDS_HELP,
        value_parser = clap::builder::PossibleValuesParser::new(FIELDS))]
    pub fields: Vec<String>,
}

impl FieldsArgs {
    pub fn selected(&self) -> bool {
        !self.fields.is_empty()
    }
}

/// The fields `--json` reports for a listed session, which `--fields`
/// selects from.
pub const FIELDS: &[&str] = &[
    "id",
    "device",
    "also_on",
    "relation",
    "provider",
    "surface",
    "state",
    "exited",
    "needs",
    "asked_at_ms",
    "background",
    "title",
    "project",
    "directory",
    "worktree",
    "worktree_view",
    "channel",
    "channel_repository",
    "lineage",
    "lineage_channel",
    "agent",
    "owner",
    "run",
    "run_state",
    "account",
    "limit",
    "failure",
    "active_at",
    "cache",
    "context",
];
