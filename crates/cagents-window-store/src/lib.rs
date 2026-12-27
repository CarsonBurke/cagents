//! Window SQLite connection ownership, schema, and writes.

#![cfg(any(feature = "host", feature = "ui"))]

// Include the configured checkout identity in dep-info for shared build slots.
const _: Option<&str> = option_env!("CAGENTS_CHECKOUT_ROOT");

use cagents::*;

pub mod damaged_database;
pub mod persistence;
#[cfg(feature = "ui")]
pub mod review_cache;
#[cfg(feature = "ui")]
pub mod session;
pub use persistence::*;

cagents::test_binary_setup!();
