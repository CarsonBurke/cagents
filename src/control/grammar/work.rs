use super::{FIELDS_HELP, PathBuf, Subcommand};
use crate::work::Column;

#[derive(Debug, Subcommand)]
#[command(defer = true)]
pub enum WorkCommand {
    /// List this project's worktrees and branches in progress.
    #[command(
        visible_alias = "ls",
        after_help = "Newest activity first. `cagents work` alone does this."
    )]
    List(WorkListArgs),
    /// Pin a card to a column, overriding the column its state implies.
    Pin {
        /// The card's branch, or its worktree's path.
        item: String,
        /// active, in-progress, in-review, landed or stale.
        column: Column,
        /// The open project the card belongs to, by name or path. The
        /// default is the project containing the current directory.
        #[arg(long)]
        project: Option<PathBuf>,
    },
    /// Remove a card's pin, returning it to the column its state implies.
    Unpin {
        /// The card's branch, or its worktree's path.
        item: String,
        /// The open project the card belongs to, by name or path. The
        /// default is the project containing the current directory.
        #[arg(long)]
        project: Option<PathBuf>,
    },
    /// Remove a card's worktree, keeping its branch.
    #[command(
        visible_alias = "remove",
        after_help = "Removal is refused while a session or process uses the worktree, and unless \
            nothing unsaved would be lost or --snapshot or --discard says what happens to it. \
            --dry-run shows the plan."
    )]
    Rm(RemoveArgs),
    /// List the snapshots worktree removals kept, newest first.
    #[command(
        after_help = "Restore one with `git stash apply --index REF` in any worktree of its project."
    )]
    Snapshots {
        /// Only the open project with this name, or containing this path.
        /// The default is the project containing the current directory, or
        /// every project outside one.
        #[arg(long)]
        project: Option<PathBuf>,
        #[arg(long, value_name = "N", help = super::LIMIT_HELP)]
        limit: Option<usize>,
    },
}

#[derive(Debug, clap::Args)]
pub struct RemoveArgs {
    /// The card's branch, or its worktree's path.
    pub item: String,
    /// The open project the card belongs to, by name or path. The default
    /// is the project containing the current directory.
    #[arg(long)]
    pub project: Option<PathBuf>,
    /// Keep unsaved changes as a snapshot before removing the worktree.
    #[arg(long, conflicts_with = "discard")]
    pub snapshot: bool,
    /// Delete unsaved changes with the worktree.
    #[arg(long)]
    pub discard: bool,
    /// Delete the branch too; allowed only when its work landed.
    #[arg(long)]
    pub delete_branch: bool,
    /// Show what removal would keep and lose, and remove nothing.
    #[arg(long, conflicts_with = "yes")]
    pub dry_run: bool,
    /// Fetch the project's remotes first, so work that landed upstream
    /// counts as landed.
    #[arg(long)]
    pub fetch: bool,
    /// Remove only if the worktree is still as the plan with this token,
    /// from `--dry-run --json`, found it.
    #[arg(long)]
    pub token: Option<String>,
    /// Confirm the removal.
    #[arg(long, short)]
    pub yes: bool,
}

#[derive(Debug, Default, PartialEq, clap::Args)]
pub struct WorkListArgs {
    /// Only the open project with this name, or containing this path. The
    /// default is the project containing the current directory, or every
    /// project outside one.
    #[arg(long)]
    pub project: Option<PathBuf>,
    /// Every open project's cards.
    #[arg(long, conflicts_with = "project")]
    pub all: bool,
    /// Only cards in this column: active, in-progress, in-review, landed or
    /// stale.
    #[arg(long)]
    pub column: Option<Column>,
    /// Rescan the projects and poll GitHub first instead of reading the
    /// daemon's latest facts.
    #[arg(long)]
    pub fresh: bool,
    /// The newest cards of each column to list, or 0 for all of them.
    /// [default: 10]
    #[arg(long, value_name = "N")]
    pub limit: Option<usize>,
    #[arg(long, value_name = "FIELDS", value_delimiter = ',', help = FIELDS_HELP,
        value_parser = clap::builder::PossibleValuesParser::new(FIELDS))]
    pub fields: Vec<String>,
}

impl WorkListArgs {
    pub fn selects_fields(&self) -> bool {
        !self.fields.is_empty()
    }
}
/// The fields `--json` reports for a card, which `--fields` selects from.
pub const FIELDS: &[&str] = &[
    "card",
    "project",
    "column",
    "derived",
    "pinned",
    "branch",
    "worktree",
    "primary",
    "locked",
    "head",
    "base",
    "ahead",
    "behind",
    "changed_paths",
    "conflicted_paths",
    "pull_request",
    "ticket",
    "sessions",
    "active_at",
    "error",
];
