//! Shared library fixtures that still need a real window store.

#![allow(
    dead_code,
    unused_imports,
    reason = "the shared unit tests use only part of the window store's public interface"
)]

#[cfg(feature = "ui")]
#[path = "../crates/cagents-window-store/src/persistence/carried.rs"]
mod carried;
#[cfg(any(feature = "ui", test))]
#[path = "../crates/cagents-window-store/src/persistence/chat_terminal_handoff.rs"]
mod chat_terminal_handoff;
#[cfg(feature = "ui")]
#[path = "../crates/cagents-window-store/src/persistence/damaged.rs"]
mod damaged;
#[path = "../crates/cagents-window-store/src/persistence/held_queue.rs"]
mod held_queue;
#[path = "../crates/cagents-window-store/src/persistence/keep_unknown.rs"]
mod keep_unknown;
use keep_unknown::*;
#[path = "../crates/cagents-window-store/src/persistence/load.rs"]
mod load;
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
pub use load::validate_workspace;
use load::*;
#[path = "../crates/cagents-window-store/src/persistence/save.rs"]
mod save;
use save::*;
pub use save::{chat_identity_change, is_snapshot_absence};
#[path = "../crates/cagents-window-store/src/persistence/transcripts.rs"]
mod transcripts;
#[cfg(feature = "host")]
pub use transcripts::read_saved_chat_ids_with_budget;
use transcripts::*;
#[cfg(any(feature = "host", test))]
pub use transcripts::{
    MigrationInspectionBudget, MigrationPane, read_labeled_migration_sessions_with_budget,
};
pub use transcripts::{
    PriorTerminalTranscript, TranscriptClaims, TranscriptListing, TranscriptOwners,
    TranscriptPruneReport, TranscriptRetention, read_claimed_transcript_names,
    read_claimed_transcript_names_for_pruning, read_navigable_session_ids,
    releasable_chat_close_receipts, transcript_name,
};

include!("../crates/cagents-window-store/src/persistence/core.rs");
