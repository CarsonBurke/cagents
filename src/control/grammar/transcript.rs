use super::FIELDS_HELP;
use crate::agent_execution::transcript::{DEFAULT_LIMIT, MAX_LIMIT};

#[derive(Debug, clap::Args)]
pub struct TranscriptArgs {
    /// An open agent's name; a session, lineage or agent ID, or at least four
    /// characters of one; or `parent`, the one that started you.
    #[arg(value_name = "SESSION")]
    pub session: String,
    /// How many messages to show, newest last; tool calls and notices
    /// between them come along. `--markdown` takes the whole conversation
    /// unless given this [default: 10].
    #[arg(long, short = 'n',
        value_parser = clap::value_parser!(u16).range(1..=i64::from(MAX_LIMIT)))]
    pub limit: Option<u16>,
    /// Show the page before this entry: the cursor the previous page's hint
    /// gives, or an entry ID from `--json`.
    #[arg(long, value_name = "CURSOR")]
    pub before: Option<String>,
    /// List each tool call with its result, instead of a count per run.
    #[arg(long)]
    pub tools: bool,
    /// Lift the usual limit on each message and tool output. One too large
    /// for the page is still cut, saying how much was left out.
    #[arg(long)]
    pub full: bool,
    /// Go on printing entries as the session adds them, until it exits or is
    /// closed. Tool calls appear once they finish. With `--json`, each entry
    /// is a line of its own.
    #[arg(long, short = 'f', conflicts_with_all = ["before", "markdown"])]
    pub follow: bool,
    /// Print the whole conversation as Markdown, without the usual limit on
    /// each message, to save as a file.
    #[arg(long, conflicts_with_all = ["before", "fields"])]
    pub markdown: bool,
    #[arg(long, value_name = "FIELDS", value_delimiter = ',', help = FIELDS_HELP,
        value_parser = clap::builder::PossibleValuesParser::new(FIELDS))]
    pub fields: Vec<String>,
}

impl TranscriptArgs {
    pub fn selects_fields(&self) -> bool {
        !self.fields.is_empty()
    }

    /// How many messages a page holds.
    pub fn page(&self) -> u16 {
        self.limit.unwrap_or(DEFAULT_LIMIT)
    }
}

/// The fields `--json` reports for an entry, which `--fields` selects from.
pub const FIELDS: &[&str] = &[
    "id",
    "at",
    "kind",
    "from",
    "summary",
    "name",
    "status",
    "text",
    "omitted",
    "commentary",
    "output",
    "output_omitted",
    "calls",
    "failed",
    "edited",
    "more_edited",
];
