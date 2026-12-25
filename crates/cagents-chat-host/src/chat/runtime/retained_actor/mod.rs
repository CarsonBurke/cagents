//! Retained Claude actor ownership and durable delivery.
//!
//! The matched host routes native Claude through the authenticated helper.
//! The journal preserves exact input receipts and semantic outcomes; cached presentation
//! never substitutes for those durable acknowledgements.
const MAX_FRAME: usize = 34 * 1024 * 1024;

mod deadline_io;
pub(super) mod execution_exit;
mod final_snapshot;
pub use final_snapshot::{
    collect_storage as collect_final_snapshot_storage,
    export_for_downgrade as export_final_snapshots_for_downgrade,
    start_storage as start_final_snapshot_storage,
};
#[cfg(debug_assertions)]
mod fixture_refusal;
#[cfg(any(test, feature = "test-support"))]
pub use final_snapshot::fixture as receipt_fixture;
pub(super) mod journal;
mod reading;
pub(super) mod transport;
