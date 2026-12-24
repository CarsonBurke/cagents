//! Finding files by name beneath a folder that need not be a Git checkout.

use crate::process::CancellationToken;
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
};

/// The most kept files and folders a search of a folder
/// visits before it stops and says so.
pub const MAX_FILE_SEARCH_VISITS: usize = 50_000;

/// The files a search by name found, and how much of the tree it searched.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Names {
    /// Relative to the searched folder, in order.
    pub paths: Vec<PathBuf>,
    /// Matches found beyond `paths`.
    pub hidden: usize,
    pub coverage: SearchCoverage,
}

/// Limits on what a folder search was able to inspect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SearchCoverage {
    pub stopped: Option<SearchStop>,
    /// At least one folder could not be listed, even if the walk continued.
    pub skipped_folders: bool,
}

/// The bound that stopped a folder search before it searched every folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SearchStop {
    /// It listed this many folders, each a request to a device.
    Folders(usize),
    /// It looked at this many files and folders.
    Entries(usize),
}

/// Files beneath `root` whose paths contain `query`, at most `limit` of them.
/// A folder that can't be read is skipped, but not `root` itself.
pub fn search(
    root: &Path,
    query: &str,
    limit: usize,
    token: &CancellationToken,
    global: &ignore::gitignore::Gitignore,
    max_visits: usize,
) -> Result<Names, String> {
    let needle = query.trim().to_ascii_lowercase();
    let mut found = Names::default();
    if needle.is_empty() {
        return Ok(found);
    }
    found.coverage = walk(root, token, global, max_visits, |path| {
        if !path
            .to_string_lossy()
            .to_ascii_lowercase()
            .contains(&needle)
        {
            return;
        }
        if found.paths.len() < limit {
            found.paths.push(path);
        } else {
            found.hidden += 1;
        }
    })?;
    found.paths.sort();
    Ok(found)
}

struct DirectoryIgnoreChain {
    parent: Option<std::rc::Rc<Self>>,
    ordinary: ignore::gitignore::Gitignore,
    git: ignore::gitignore::Gitignore,
    git_root: bool,
}

impl DirectoryIgnoreChain {
    fn load(
        handle_root: &crate::fs_safety::Root,
        canonical_root: &Path,
        relative_dir: &Path,
        parent: Option<std::rc::Rc<Self>>,
        token: &CancellationToken,
    ) -> Self {
        let abs_dir = if relative_dir.as_os_str().is_empty() {
            canonical_root.to_path_buf()
        } else {
            canonical_root.join(relative_dir)
        };
        let git_root = !relative_dir.as_os_str().is_empty()
            && crate::fs_safety::metadata_beneath(handle_root, &relative_dir.join(".git"))
                .is_ok_and(|metadata| metadata.is_dir() || metadata.is_file());
        Self {
            parent,
            ordinary: load_directory_ignore(handle_root, &abs_dir, relative_dir, ".ignore", token),
            git: load_directory_ignore(handle_root, &abs_dir, relative_dir, ".gitignore", token),
            git_root,
        }
    }

    fn allows(&self, abs_path: &Path, is_dir: bool, global: &ignore::gitignore::Gitignore) -> bool {
        if let Some(matched) = self.match_ordinary(abs_path, is_dir) {
            return matched.is_whitelist();
        }
        if let Some(matched) = self.match_git(abs_path, is_dir) {
            return matched.is_whitelist();
        }
        let matched = global.matched(abs_path, is_dir);
        if !matched.is_none() {
            return matched.is_whitelist();
        }
        true
    }

    fn match_ordinary(
        &self,
        abs_path: &Path,
        is_dir: bool,
    ) -> Option<ignore::Match<&ignore::gitignore::Glob>> {
        let mut current = Some(self);
        while let Some(node) = current {
            let matched = node.ordinary.matched(abs_path, is_dir);
            if !matched.is_none() {
                return Some(matched);
            }
            current = node.parent.as_deref();
        }
        None
    }

    fn match_git(
        &self,
        abs_path: &Path,
        is_dir: bool,
    ) -> Option<ignore::Match<&ignore::gitignore::Glob>> {
        let mut current = Some(self);
        while let Some(node) = current {
            let matched = node.git.matched(abs_path, is_dir);
            if !matched.is_none() {
                return Some(matched);
            }
            if node.git_root {
                break;
            }
            current = node.parent.as_deref();
        }
        None
    }
}

fn load_directory_ignore(
    handle_root: &crate::fs_safety::Root,
    abs_dir: &Path,
    relative_dir: &Path,
    file_name: &str,
    token: &CancellationToken,
) -> ignore::gitignore::Gitignore {
    use std::io::Read as _;

    const MAX_IGNORE_BYTES: usize = 1024 * 1024;
    const MAX_IGNORE_LINES: usize = 10_000;
    if token.is_cancelled() {
        return ignore::gitignore::Gitignore::empty();
    }
    let rel = if relative_dir.as_os_str().is_empty() {
        PathBuf::from(file_name)
    } else {
        relative_dir.join(file_name)
    };
    let Ok(file) = crate::fs_safety::open_beneath(handle_root, &rel) else {
        return ignore::gitignore::Gitignore::empty();
    };
    let Ok(metadata) = file.metadata() else {
        return ignore::gitignore::Gitignore::empty();
    };
    if !metadata.is_file() || metadata.len() > MAX_IGNORE_BYTES as u64 {
        return ignore::gitignore::Gitignore::empty();
    }
    let mut bytes = Vec::new();
    if file
        .take(MAX_IGNORE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .is_err()
        || bytes.len() > MAX_IGNORE_BYTES
    {
        return ignore::gitignore::Gitignore::empty();
    }
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return ignore::gitignore::Gitignore::empty();
    };
    let mut builder = ignore::gitignore::GitignoreBuilder::new(abs_dir);
    for (index, line) in text.trim_start_matches('\u{feff}').lines().enumerate() {
        if token.is_cancelled() {
            return ignore::gitignore::Gitignore::empty();
        }
        if index == MAX_IGNORE_LINES {
            break;
        }
        // Preserve valid rules when an individual pattern is malformed.
        let _ = builder.add_line(None, line);
    }
    builder
        .build()
        .unwrap_or_else(|_| ignore::gitignore::Gitignore::empty())
}

/// Hands `file` each file beneath `root`, breadth first, honoring `.ignore`, `.gitignore` and
/// `global` Git excludes even when `root` is not a Git checkout, keeping
/// hidden entries consistent with the folder tree, and counting only kept
/// entries against `max_visits`.
pub fn walk(
    root: &Path,
    token: &CancellationToken,
    global: &ignore::gitignore::Gitignore,
    max_visits: usize,
    mut file: impl FnMut(PathBuf),
) -> Result<SearchCoverage, String> {
    const LIMIT: usize = 20_000;
    let canonical_root = std::fs::canonicalize(root).map_err(|error| error.to_string())?;
    let handle_root =
        crate::fs_safety::Root::open(&canonical_root).map_err(|error| error.to_string())?;
    let mut coverage = SearchCoverage::default();
    let mut queue: VecDeque<(PathBuf, Option<std::rc::Rc<DirectoryIgnoreChain>>)> =
        VecDeque::from([(PathBuf::new(), None)]);
    let mut visited = 0usize;
    'walk: while let Some((directory, parent_chain)) = queue.pop_front() {
        if token.is_cancelled() {
            break;
        }
        let entries = crate::fs_safety::first_entries_beneath(&handle_root, &directory, LIMIT)
            .map_err(|error| error.to_string())
            .and_then(|(mut names, more)| {
                if more {
                    Err("This folder has more than 20,000 entries; open a narrower folder.".into())
                } else {
                    names.sort();
                    Ok(names)
                }
            });
        let names = match entries {
            Ok(names) => names,
            Err(error) if directory.as_os_str().is_empty() => return Err(error),
            Err(_) => {
                coverage.skipped_folders = true;
                continue;
            }
        };
        let chain = std::rc::Rc::new(DirectoryIgnoreChain::load(
            &handle_root,
            &canonical_root,
            &directory,
            parent_chain,
            token,
        ));
        for name in names {
            if token.is_cancelled() {
                break 'walk;
            }
            if name == ".git" {
                continue;
            }
            let path = if directory.as_os_str().is_empty() {
                PathBuf::from(&name)
            } else {
                directory.join(&name)
            };
            if crate::repository::RepoPath::parse(&path).is_err() {
                continue;
            }
            let Ok(metadata) = crate::fs_safety::metadata_beneath(&handle_root, &path) else {
                continue;
            };
            let is_dir = metadata.is_dir();
            if !chain.allows(&canonical_root.join(&path), is_dir, global) {
                continue;
            }
            visited += 1;
            if visited > max_visits {
                coverage.stopped = Some(SearchStop::Entries(max_visits));
                break 'walk;
            }
            if is_dir {
                queue.push_back((path, Some(std::rc::Rc::clone(&chain))));
            } else {
                file(path);
            }
        }
    }
    Ok(coverage)
}
