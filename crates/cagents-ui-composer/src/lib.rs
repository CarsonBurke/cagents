//! Chat composer logic that can be checked and tested without the application.

const _: Option<&str> = option_env!("CAGENTS_CHECKOUT_ROOT");

pub mod completion;

cagents::test_binary_setup!();
