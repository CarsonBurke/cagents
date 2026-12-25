use super::LIMIT_HELP;
use crate::account::reference::AccountRef;
use crate::usage::{Breakdown, MAX_DAYS};

#[derive(Debug, clap::Args)]
pub struct UsageArgs {
    /// How many days to count, today among them.
    #[arg(long, value_name = "N", default_value_t = 7,
        value_parser = clap::value_parser!(u16).range(1..=MAX_DAYS as i64))]
    pub days: u16,
    /// What to break the total down by.
    #[arg(long, value_enum, default_value_t)]
    pub by: Breakdown,
    /// Count only this account's use, named as `cagents account list` does.
    #[arg(long, value_name = "ACCOUNT")]
    pub account: Option<AccountRef>,
    /// Count only cagents chats, not agents in terminals or what ran outside.
    #[arg(long)]
    pub cagents_only: bool,
    #[arg(long, value_name = "N", help = LIMIT_HELP)]
    pub limit: Option<usize>,
}
