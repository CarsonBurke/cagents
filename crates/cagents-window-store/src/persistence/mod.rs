#[cfg(any(feature = "ui", test))]
mod chat_terminal_handoff;
mod project_owners;
#[cfg(feature = "ui")]
mod pull_request_memory;
mod refusal;
#[cfg(feature = "ui")]
mod review_cache;
mod schema;
#[cfg(feature = "ui")]
mod update_resume;

#[cfg(test)]
mod history_scale;

#[cfg(test)]
use schema::{migrate_to_v1, migrate_to_v2, migrate_to_v3, migrate_to_v4};

include!("core.rs");

#[cfg(test)]
mod tests;
