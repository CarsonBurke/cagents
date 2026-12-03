//! Window SQLite connection ownership, schema, and writes.

#![cfg(any(feature = "host", feature = "ui"))]
#![cfg_attr(
    test,
    allow(
        clippy::cloned_ref_to_slice_refs,
        reason = "an assertion's expected `[value.clone()]` reads as the value it expects"
    )
)]

// Include the configured checkout identity in dep-info for shared build slots.
const _: Option<&str> = option_env!("CAGENTS_CHECKOUT_ROOT");

use cagents::*;

pub mod persistence;
#[cfg(feature = "ui")]
pub mod session;
pub use persistence::*;

cagents::test_binary_setup!();
