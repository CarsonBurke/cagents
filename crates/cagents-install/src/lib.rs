//! What an installation of cagents looks like on disk, and how it moves from
//! one version to the next and back.
//!
//! An installation is a folder with complete versions side by side and a few
//! links that say what they are for:
//!
//! ```text
//! PREFIX/versions/0.2.21-1f0c…/   a complete version, and its list of files
//! PREFIX/current                  the last one that worked here for a while
//! PREFIX/previous                 the one before it
//! PREFIX/next                     verified, tried out and waiting
//! PREFIX/state.json               what else is worth remembering
//! PREFIX/start                    starts `current`, or else `previous`
//! PREFIX/entries/                 what the menu and the login start it with
//! ```
//!
//! Every change here is one rename, and a process or a computer that stops
//! between any two of them leaves versions that work. Nothing here downloads,
//! starts or stops a program.

#[cfg(feature = "host")]
mod collect;
#[cfg(test)]
mod cut;
#[cfg(target_os = "linux")]
mod entries;
mod layout;
mod list;
pub mod network;
mod select;
pub mod signature;
mod start;
mod state;

#[cfg(target_os = "linux")]
pub use entries::Desktop;
pub use layout::{Install, Lock, Tree};
pub use list::{Digest, Entry, FileList, LIST_NAME, Part, Patch, Pieces, Span, version_in};
pub use start::{CANNOT_RUN, REPLACED_CURRENT_ENV, cannot_run};
pub use state::{Checked, Failed, Staged, State, Target, Wanted, Withdrawn};

use std::{io, path::Path};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A build from source, or one a system package owns.
    #[error("this cagents was not installed by its own installer")]
    NotInstalled,
    #[error("something else is changing this installation")]
    Busy,
    #[error("{0}")]
    Invalid(String),
    #[error("{path}: {source}")]
    Io { path: String, source: io::Error },
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

fn invalid(message: impl Into<String>) -> Error {
    Error::Invalid(message.into())
}

/// Names the file an error is about; "Permission denied" alone helps nobody.
trait At<T> {
    fn at(self, path: &Path) -> Result<T>;
}

impl<T> At<T> for io::Result<T> {
    fn at(self, path: &Path) -> Result<T> {
        self.map_err(|source| Error::Io {
            path: path.display().to_string(),
            source,
        })
    }
}
