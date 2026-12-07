use crate::agent::Provider;

#[derive(Debug, clap::Subcommand)]
pub enum AccountCommand {
    /// Spend an available reset after confirming the account and scope.
    Reset {
        /// Stable provider/account ID from account list.
        account: crate::account::AccountId,
        /// Window to refill, or the original scope label when retrying a reset.
        #[arg(long)]
        scope: Option<String>,
        /// Select an exact reset; retries must also use the original idempotency key.
        #[arg(long)]
        reset_id: Option<String>,
        /// Confirm spending one reset without an interactive prompt.
        #[arg(long)]
        yes: bool,
        /// Reuse this key only to resolve the same previously submitted reset.
        #[arg(long, requires = "reset_id", value_name = "KEY")]
        idempotency_key: Option<String>,
    },
    /// Register an existing provider home.
    #[command(
        after_help = "Registers it on this device, or on --device. Does not transfer credentials or verify coding access."
    )]
    Link {
        /// Provider whose existing home is registered: claude, codex, or agy.
        #[arg(value_parser = parse_link_provider)]
        provider: crate::agent::Provider,
        /// Absolute home on the selected device, or one starting with ~/ (quote it).
        #[arg(value_parser = parse_link_home)]
        home: String,
    },
    /// Choose the selected daemon's account for new conversations.
    Default {
        /// Provider whose default changes. OMP accepts automatic only.
        #[arg(value_parser = super::agents::parse_provider)]
        provider: crate::agent::Provider,
        /// A full ID from account list (for example claude/system), or automatic.
        selection: crate::account::preferences::DefaultSelection,
    },
    /// Forget a linked account or a managed Antigravity account.
    #[command(after_help = "Deleting managed account files is not available.")]
    Remove {
        /// Stable account ID from account list on the selected device.
        account: crate::account::AccountId,
        /// Confirm forgetting the registration and keeping its files.
        #[arg(long, required = true)]
        yes: bool,
    },
    /// Count saved conversations in a managed account's home.
    RemovalPlan {
        /// Stable account ID from account list on the selected device.
        account: crate::account::AccountId,
    },
    /// Sign out a managed account and keep its history.
    Archive {
        /// Stable account ID from account list on the selected device.
        account: crate::account::AccountId,
        /// Copy saved conversations to this active account before signing out.
        #[arg(long)]
        move_to: Option<crate::account::AccountId>,
        /// Confirm signing out and removing this account from routing.
        #[arg(long, required = true)]
        yes: bool,
    },
    /// List accounts with their plan and what is left of each.
    #[command(
        after_help = "One row per active account, and the one your session runs on even if it is archived: its stable ID, name, default and current markers, plan, and the window that limits it most, with what is left and when it resets. Plans and allowances are the selected daemon's last reading; nothing is probed, so an account it has not read shows unknown. For every window, resets and extra usage, use account info."
    )]
    List {
        /// Limit rows to claude, codex, agy, muse, or omp; never probe its CLI.
        #[arg(long, value_parser = super::agents::parse_provider)]
        provider: Option<crate::agent::Provider>,
    },
    /// Show each account's plan, usage windows, resets and extra usage in detail.
    #[command(
        after_help = "Inside a cagents session, also shows the caller's context occupancy and account. Reads the selected daemon's last usage readings and probes no provider unless --refresh asks. For one line per account, use account list."
    )]
    Info {
        /// Limit account rows to claude, codex, agy, muse, or omp.
        #[arg(long, value_parser = super::agents::parse_provider)]
        provider: Option<crate::agent::Provider>,
        /// Select a stable provider/account ID from this report.
        #[arg(long)]
        account: Option<crate::account::AccountId>,
        /// Ask this account's provider CLI for fresh usage. Requires --account.
        #[arg(long, requires = "account")]
        refresh: bool,
    },
}

pub fn parse_link_provider(value: &str) -> Result<Provider, String> {
    let provider = super::agents::parse_provider(value)
        .map_err(|_| "Choose claude, codex, or agy".to_owned())?;
    if !crate::account::Account::PROVIDERS.contains(&provider) {
        return Err(format!(
            "{} does not support linked homes. Choose claude, codex, or agy",
            provider.label()
        ));
    }
    Ok(provider)
}

pub fn parse_link_home(value: &str) -> Result<String, String> {
    crate::account::validate_linked_home_operand(value)?;
    // Expansion and physical-home validation belong to the selected daemon.
    // In particular, a remote ~/ path must not use this client's HOME.
    Ok(value.into())
}
