//! What every conversation on this computer used, by project, model and day.
//!
//! Each provider writes what a response used into its own transcripts, for
//! helpers and terminal sessions as for chats, whether or not cagents started
//! them. The daemon reads those once, in the background, then only what is
//! added to them ([`Counter`]), and keeps counts of its own ([`store`]):
//! providers delete their transcripts, and reading them all takes minutes.
//! A report is made from the counts alone ([`report`]).
mod count;
mod find;
mod locate;
pub mod read;
pub mod report;
pub mod split;
pub mod store;

pub use count::{Counter, SETTLING_MS, Sweep};
pub use find::Root;
pub use store::{Live, Turn};

use std::path::PathBuf;

/// Where the counts are kept. Unlike the other files read from transcripts,
/// they can't be made again once a provider deleted those.
pub fn store_path() -> Option<PathBuf> {
    crate::instance::project_dirs().map(|dirs| dirs.data_dir().join("usage.sqlite3"))
}
