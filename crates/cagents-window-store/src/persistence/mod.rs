mod carried;
#[cfg(feature = "ui")]
mod carried_files;
#[cfg(any(feature = "ui", test))]
mod chat_terminal_handoff;
#[cfg(feature = "ui")]
mod damaged;
mod held_queue;
mod keep_unknown;
#[cfg(feature = "ui")]
mod lend;
#[cfg(feature = "ui")]
pub use lend::Lent;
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

use keep_unknown::{keep_unknown, keep_unknown_with};
mod load;
#[cfg(test)]
use load::OPEN_EXISTENCE_JSON;
pub use load::validate_workspace;
use load::{
    ExistingCard, StoredExistence, admit_device_layouts, card_kind, check_generation, column_bytes,
    device_layouts_key, ensure_payload_identity, existing_cards, from_json, from_json_bytes,
    i64_to_u64, i64_to_usize, load_card_connection, load_card_kind, load_terminal_record,
    load_workspace_manifest_connection, metadata, next_generation, now_unix_ms, ordered_map_json,
    ordered_set_json, parse_id, reject_tombstone_resurrection, retarget_dropped_cards,
    save_device_layouts, select_existence, select_generation, set_json_metadata, set_map_metadata,
    set_metadata, to_json, u64_to_i64, unsent_text_key, usize_to_i64, validate_browser_descriptor,
};
#[cfg(any(feature = "host", test))]
use load::{load_terminal_record_at_schema, terminal_provenance_columns};
mod save;
#[cfg(any(feature = "ui", test))]
use save::ChatHandoffSource;
#[cfg(test)]
use save::save_workspace_transaction;
#[cfg(test)]
use save::{CARD_WRITES_BUILT, save_prior_terminal_output};
use save::{
    CarriedMark, PayloadIdentity, WindowViewMark, adopt_chat_identity_transaction,
    backfill_peer_prior_terminal_output, backfill_prior_terminal_output, is_explicit_close,
    nullable_chat_content, replace_chat_identity_transaction,
    replace_terminal_identity_transaction, retract_chat_close_transaction, save_card,
    save_workspace_transaction_cached,
};
pub use save::{
    SNAPSHOT_ABSENCE_REASON, card_kind_may_return_as_chat, card_may_return_as_chat,
    chat_identity_change, chat_may_return, is_snapshot_absence,
};
mod transcripts;
#[cfg(feature = "host")]
pub use transcripts::read_saved_chat_ids_with_budget;
use transcripts::{
    ArchivedTerminalTranscript, SavedPriorTerminalOutput, collect_claimed_transcript_names,
    lock_window_snapshots,
};
#[cfg(any(feature = "host", test))]
pub use transcripts::{
    MigrationInspectionBudget, MigrationPane, read_labeled_migration_sessions_with_budget,
};
pub use transcripts::{
    PriorTerminalTranscript, TRANSCRIPT_PRUNE_GRACE, TranscriptClaims, TranscriptListing,
    TranscriptOwners, TranscriptPruneReport, TranscriptRetention, collect_window_transcript_owners,
    read_claimed_transcript_names, read_claimed_transcript_names_for_pruning,
    read_navigable_session_ids, releasable_chat_close_receipts, transcript_name,
};
#[cfg(test)]
use transcripts::{
    claim_transcript_row, exclude_claimed_chat_close_receipts, read_migration_session_at,
};

include!("core.rs");

#[cfg(feature = "ui")]
pub use carried_files::{CarriedFile, CarriedFiles, LentCarriedFiles};

#[cfg(test)]
mod tests;
