use clap::{ArgGroup, Args, Subcommand};
use std::path::PathBuf;
use uuid::Uuid;

use crate::{
    account::reference::AccountRef,
    agent::Provider,
    candidates::{DEFAULT_LIMIT, MAX_LIMIT},
};

use super::agents::parse_provider;

#[derive(Debug, Subcommand)]
#[command(defer = true)]
pub enum CandidateCommand {
    /// File the work on a Git branch for review.
    Create {
        /// Candidate title.
        title: String,
        #[command(flatten)]
        description: Description,
        /// A directory inside the candidate's worktree, on the computer
        /// this command acts on.
        /// Defaults to the current directory.
        #[arg(long, value_name = "PATH")]
        directory: Option<PathBuf>,
        /// The branch the candidate would merge into.
        #[arg(long, value_name = "BRANCH")]
        base_branch: Option<String>,
        /// Candidate UUID to use, including when retrying a previous create.
        #[arg(long, value_name = "UUID")]
        id: Option<Uuid>,
    },
    /// Change a candidate's title or Markdown description.
    #[command(group(ArgGroup::new("changes").required(true).multiple(true).args(["title", "description", "description_file"])))]
    Update {
        /// Candidate ID, or at least four characters of it, from
        /// `cagents candidates list`.
        id: String,
        /// Replacement title.
        #[arg(long)]
        title: Option<String>,
        #[command(flatten)]
        description: Description,
    },
    /// List filed candidates, including candidates whose worktree is gone or whose chat ended.
    #[command(visible_alias = "ls")]
    List {
        /// Show only candidates filed in this project's root directory.
        #[arg(long, value_name = "PATH")]
        project: Option<PathBuf>,
        #[command(flatten)]
        page: Page,
    },
    /// Show a candidate and its timeline.
    Show {
        /// Candidate ID, or at least four characters of it, from
        /// `cagents candidates list`.
        id: String,
        #[command(flatten)]
        page: Page,
    },
    /// Post a reply on a candidate's timeline.
    Comment {
        /// Candidate ID, or at least four characters of it, from
        /// `cagents candidates list`.
        id: String,
        #[command(flatten)]
        message: super::messages::MessageArgs,
    },
    /// Record the pull request that a candidate was promoted to.
    Close {
        /// Candidate ID, or at least four characters of it, from
        /// `cagents candidates list`.
        id: String,
        /// URL of the opened pull request.
        #[arg(long = "pr", value_name = "URL")]
        pull_request: String,
    },
    /// Mark a candidate as discarded and keep its timeline.
    Discard {
        /// Candidate ID, or at least four characters of it, from
        /// `cagents candidates list`.
        id: String,
    },
    /// Send your feedback to the chat that wrote it, or a new one. An agent needs Full approvals.
    #[command(group(ArgGroup::new("destination").required(true).args(["author", "new_session"])))]
    Feedback(FeedbackArgs),
}

#[derive(Debug, Args)]
pub struct Description {
    /// Markdown description. A lone `-` reads Markdown from standard input.
    #[arg(long, value_name = "MARKDOWN", allow_hyphen_values = true)]
    pub description: Option<String>,
    /// Read the Markdown description from this file.
    #[arg(long, value_name = "FILE", conflicts_with = "description")]
    pub description_file: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct Page {
    /// Read the previous page using the earlier cursor from the last response.
    #[arg(long, value_name = "CURSOR", value_parser = clap::value_parser!(i64).range(1..))]
    pub before: Option<i64>,
    /// Maximum number of candidates or events in this page.
    #[arg(long, default_value_t = DEFAULT_LIMIT, value_parser = clap::value_parser!(u16).range(1..=i64::from(MAX_LIMIT)))]
    pub limit: u16,
}

#[derive(Debug, Args)]
pub struct FeedbackArgs {
    /// Candidate ID, or at least four characters of it, from
    /// `cagents candidates list`.
    pub id: String,
    /// Send to the chat that wrote it.
    #[arg(long)]
    pub author: bool,
    /// Start a chat in the candidate's worktree and channel.
    #[arg(long)]
    pub new_session: bool,
    /// Provider for a new chat. Omit for Auto.
    #[arg(long, value_parser = parse_provider, conflicts_with = "author")]
    pub provider: Option<Provider>,
    /// Account, by email, label, the part of its email before @ (such as plan1), or ID. Omit for Auto.
    #[arg(long, conflicts_with = "author")]
    pub account: Option<AccountRef>,
    /// Feedback UUID to use, including when retrying the same feedback.
    #[arg(long, value_name = "UUID")]
    pub feedback_id: Option<Uuid>,
    #[command(flatten)]
    pub message: super::messages::MessageArgs,
    /// Read inline feedback as a JSON array of objects with file, line, commit and text fields.
    #[arg(long, value_name = "FILE", conflicts_with_all = ["text", "file"])]
    pub review_file: Option<PathBuf>,
}
