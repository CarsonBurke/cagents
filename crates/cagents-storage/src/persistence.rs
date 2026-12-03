//! Window state database and read-only inspection of peer windows.

#[cfg(any(feature = "ui", test))]
mod chat_terminal_handoff;
#[cfg(test)]
mod history_scale;
mod inspection;
mod journal;
#[cfg(feature = "ui")]
mod review_cache;
mod schema;
#[cfg(test)]
mod tests;
#[cfg(feature = "ui")]
mod update_resume;
#[cfg(feature = "ui")]
pub use update_resume::{Taken, UpdateResumeStore};

#[cfg(feature = "host")]
pub use inspection::read_saved_chat_ids_with_budget;
#[cfg(any(feature = "host", test))]
pub use inspection::{
    MigrationInspectionBudget, MigrationPane, read_labeled_migration_sessions_with_budget,
};
pub use inspection::{add_saved_owners, read_project_session_owners};
#[cfg(test)]
use inspection::{
    read_migration_session_at, read_open_migration_sessions,
    read_open_migration_sessions_with_budget,
};
use schema::{configure_connection, migrate, require_current_descriptor_write};
#[cfg(test)]
use schema::{migrate_to_v1, migrate_to_v2, migrate_to_v3, migrate_to_v4};

include!("persistence/store.rs");
