//! Account usage state for the desktop. The window executes admitted reads
//! and applies the effects returned by their owner.

const _: Option<&str> = option_env!("CAGENTS_CHECKOUT_ROOT");

pub mod forecast;
pub mod probe;

cagents::test_binary_setup!();
