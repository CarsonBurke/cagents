//! Git metadata discovery without starting a Git process.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use cagents_os::{fs_safety, git_marker};

pub const GIT_REPOSITORY_ENVIRONMENT: [&str; 4] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
];

/// Where Git keeps a checkout's metadata: its private directory, which holds
/// its index and `HEAD`, and the common directory it shares objects and refs
/// with every other worktree of the repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitDirectories {
    pub private: PathBuf,
    pub common: PathBuf,
}

/// Reads `checkout`'s `.git` marker as Git's own discovery does, without a
/// Git process. A linked worktree or submodule names its private Git
/// directory, and that directory names the shared one it borrows objects and
/// refs from. `None` when the checkout has no marker, or one that names
/// nothing readable; such a marker is skipped, not trusted.
pub fn git_directories(checkout: &Path) -> Option<GitDirectories> {
    let marker = checkout.join(".git");
    if !git_marker::present(&marker).ok()? {
        return None;
    }
    let private = if fs::metadata(&marker).ok()?.is_dir() {
        fs::canonicalize(&marker).ok()?
    } else {
        let content = git_marker_text(&marker).ok()?;
        fs::canonicalize(checkout.join(line(content.strip_prefix("gitdir: ")?))).ok()?
    };
    let common = match git_marker_text(&private.join("commondir")) {
        Ok(common) => fs::canonicalize(private.join(line(&common))).ok()?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => private.clone(),
        Err(_) => return None,
    };
    Some(GitDirectories { private, common })
}

fn git_marker_text(path: &Path) -> io::Result<String> {
    use std::os::unix::fs::OpenOptionsExt;

    // A Git path fits well within this limit. Do not wait for an unusual
    // filesystem entry while reading project metadata at launch.
    const MAX_GIT_MARKER: u64 = 64 * 1024;
    let mut file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("Git marker is not a regular file"));
    }
    let bytes = fs_safety::read_bounded(&mut file, MAX_GIT_MARKER)?;
    if bytes.len() as u64 > MAX_GIT_MARKER {
        return Err(io::Error::other("Git marker exceeds 64 KiB"));
    }
    String::from_utf8(bytes).map_err(io::Error::other)
}

/// One line of a Git metadata file, which Git accepts with CRLF too.
fn line(content: &str) -> &str {
    content.trim_end_matches(['\r', '\n'])
}
