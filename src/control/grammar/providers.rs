use super::{Subcommand, agents};
use crate::agent::Provider;

#[derive(Debug, Subcommand)]
#[command(defer = true)]
pub enum ProviderCommand {
    /// Show installed versions, install methods and the last update result.
    #[command(visible_aliases = ["list", "ls"])]
    Status,
    /// Check for a new release and update a managed provider CLI.
    Update {
        /// Provider to update, such as claude.
        #[arg(value_parser = agents::parse_provider, value_name = "NAME")]
        provider: Provider,
    },
    /// Install a provider CLI that the background service can keep current.
    Manage {
        /// Provider to install under Cagents management, such as claude.
        #[arg(value_parser = agents::parse_provider, value_name = "NAME")]
        provider: Provider,
    },
    /// Show retained provider versions and private staging.
    Storage {
        /// Managed provider, such as claude.
        #[arg(value_parser = agents::parse_provider, value_name = "NAME")]
        provider: Provider,
        /// Remove abandoned private staging.
        #[arg(long)]
        clean: bool,
    },
}
