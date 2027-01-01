#[cfg(any(test, feature = "ui", feature = "test-support"))]
use super::standard_input;
use super::{PathBuf, parse_positive_seconds};

/// Short enough for an agent harness's default command timeout, so the
/// wait ends before the harness kills it and keeps holding the reply.
const DEFAULT_WAIT: &str = "90";

// A message given as an argument, in a file, or on standard input.
// Not a doc comment: it would become the summary of every command that
// flattens these options (see `deferred_commands_keep_their_own_summaries`).
#[derive(Debug, clap::Args)]
pub struct MessageArgs {
    /// The message; pass `--` before text beginning with `-`, or a lone `-` to read standard input.
    #[arg(value_name = "MESSAGE")]
    pub text: Option<String>,
    /// Read the message from this file, or from standard input for `-`.
    #[arg(long, value_name = "FILE", conflicts_with = "text")]
    pub file: Option<PathBuf>,
}

impl MessageArgs {
    /// Whether the message is read from standard input.
    #[cfg(any(test, feature = "ui", feature = "test-support"))]
    pub fn reads_stdin(&self) -> bool {
        self.text.as_deref().is_some_and(standard_input)
            || self.file.as_deref().is_some_and(standard_input)
    }
}

#[derive(Debug, clap::Args)]
pub struct SendArgs {
    /// An open agent's name, a session, lineage or agent ID (or at least four
    /// characters of one), or `parent` for the one that started you.
    /// For a shared name, your own agent wins. Use a full ID if a name and ID
    /// prefix point to different recipients. `DEVICE:NAME` is one on a saved
    /// device, as with `--device DEVICE`.
    #[arg(value_name = "SESSION")]
    pub to: String,
    #[command(flatten)]
    pub message: MessageArgs,
}

#[derive(Debug, clap::Args)]
pub struct SendCommandArgs {
    #[command(flatten)]
    pub send: SendArgs,
    /// Send even where it wakes a long inactive chat with a large context,
    /// which is otherwise refused with exit code 6.
    #[arg(long)]
    pub anyway: bool,
}

#[derive(Debug, clap::Args)]
pub struct AskArgs {
    #[command(flatten)]
    pub send: SendArgs,
    /// How long to wait for the reply, in seconds; a later one arrives as a
    /// message.
    #[arg(long, default_value = DEFAULT_WAIT, value_parser = parse_wait)]
    pub timeout: f64,
}

#[derive(Debug, clap::Args)]
pub struct ReplyArgs {
    /// The message to answer, by its ID or at least four characters of it.
    #[arg(value_name = "MESSAGE_ID")]
    pub id: String,
    #[command(flatten)]
    pub message: MessageArgs,
    /// Wait for the answer to this reply, as `ask` does.
    #[arg(long)]
    pub wait: bool,
    /// Maximum time to wait for a message or reply, in seconds.
    #[arg(long, default_value = DEFAULT_WAIT, value_parser = parse_wait, requires = "wait")]
    pub timeout: f64,
}

#[derive(Debug, clap::Args)]
pub struct InboxArgs {
    /// List recent messages, including those already received, rather than
    /// only new ones. New ones are shown whole; of the others, a page of the
    /// newest, each in its first lines.
    #[arg(long)]
    pub all: bool,
    #[arg(long, value_name = "N", requires = "all", help = super::LIMIT_HELP)]
    pub limit: Option<usize>,
    /// With --all: show messages already received whole, rather than their
    /// first lines. New messages are always shown whole.
    #[arg(long, requires = "all")]
    pub full: bool,
    /// Wait for a message if none is new.
    #[arg(long, conflicts_with = "all")]
    pub wait: bool,
    /// Maximum time to wait for a message or reply, in seconds.
    #[arg(long, default_value = DEFAULT_WAIT, value_parser = parse_wait, requires = "wait")]
    pub timeout: f64,
}

fn parse_wait(value: &str) -> Result<f64, String> {
    let seconds = parse_positive_seconds(value)?;
    let limit = crate::agent_execution::mailbox::MAX_WAIT_MS / 1000;
    if seconds > limit as f64 {
        return Err(format!("timeout must not exceed {limit} seconds"));
    }
    Ok(seconds)
}
