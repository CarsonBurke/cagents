//! Leases that keep automatic worktree cleanup away from a directory while a
//! process shows, edits or operates on it.
//!
//! Locks live outside repositories and are never unlinked: every process must
//! contend on the same file description, including across daemon restarts.

use crate::digest::sha256_hex;
use std::{
    io,
    iter::{FilterMap, Skip},
    path::{Ancestors, Path, PathBuf},
};

pub struct Protection {
    /// The physical directory the lease holds, after following links.
    directory: PathBuf,
    /// The path the caller asked to protect, which names `directory` through
    /// any symbolic links it contains.
    requested: PathBuf,
    _locks: Vec<crate::user_runtime::OwnedLock>,
    _directories: Vec<std::fs::File>,
}

impl std::fmt::Debug for Protection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Protection").field(&self.directory).finish()
    }
}

impl Protection {
    /// Actual retained native descriptors, including every discovered Git
    /// ancestor's two locks and held directory. Does no filesystem work.
    pub(crate) fn retained_descriptor_count(&self) -> usize {
        self._locks.len() + self._directories.len()
    }

    #[cfg(feature = "ui")]
    pub fn retain_displaced_directory(&mut self, mut previous: Self) {
        use std::os::unix::fs::MetadataExt;
        let same_directories =
            self._directories.len() == previous._directories.len()
                && self._directories.iter().zip(&previous._directories).all(
                    |(current, previous)| {
                        let (Ok(current), Ok(previous)) = (current.metadata(), previous.metadata())
                        else {
                            return false;
                        };
                        (current.dev(), current.ino()) == (previous.dev(), previous.ino())
                    },
                );
        if !same_directories {
            // An editor can still be using a directory moved away from its
            // admitted pathname. Keep its original leases with that scope.
            self._locks.append(&mut previous._locks);
            self._directories.append(&mut previous._directories);
        }
    }

    /// Worker-side proof that this already-acquired lease protects the exact
    /// model-open root; lexical path equality is insufficient after replacement.
    pub fn protects_root(&self, root: &crate::fs_safety::Root) -> io::Result<bool> {
        use std::os::unix::fs::MetadataExt;
        let expected = root.metadata()?;
        for directory in &self._directories {
            let actual = directory.metadata()?;
            if (expected.dev(), expected.ino()) == (actual.dev(), actual.ino()) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Independent open descriptions retain shared protection in exec children.
    /// OwnedLock explicitly unlocks on drop, so duplicating its descriptor would
    /// let the parent's retirement unlock the child's shared open description.
    pub fn retained_child_files(&self) -> io::Result<Vec<std::sync::Arc<std::fs::File>>> {
        use std::os::fd::AsRawFd;
        let mut files = Vec::new();
        for lock in &self._locks {
            // A new open description, so its shared lock is the child's own.
            let file = crate::descriptor::reopen(lock, 0)?;
            // SAFETY: file owns this independent open description. It only
            // closes on drop; an inherited child keeps its SH lock alive.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } != 0 {
                return Err(io::Error::last_os_error());
            }
            files.push(std::sync::Arc::new(file));
        }
        for directory in &self._directories {
            files.push(std::sync::Arc::new(directory.try_clone()?));
        }
        Ok(files)
    }

    /// The held directories, the protected one first and then the Git
    /// worktrees containing it, in the order they were acquired.
    #[cfg(feature = "ui")]
    pub fn held_directories(&self) -> &[std::fs::File] {
        &self._directories
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    /// The path this lease was requested for, before following links.
    pub fn requested(&self) -> &Path {
        &self.requested
    }
}

fn lock_path(runtime: &Path, directory: &Path) -> io::Result<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let locks = runtime.join("cagents-worktree-protection");
    crate::secure_file::prepare_private_directory(&locks)?;
    Ok(locks.join(format!(
        "{}.lock",
        sha256_hex(directory.as_os_str().as_bytes())
    )))
}

pub fn acquire(runtime: &Path, directory: &Path, exclusive: bool) -> io::Result<Protection> {
    acquire_with_directory_pin(runtime, directory, exclusive, pin_directory)
}

pub fn pin_directory(path: &Path) -> io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
}

/// The type is written out because of how rustc numbers the lifetimes that
/// `impl Trait` return types capture. With several such functions in a crate
/// the order varies between compiles, so the same source gives different
/// metadata and every crate above is compiled again.
pub fn worktree_ancestors(
    directory: &Path,
) -> FilterMap<Skip<Ancestors<'_>>, fn(&Path) -> Option<io::Result<&Path>>> {
    let root: fn(&Path) -> Option<io::Result<&Path>> = worktree_root;
    directory.ancestors().skip(1).filter_map(root)
}

/// `directory` when it holds a Git marker, or why that can't be told.
fn worktree_root(directory: &Path) -> Option<io::Result<&Path>> {
    match crate::git_marker::present(&directory.join(".git")) {
        Ok(true) => Some(Ok(directory)),
        Ok(false) => None,
        Err(error) => Some(Err(error)),
    }
}

pub fn acquire_with_directory_pin(
    runtime: &Path,
    directory: &Path,
    exclusive: bool,
    mut pin: impl FnMut(&Path) -> io::Result<std::fs::File>,
) -> io::Result<Protection> {
    use std::os::unix::fs::MetadataExt;
    // A removal names the checkout by the physical path Git registered, and
    // its exclusive lease must not be redirected through a link to some other
    // directory. A shared lease only keeps cleanup away from a directory a
    // reader shows or edits, which is often reached through the user's own
    // links (a dotfiles checkout behind `~/.config`, say). It follows them to
    // the physical directory the read reaches, as the read itself does; a
    // link can then only point the lease at a directory that cleanup must
    // leave alone anyway.
    if exclusive {
        crate::secure_file::reject_symlink_components(directory)?;
    }
    let requested = directory.to_owned();
    let directory = directory.canonicalize()?;
    // A nested folder or submodule editor also protects containing Git worktrees.
    // Ordinary folder ancestors do not consume a descriptor each.
    let mut roots = vec![directory.as_path()];
    if !exclusive {
        for ancestor in worktree_ancestors(&directory) {
            roots.push(ancestor?);
        }
    }
    let mut locks = Vec::with_capacity(roots.len() * 2);
    let mut directories = Vec::with_capacity(roots.len());
    for root in roots {
        let held_directory = pin(root)?;
        let identity = held_directory.metadata()?;
        let path = lock_path(runtime, root)?;
        let inode_path = path.with_file_name(format!(
            "directory-{:x}-{:x}.lock",
            identity.dev(),
            identity.ino()
        ));
        // The path lease covers replacement at the same pathname. The inode
        // lease follows an externally moved worktree, while the held directory
        // descriptor prevents inode reuse until the protection retires.
        let mut lock_paths = [path, inode_path];
        lock_paths.sort();
        for path in lock_paths {
            let lock = crate::user_runtime::owned_lock(
                &path,
                (if exclusive {
                    libc::LOCK_EX
                } else {
                    libc::LOCK_SH
                }) | libc::LOCK_NB,
            )?;
            let held = lock.metadata()?;
            let named = path.symlink_metadata()?;
            if !named.is_file() || (held.dev(), held.ino()) != (named.dev(), named.ino()) {
                return Err(io::Error::other("worktree protection lock was replaced"));
            }
            locks.push(lock);
        }
        let named_directory = root.symlink_metadata()?;
        if !named_directory.is_dir()
            || (named_directory.dev(), named_directory.ino()) != (identity.dev(), identity.ino())
        {
            return Err(io::Error::other(
                "protected directory changed while acquiring its leases",
            ));
        }
        directories.push(held_directory);
    }
    Ok(Protection {
        directory,
        requested,
        _locks: locks,
        _directories: directories,
    })
}

/// Worker-only physical lease for an explicit local filesystem operation,
/// including intake without an initialized window. This only protects the
/// original root against cooperating automatic cleanup; it grants no global
/// root-adoption, placement or publication authority. It never returns an
/// unprotected compatibility fallback.
pub fn protect_root_operation(root: &crate::fs_safety::Root) -> io::Result<Protection> {
    protect_root_operation_in_runtime(&crate::user_runtime::runtime_directory()?, root)
}
fn protect_root_operation_in_runtime(
    runtime: &Path,
    root: &crate::fs_safety::Root,
) -> io::Result<Protection> {
    // An operation needs a physical directory pin, not enumeration rights.
    // Keep the ordinary path/host protection API's read-capable pins intact.
    let protection = acquire_with_directory_pin(runtime, root.path(), false, |path| {
        crate::fs_safety::Root::open(path)?.retained_directory()
    })?;
    if !protection.protects_root(root)? {
        return Err(io::Error::other(
            "The operation source root changed while acquiring cleanup protection; no file was changed.",
        ));
    }
    Ok(protection)
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn fixture_protection(
    runtime: &Path,
    directory: &Path,
    exclusive: bool,
) -> io::Result<Protection> {
    acquire(runtime, directory, exclusive)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_directory() -> tempfile::TempDir {
        // Positive fixtures need physical paths even when TMPDIR names a symlink.
        // Keep the TempDir guard; an exclusive lease rejects symlink components.
        let parent = std::env::temp_dir().canonicalize().unwrap();
        tempfile::tempdir_in(parent).unwrap()
    }

    #[test]
    fn root_operation_protection_uses_path_pins_for_write_search_only_parents() {
        use std::os::{fd::AsRawFd, unix::fs::PermissionsExt};
        let runtime = fixture_directory();
        let tree = fixture_directory();
        let directory = tree.path().join("parent");
        std::fs::create_dir(&directory).unwrap();
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o300)).unwrap();
        let root = crate::fs_safety::Root::open(&directory).unwrap();
        let protection = protect_root_operation_in_runtime(runtime.path(), &root).unwrap();
        assert!(protection.protects_root(&root).unwrap());
        for pin in &protection._directories {
            let flags = unsafe { libc::fcntl(pin.as_raw_fd(), libc::F_GETFL) };
            assert!(flags >= 0);
            #[cfg(target_os = "linux")]
            assert_ne!(flags & libc::O_PATH, 0);
        }
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn root_operation_protection_holds_the_original_directory() {
        let runtime = fixture_directory();
        let tree = fixture_directory();
        let directory = tree.path().join("checkout");
        std::fs::create_dir(&directory).unwrap();
        let root = crate::fs_safety::Root::open(&directory).unwrap();
        let protection = protect_root_operation_in_runtime(runtime.path(), &root).unwrap();
        assert!(protection.protects_root(&root).unwrap());
        assert!(acquire(runtime.path(), &directory, true).is_err());
        drop(protection);
        assert!(acquire(runtime.path(), &directory, true).is_ok());
    }

    #[test]
    fn root_operation_protection_rejects_replacement_at_the_original_path() {
        let runtime = fixture_directory();
        let tree = fixture_directory();
        let directory = tree.path().join("checkout");
        let moved = tree.path().join("moved");
        std::fs::create_dir(&directory).unwrap();
        let root = crate::fs_safety::Root::open(&directory).unwrap();
        std::fs::rename(&directory, &moved).unwrap();
        std::fs::create_dir(&directory).unwrap();
        assert!(protect_root_operation_in_runtime(runtime.path(), &root).is_err());
        // Rejection must release the replacement's temporary acquisition.
        assert!(acquire(runtime.path(), &directory, true).is_ok());
        assert!(acquire(runtime.path(), &moved, true).is_ok());
    }

    #[test]
    fn canonical_aliases_share_one_stable_protection_file() {
        let runtime = fixture_directory();
        let directory = fixture_directory();
        let first = acquire(runtime.path(), directory.path(), false).unwrap();
        assert_eq!(
            acquire(runtime.path(), &directory.path().join("."), true)
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        let before = lock_path(runtime.path(), &directory.path().canonicalize().unwrap()).unwrap();
        let inode = std::os::unix::fs::MetadataExt::ino(&before.metadata().unwrap());
        drop(first);
        drop(acquire(runtime.path(), directory.path(), true).unwrap());
        assert_eq!(
            inode,
            std::os::unix::fs::MetadataExt::ino(&before.metadata().unwrap())
        );
    }
}
