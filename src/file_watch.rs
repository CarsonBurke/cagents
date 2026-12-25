//! Learning that files changed, on the computer the window works with.
//!
//! A window on this computer watches paths itself ([`paths`]). A device
//! window holds one request open to the device's daemon ([`device`]), which
//! watches them there and answers when one changed: nothing crosses the link
//! while nothing happens. The request says what the window last knew of each
//! path, so a change made while the link was down is reported when it is back.
//!
//! [`Request`] and [`Reply`] cross the wire as JSON inside
//! [`WatchFiles`](crate::terminal_ipc::named::WatchFiles).

#[cfg(feature = "ui")]
pub mod device;
pub mod paths;
#[cfg(feature = "ui")]
mod window;
#[cfg(feature = "ui")]
pub use window::FileWatch;

use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

/// How long the daemon holds a [`Request`] that has nothing to report. The
/// window then asks again, which also finds out that the link is gone.
pub const HOLD: Duration = Duration::from_secs(120);

/// The most paths one request watches. A window shows far fewer.
pub const MAX_TARGETS: usize = 512;

/// Something a window shows and wants to keep current.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Target {
    /// The file at a path, whichever file that is.
    File(PathBuf),
    /// The names in a folder, not what its files hold or its subfolders list.
    Folder(PathBuf),
    /// The files, index and references of a Git checkout.
    Checkout(PathBuf),
}

impl Target {
    pub fn path(&self) -> &Path {
        match self {
            Self::File(path) | Self::Folder(path) | Self::Checkout(path) => path,
        }
    }

    /// Why no computer watches this target, if none does. A window finds out
    /// before it asks, since a device refuses the whole request over one.
    fn refusal(&self) -> Option<String> {
        let path = self.path();
        let watchable = path.is_absolute()
            && !path
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir));
        (!watchable).then(|| {
            format!(
                "Changes to {} can't be followed: its path isn't a direct one.",
                path.display()
            )
        })
    }
}

/// What the watching computer last knew of a target. Only it can read one;
/// a window keeps it to say what it already showed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Observed {
    At(String),
    /// It isn't watched yet, or not again yet. What it is follows.
    Waiting,
    /// No change to it would be noticed, for this reason.
    Unwatched(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Watched {
    pub target: Target,
    pub seen: Option<Observed>,
}

/// Answered once any target is other than its `seen`, or after
/// [`hold`](Self::hold).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub targets: Vec<Watched>,
    /// When the window has something else to ask, at most [`HOLD`].
    pub hold_seconds: u64,
}

/// What the watching computer knows of each target, in the order asked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reply {
    pub observed: Vec<Observed>,
}

impl Request {
    pub fn hold(&self) -> Duration {
        Duration::from_secs(self.hold_seconds).min(HOLD)
    }

    pub fn encode(&self) -> Result<String, String> {
        serde_json::to_string(self).map_err(|error| error.to_string())
    }

    /// Refuses what no window asks for.
    pub fn decode(request: &str) -> Result<Self, String> {
        let request: Self = serde_json::from_str(request).map_err(|error| error.to_string())?;
        if request.targets.len() > MAX_TARGETS {
            return Err(format!("At most {MAX_TARGETS} paths are watched at once."));
        }
        match request
            .targets
            .iter()
            .find_map(|watched| watched.target.refusal())
        {
            Some(refusal) => Err(refusal),
            None => Ok(request),
        }
    }
}

impl Reply {
    pub fn encode(&self) -> Result<String, String> {
        serde_json::to_string(self).map_err(|error| error.to_string())
    }

    pub fn decode(reply: &str) -> Result<Self, String> {
        serde_json::from_str(reply).map_err(|error| error.to_string())
    }
}

/// Identifies what `path` holds now, so that comparing two tells whether it
/// changed between them. Never fails: a missing file is a state of its own.
pub fn stamp(path: &Path) -> Observed {
    use std::os::unix::fs::MetadataExt as _;
    let of = |metadata: std::io::Result<std::fs::Metadata>| match metadata {
        Ok(metadata) => format!(
            "{}:{}:{}:{}.{}:{}.{}",
            metadata.dev(),
            metadata.ino(),
            metadata.size(),
            metadata.mtime(),
            metadata.mtime_nsec(),
            metadata.ctime(),
            metadata.ctime_nsec(),
        ),
        Err(error) => error.kind().to_string(),
    };
    let entry = path.symlink_metadata();
    let link = entry
        .as_ref()
        .is_ok_and(|entry| entry.file_type().is_symlink());
    let entry = of(entry);
    Observed::At(if link {
        format!("{entry}>{}", of(path.metadata()))
    } else {
        entry
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stamp_follows_what_a_path_holds() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("notes.md");
        let missing = stamp(&file);
        std::fs::write(&file, "one").unwrap();
        let written = stamp(&file);
        assert_ne!(written, missing);
        assert_eq!(stamp(&file), written, "reading a file does not change it");
        // An editor that saves by replacing the file keeps its size.
        let replacement = directory.path().join("notes.md.new");
        std::fs::write(&replacement, "two").unwrap();
        std::fs::rename(&replacement, &file).unwrap();
        let replaced = stamp(&file);
        assert_ne!(replaced, written);

        let link = directory.path().join("link.md");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        let linked = stamp(&link);
        std::fs::write(&file, "three and more").unwrap();
        assert_ne!(stamp(&link), linked, "a link changes with what it names");
        std::fs::remove_file(&file).unwrap();
        assert_ne!(stamp(&file), replaced);
    }

    #[test]
    fn a_request_names_absolute_paths_and_a_bounded_number_of_them() {
        let request = |targets| {
            Request {
                targets,
                hold_seconds: 120,
            }
            .encode()
            .unwrap()
        };
        let watched = |path: &str| Watched {
            target: Target::File(path.into()),
            seen: None,
        };
        assert!(Request::decode(&request(vec![watched("/project/notes.md")])).is_ok());
        assert!(Request::decode(&request(vec![watched("notes.md")])).is_err());
        assert!(Request::decode(&request(vec![watched("/project/../notes.md")])).is_err());
        assert!(Request::decode(&request(vec![watched("/project/a"); MAX_TARGETS + 1])).is_err());
    }
}
