use super::Subcommand;
use std::net::SocketAddr;

#[derive(Debug, Clone, Subcommand)]
#[command(defer = true)]
pub enum RemoteAccessCommand {
    /// Let paired computers reach this one's SSH server, from now on and
    /// after it restarts.
    #[command(
        after_help = "Nothing can connect until you pair it with `cagents remote-access invite`. Without a relay, only computers that can send to one of this computer's addresses reach it, such as those on the same network. Options that are left out stay as they were."
    )]
    On {
        /// A relay to wait at, for computers with no direct way here, as an
        /// https:// address. Repeat for several; they replace earlier ones.
        #[arg(long, value_name = "URL")]
        relay: Vec<String>,
        /// Wait at no relay.
        #[arg(long, conflicts_with = "relay")]
        no_relay: bool,
        /// Another address this computer has, such as a forwarded port's, as
        /// IP:PORT. Repeat for several; they replace earlier ones.
        #[arg(long, value_name = "IP:PORT")]
        address: Vec<SocketAddr>,
        /// Give out no addresses beside this computer's own.
        #[arg(long, conflicts_with = "address")]
        no_address: bool,
        /// The UDP port to listen on, instead of one cagents picked.
        #[arg(long, value_parser = clap::value_parser!(u16).range(1..))]
        port: Option<u16>,
        /// The port of this computer's SSH server, if it isn't 22.
        #[arg(long, value_parser = clap::value_parser!(u16).range(1..))]
        ssh_port: Option<u16>,
    },
    /// Let nobody in, ending the connections that are open.
    #[command(after_help = "Paired computers stay paired, for when you turn it on again.")]
    Off,
    /// Show whether paired computers can reach this one, and which are paired.
    Status,
    /// Pair another computer, which can then sign in to this one as you.
    #[command(
        after_help = "Shows an invitation to paste into `cagents device pair` on the other computer, then a code to compare. The invitation works once, for five minutes."
    )]
    Invite,
    /// Unpair a computer, ending its connections at once.
    #[command(
        after_help = "Its key is removed from authorized_keys too. What it started here keeps running."
    )]
    Remove {
        /// The computer's name or ID, as `cagents remote-access status` shows them.
        computer: String,
    },
}

impl RemoteAccessCommand {
    /// Whether the command changes who can get in.
    pub fn changes_access(&self) -> bool {
        !matches!(self, Self::Status)
    }
}
