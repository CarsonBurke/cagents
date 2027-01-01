use crate::agent::Provider;

#[derive(Debug, clap::Subcommand)]
#[command(defer = true)]
pub enum AccountCommand {
    /// Spend an available reset after confirming the account and scope.
    Reset {
        /// The account, by email, label, the part of its email before @, or ID.
        account: crate::account::reference::AccountRef,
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
        #[arg(value_parser = parse_home_provider)]
        provider: crate::agent::Provider,
        /// Absolute home on the selected device, or one starting with ~/ (quote it).
        #[arg(value_parser = parse_link_home)]
        home: String,
    },
    /// Restore a managed home missing from the account list.
    #[command(
        after_help = "Checks the selected home's sign-in with its provider CLI and restores it under its original account ID. Use the UUID from the managed home's directory name on the selected device."
    )]
    Restore {
        /// Provider for the managed home.
        #[arg(value_parser = parse_home_provider)]
        provider: crate::agent::Provider,
        /// UUID of the managed home's directory.
        key: uuid::Uuid,
    },
    /// Choose the account for new chats.
    Default {
        /// Provider whose new chats it is for. OMP accepts automatic only.
        #[arg(value_parser = super::agents::parse_provider)]
        provider: crate::agent::Provider,
        /// An account of that provider, by email, label, the part of its email before @, or ID; or automatic.
        selection: DefaultChoice,
    },
    /// Forget a linked account or a managed Antigravity account.
    #[command(
        alias = "rm",
        after_help = "Deleting managed account files is not available."
    )]
    Remove {
        /// The account, by email, label, the part of its email before @, or ID.
        account: crate::account::reference::AccountRef,
        /// Confirm forgetting the registration and keeping its files.
        #[arg(long, required = true)]
        yes: bool,
    },
    /// Count saved chats in a managed account's home.
    RemovalPlan {
        /// The account, by email, label, the part of its email before @, or ID.
        account: crate::account::reference::AccountRef,
    },
    /// Sign out a managed account and keep its history.
    Archive {
        /// The account, by email, label, the part of its email before @, or ID.
        account: crate::account::reference::AccountRef,
        /// Copy saved chats to this active account of the same provider before signing out.
        #[arg(long)]
        move_to: Option<crate::account::reference::AccountRef>,
        /// Confirm signing out and removing this account from routing.
        #[arg(long, required = true)]
        yes: bool,
    },
    /// List accounts with their plan and what is left of each.
    #[command(
        alias = "ls",
        after_help = "One row per active account, and the one you run on even if it is archived: its provider and name, whether new chats use it (default) and whether you run on it (current), plan, and the window that limits it most, with what is left and when it resets. Plans and usage limits are the selected background service's last reading; nothing is probed, so an account it has not read shows unknown. For every window, resets and extra usage, use account info.\n\nEvery command takes an account by its email or label as listed here, by the part of its email before @ (plan1 for plan1@example.com), after its provider where two providers share it (claude/plan1), or by its ID. A name that matches no account, or more than one, is refused with the accounts it could mean."
    )]
    List {
        /// Limit rows to claude, codex, agy, muse, opencode, vibe, or omp; never probe its CLI.
        #[arg(long, value_parser = super::agents::parse_provider)]
        provider: Option<crate::agent::Provider>,
        /// Add each account's stable ID; --json always includes it.
        #[arg(long)]
        ids: bool,
        /// List archived accounts too, each marked as archived.
        #[arg(long)]
        archived: bool,
    },
    /// Show locally observed sign-in changes and provider processes.
    #[command(
        after_help = "Reads this installation's last 32 changes per account. The timestamp is when cagents observed the state."
    )]
    LoginHistory {
        /// Limit the history to one account, by email, label, the part of its email before @, or ID.
        #[arg(value_name = "ACCOUNT")]
        named: Option<crate::account::reference::AccountRef>,
        /// The same as ACCOUNT.
        #[arg(long, conflicts_with = "named")]
        account: Option<crate::account::reference::AccountRef>,
    },
    /// Show how well automatic routing forecast each account's consumption.
    #[command(
        after_help = "Reads this installation's routing decisions from the last two weeks, scored once each account's window has reset, and the rates learned from measured work."
    )]
    Forecasts,
    /// Show each account's plan, usage windows, resets and extra usage in detail.
    #[command(
        after_help = "Inside a cagents chat or terminal, also shows the caller's context occupancy and account. Reads the selected background service's last usage readings and probes no provider unless --refresh asks. For one line per account, use account list."
    )]
    #[command(group(clap::ArgGroup::new("one").args(["named", "account"])))]
    Info {
        /// Show one account, by email, label, the part of its email before @, or ID.
        #[arg(value_name = "ACCOUNT")]
        named: Option<crate::account::reference::AccountRef>,
        /// Limit account rows to claude, codex, agy, muse, opencode, vibe, or omp.
        #[arg(long, value_parser = super::agents::parse_provider)]
        provider: Option<crate::agent::Provider>,
        /// The same as ACCOUNT.
        #[arg(long)]
        account: Option<crate::account::reference::AccountRef>,
        /// Ask this account's provider CLI for fresh usage. Requires ACCOUNT.
        #[arg(long, requires = "one")]
        refresh: bool,
        /// Add each account's stable ID; --json always includes it.
        #[arg(long)]
        ids: bool,
    },
}

/// The account `account default` chooses: one of the provider's accounts,
/// however a command names it, or automatic routing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DefaultChoice {
    Automatic,
    Account(crate::account::reference::AccountRef),
}

impl std::str::FromStr for DefaultChoice {
    type Err = String;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value.trim().eq_ignore_ascii_case("automatic") {
            Ok(Self::Automatic)
        } else {
            value.parse().map(Self::Account)
        }
    }
}

pub fn parse_home_provider(value: &str) -> Result<Provider, String> {
    let provider = super::agents::parse_provider(value)
        .map_err(|_| "Choose claude, codex, or agy".to_owned())?;
    if !crate::account::Account::PROVIDERS.contains(&provider) {
        return Err(format!(
            "{} does not support additional account homes. Choose claude, codex, or agy",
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
