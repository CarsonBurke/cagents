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
        /// A directory inside the candidate's checkout on the daemon's device.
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
        /// Candidate UUID.
        id: Uuid,
        /// Replacement title.
        #[arg(long)]
        title: Option<String>,
        #[command(flatten)]
        description: Description,
    },
    /// List filed candidates, including candidates whose checkout or session ended.
    List {
        /// Show only candidates filed in this project's root directory.
        #[arg(long, value_name = "PATH")]
        project: Option<PathBuf>,
        #[command(flatten)]
        page: Page,
    },
    /// Show a candidate and its timeline.
    Show {
        /// Candidate UUID.
        id: Uuid,
        #[command(flatten)]
        page: Page,
    },
    /// Post a reply on a candidate's timeline.
    #[command(group(ArgGroup::new("body").required(true).args(["text", "file"])))]
    Comment {
        /// Candidate UUID.
        id: Uuid,
        #[command(flatten)]
        message: super::messages::MessageArgs,
    },
    /// Record the pull request that a candidate was promoted to.
    Close {
        /// Candidate UUID.
        id: Uuid,
        /// URL of the opened pull request.
        #[arg(long = "pr", value_name = "URL")]
        pull_request: String,
    },
    /// Mark a candidate as discarded and keep its timeline.
    Discard {
        /// Candidate UUID.
        id: Uuid,
    },
    /// Send your feedback to the authoring session or a new session.
    #[command(
        group(ArgGroup::new("destination").required(true).args(["author", "new_session"])),
        group(ArgGroup::new("body").required(true).args(["text", "file", "review_file"]))
    )]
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
    /// Candidate UUID.
    pub id: Uuid,
    /// Send to the authoring session.
    #[arg(long)]
    pub author: bool,
    /// Start a session in the candidate's checkout and channel.
    #[arg(long)]
    pub new_session: bool,
    /// Provider for a new session. Omit for Auto.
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
    #[arg(long, value_name = "FILE")]
    pub review_file: Option<PathBuf>,
}
