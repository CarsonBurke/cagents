//! File revision and notification capabilities of the mounted filesystem.

use std::{os::unix::ffi::OsStrExt as _, path::Path};

/// A filesystem, as `statfs` names it by its superblock magic. It decides two
/// things that want different defaults for a filesystem it does not name:
///
/// - Whether it is watched. Inotify sees every change made through this
///   kernel, so only changes made elsewhere escape it: by another machine, a
///   cluster node, a hypervisor host or a FUSE server. Those are named, and an
///   unknown filesystem is watched, as one that misses events would be at
///   worst caught by the daemon's periodic re-read of a covered project,
///   while polling it would cost a Git process per worktree each round.
/// - Whether an index census is kept by the index file's identity. A stale
///   census silently drops watches, while reading the index again costs one
///   `git ls-files`, so only local filesystems whose attributes come from the
///   kernel's own inode qualify, and an unknown one never does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Filesystem(pub u64);

/// Superblock magic numbers, from the kernel's `include/uapi/linux/magic.h`
/// unless noted.
pub mod magic {
    pub const EXT4: u64 = 0xef53; // also ext2 and ext3
    pub const BTRFS: u64 = 0x9123_683e;
    pub const XFS: u64 = 0x5846_5342;
    pub const F2FS: u64 = 0xf2f5_2010;
    pub const TMPFS: u64 = 0x0102_1994;
    pub const BCACHEFS: u64 = 0xca45_1a4e;
    pub const OVERLAYFS: u64 = 0x794c_7630;
    /// OpenZFS `include/os/linux/zfs/sys/zfs_vfsops_os.h`.
    pub const ZFS: u64 = 0x2fc1_2fc1;
    /// Synthetic Darwin tag for local APFS volumes (mapped from `statfs.f_fstypename`).
    pub const APFS: u64 = 0x4150_4653;

    pub const NFS: u64 = 0x6969;
    pub const SMB: u64 = 0x517b;
    pub const CIFS: u64 = 0xff53_4d42;
    pub const SMB2: u64 = 0xfe53_4d42;
    /// Also virtiofs, which is FUSE underneath.
    pub const FUSE: u64 = 0x6573_5546;
    /// 9p: WSL2's Windows drives and virtual machine shares.
    pub const V9FS: u64 = 0x0102_1997;
    pub const CEPH: u64 = 0x00c3_6400;
    pub const AFS: u64 = 0x5346_414f;
    pub const AFS_FS: u64 = 0x6b41_4653;
    pub const CODA: u64 = 0x7375_7245;
    pub const OCFS2: u64 = 0x7461_636f;
    /// `include/uapi/linux/gfs2_ondisk.h`.
    pub const GFS2: u64 = 0x0116_1970;
    /// Lustre's `LL_SUPER_MAGIC`, as in its `lustre_user.h`.
    pub const LUSTRE: u64 = 0x0bd0_0bd0;
    /// VirtualBox shared folders, `fs/vboxsf/super.c`.
    pub const VBOXSF: u64 = 0x786f_4256;
    /// User-mode Linux's view of its host.
    pub const HOSTFS: u64 = 0x00c0_ffee;
}

/// Whether native notifications can cover external writes to this directory.
#[cfg(feature = "host")]
pub fn reliable_filesystem_events(path: &Path) -> bool {
    !Filesystem::of(path).is_ok_and(Filesystem::omits_events)
}

/// Whether a regular file on this filesystem can be cached by its metadata.
#[cfg(feature = "host")]
pub fn supports_file_revisions(path: &Path) -> bool {
    let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: the path is NUL-terminated and the helper supplies writable storage.
    supports_revisions(|stat| unsafe { libc::statfs(path.as_ptr(), stat) })
}

/// Checks the filesystem of the file actually opened.
#[cfg(feature = "host")]
pub fn supports_open_file_revisions(file: &std::fs::File) -> bool {
    use std::os::fd::AsRawFd as _;
    // SAFETY: the file stays open and the helper supplies writable storage.
    supports_revisions(|stat| unsafe { libc::fstatfs(file.as_raw_fd(), stat) })
}

#[cfg(feature = "host")]
fn supports_revisions(stat: impl FnOnce(*mut libc::statfs) -> libc::c_int) -> bool {
    let mut metadata = std::mem::MaybeUninit::<libc::statfs>::uninit();
    if stat(metadata.as_mut_ptr()) != 0 {
        return false;
    }
    // SAFETY: successful statfs initialized the complete structure.
    let metadata = unsafe { metadata.assume_init() };
    Filesystem::from_statfs(&metadata).reports_rewrites()
}

impl Filesystem {
    #[cfg(target_os = "linux")]
    fn from_statfs(stat: &libc::statfs) -> Self {
        // `f_type` is signed on some targets; the magic is its low 32 bits.
        Self(stat.f_type as u64 & 0xffff_ffff)
    }

    #[cfg(target_os = "macos")]
    fn from_statfs(stat: &libc::statfs) -> Self {
        // SAFETY: Darwin `statfs` NUL-terminates `f_fstypename`.
        let name = unsafe { std::ffi::CStr::from_ptr(stat.f_fstypename.as_ptr()) };
        match name.to_bytes() {
            b"apfs" => Self(magic::APFS),
            b"nfs" => Self(magic::NFS),
            b"smbfs" => Self(magic::SMB),
            b"afpfs" => Self(magic::AFS),
            b"osxfuse" | b"macfuse" => Self(magic::FUSE),
            bytes if bytes.starts_with(b"fuse") => Self(magic::FUSE),
            _ => Self(0),
        }
    }

    pub fn of(path: &Path) -> std::io::Result<Self> {
        let path = std::ffi::CString::new(path.as_os_str().as_bytes())
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidInput, error))?;
        let mut stat = std::mem::MaybeUninit::<libc::statfs>::uninit();
        // SAFETY: path is NUL-terminated and stat points to a writable statfs.
        if unsafe { libc::statfs(path.as_ptr(), stat.as_mut_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: successful statfs initialized the complete structure.
        let stat = unsafe { stat.assume_init() };
        Ok(Self::from_statfs(&stat))
    }

    /// Whether changes may arrive without this kernel seeing them.
    pub fn omits_events(self) -> bool {
        use magic::*;
        matches!(
            self.0,
            NFS | SMB
                | CIFS
                | SMB2
                | FUSE
                | V9FS
                | CEPH
                | AFS
                | AFS_FS
                | CODA
                | OCFS2
                | GFS2
                | LUSTRE
                | VBOXSF
                | HOSTFS
        )
    }

    /// Whether every write to a file shows in its attributes as this kernel
    /// reports them, so an unchanged identity means an unchanged index.
    pub fn reports_rewrites(self) -> bool {
        use magic::*;
        matches!(
            self.0,
            EXT4 | BTRFS | XFS | F2FS | TMPFS | BCACHEFS | OVERLAYFS | ZFS | APFS
        )
    }
}
