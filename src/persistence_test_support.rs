//! The real store for integration tests that also exercise private shared-library
//! functions. The production store lives in `cagents-storage`; depending on it
//! here would introduce a second, incompatible copy of the shared model.
#![allow(dead_code, unused_imports)]

#[cfg(feature = "ui")]
#[path = "../crates/cagents-storage/src/persistence/review_cache.rs"]
mod review_cache;

#[path = "../crates/cagents-storage/src/persistence/journal.rs"]
mod journal;
#[path = "../crates/cagents-storage/src/persistence/schema.rs"]
mod schema;
use schema::{configure_connection, migrate, require_current_descriptor_write};

include!("../crates/cagents-storage/src/persistence/store.rs");
