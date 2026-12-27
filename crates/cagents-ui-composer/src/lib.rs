//! Chat composer logic that can be checked and tested without the application.

const _: Option<&str> = option_env!("CAGENTS_CHECKOUT_ROOT");

pub mod admission;
pub mod completion;
pub mod file_suggestions;
pub mod history;

#[cfg(test)]
mod draft_tests;

cagents::test_binary_setup!();
