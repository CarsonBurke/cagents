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
        after_help = "The holder is the chat or terminal that last opened the pull request, pushed to its branch or edited files there, itself or through a subagent."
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
        #[arg(long, value_name = "N", help = super::LIMIT_HELP)]
        limit: Option<usize>,
    },
    /// Pin a card to a column, overriding the column its state implies.
    Pin {
        /// The card's branch, or its worktree's path.
        item: String,
        /// active, started (or in-progress), in-review, landed or stale.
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
    /// Merge a pull request on GitHub, or say what merging it would do.
    #[command(
        after_help = "Merges the commit the plan shows, the way GitHub offers first in its repository. \
            Conflicts, a draft and the base's own rules hold a merge back. A check that failed or still \
            runs, or a review that asks for changes, stops it unless --anyway is given. --dry-run shows the plan."
    )]
    Merge(MergeArgs),
    /// Remove a card's worktree, or every landed one, keeping the branch.
    #[command(
        visible_alias = "remove",
        after_help = "Removal is refused while a chat, terminal or process uses the worktree, and unless \
            nothing unsaved would be lost or --snapshot or --discard says what happens to it. \
            --dry-run shows the plan. --landed leaves out every worktree that would lose \
            anything, ignored files such as .env included."
    )]
    Rm(RemoveArgs),
    /// Bring back a removed worktree with the unsaved work its removal kept.
    #[command(
        after_help = "The worktree is made again where it was, on its branch if that hasn't moved on, with its \
            staged, changed and new files. Ignored files, such as .env, are not in a snapshot. \
            The snapshot stays."
    )]
    Restore {
        /// The snapshot, as `cagents work snapshots` names it; the part after
        /// the last slash is enough.
        snapshot: String,
        /// Only the open project with this name, or containing this path.
        /// The default is every project.
        #[arg(long)]
        project: Option<PathBuf>,
    },
    /// List the snapshots worktree removals kept, newest first.
    #[command(
        after_help = "Bring a worktree back with `cagents work restore SNAPSHOT`, or restore into another with `git stash apply --index REF` in any worktree of its project, on the device it was taken on."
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
            comment goes to no agent on its own, and not to GitHub. You and agents with Full approvals can add, edit or remove one; other agents can read them."
    )]
    Comments {
        #[command(subcommand)]
        command: Option<WorkCommentsCommand>,
    },
    /// List or change the steward queue: work you marked for your automations.
    #[command(
        after_help = "Alone, `cagents work steward` lists the queue. An automation of yours that starts \
            on the steward queue takes one item per run, in its worktree and with your own \
            prompt. You and agents with Full approvals can change the queue; other agents can read it."
    )]
    Steward {
        #[command(subcommand)]
        command: Option<WorkStewardCommand>,
    },
    /// Inspect, initialize, trust, untrust, prepare, or run a repository's `.cagents/worktree.toml` setup.
    Setup {
        #[command(subcommand)]
        command: WorkSetupCommand,
    },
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
        /// The comment's ID, or at least four characters of it, from
        /// `cagents work comments`.
        id: String,
        #[command(flatten)]
        message: super::messages::MessageArgs,
    },
    /// Remove a comment that waits.
    #[command(alias = "rm")]
    Remove {
        /// The comment's ID, or at least four characters of it, from
        /// `cagents work comments`.
        id: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum WorkStewardCommand {
    /// Put cards at the end of the queue, in this order.
    #[command(
        after_help = "A card that already waits keeps its place and takes the mode given here. One that finished is queued again."
    )]
    Add {
        /// Each card's branch, its worktree's path, or its pull request's
        /// number or address.
        #[arg(required = true, value_name = "ITEM")]
        items: Vec<String>,
        /// Have it merged too. Without this, merging is left to you.
        #[arg(long)]
        merge: bool,
        /// The open project the cards belong to, by name or path. The
        /// default is the project containing the current directory.
        #[arg(long)]
        project: Option<PathBuf>,
    },
    /// Move a card that waits.
    #[command(group(clap::ArgGroup::new("place").required(true).args(["first", "last", "before"])))]
    Move {
        /// Its branch, worktree's path, pull request or ID, from `cagents work steward`.
        item: String,
        /// Have it taken next.
        #[arg(long)]
        first: bool,
        /// Have it taken after all others.
        #[arg(long)]
        last: bool,
        /// Have it taken right before this one.
        #[arg(long, value_name = "ITEM")]
        before: Option<String>,
    },
    /// Take cards off the queue. One an agent works on stays until its run ends.
    #[command(alias = "rm")]
    Remove {
        /// Each card's branch, worktree's path, pull request or ID, from `cagents work steward`.
        #[arg(required = true, value_name = "ITEM")]
        items: Vec<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum WorkSetupCommand {
    /// Generate a starter `.cagents/worktree.toml` in the repository's main checkout.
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
    /// Approve the current `.cagents/worktree.toml` setup commands.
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
        /// Repository or main checkout path (default: inferred from the worktree).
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
        /// Repository or main checkout path (default: inferred from the worktree).
        #[arg(long)]
        project: Option<PathBuf>,
        /// Skip copying and command execution without modifying the worktree.
        #[arg(long)]
        skip: bool,
    },
}

#[derive(Debug, clap::Args)]
pub struct MergeArgs {
    /// A pull request's number in this project, its URL or OWNER/REPO#N; a
    /// card's branch, or its worktree's path. A shell reads `#123` as a
    /// comment unless quoted, so give `123`.
    #[arg(value_name = "NUMBER|URL|BRANCH|PATH")]
    pub subject: String,
    /// The open project it is in, by name or path. The default is the
    /// project containing the current directory.
    #[arg(long)]
    pub project: Option<PathBuf>,
    /// Merge only if it is still at this commit: its full name, or its first
    /// 7 characters or more.
    #[arg(long, value_name = "COMMIT")]
    pub head: Option<String>,
    /// The title of the commit it makes, instead of the one GitHub proposes.
    #[arg(long)]
    pub title: Option<String>,
    /// The text of that commit below its title, instead of the one GitHub
    /// proposes.
    #[arg(long)]
    pub body: Option<String>,
    /// Merge despite what the plan says is against it, such as a failed check.
    #[arg(long)]
    pub anyway: bool,
    /// Show what merging it would do, and merge nothing.
    #[arg(long, conflicts_with = "yes")]
    pub dry_run: bool,
    /// Confirm the merge.
    #[arg(long, short)]
    pub yes: bool,
}

#[derive(Debug, clap::Args)]
pub struct RemoveArgs {
    /// The card's branch, or its worktree's path.
    #[arg(required_unless_present = "landed")]
    pub item: Option<String>,
    /// Every worktree of the project whose work landed and which holds
    /// nothing else, instead of one card's.
    #[arg(long, conflicts_with_all = ["item", "snapshot", "discard", "token"])]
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
    /// Only cards in this column: active, started (or in-progress), in-review,
    /// landed or stale.
    #[arg(long)]
    pub column: Option<Column>,
    /// Rescan the projects and poll GitHub first instead of reading the
    /// background service's latest facts.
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
    "sent_back",
    "sessions",
    "active_at",
    "error",
];
