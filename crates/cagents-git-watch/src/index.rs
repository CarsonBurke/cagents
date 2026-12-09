//! Recognize an unchanged census directly in a regular Git index. Git still
//! reads anything that needs a new census or uses a more complex layout.

use std::{fs::OpenOptions, io::Read, os::unix::fs::OpenOptionsExt, path::Path};

use super::{Census, FileIdentity};

// Keep the speculative read bounded. Larger indexes go straight to Git.
const MAX_INDEX_BYTES: u64 = 16 * 1024 * 1024;

pub(super) fn matches_census(
    path: &Path,
    identity: FileIdentity,
    head_oid: Option<&str>,
    census: &Census,
) -> bool {
    // The worktree listing or status names HEAD using the repository's
    // object format, which also determines the width of IDs in the index.
    let oid_bytes = match head_oid.map(str::len) {
        Some(40) => 20,
        Some(64) => 32,
        _ => return false,
    };
    identity.size <= MAX_INDEX_BYTES
        && read_matching_census(path, identity, oid_bytes, census).is_some()
}

fn read_matching_census(
    path: &Path,
    identity: FileIdentity,
    oid_bytes: usize,
    census: &Census,
) -> Option<()> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let unchanged = |file: &std::fs::File| {
        FileIdentity::from_metadata(&file.metadata().ok()?).filter(|current| *current == identity)
    };
    unchanged(&file)?;
    let mut bytes = Vec::with_capacity(identity.size as usize);
    (&mut file)
        .take(identity.size + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() != identity.size as usize {
        return None;
    }
    unchanged(&file)?;
    matches_entries(&bytes, oid_bytes, census)
}

// https://git-scm.com/docs/gitformat-index
fn matches_entries(bytes: &[u8], oid_bytes: usize, census: &Census) -> Option<()> {
    let data = bytes.get(..bytes.len().checked_sub(oid_bytes)?)?;
    let (header, mut entries) = data.split_first_chunk::<12>()?;
    let version = u32::from_be_bytes(header[4..8].try_into().ok()?);
    let count = u32::from_be_bytes(header[8..12].try_into().ok()?) as usize;
    if &header[..4] != b"DIRC" || !matches!(version, 2 | 3) || count != census.files.ends.len() {
        return None;
    }

    let mut gitlinks = false;
    for index in 0..count {
        let path = census.files.get(index);
        let mode = u32::from_be_bytes(entries.get(24..28)?.try_into().ok()?);
        match mode {
            0o100644 | 0o100755 | 0o120000 => {}
            0o160000 => gitlinks = true,
            _ => return None,
        }
        let flags_at = 40 + oid_bytes;
        let flags = u16::from_be_bytes(entries.get(flags_at..flags_at + 2)?.try_into().ok()?);
        // Conflicts can have multiple entries per path. Compare only indexes
        // with one stage-zero entry per path, in the same order as the census.
        if flags & 0x3000 != 0 || usize::from(flags & 0x0fff) != path.len().min(0x0fff) {
            return None;
        }
        let mut path_at = flags_at + 2;
        if flags & 0x4000 != 0 {
            let extended = u16::from_be_bytes(entries.get(path_at..path_at + 2)?.try_into().ok()?);
            if version != 3 || extended & !0x6000 != 0 {
                return None;
            }
            path_at += 2;
        }
        let path_end = path_at + path.len();
        let entry_end = (path_end + 1).next_multiple_of(8);
        if entries.get(path_at..path_end)? != path
            || entries
                .get(path_end..entry_end)?
                .iter()
                .any(|byte| *byte != 0)
        {
            return None;
        }
        entries = entries.get(entry_end..)?;
    }
    // Split and sparse indexes use required (lowercase) extensions and can
    // represent paths outside the entries above. Let Git interpret them.
    while !entries.is_empty() {
        let (extension, payload) = entries.split_first_chunk::<8>()?;
        if !extension[0].is_ascii_uppercase() {
            return None;
        }
        let length = u32::from_be_bytes(extension[4..].try_into().ok()?) as usize;
        entries = payload.get(length..)?;
    }
    (gitlinks == census.submodules).then_some(())
}
