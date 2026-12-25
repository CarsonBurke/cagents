//! Command execution for the cagents CLI.

const _: Option<&str> = option_env!("CAGENTS_CHECKOUT_ROOT");

mod control;
mod mobile_bridge;

pub use control::run_from;

cagents::test_binary_setup!();
