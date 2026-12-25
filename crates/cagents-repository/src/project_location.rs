//! Git metadata discovery without starting a Git process.

use std::{
    fs, io,
    path::{Component, Path, PathBuf},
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

/// Whether Git has written the files of the linked worktree at `checkout`. It
/// names a new worktree's branch before them, and writes its index after them
/// and before it runs the hook that may set the worktree up.
pub fn files_written(checkout: &Path) -> bool {
    git_directories(checkout).is_some_and(|directories| directories.private.join("index").is_file())
}

/// The common directory of the project at `project`, which is one of its
/// checkouts or, as projects are saved, the common directory itself.
pub fn common_directory(project: &Path) -> Option<PathBuf> {
    git_directories(project)
        .map(|directories| directories.common)
        .or_else(|| {
            let is_one = project.join("HEAD").is_file() && project.join("objects").is_dir();
            is_one.then(|| fs::canonicalize(project).ok()).flatten()
        })
}

/// `path` with its `.` and `..` components resolved by name alone, as it may
/// no longer exist.
pub fn lexically_normal(path: &Path) -> PathBuf {
    let mut normal = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normal.pop();
            }
            component => normal.push(component),
        }
    }
    normal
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

#[cfg(all(test, not(any(feature = "host", feature = "ui"))))]
mod tests {
    use super::*;

    #[test]
    fn git_directories_follow_markers_and_commondir_as_git_does() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let common = root.join("repository/.git");
        let private = common.join("worktrees/linked");
        fs::create_dir_all(&private).unwrap();
        fs::write(common.join("HEAD"), "ref: refs/heads/main\n").unwrap();

        // A linked worktree: a `gitdir: ` file naming its private directory
        // relative to the checkout, whose `commondir` is relative to it.
        let linked = root.join("linked");
        fs::create_dir_all(&linked).unwrap();
        fs::write(
            linked.join(".git"),
            "gitdir: ../repository/.git/worktrees/linked\r\n",
        )
        .unwrap();
        fs::write(private.join("commondir"), "../..\n").unwrap();
        assert_eq!(
            git_directories(&linked),
            Some(GitDirectories {
                private: private.clone(),
                common: common.clone(),
            })
        );

        // Without `commondir`, the private directory is the common one.
        assert_eq!(
            git_directories(&root.join("repository")),
            Some(GitDirectories {
                private: common.clone(),
                common: common.clone(),
            })
        );

        // A `.git` directory may name its common directory too, absolutely.
        let shared = root.join("shared");
        fs::create_dir_all(shared.join(".git")).unwrap();
        fs::write(shared.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(
            shared.join(".git/commondir"),
            format!("{}\n", common.display()),
        )
        .unwrap();
        assert_eq!(
            git_directories(&shared),
            Some(GitDirectories {
                private: shared.join(".git"),
                common: common.clone(),
            })
        );

        // A `commondir` that exists but cannot be read leaves the answer to
        // Git rather than guessing the private directory is the common one.
        fs::remove_file(private.join("commondir")).unwrap();
        fs::create_dir(private.join("commondir")).unwrap();
        assert_eq!(git_directories(&linked), None);

        // Git requires the prefix exactly.
        fs::write(linked.join(".git"), "gitdir:../repository/.git\n").unwrap();
        assert_eq!(git_directories(&linked), None);
    }
}
