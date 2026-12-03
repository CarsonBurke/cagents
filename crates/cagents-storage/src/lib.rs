//! Storage for the window database, used by the desktop and daemon.

#![cfg_attr(test, allow(clippy::cloned_ref_to_slice_refs))]

// These modules share their paths with StateStore's domain integration tests.
#[cfg(any(feature = "host", feature = "ui"))]
use cagents::*;

const _: Option<&str> = option_env!("CAGENTS_CHECKOUT_ROOT");

#[cfg(any(feature = "host", feature = "ui"))]
pub mod persistence;
#[cfg(feature = "ui")]
pub mod session;

cagents::test_binary_setup!();
