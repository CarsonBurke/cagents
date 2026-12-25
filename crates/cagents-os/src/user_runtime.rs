//! This user's private runtime directory and the drop-safe locks in it.
//!
//! Everything here rests only on the standard library and the C library, so
//! the low-level filesystem and process modules can share it without reaching
//! into the daemon or a window's instance state.

#[cfg(target_os = "macos")]
use std::sync::OnceLock;
use std::{
    env,
    fs::{self, File, OpenOptions},
    io,
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
};

pub const PRIVATE_FILE_MODE: u32 = 0o600;

pub fn current_uid() -> u32 {
    // SAFETY: geteuid has no preconditions and no failure state.
    unsafe { libc::geteuid() }
}

/// The systemd user manager's runtime directory, where `systemctl --user`,
/// `systemd-run --user` and `busctl --user` reach it: the user's own, not the
/// isolated one a development, fixture or test process may have in
/// `XDG_RUNTIME_DIR`.
pub fn user_manager_runtime() -> PathBuf {
    PathBuf::from(format!("/run/user/{}", current_uid()))
}

pub fn runtime_directory() -> io::Result<PathBuf> {
    let path = runtime_base()?.ok_or_else(|| {
        io::Error::new(io::ErrorKind::NotFound, "XDG_RUNTIME_DIR is not absolute")
    })?;
    require_owned_runtime_directory(&path)?;
    Ok(path)
}

/// The per-user directory that holds sockets, leases and locks, or `None`
/// when the session names none.
///
/// An absolute `XDG_RUNTIME_DIR` always wins. Linux sessions provide one.
/// Darwin has no session runtime directory, so it uses a private `cagents`
/// directory in the user's persistent Darwin directory, creating it on first
/// use. The temporary directories there and `/tmp` are unsuitable: macOS
/// cleans files from them that it has not seen used, which would unlink a lock
/// a long-running daemon still holds.
///
/// A process that [keeps to a directory](crate::instance_identity::keep_to)
/// has it there.
pub fn runtime_base() -> io::Result<Option<PathBuf>> {
    if let Some(directory) = crate::instance_identity::kept_to() {
        return Ok(Some(directory.to_owned()));
    }
    if let Some(path) = env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
    {
        return Ok(Some(path));
    }
    #[cfg(target_os = "linux")]
    return Ok(None);
    #[cfg(target_os = "macos")]
    darwin_runtime_base().map(Some)
}

#[cfg(target_os = "macos")]
pub fn darwin_runtime_base() -> io::Result<PathBuf> {
    use std::os::unix::{ffi::OsStringExt, fs::DirBuilderExt};
    static BASE: OnceLock<PathBuf> = OnceLock::new();
    if let Some(base) = BASE.get() {
        return Ok(base.clone());
    }
    let mut buffer = vec![0_u8; libc::PATH_MAX as usize];
    // SAFETY: confstr writes at most `buffer.len()` bytes, NUL included.
    let length = unsafe {
        libc::confstr(
            libc::_CS_DARWIN_USER_DIR,
            buffer.as_mut_ptr().cast(),
            buffer.len(),
        )
    };
    if length == 0 || length > buffer.len() {
        return Err(io::Error::other(
            "the per-user Darwin directory is unavailable",
        ));
    }
    buffer.truncate(length - 1);
    let base = PathBuf::from(std::ffi::OsString::from_vec(buffer)).join("cagents");
    match fs::DirBuilder::new().mode(0o700).create(&base) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let metadata = fs::symlink_metadata(&base)?;
    if !metadata.is_dir() || metadata.uid() != current_uid() || metadata.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} must be a private directory you own", base.display()),
        ));
    }
    Ok(BASE.get_or_init(|| base).clone())
}

pub fn require_owned_runtime_directory(runtime_directory: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(runtime_directory)?;
    if !metadata.is_dir() || metadata.uid() != current_uid() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "runtime path is not an owned directory",
        ));
    }
    Ok(())
}

/// A lock ends with its owning scope, even if a concurrent fork inherited the
/// file description and has not reached exec yet. Closing a File alone does
/// not release flock until every inherited descriptor has also closed.
#[derive(Debug)]
pub struct OwnedLock(Option<File>);

impl std::ops::Deref for OwnedLock {
    type Target = File;

    fn deref(&self) -> &File {
        self.0.as_ref().expect("owned lock file")
    }
}

impl OwnedLock {
    /// Owns a lock the caller has already taken on `file`.
    pub fn held(file: File) -> Self {
        Self(Some(file))
    }

    pub fn file_mut(&mut self) -> &mut File {
        self.0.as_mut().expect("owned lock file")
    }

    /// Hand this description to a process that already inherited its own copy.
    /// Closing the returned file preserves that recipient's lock ownership.
    pub fn into_file(mut self) -> File {
        self.0.take().expect("owned lock file")
    }
}

impl Drop for OwnedLock {
    fn drop(&mut self) {
        if let Some(file) = &self.0 {
            let _ = file.unlock();
        }
    }
}

pub fn owned_lock(path: &Path, operation: i32) -> io::Result<OwnedLock> {
    owned_file_lock(open_owned_lock(path)?, operation)
}

pub fn open_owned_lock(path: &Path) -> io::Result<File> {
    let lock = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .mode(PRIVATE_FILE_MODE)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    let metadata = lock.metadata()?;
    if !metadata.is_file() || metadata.uid() != current_uid() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "lock is not an owned regular file",
        ));
    }
    lock.set_permissions(fs::Permissions::from_mode(PRIVATE_FILE_MODE))?;
    Ok(lock)
}

/// Acquire the existing drop-safe advisory lock on a file a confined storage
/// caller has already opened and validated through its retained directory.
pub fn owned_file_lock(lock: File, operation: i32) -> io::Result<OwnedLock> {
    // SAFETY: the descriptor remains owned by the returned file.
    if unsafe { libc::flock(lock.as_raw_fd(), operation) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(OwnedLock::held(lock))
}

/// Probe with a separate open file description so a shared observer never
/// looks like an exclusive owner.
pub fn exclusive_lock_is_held(probe: &File) -> io::Result<bool> {
    match probe.try_lock_shared() {
        Ok(()) => probe.unlock().map(|()| false),
        Err(fs::TryLockError::WouldBlock) => Ok(true),
        Err(fs::TryLockError::Error(error)) => Err(error),
    }
}
