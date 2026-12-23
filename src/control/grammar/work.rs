use clap::Args;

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
    /// Show one pull request or card: how it stands, who holds it and who else worked on it.
    #[command(
        after_help = "The holder is the session that last opened the pull request, pushed to its branch or edited files there, itself or through a subagent."
    )]
    Show {
        /// A pull request's number in this project, its URL or OWNER/REPO#N;
        /// a card's branch, or its worktree's path. A shell reads `#123` as a
        /// comment unless quoted, so give `123`.
        #[arg(value_name = "NUMBER|URL|BRANCH|PATH")]
        subject: String,
        /// The open project it is in, by name or path. The default is the
        /// project containing the current directory.
        #[arg(long)]
        project: Option<PathBuf>,
    },
    /// Merge a pull request that is ready.
    #[command(
        after_help = "Without --head this only shows the pull request, its last commit and where it goes, with the command that merges exactly that. One that isn't ready, has other commits by then or goes elsewhere is refused with the reason: nothing waits, and nothing is tried again later. The commit says what GitHub proposes, without lines that credit an AI. Only you can do this, not an agent."
    )]
    Land {
        /// The pull request's number in this project, its URL or
        /// OWNER/REPO#N; its card's branch, or its worktree's path.
        #[arg(value_name = "NUMBER|URL|BRANCH|PATH")]
        subject: String,
        #[command(flatten)]
        shown: ShownArgs,
    },
    /// Push a branch and open a pull request for it.
    #[command(
        after_help = "Without --head this only shows what the pull request would have and where it would go, with the command that opens exactly that. It pushes that commit, never by force, and merges nothing. Only you can do this, not an agent."
    )]
    OpenPr {
        /// The branch, or its worktree's path.
        #[arg(value_name = "BRANCH|PATH")]
        branch: String,
        #[command(flatten)]
        shown: ShownArgs,
    },
    /// Close a pull request without merging it, and keep its branch.
    #[command(
        after_help = "Without --head this only shows the pull request and its last commit, with the command that closes it. One that has other commits by then stays open. Only you can do this, not an agent."
    )]
    Dismiss {
        /// The pull request's number in this project, its URL or
        /// OWNER/REPO#N; its card's branch, or its worktree's path.
        #[arg(value_name = "NUMBER|URL|BRANCH|PATH")]
        subject: String,
        /// The last commit you were shown, by its ID or at least its first 7
        /// characters.
        #[arg(long, value_name = "COMMIT")]
        head: Option<String>,
        /// The open project it is in, by name or path. The default is the
        /// project containing the current directory.
        #[arg(long)]
        project: Option<PathBuf>,
    },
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
    /// Remove a card's worktree, or every landed one, keeping the branch.
    #[command(
        visible_alias = "remove",
        after_help = "Removal is refused while a session or process uses the worktree, and unless \
            nothing unsaved would be lost or --snapshot or --discard says what happens to it. \
            --dry-run shows the plan. --landed leaves out every worktree that would lose \
            anything, ignored files such as .env included."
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
    /// List or change the comments you keep on branches and pull requests.
    #[command(
        after_help = "Alone, `cagents work comments` lists every branch and pull request with \
            comments that no agent was given yet, also once it is finished and off the board. A \
            comment goes to no agent on its own, and not to GitHub. Only you can add, edit or remove one; agents can read them."
    )]
    Comments {
        #[command(subcommand)]
        command: Option<WorkCommentsCommand>,
    },
    /// Inspect, initialize, trust, untrust, prepare, or run a repository's `.cagents/worktree.toml` setup.
    Setup {
        #[command(subcommand)]
        command: WorkSetupCommand,
    },
}

/// What the person was shown, which is all that is acted on.
#[derive(Debug, Args)]
pub struct ShownArgs {
    /// The last commit you were shown, by its ID or at least its first 7
    /// characters.
    #[arg(long, value_name = "COMMIT", requires = "into")]
    pub head: Option<String>,
    /// The branch you were shown that it goes into.
    #[arg(long, value_name = "BRANCH", requires = "head")]
    pub into: Option<String>,
    /// The open project it is in, by name or path. The default is the
    /// project containing the current directory.
    #[arg(long)]
    pub project: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
pub enum WorkCommentsCommand {
    /// Keep a comment on a card's work.
    Add {
        /// The card's branch, its worktree's path, or its pull request's
        /// number or address.
        item: String,
        #[command(flatten)]
        message: super::messages::MessageArgs,
        /// The open project the card belongs to, by name or path. The
        /// default is the project containing the current directory.
        #[arg(long)]
        project: Option<PathBuf>,
    },
    /// Change what a comment that waits says.
    Edit {
        /// The comment's ID, or the start of it, from `cagents work comments`.
        id: String,
        #[command(flatten)]
        message: super::messages::MessageArgs,
    },
    /// Remove a comment that waits.
    Remove {
        /// The comment's ID, or the start of it, from `cagents work comments`.
        id: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum WorkSetupCommand {
    /// Generate a starter `.cagents/worktree.toml` in the repository's primary checkout.
    Init {
        /// Repository or worktree path (default: current directory).
        #[arg(long)]
        project: Option<PathBuf>,
        /// Overwrite an existing `.cagents/worktree.toml`.
        #[arg(long)]
        force: bool,
        /// Print the generated `.cagents/worktree.toml` without writing it.
        #[arg(long)]
        dry_run: bool,
    },
    /// Show the repository's `.cagents/worktree.toml` plan and whether it is trusted.
    Show {
        /// Repository or worktree path (default: current directory).
        #[arg(long)]
        project: Option<PathBuf>,
    },
    /// Record explicit user trust for the current `.cagents/worktree.toml` setup commands.
    Trust {
        /// Repository or worktree path (default: current directory).
        #[arg(long)]
        project: Option<PathBuf>,
        /// Require this exact SHA-256 fingerprint from `cagents work setup show`.
        #[arg(long)]
        fingerprint: Option<String>,
    },
    /// Revoke any recorded trust for the repository's `.cagents/worktree.toml` setup commands.
    Untrust {
        /// Repository or worktree path (default: current directory).
        #[arg(long)]
        project: Option<PathBuf>,
    },
    /// Copy approved files from `.cagents/worktree.toml` into a linked worktree and print the prepared command.
    Prepare {
        /// Path to the linked worktree to prepare.
        worktree: PathBuf,
        /// Repository or primary checkout path (default: inferred from the worktree).
        #[arg(long)]
        project: Option<PathBuf>,
        /// Skip copying and command preparation without modifying the worktree.
        #[arg(long)]
        skip: bool,
    },
    /// Copy approved files and run trusted `.cagents/worktree.toml` setup commands in a linked worktree.
    Run {
        /// Path to the linked worktree to set up.
        worktree: PathBuf,
        /// Repository or primary checkout path (default: inferred from the worktree).
        #[arg(long)]
        project: Option<PathBuf>,
        /// Skip copying and command execution without modifying the worktree.
        #[arg(long)]
        skip: bool,
    },
}

#[derive(Debug, Args)]
pub struct RemoveArgs {
    /// The card's branch, or its worktree's path.
    #[arg(required_unless_present = "landed")]
    pub item: Option<String>,
    /// Every worktree of the project whose work landed and which holds
    /// nothing else, instead of one card's.
    #[arg(long, conflicts_with_all = ["item", "snapshot", "discard", "fetch", "token"])]
    pub landed: bool,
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

#[derive(Debug, Default, PartialEq, Args)]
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
    "holder",
    "sessions",
    "active_at",
    "error",
];
