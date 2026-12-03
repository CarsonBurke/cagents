//! Search matches, shared by the terminal worker, IPC and the UI. The type stays
//! here rather than with the worker's matcher because the wire-format registry
//! names it by this path.
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchMatch {
    pub start_row: u64,
    pub start_column: u16,
    pub end_row: u64,
    pub end_column: u16,
}
