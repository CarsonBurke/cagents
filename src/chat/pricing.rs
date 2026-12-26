//! API-equivalent text token estimates, never provider billing or plan credits.
//!
//! Checked primary sources and estimator limitations are recorded in
//! docs/codex-cost-estimates.md. Unknown models and tiers deliberately have no
//! inferred fallback price.
use serde::{Deserialize, Serialize};

/// The day the rates were last checked against those sources.
pub const RATES_CHECKED: &str = "2026-12-22";

// Only the daemon prices the usage its providers report; every lane shows the result.
#[cfg(feature = "host")]
mod responses;
#[cfg(feature = "host")]
mod tracker;
#[cfg(feature = "host")]
pub use responses::{Context, Response, Speed};
#[cfg(feature = "host")]
pub use tracker::{CostTracker, Tokens};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CostEstimate {
    pub microusd: u64,
    /// Some usage was unobserved, unpriced, or could not be reconciled.
    pub partial: bool,
}
