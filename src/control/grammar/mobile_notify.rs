use clap::{Subcommand, ValueEnum};

#[derive(Debug, Subcommand)]
#[command(defer = true)]
pub enum MobileCommand {
    /// List the phones set up on this computer and what each may do.
    #[command(aliases = ["list", "ls"])]
    Phones,
    /// Allow a phone to act for you here: read your chats, code and
    /// pull requests, message your agents, approve what they ask, start agents
    /// in your projects, commit and push changes, and open and merge pull
    /// requests as you.
    ///
    /// Pairing from the phone menu does this for you. A phone set up by hand
    /// can't connect until you allow it. A phone you already allowed is
    /// allowed exactly this, more or less than before.
    Allow {
        /// Its key's SSH fingerprint, or its name once it is allowed.
        phone: String,
        /// Let it follow and answer agents, and nothing more.
        #[arg(long)]
        follow_only: bool,
    },
    /// Remove a phone, and end its connection if it has one.
    #[command(alias = "rm")]
    Remove {
        /// The phone's name or its key's SSH fingerprint.
        phone: String,
    },
    /// Let in a phone that another of your computers is paired with, as the
    /// request on standard input says. That computer runs this over SSH.
    #[command(hide = true)]
    Introduce,
    /// Remove a phone that another of your computers introduced, as the
    /// request on standard input says.
    #[command(hide = true)]
    Withdraw,
    /// Manage optional phone alerts through an ntfy relay.
    Notify {
        #[command(subcommand)]
        command: NotifyCommand,
    },
}

impl MobileCommand {
    pub fn uses_daemon(&self) -> bool {
        match self {
            Self::Phones
            | Self::Allow { .. }
            | Self::Remove { .. }
            | Self::Introduce
            | Self::Withdraw => true,
            Self::Notify { command } => matches!(command, NotifyCommand::Test),
        }
    }
}

#[derive(Debug, Subcommand)]
#[command(defer = true)]
pub enum NotifyCommand {
    /// Show whether the relay is enabled and how much detail it shares.
    Status,
    /// Change the relay settings for this computer.
    #[command(arg_required_else_help = true)]
    Set {
        /// Enable or disable delivery.
        #[arg(long, action = clap::ArgAction::Set)]
        enabled: Option<bool>,
        /// The public HTTPS origin of the ntfy server.
        #[arg(long)]
        server: Option<String>,
        /// Show a generic alert or share the chat's title when it has one.
        #[arg(long, value_enum)]
        detail: Option<DetailArg>,
        /// Also send alerts when a run finishes successfully.
        #[arg(long, action = clap::ArgAction::Set)]
        finished: Option<bool>,
        /// The name or SSH fingerprint of a paired phone.
        #[arg(long)]
        phone: Option<String>,
    },
    /// Show the selected phone's private topic in your terminal for ntfy setup.
    Subscribe,
    /// Ask the background service to send one generic test notification.
    Test,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum DetailArg {
    Generic,
    Titles,
}
