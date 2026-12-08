//! Shared library fixtures that still need a real window store.

#![allow(
    dead_code,
    unused_imports,
    reason = "the shared unit tests use only part of the window store's public interface"
)]

#[cfg(any(feature = "ui", test))]
#[path = "../crates/cagents-window-store/src/persistence/chat_terminal_handoff.rs"]
mod chat_terminal_handoff;
#[path = "../crates/cagents-window-store/src/persistence/project_owners.rs"]
mod project_owners;
#[cfg(feature = "ui")]
#[path = "../crates/cagents-window-store/src/persistence/pull_request_memory.rs"]
mod pull_request_memory;
#[path = "../crates/cagents-window-store/src/persistence/refusal.rs"]
mod refusal;
#[cfg(feature = "ui")]
#[path = "../crates/cagents-window-store/src/persistence/review_cache.rs"]
mod review_cache;
#[path = "../crates/cagents-window-store/src/persistence/schema.rs"]
mod schema;
#[cfg(feature = "ui")]
#[path = "../crates/cagents-window-store/src/persistence/update_resume.rs"]
mod update_resume;

include!("../crates/cagents-window-store/src/persistence/core.rs");
