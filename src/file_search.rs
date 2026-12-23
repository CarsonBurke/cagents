//! Searching a folder's file names and contents on the computer it is on.
//!
//! A window on this computer walks the folder itself. A device window sends
//! the search to the device's daemon, which walks it there and answers once
//! with a bounded result. Whoever stops waiting closes the connection, and
//! the walk ends.
//!
//! [`Request`] and [`Reply`] cross the wire as JSON inside
//! [`SearchFiles`](crate::terminal_ipc::named::SearchFiles).

pub mod contents;
pub mod names;
#[cfg(feature = "ui")]
mod window;
#[cfg(feature = "ui")]
pub use window::*;

use crate::process::CancellationToken;
use contents::{Contents, Options};
use names::Names;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// The most names one search answers with; the rest are counted.
const MAX_NAMES: usize = 2_000;

/// Far beyond what a person types, and a bound on what a pattern costs.
const MAX_QUERY_BYTES: usize = 4 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    /// Files whose path beneath `root` contains `query`, in any case, leaving
    /// out what its ignore files name.
    Names {
        root: PathBuf,
        query: String,
        limit: usize,
    },
    /// Lines that match `query` in the files beneath `root`.
    Contents {
        root: PathBuf,
        query: String,
        options: Options,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reply {
    Names(Names),
    Contents(Contents),
}

impl Request {
    pub fn root(&self) -> &Path {
        match self {
            Self::Names { root, .. } | Self::Contents { root, .. } => root,
        }
    }

    pub fn encode(&self) -> Result<String, String> {
        serde_json::to_string(self).map_err(|error| error.to_string())
    }

    /// Refuses what no window asks for.
    pub fn decode(request: &str) -> Result<Self, String> {
        let request: Self = serde_json::from_str(request).map_err(|error| error.to_string())?;
        if !request.root().is_absolute() {
            return Err("Only an absolute folder can be searched.".into());
        }
        let (Self::Names { query, .. } | Self::Contents { query, .. }) = &request;
        if query.len() > MAX_QUERY_BYTES {
            return Err("That is too long to search for.".into());
        }
        Ok(request)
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

/// Searches this computer, until it is done or `cancel` says to stop.
pub fn carry_out(request: &Request, cancel: &CancellationToken) -> Result<Reply, String> {
    let reply = match request {
        Request::Names { root, query, limit } => {
            let (global, _) = ignore::gitignore::Gitignore::global();
            let mut found = names::search(
                root,
                query,
                (*limit).min(MAX_NAMES),
                cancel,
                &global,
                names::MAX_FILE_SEARCH_VISITS,
            )?;
            // The answer is text, and so is every name it can carry.
            found.paths.retain(|path| path.to_str().is_some());
            Reply::Names(found)
        }
        Request::Contents {
            root,
            query,
            options,
        } => Reply::Contents(contents::collect(root, query, *options, cancel)?),
    };
    if cancel.is_cancelled() {
        return Err(CANCELLED.into());
    }
    Ok(reply)
}

pub const CANCELLED: &str = "The search was stopped.";

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(request: &Request) -> Result<Reply, String> {
        let request = Request::decode(&request.encode().unwrap())?;
        let reply = carry_out(&request, &CancellationToken::new())?;
        Reply::decode(&reply.encode().unwrap())
    }

    #[test]
    fn a_folder_is_searched_by_name_and_by_contents() {
        let folder = tempfile::tempdir().unwrap();
        let write = |path: &str, text: &str| {
            let path = folder.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write(".gitignore", "target/\n");
        write(
            "src/plan.rs",
            "fn later() {}\n// TODO plan\n// todo twice, TODO\n",
        );
        write("docs/plan.md", "Nothing to see.\n");
        write("target/plan.rs", "// TODO generated\n");

        let names = |limit| {
            let request = Request::Names {
                root: folder.path().into(),
                query: "PLAN".into(),
                limit,
            };
            let Ok(Reply::Names(found)) = ask(&request) else {
                panic!("names are answered with names");
            };
            (found.paths, found.hidden)
        };
        assert_eq!(
            names(10),
            (vec!["docs/plan.md".into(), "src/plan.rs".into()], 0)
        );
        let (first, hidden) = names(1);
        assert_eq!((first.len(), hidden), (1, 1));

        let request = Request::Contents {
            root: folder.path().into(),
            query: "TODO".into(),
            options: Options {
                find: crate::settings::EditorFindOptions {
                    case_sensitive: true,
                    ..Default::default()
                },
                ..Options::default()
            },
        };
        let Ok(Reply::Contents(found)) = ask(&request) else {
            panic!("contents are answered with contents");
        };
        assert_eq!(found.summary, contents::Summary::default());
        let [file] = found.files.as_slice() else {
            panic!("one file matches: {:?}", found.files);
        };
        assert_eq!(file.path, Path::new("src/plan.rs"));
        assert_eq!(
            file.matches
                .iter()
                .map(|found| (found.line, found.range.clone(), found.snippet.as_str()))
                .collect::<Vec<_>>(),
            [
                (1, 3..7, "// TODO plan"),
                (2, 15..19, "// todo twice, TODO"),
            ]
        );
    }

    #[test]
    fn a_stopped_or_unreasonable_search_answers_nothing() {
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(folder.path().join("notes.md"), "a").unwrap();
        let request = Request::Contents {
            root: folder.path().into(),
            query: "a".into(),
            options: Options::default(),
        };
        let stopped = CancellationToken::new();
        stopped.cancel();
        assert_eq!(carry_out(&request, &stopped), Err(CANCELLED.into()));

        let long = Request::Contents {
            root: folder.path().into(),
            query: "a".repeat(MAX_QUERY_BYTES + 1),
            options: Options::default(),
        };
        assert!(ask(&long).is_err());
        let relative = Request::Names {
            root: "notes".into(),
            query: "a".into(),
            limit: 1,
        };
        assert!(ask(&relative).is_err());
    }
}
