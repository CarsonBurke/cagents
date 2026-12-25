use std::path::PathBuf;

#[derive(Debug, clap::Args)]
pub struct ResumeArgs {
    /// Chats to resume: an open agent's name, or a session, lineage or agent
    /// ID or at least four characters of one, as `cagents send` takes.
    #[arg(value_name = "SESSION", conflicts_with_all = ["channel", "all", "project", "list"])]
    pub sessions: Vec<String>,
    /// List the stopped chats in scope that can be resumed, and why each
    /// stopped, without resuming any. With no scope, lists every project's.
    #[arg(long)]
    pub list: bool,
    /// Resume every stopped chat in this channel, by its title, its ID or at
    /// least four characters of that, or in yours when none is given.
    #[arg(long, value_name = "CHANNEL", num_args = 0..=1, default_missing_value = "",
        conflicts_with_all = ["all", "project"])]
    pub channel: Option<String>,
    /// Resume every stopped chat in every project.
    #[arg(long, conflicts_with = "project")]
    pub all: bool,
    /// Resume every stopped chat in the open project with this name, or
    /// containing this path.
    #[arg(long)]
    pub project: Option<PathBuf>,
    /// Only a listing takes it: a resume resumes every session in scope.
    #[arg(long, value_name = "N", help = super::LIMIT_HELP, conflicts_with = "sessions")]
    pub limit: Option<usize>,
}
