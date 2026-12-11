use clap::{Subcommand, ValueEnum};

#[derive(Debug, Subcommand)]
#[command(defer = true)]
pub enum MobileCommand {
    /// Manage optional phone alerts through an ntfy relay.
    Notify {
        #[command(subcommand)]
        command: NotifyCommand,
    },
}

impl MobileCommand {
    pub fn uses_daemon(&self) -> bool {
        matches!(
            self,
            Self::Notify {
                command: NotifyCommand::Test
            }
        )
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
        /// Show a generic alert or share the available conversation title.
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
    /// Ask the daemon to send one generic test notification.
    Test,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum DetailArg {
    Generic,
    Titles,
}
