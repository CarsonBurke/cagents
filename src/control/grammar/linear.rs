use clap::{Args, Subcommand, ValueEnum};
use std::path::PathBuf;

#[derive(Debug, Args)]
pub struct LinearCommand {
    /// Name of the workspace whose key to use, saved with `linear key set` or
    /// in CAGENTS_LINEAR_API_KEY_<NAME>.
    #[arg(long, global = true)]
    pub workspace: Option<String>,
    #[command(subcommand)]
    pub command: Operation,
}

#[derive(Debug, Subcommand)]
#[command(defer = true)]
pub enum Operation {
    /// Read an issue.
    Issue {
        #[command(flatten)]
        target: IssueTarget,
        #[arg(long)]
        #[arg(help = "Include the complete issue, comments, attachments, children and relations.")]
        full: bool,
    },
    /// Read a page of comments, including Markdown image URLs.
    Comments {
        #[command(flatten)]
        target: Target,
        #[command(flatten)]
        page: Page,
    },
    /// List links attached to an issue, such as pull requests.
    Attachments {
        #[command(flatten)]
        target: Target,
        #[command(flatten)]
        page: Page,
    },
    /// Read child issues and their descriptions.
    Children {
        #[command(flatten)]
        target: Target,
        #[command(flatten)]
        page: Page,
    },
    /// List an issue's relations, outgoing by default.
    Relations {
        #[command(flatten)]
        target: Target,
        #[command(flatten)]
        page: Page,
        #[arg(long)]
        #[arg(help = "List incoming relations instead of outgoing ones.")]
        inverse: bool,
    },
    /// Search issues in the selected workspace.
    Search {
        #[arg(help = "Search text for matching issues.")]
        query: String,
        #[command(flatten)]
        page: Page,
    },
    /// List issues with optional team, state, assignee, and priority filters.
    #[command(visible_alias = "list-issues", alias = "ls")]
    List {
        #[command(flatten)]
        page: Page,
        #[arg(long)]
        #[arg(help = "Team ID, key, or unique team name.")]
        team: Option<String>,
        #[arg(long)]
        #[arg(help = "Workflow state ID or unique name.")]
        state: Option<String>,
        #[arg(long)]
        #[arg(help = "Assignee ID, email, or unique name; use none to clear.")]
        assignee: Option<String>,
        #[arg(long, value_parser = priority)]
        #[arg(help = "Priority: none, urgent, high, normal or low, or its number, 0 through 4.")]
        priority: Option<u8>,
    },
    /// Discover teams, workflow states, labels, and members.
    Team {
        #[command(subcommand)]
        command: TeamCommand,
    },
    /// Discover projects in the selected workspace.
    Project {
        #[command(subcommand)]
        command: ProjectCommand,
    },
    /// Create an issue, or update one.
    #[command(
        visible_alias = "save-issue",
        after_help = "--id or --current names the issue to update. Names must resolve uniquely."
    )]
    Create(Save),
    /// Set one common issue field.
    Set {
        #[command(flatten)]
        target: Target,
        #[arg(value_enum)]
        #[arg(help = "Issue field to change.")]
        field: Field,
        #[arg(
            help = "New field value; none clears an assignee, project, parent, estimate or due date."
        )]
        value: String,
    },
    /// Change an issue's workflow state.
    Status {
        #[command(subcommand)]
        command: StatusCommand,
    },
    /// Add a Markdown comment to an issue.
    Comment {
        #[command(subcommand)]
        command: CommentCommand,
    },
    /// Attach an HTTP(S) link to an issue.
    Attach {
        #[command(flatten)]
        target: Target,
        #[arg(long)]
        #[arg(help = "HTTP(S) URL to attach.")]
        url: String,
        #[arg(long)]
        #[arg(help = "Title of the issue or attached link.")]
        title: String,
    },
    /// Add, remove, or replace issue labels.
    Label {
        #[command(subcommand)]
        command: LabelCommand,
    },
    /// Create or remove a relation between issues.
    Relation {
        #[command(subcommand)]
        command: RelationCommand,
    },
    /// Save a validated issue UUID and credential alias for this worktree.
    Link {
        #[arg(help = "The stable resource ID.")]
        id: String,
    },
    /// Remove this worktree's ticket link without contacting Linear.
    Unlink,
    /// Save or remove the Linear API key in the desktop keyring, where every
    /// session finds it.
    Key {
        #[command(subcommand)]
        command: KeyCommand,
    },
}
#[derive(Debug, Subcommand)]
pub enum KeyCommand {
    /// Check a personal API key with Linear and save it.
    #[command(
        after_help = "The key is asked for, or read from standard input when that isn't a terminal. \
                      With `linear --workspace NAME`, it is that workspace's key. A key in the \
                      environment is used before a saved one."
    )]
    Set,
    /// Remove the saved key.
    #[command(alias = "rm")]
    Remove,
}
#[derive(Debug, Args)]
pub struct Target {
    /// Issue identifier, UUID, or official Linear issue URL.
    #[arg(long, required_unless_present = "current", conflicts_with = "current")]
    pub id: Option<String>,
    /// Use this Git worktree's explicitly linked issue and workspace.
    #[arg(long)]
    pub current: bool,
}
#[derive(Debug, Args)]
pub struct IssueTarget {
    #[arg(required_unless_present = "current", conflicts_with = "current")]
    #[arg(help = "The stable resource ID.")]
    pub id: Option<String>,
    #[arg(long)]
    #[arg(help = "Use the issue linked to this Git worktree.")]
    pub current: bool,
}
impl From<IssueTarget> for Target {
    fn from(t: IssueTarget) -> Self {
        Self {
            id: t.id,
            current: t.current,
        }
    }
}
#[derive(Debug, Args)]
pub struct Page {
    #[arg(long, value_parser=clap::value_parser!(u16).range(1..=100), help = super::PAGE_HELP)]
    pub limit: Option<u16>,
    /// Continue from the preceding pageInfo.endCursor.
    #[arg(long, visible_alias = "cursor")]
    pub after: Option<String>,
}

/// A priority by Linear's number or its name, as listings print it.
pub fn priority(value: &str) -> Result<u8, String> {
    match value.to_ascii_lowercase().as_str() {
        "0" | "none" => Ok(0),
        "1" | "urgent" => Ok(1),
        "2" | "high" => Ok(2),
        "3" | "normal" | "medium" => Ok(3),
        "4" | "low" => Ok(4),
        _ => Err("Use none, urgent, high, normal or low, or 0 through 4".into()),
    }
}

#[derive(Debug, Subcommand)]
#[command(defer = true)]
pub enum TeamCommand {
    /// List teams in the selected workspace.
    #[command(alias = "ls")]
    List {
        #[command(flatten)]
        page: Page,
    },
    /// List workflow states for a team.
    States {
        #[arg(help = "Team ID, key, or unique team name.")]
        team: String,
        #[command(flatten)]
        page: Page,
    },
    /// List labels for a team.
    Labels {
        #[arg(help = "Team ID, key, or unique team name.")]
        team: String,
        #[command(flatten)]
        page: Page,
    },
    /// List members of a team.
    Members {
        #[arg(help = "Team ID, key, or unique team name.")]
        team: String,
        #[command(flatten)]
        page: Page,
    },
}
#[derive(Debug, Subcommand)]
#[command(defer = true)]
pub enum ProjectCommand {
    /// List projects in the selected workspace.
    #[command(alias = "ls")]
    List {
        #[command(flatten)]
        page: Page,
    },
}
#[derive(Debug, Args)]
pub struct Save {
    #[arg(long, conflicts_with = "current")]
    #[arg(help = "The stable resource ID.")]
    pub id: Option<String>,
    #[arg(long)]
    #[arg(help = "Use the issue linked to this Git worktree.")]
    pub current: bool,
    #[arg(long)]
    #[arg(help = "Team ID, key, or unique team name.")]
    pub team: Option<String>,
    #[arg(long)]
    #[arg(help = "Title of the issue or attached link.")]
    pub title: Option<String>,
    /// Markdown file, or - to read stdin (maximum 2 MiB).
    #[arg(long)]
    pub body_file: Option<PathBuf>,
    #[arg(long, conflicts_with = "parent_current")]
    #[arg(help = "Parent issue identifier or UUID; use none to clear.")]
    pub parent: Option<String>,
    #[arg(long)]
    #[arg(help = "Use this worktree’s linked issue as the parent.")]
    pub parent_current: bool,
    #[arg(long)]
    #[arg(help = "Workflow state ID or unique name.")]
    pub status: Option<String>,
    #[arg(long)]
    #[arg(help = "Assignee ID, email, or unique name; use none to clear.")]
    pub assignee: Option<String>,
    #[arg(long)]
    #[arg(help = "Project ID or unique name; use none to clear.")]
    pub project: Option<String>,
    #[arg(long, value_delimiter = ',')]
    #[arg(help = "Label names or IDs; comma-separate option values.")]
    pub labels: Option<Vec<String>>,
    #[arg(long, value_parser = priority)]
    #[arg(help = "Priority: none, urgent, high, normal or low, or its number, 0 through 4.")]
    pub priority: Option<u8>,
    #[arg(long, value_parser=clap::value_parser!(u32).range(0..=2147483647))]
    #[arg(help = "Nonnegative issue estimate.")]
    pub estimate: Option<u32>,
    #[arg(long)]
    #[arg(help = "Due date in YYYY-MM-DD format; use none to clear.")]
    pub due_date: Option<String>,
    /// UUID for reconciling an uncertain create result. No automatic write retries.
    #[arg(long)]
    pub request_id: Option<uuid::Uuid>,
}
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Field {
    Title,
    Description,
    Status,
    Assignee,
    Project,
    Parent,
    Priority,
    Estimate,
    DueDate,
}
#[derive(Debug, Subcommand)]
#[command(defer = true)]
pub enum StatusCommand {
    /// Set an issue workflow state.
    Set {
        #[command(flatten)]
        target: Target,
        #[arg(help = "Workflow state ID or unique name.")]
        state: String,
    },
}
#[derive(Debug, Subcommand)]
#[command(defer = true)]
pub enum CommentCommand {
    /// Add a Markdown comment to an issue.
    Add {
        #[command(flatten)]
        target: Target,
        #[arg(
            long,
            conflicts_with = "body_file",
            required_unless_present = "body_file"
        )]
        #[arg(help = "Markdown comment text.")]
        body: Option<String>,
        #[arg(long)]
        #[arg(help = "Markdown file; use - to read standard input (maximum 2 MiB).")]
        body_file: Option<PathBuf>,
        #[arg(long)]
        #[arg(help = "Stable retry UUID; reuse it when retrying the same request.")]
        request_id: Option<uuid::Uuid>,
    },
}
#[derive(Debug, Subcommand)]
#[command(defer = true)]
pub enum LabelCommand {
    /// Add labels without removing current labels.
    Add {
        #[command(flatten)]
        target: Target,
        #[arg(help = "Label names or IDs as separate arguments; quote names with spaces.")]
        labels: Vec<String>,
    },
    /// Remove the named labels from an issue.
    #[command(alias = "rm")]
    Remove {
        #[command(flatten)]
        target: Target,
        #[arg(help = "Label names or IDs as separate arguments; quote names with spaces.")]
        labels: Vec<String>,
    },
    /// Replace the complete issue label set.
    Set {
        #[command(flatten)]
        target: Target,
        #[arg(help = "Label names or IDs as separate arguments; quote names with spaces.")]
        labels: Vec<String>,
    },
}
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum RelationType {
    Blocks,
    Duplicate,
    Related,
    Similar,
}
#[derive(Debug, Subcommand)]
#[command(defer = true)]
pub enum RelationCommand {
    /// Create a typed relation between two issues.
    Add {
        #[command(flatten)]
        target: Target,
        #[arg(help = "Related issue identifier, UUID or URL.")]
        related: String,
        #[arg(long, value_enum)]
        #[arg(help = "Relation type to create.")]
        kind: RelationType,
        #[arg(long)]
        #[arg(help = "Stable retry UUID; reuse it when retrying the same request.")]
        request_id: Option<uuid::Uuid>,
    },
    /// Remove by the relation UUID shown by issue --full.
    #[command(alias = "rm")]
    Remove {
        /// The stable resource ID.
        id: uuid::Uuid,
    },
}

#[cfg(any(test, feature = "ui", feature = "test-support"))]
impl LinearCommand {
    /// Whether the command reads a body from standard input, as the CLI does for `--body-file -`.
    pub fn reads_stdin(&self) -> bool {
        let body_file = match &self.command {
            Operation::Key {
                command: KeyCommand::Set,
            } => return true,
            Operation::Create(save) => &save.body_file,
            Operation::Comment {
                command: CommentCommand::Add { body_file, .. },
            } => body_file,
            _ => return false,
        };
        body_file.as_deref().is_some_and(super::standard_input)
    }

    /// What the command does, as the verb a transcript step opens with, and
    /// what it did it to. Empty where the verb says it all.
    pub fn describe(&self) -> (&'static str, String) {
        fn ticket(id: &Option<String>) -> String {
            id.clone()
                .unwrap_or_else(|| "this checkout's ticket".to_owned())
        }
        let issue = |target: &Target| ticket(&target.id);
        match &self.command {
            Operation::Issue { target, .. } => ("Read ticket", ticket(&target.id)),
            Operation::Comments { target, .. } => ("Read comments on", issue(target)),
            Operation::Attachments { target, .. } => ("Read links on", issue(target)),
            Operation::Children { target, .. } => ("Read sub-issues of", issue(target)),
            Operation::Relations { target, .. } => ("Read relations of", issue(target)),
            Operation::Search { query, .. } => ("Searched tickets for", query.clone()),
            Operation::List { .. } => ("Listed tickets", String::new()),
            Operation::Team { .. } => ("Read Linear teams", String::new()),
            Operation::Project { .. } => ("Listed Linear projects", String::new()),
            Operation::Create(save) if save.id.is_some() || save.current => {
                ("Updated ticket", ticket(&save.id))
            }
            Operation::Create(save) => ("Created ticket", save.title.clone().unwrap_or_default()),
            Operation::Set { target, .. }
            | Operation::Label {
                command:
                    LabelCommand::Add { target, .. }
                    | LabelCommand::Remove { target, .. }
                    | LabelCommand::Set { target, .. },
            } => ("Updated ticket", issue(target)),
            Operation::Status {
                command: StatusCommand::Set { target, state },
            } => ("Moved ticket", format!("{} to {state}", issue(target))),
            Operation::Comment {
                command: CommentCommand::Add { target, .. },
            } => ("Commented on", issue(target)),
            Operation::Attach { target, .. } => ("Attached a link to", issue(target)),
            Operation::Relation {
                command:
                    RelationCommand::Add {
                        target, related, ..
                    },
            } => ("Related", format!("{} to {related}", issue(target))),
            Operation::Relation {
                command: RelationCommand::Remove { .. },
            } => ("Removed a ticket relation", String::new()),
            Operation::Link { id } => ("Linked this checkout to", id.clone()),
            Operation::Unlink => ("Unlinked this checkout's ticket", String::new()),
            Operation::Key {
                command: KeyCommand::Set,
            } => ("Saved a Linear key", String::new()),
            Operation::Key {
                command: KeyCommand::Remove,
            } => ("Removed a Linear key", String::new()),
        }
    }
}
