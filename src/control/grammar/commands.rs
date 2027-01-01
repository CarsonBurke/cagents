#[cfg(any(test, feature = "ui", feature = "test-support"))]
use super::standard_input;
use super::{PathBuf, Subcommand, agents::WaitArgs};
use crate::{
    account::reference::AccountRef,
    model::{AgentId, RunId},
};
use uuid::Uuid;

#[derive(Debug, Subcommand)]
#[command(defer = true)]
pub enum CommandCommand {
    /// List saved commands.
    #[command(alias = "ls")]
    List {
        /// Continue after the last command ID in the previous page.
        #[arg(long)]
        after: Option<Uuid>,
        #[arg(long, value_parser = page_limit, help = super::PAGE_HELP)]
        limit: Option<u32>,
    },
    /// Show a command's definition and revision.
    Show {
        /// Saved command name or UUID.
        #[arg(value_name = "NAME_OR_UUID")]
        command: String,
    },
    /// Save a command, or propose it for the user's approval.
    // The CLI's tests read the JSON.
    #[command(after_help = r#"A definition:

{
  "name": "review-pr",
  "description": "Review a pull request",
  "accepts": "pull_request",
  "prompt": "Review {{pr.url}} and list what must change.",
  "variants": [{ "provider": "claude" }]
}

- "accepts" is "nothing", "pull_request" or "issue"; left out, it is "nothing".
- "variants" are its agents in order of preference. Each also takes "model", "permission_mode" and "reasoning_effort".
- "input_label" asks for text under that name, which {{input}} places in the prompt.
- "accounts" is "auto" or {"pinned": [ACCOUNT_ID]}, and "session" is "foreground" or "background"."#)]
    Create {
        /// JSON definition file. Use - to read standard input.
        #[arg(long)]
        definition: PathBuf,
        /// Reuse this ID if you retry a proposal.
        #[arg(long)]
        request_id: Option<Uuid>,
    },
    /// Edit a saved revision, or propose the edit for the user's approval.
    #[command(
        after_help = "The definition replaces every field: start from the one `show` prints with --json."
    )]
    Edit {
        /// Saved command name or UUID.
        #[arg(value_name = "NAME_OR_UUID")]
        command: String,
        /// Exact revision from command show.
        #[arg(long)]
        revision: u64,
        /// JSON definition file. Use - to read standard input.
        #[arg(long)]
        definition: PathBuf,
        /// Reuse this ID if you retry a proposal.
        #[arg(long)]
        request_id: Option<Uuid>,
    },
    /// Remove a command and retain its run history.
    #[command(alias = "rm")]
    Remove {
        /// Saved command name or UUID.
        #[arg(value_name = "NAME_OR_UUID")]
        command: String,
        /// Exact revision from command show.
        #[arg(long)]
        revision: u64,
    },
    /// Run a saved command on the selected subject.
    #[command(
        after_help = "In a cagents chat or terminal, --wait also returns when a message arrives. Exit code 5 means the run or message needs your attention."
    )]
    Run {
        /// Saved command name or UUID.
        #[arg(value_name = "NAME_OR_UUID")]
        command: String,
        /// Exact revision to run. Defaults to the current revision.
        #[arg(long)]
        revision: Option<u64>,
        /// GitHub pull request URL or number in the selected project.
        #[arg(long, value_name = "URL|N", conflicts_with = "issue")]
        pr: Option<String>,
        /// GitHub issue URL or number in the selected project.
        #[arg(long, value_name = "URL|N")]
        issue: Option<String>,
        /// Text for the command's input field, up to 4 KiB.
        #[arg(long)]
        input: Option<String>,
        /// Path within an open project. Without a subject URL or agent, defaults to the current directory. A subject URL of another repository runs in that repository's project instead, and the answer says so.
        #[arg(long)]
        project: Option<PathBuf>,
        /// Send to this existing agent ID.
        #[arg(long)]
        agent: Option<AgentId>,
        /// Use this account for this run, by email, label, the part of its email before @ (such as plan1), or ID.
        #[arg(long)]
        account: Option<AccountRef>,
        /// Reuse this request ID if you retry the same run.
        #[arg(long, value_name = "UUID")]
        idempotency_key: Option<Uuid>,
        #[command(flatten)]
        wait: WaitArgs,
    },
    /// List a command's past and in-progress runs.
    History {
        /// Command name or UUID. Use the UUID for a removed command.
        #[arg(value_name = "NAME_OR_UUID")]
        command: String,
        /// Last acceptance time in milliseconds from the previous page.
        #[arg(long, requires = "before_run")]
        before_ms: Option<u64>,
        /// Last run ID from the previous page.
        #[arg(long, requires = "before_ms")]
        before_run: Option<RunId>,
        #[arg(long, value_parser = page_limit, help = super::PAGE_HELP)]
        limit: Option<u32>,
    },
    /// List pending proposals or inspect one proposal's full definition.
    Proposals {
        /// Show this proposal.
        #[arg(conflicts_with_all = ["after", "limit"])]
        id: Option<Uuid>,
        /// Continue after the last proposal ID in the previous page.
        #[arg(long)]
        after: Option<Uuid>,
        #[arg(long, value_parser = page_limit, help = super::PAGE_HELP)]
        limit: Option<u32>,
    },
    /// Approve the exact definition shown in a proposal.
    Approve {
        /// Pending proposal UUID from command proposals.
        id: Uuid,
        /// Exact revision from command proposals.
        #[arg(long)]
        revision: u64,
    },
    /// Reject a pending proposal.
    #[command(alias = "decline")]
    Reject {
        /// Pending proposal UUID from command proposals.
        id: Uuid,
        /// Exact revision from command proposals.
        #[arg(long)]
        revision: u64,
    },
}

impl CommandCommand {
    #[cfg(any(test, feature = "ui", feature = "test-support"))]
    pub(crate) fn reads_stdin(&self) -> bool {
        match self {
            Self::Create { definition, .. } | Self::Edit { definition, .. } => {
                standard_input(definition)
            }
            _ => false,
        }
    }
}

fn page_limit(value: &str) -> Result<u32, String> {
    let max = crate::commands::MAX_PAGE;
    value
        .parse()
        .ok()
        .filter(|&limit| (1..=max as u32).contains(&limit))
        .ok_or_else(|| format!("Choose a page size from 1 through {max}"))
}
