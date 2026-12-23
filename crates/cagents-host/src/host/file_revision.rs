use std::{fs::Metadata, os::unix::fs::MetadataExt as _};

/// Identity and change times for a snapshot of a regular file.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct FileRevision {
    device: u64,
    inode: u64,
    modified: (i64, i64),
    changed: (i64, i64),
    pub(super) len: u64,
}

impl FileRevision {
    pub(super) fn of(metadata: &Metadata) -> Option<Self> {
        metadata.is_file().then(|| Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
            len: metadata.len(),
        })
    }

    pub(super) fn same_file(self, other: Self) -> bool {
        self.device == other.device && self.inode == other.inode
    }
}

/// When a file was last written, in Unix milliseconds.
pub(super) fn modified_unix_ms(metadata: &Metadata) -> Option<u64> {
    let since_epoch = metadata
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    u64::try_from(since_epoch.as_millis()).ok()
}
