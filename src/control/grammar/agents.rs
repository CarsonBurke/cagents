#[cfg(any(test, feature = "ui", feature = "test-support"))]
use super::standard_input;
use super::{FIELDS_HELP, Handle, PathBuf, Subcommand, parse_positive_seconds};
use crate::{
    account::reference::AccountRef,
    agent::Provider,
    model::{AgentId, ChannelId, id_prefix},
};

/// What the commands that act on any session's agent take.
const ANY_HANDLE: &str = "Agent handle or ID, or a session ID. Unique ID prefixes work";
/// Whose agents they act on.
const ANY_AGENT: &str = "The person, and an agent with Full approvals, can name any \
    session's agent or chat, whoever started it. It keeps its owner. An agent with limited \
    approvals can name only agents it started.";

// Parsed once per CLI invocation and dispatched at once, so boxing `Spawn` would only add indirection.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Subcommand)]
#[command(defer = true)]
pub enum AgentCommand {
    /// The terminal presentation of an already hosted execution agent.
    #[command(hide = true)]
    Console {
        #[arg(help = "The hosted agent ID")]
        agent_id: AgentId,
    },
    /// Start an agent on one prompt, accepted durably.
    #[command(
        aliases = ["start", "create", "new"],
        after_help = "Without --channel or --worktree, the agent joins the caller's channel \
        or worktree, or the channel its lineage last belonged to when that is missing or \
        ambiguous. An agent for another project, or for a caller that never belonged to a \
        channel, gets a new channel."
    )]
    Spawn {
        #[command(flatten)]
        prompt: PromptArgs,
        /// Unique lowercase handle among your open agents, such as reviewer.
        #[arg(long)]
        name: Option<String>,
        /// claude, codex, agy, muse or omp; defaults to the caller's,
        /// or in your own shell to the default you set for new chats.
        #[arg(long, value_parser = parse_provider)]
        provider: Option<Provider>,
        /// The open project to work in, by name or any directory inside it;
        /// defaults to the one containing the agent's directory, or
        /// --channel's project when --directory is omitted outside any open
        /// project.
        #[arg(long, visible_alias = "project")]
        repository: Option<PathBuf>,
        /// The agent's working directory; defaults to --worktree or
        /// --channel's bound worktree (unless --project names another project),
        /// else the current directory when inside the chosen project, else the
        /// --project path or the chosen project's main checkout.
        #[arg(long)]
        directory: Option<PathBuf>,
        /// Place the agent in this channel, by its title, its ID or at least
        /// four characters of that. Without --directory, a channel bound to a
        /// worktree starts there unless --project names another project;
        /// without --project either, an unbound channel starts in its project's
        /// main checkout from outside any open project. The default is below.
        #[arg(long)]
        channel: Option<Handle<ChannelId>>,
        /// Place the agent among the panes of the project's folder or of
        /// this worktree, instead of a channel; also the working
        /// directory unless --directory names another.
        #[arg(long, conflicts_with = "channel")]
        worktree: Option<PathBuf>,
        #[arg(long)]
        #[arg(
            help = "Account of the agent's provider, by email, label, the part of its email before @ (such as plan1), or ID; see cagents account list"
        )]
        account: Option<AccountRef>,
        #[arg(long, default_value = "chat", value_parser = ["chat", "terminal"])]
        #[arg(help = "Show the agent as a chat or in a terminal")]
        surface: String,
        #[arg(long)]
        #[arg(
            help = "Provider model ID; omitted, your own command uses the default you set for new chats, if any, and otherwise the provider's. Claude: an alias the installed Claude Code resolves, such as fable, opus, sonnet or haiku, or a full ID such as claude-fable-5-2. Codex: an exact provider catalog ID. Antigravity: a model ID such as gemini-3.8-flash. Muse: a model ID such as muse-spark-1.2. Oh My Pi: provider/model. The chat model picker lists available IDs. For Claude or Codex, one the agent's account doesn't list still starts, with a warning that names those it does"
        )]
        model: Option<String>,
        #[arg(long, value_name = "MODE")]
        #[arg(help = "Permissions. Claude Code: default, manual, auto, acceptEdits, plan, dontAsk or bypassPermissions. Codex: untrusted, on-failure, on-request or never, each optionally followed by /read-only, /workspace-write or /danger-full-access. Antigravity: default, acceptEdits, auto, plan or bypassPermissions. Muse: manual, auto, dontAsk or bypassPermissions, or its terminal's untrusted, on-request or never. Oh My Pi: always-ask, write or yolo. Claude Code also takes dontAsk/read-only, in which it only reads files. An agent's child gets no more than the agent's own mode; omitted, it gets that mode, or the nearest one its provider has within it. Your own command uses the default you set for new chats, or the provider's own configuration if you set none",
            value_parser = permission_mode)]
        permission_mode: Option<String>,
        /// The provider's effort name, such as low or high; omitted, it goes
        /// with the model.
        #[arg(long, value_name = "EFFORT", visible_alias = "effort")]
        reasoning_effort: Option<String>,
        #[command(flatten)]
        retry: RetryArgs,
        #[command(flatten)]
        wait: WaitArgs,
        #[command(flatten)]
        show: ShowArgs,
    },
    /// Send a follow-up prompt to an owned agent.
    #[command(
        after_help = "An idle agent starts a run with it now, reopening its chat \
        if its process stopped. A busy one holds it, unsent, and runs it as soon as its \
        current work ends. --model, --effort and --fast change the agent's settings first, \
        as `agent set` does, so this run and the ones after it use them. A refused setting \
        sends nothing; settings that took stay changed even if the prompt is then refused."
    )]
    Send {
        #[arg(help = ANY_HANDLE)]
        agent: String,
        #[command(flatten)]
        prompt: PromptArgs,
        #[command(flatten)]
        settings: SettingsArgs,
        /// Interrupt the current turn so this prompt runs when it stops,
        /// ahead of prompts and messages already waiting, which keep their
        /// order behind it. It fails, saying so, when nothing could be
        /// stopped; the prompt then still goes first. To wait for it, use its
        /// whole run ID: `wait AGENT` follows the last waiting run.
        #[arg(long)]
        interrupt: bool,
        /// Go on only if this is the run that was interrupted. Without it, the
        /// prompt goes on from whichever run was. Takes the run's ID, or at
        /// least four characters of it, as `agent list` shows it.
        #[arg(long, value_name = "RUN", conflicts_with = "interrupt", value_parser = parse_run_prefix)]
        acknowledge_interrupted: Option<String>,
        #[command(flatten)]
        retry: RetryArgs,
        #[command(flatten)]
        wait: WaitArgs,
        #[command(flatten)]
        show: ShowArgs,
    },
    /// Read agents, each with its latest run.
    #[command(after_help = ANY_AGENT)]
    Status {
        #[arg(help = ANY_HANDLE, value_name = "AGENT", required = true)]
        agents: Vec<String>,
        #[command(flatten)]
        show: ShowArgs,
    },
    /// List this caller's open agents without their results.
    #[command(after_help = "`cagents sessions --all` lists every session's agents and chats.")]
    List {
        #[arg(long, value_name = "FIELDS", value_delimiter = ',', help = FIELDS_HELP,
            value_parser = clap::builder::PossibleValuesParser::new(LIST_FIELDS))]
        fields: Vec<String>,
    },
    /// Wait for runs to settle or ask for input.
    #[command(
        after_help = "Exit codes: 0 succeeded; 3 timed out; 4 failed, cancelled or \
        interrupted; 5 waiting for input, approval or an arrived message. With --any, the \
        first ready run decides; otherwise failure outranks input, then timeout."
    )]
    Wait {
        #[arg(value_name = "AGENT_OR_RUN")]
        #[arg(
            help = "Without any, waits for every agent of yours that hasn't finished. Agent handles, IDs or their session IDs wait for the agent's last waiting run, or its standing one, and any active turn. Run IDs wait for that run. Unique prefixes work, except of a run with others waiting behind it, which takes its whole ID."
        )]
        handles: Vec<String>,
        /// Return as soon as any of them is ready, rather than all.
        #[arg(long)]
        any: bool,
        #[arg(long, default_value = "60", value_parser = parse_positive_seconds)]
        #[arg(help = "Maximum time to wait, in seconds")]
        timeout: f64,
        #[command(flatten)]
        show: ShowArgs,
    },
    /// List the questions and approvals agents are waiting on.
    #[command(after_help = ANY_AGENT)]
    Requests {
        #[arg(
            help = "Agent handle or ID, or a session ID. Unique ID prefixes work. Without one, lists what each of your agents asks"
        )]
        agent: Option<String>,
        /// List what every session's agent or chat asks, whoever started it.
        #[arg(long, conflicts_with = "agent")]
        all: bool,
    },
    /// Answer one of an agent's requests with one of its actions.
    #[command(after_help = ANY_AGENT)]
    Answer {
        #[arg(help = ANY_HANDLE)]
        agent: String,
        /// The request ID `requests` lists.
        request: String,
        /// One of the request's actions, such as allow or submit.
        action: String,
        /// A field's value; repeat for several fields or values. A choice is
        /// given as `requests` lists it, which is usually its label rather
        /// than the value the agent is sent.
        #[arg(long = "field", value_name = "FIELD=VALUE")]
        fields: Vec<String>,
    },
    /// Interrupt an agent's active run.
    #[command(
        after_help = "It also withdraws, unsent, the prompts you left waiting for the \
        agent, and names them. Messages from others stay and run next, as does everything \
        that waits for an agent you didn't start. To stop your agent and tell it something \
        else, use `agent send --interrupt`. The person, and an agent with Full approvals, \
        can name any session's agent or chat. It keeps its owner."
    )]
    Interrupt {
        #[arg(help = ANY_HANDLE)]
        agent: String,
        /// Also stop the provider's background subagents with the interrupt,
        /// including any waiting on their own background work.
        #[arg(long)]
        including_subagents: bool,
    },
    /// Change an owned agent's model, reasoning effort or fast mode.
    #[command(
        after_help = "The change applies from the agent's next turn; how a turn already \
        under way treats it is up to its provider. It goes through the agent's chat as the model picker does, so \
        its pane shows it, and an agent whose chat stopped is reopened to take it. \
        A model or effort its provider doesn't offer is refused with the choices it does.",
        group(clap::ArgGroup::new("change").required(true).multiple(true)
            .args(["model", "effort", "fast", "no_fast"]))
    )]
    Set {
        #[arg(help = ANY_HANDLE)]
        agent: String,
        #[command(flatten)]
        settings: SettingsArgs,
    },
    /// Stop and close agents, including their background subagents.
    #[command(after_help = ANY_AGENT)]
    Close {
        #[arg(help = ANY_HANDLE)]
        #[arg(
            required_unless_present = "interrupted",
            conflicts_with = "interrupted"
        )]
        #[arg(value_name = "AGENT")]
        agents: Vec<String>,
        /// Close your open agents whose interrupted runs nobody has continued.
        #[arg(long)]
        interrupted: bool,
    },
}

// A prompt given as an argument, in a file, or on standard input.
// Not a doc comment: it would become the summary of every command that
// flattens these options (see `deferred_commands_keep_their_own_summaries`).
#[derive(Debug, clap::Args)]
pub struct PromptArgs {
    /// The prompt; pass `--` before text beginning with `-`, or a lone `-` to read standard input.
    #[arg(value_name = "PROMPT")]
    pub text: Option<String>,
    /// Read the prompt from this file, or from standard input for `-`.
    #[arg(
        long,
        visible_alias = "file",
        value_name = "FILE",
        conflicts_with = "text"
    )]
    pub prompt_file: Option<PathBuf>,
    /// Legacy named prompt; prefer the positional prompt or --prompt-file.
    #[arg(long = "prompt", hide = true, conflicts_with_all = ["text", "prompt_file"])]
    pub flag: Option<String>,
}

// An agent's model, effort and fast mode, as `set` and `send` change them.
// Not a doc comment, for the reason `PromptArgs` gives.
#[derive(Debug, Default, clap::Args)]
pub struct SettingsArgs {
    /// Provider model ID, as the chat's model picker lists it; a model the
    /// provider doesn't offer is refused with the ones it does.
    #[arg(long, value_name = "MODEL")]
    pub model: Option<String>,
    /// The provider's effort name for the model, such as low or high.
    #[arg(long, value_name = "EFFORT", visible_alias = "reasoning-effort")]
    pub effort: Option<String>,
    /// Turn the provider's fast mode on.
    #[arg(long, conflicts_with = "no_fast")]
    pub fast: bool,
    /// Turn the provider's fast mode off.
    #[arg(long)]
    pub no_fast: bool,
}

impl SettingsArgs {
    /// The settings asked for, or `None` when none were.
    pub fn settings(self) -> Option<crate::agent_execution::Settings> {
        let settings = crate::agent_execution::Settings {
            model: self.model,
            reasoning_effort: self.effort,
            fast: match (self.fast, self.no_fast) {
                (true, _) => Some(true),
                (_, true) => Some(false),
                _ => None,
            },
        };
        (!settings.is_empty()).then_some(settings)
    }
}

#[derive(Debug, clap::Args)]
pub struct RetryArgs {
    /// Retrying with this key and the same request returns the original
    /// acceptance instead of starting again; generated when omitted.
    #[arg(long, value_name = "KEY")]
    pub idempotency_key: Option<String>,
}

#[derive(Debug, clap::Args)]
pub struct WaitArgs {
    /// Wait for the run. Exit: 0 success, 3 timeout, 4 failure/cancellation,
    /// 5 input or approval needed.
    #[arg(long)]
    pub wait: bool,
    /// How long `--wait` waits, in seconds.
    #[arg(long, default_value = "60", value_parser = parse_positive_seconds, requires = "wait")]
    pub timeout: f64,
}

#[derive(Debug, Clone, Copy, clap::Args)]
pub struct ShowArgs {
    /// Print a result whole rather than its last lines.
    #[arg(long, conflicts_with = "tail")]
    pub full: bool,
    /// How many of a result's last lines to print; pictures in earlier ones
    /// are named too.
    #[arg(long, default_value_t = 400)]
    pub tail: usize,
}

/// A run ID, whole or shortened to at least four characters.
fn parse_run_prefix(value: &str) -> Result<String, String> {
    id_prefix(value).ok_or_else(|| "give the run's ID, or at least four characters of it".into())
}

pub fn parse_provider(value: &str) -> Result<Provider, String> {
    Provider::ALL
        .into_iter()
        .find(|provider| provider.executable().eq_ignore_ascii_case(value))
        .ok_or_else(|| "Choose omp, claude, codex, agy or muse".into())
}

impl PromptArgs {
    /// Whether the prompt is read from standard input. The legacy
    /// `--prompt -` is the literal text `-`.
    #[cfg(any(test, feature = "ui", feature = "test-support"))]
    pub fn reads_stdin(&self) -> bool {
        self.flag.is_none()
            && (self.text.as_deref().is_some_and(standard_input)
                || self.prompt_file.as_deref().is_some_and(standard_input))
    }
}
/// The fields `agent list --fields` selects from.
pub const LIST_FIELDS: &[&str] = &[
    "id",
    "name",
    "provider",
    "model",
    "account",
    "state",
    "taken_over",
    "run",
    "exit",
    "stopped",
    "project",
    "directory",
    "channel",
    "worktree",
    "session",
    "console",
    "background",
    "created_at",
];

/// An agent as `agent list --json` reports it: a row with only the facts it
/// has, or every field with `Detail::Complete`, as `--fields` selects from.
/// It names its project by the name the daemon's `projects` give it, and its
/// hosted session and console by their IDs rather than their launch
/// A `--permission-mode` value one of the providers names; the request's own
/// provider is checked once the provider is resolved.
pub fn permission_mode(value: &str) -> Result<String, String> {
    if Provider::ALL
        .into_iter()
        .any(|provider| provider.check_permission_mode(value).is_ok())
    {
        Ok(value.to_owned())
    } else {
        Err(format!("unknown permissions {value:?}"))
    }
}
