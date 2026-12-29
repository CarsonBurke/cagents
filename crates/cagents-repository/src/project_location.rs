//! Git metadata discovery without starting a Git process.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use cagents_os::{fs_safety, git_marker};

use crate::git_read::is_git_directory;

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
        fs::canonicalize(named_git_directory(&marker)?).ok()?
    };
    let common = match git_marker_text(&private.join("commondir")) {
        Ok(common) => fs::canonicalize(private.join(line(&common))).ok()?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => private.clone(),
        Err(_) => return None,
    };
    Some(GitDirectories { private, common })
}

/// Whether `folder` lies in a linked worktree rather than in a repository's
/// main checkout. `None` where it lies in no checkout, or that can't be told.
pub fn in_linked_worktree(folder: &Path) -> Option<bool> {
    checkout_around(folder).map(|(_, linked)| linked)
}

/// The main checkout `folder` lies in, unless it is in a linked worktree.
pub fn main_checkout_around(folder: &Path) -> Option<PathBuf> {
    checkout_around(folder).and_then(|(checkout, linked)| (!linked).then_some(checkout))
}

/// The checkout `folder` lies in, and whether that is a linked worktree.
fn checkout_around(folder: &Path) -> Option<(PathBuf, bool)> {
    let folder = fs::canonicalize(folder).ok()?;
    // The nearest is the one Git works in, whether or not it can be read.
    let checkout = folder
        .ancestors()
        .find(|folder| fs::symlink_metadata(folder.join(".git")).is_ok())?;
    let directories = git_directories(checkout)?;
    Some((
        checkout.to_owned(),
        directories.private != directories.common,
    ))
}

/// The Git directory that the file `marker` names, as a linked worktree's
/// does. It may be missing, or closed to the account.
pub fn named_git_directory(marker: &Path) -> Option<PathBuf> {
    let content = git_marker_text(marker).ok()?;
    Some(
        marker
            .parent()?
            .join(line(content.strip_prefix("gitdir: ")?)),
    )
}

/// Whether Git has written the files of the linked worktree at `checkout`. It
/// names a new worktree's branch before them, and writes its index after them
/// and before it runs the hook that may set the worktree up.
pub fn files_written(checkout: &Path) -> bool {
    git_directories(checkout).is_some_and(|directories| directories.private.join("index").is_file())
}

/// The `.git` directly inside `folder`, when that is the whole of its
/// repository's metadata: not a linked worktree's, a submodule's, a separate
/// Git directory's or an enclosing repository's.
pub fn own_git_directory(folder: &Path) -> Option<PathBuf> {
    let own = folder.join(".git");
    git_directories(folder)
        .is_some_and(|directories| directories.private == own && directories.common == own)
        .then_some(own)
}

/// The common Git directory of the project kept under `key`. That is the key
/// itself, or the `.git` inside it when the project was opened as a folder
/// before Git was set up there: such a project keeps the key it had.
pub fn common_directory(key: &Path) -> PathBuf {
    own_git_directory(key).unwrap_or_else(|| key.to_path_buf())
}

/// The common Git directory of the Git project kept under `key`, never of a
/// repository around it. `None` when the key is a folder without a repository
/// of its own, as one is again after its `.git` was removed. An error when that
/// can't be told: the folder is out of reach, or its `.git` is no repository.
pub fn recorded_repository(key: &Path) -> io::Result<Option<PathBuf>> {
    if key.file_name().is_some_and(|name| name == ".git") || is_git_directory(key) {
        return Ok(Some(key.to_path_buf()));
    }
    let own = key.join(".git");
    match fs::symlink_metadata(&own) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            fs::read_dir(key)?;
            return Ok(None);
        }
        Err(error) => return Err(error),
    }
    match git_directories(key) {
        Some(found) if found.private != own || found.common != own => Ok(None),
        Some(_) if is_git_directory(&own) => Ok(Some(own)),
        _ => Err(io::Error::other(format!(
            "{} is not a Git repository",
            own.display()
        ))),
    }
}

/// The common Git directory `checkout` belongs to. One that is gone is given as
/// the checkout's `.git` file spells it: the repository a linked worktree was
/// made in, else the very directory named, such as one kept apart or a
/// submodule's.
pub fn claimed_repository(checkout: &Path) -> Option<PathBuf> {
    if let Some(found) = git_directories(checkout) {
        return Some(found.common);
    }
    let content = git_marker_text(&checkout.join(".git")).ok()?;
    let private = checkout.join(line(content.strip_prefix("gitdir: ")?));
    let common = private
        .parent()
        .filter(|parent| parent.ends_with("worktrees"))
        .and_then(Path::parent)
        .map(Path::to_path_buf);
    Some(common.unwrap_or(private))
}

/// Looks up the common Git directory of `project`, given as one of its
/// checkouts or as the key it is saved under. `None` when there is none.
pub fn find_common_directory(project: &Path) -> Option<PathBuf> {
    git_directories(project)
        .map(|directories| directories.common)
        .or_else(|| {
            let is_one = project.join("HEAD").is_file() && project.join("objects").is_dir();
            is_one.then(|| fs::canonicalize(project).ok()).flatten()
        })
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

        // The nearest checkout around a folder is the one it is in.
        let inside = root.join("repository/.worktrees/other/src");
        fs::create_dir_all(&inside).unwrap();
        assert_eq!(in_linked_worktree(&inside), Some(false));
        assert_eq!(main_checkout_around(&inside), Some(root.join("repository")));
        fs::copy(linked.join(".git"), inside.join("../.git")).unwrap();
        assert_eq!(in_linked_worktree(&inside), None, "it can't be read");
        fs::write(
            inside.join("../.git"),
            format!("gitdir: {}\n", private.display()),
        )
        .unwrap();
        assert_eq!(in_linked_worktree(&inside), Some(true));
        assert_eq!(main_checkout_around(&inside), None);
        assert_eq!(in_linked_worktree(&root.join("gone")), None);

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

    #[test]
    fn a_folder_key_names_only_the_repository_inside_it() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let git_directory = |path: &Path| {
            fs::create_dir_all(path.join("objects")).unwrap();
            fs::create_dir_all(path.join("refs")).unwrap();
            fs::write(path.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        };
        git_directory(&root.join(".git"));
        let folder = root.join("notes");
        let own = folder.join(".git");
        fs::create_dir(&folder).unwrap();
        assert_eq!(recorded_repository(&folder).unwrap(), None);
        git_directory(&own);
        assert_eq!(
            recorded_repository(&folder).unwrap().as_deref(),
            Some(own.as_path())
        );
        fs::remove_file(own.join("HEAD")).unwrap();
        assert!(recorded_repository(&folder).is_err());
        fs::remove_dir_all(&own).unwrap();
        assert_eq!(recorded_repository(&folder).unwrap(), None);

        // The repository of another folder is not this one's.
        fs::write(&own, "gitdir: ../.git\n").unwrap();
        assert_eq!(recorded_repository(&folder).unwrap(), None);
        assert!(recorded_repository(&root.join("missing")).is_err());

        // A Git directory is its own key, there or not.
        let bare = root.join("bare.git");
        git_directory(&bare);
        for key in [bare, root.join(".git"), root.join("missing/.git")] {
            assert_eq!(recorded_repository(&key).unwrap(), Some(key));
        }
    }
}
