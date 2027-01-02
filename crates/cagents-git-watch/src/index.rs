//! Read a worktree's tracked-path census directly from a regular Git index
//! (versions 2, 3, and 4). Git still reads split, sparse, conflicted, or
//! otherwise unusual indexes.

use std::{fs::OpenOptions, io::Read, os::unix::fs::OpenOptionsExt, path::Path};

use super::{Census, Directories, FileIdentity};

// Keep the speculative read bounded. Larger indexes go straight to Git.
const MAX_INDEX_BYTES: u64 = 16 * 1024 * 1024;
// Bound total reconstructed v4 path bytes against adversarial prefix expansion.
const MAX_V4_DECODED_BYTES: usize = 64 * 1024 * 1024;

pub(super) enum IndexCensus {
    /// The index tracks the exact same paths and submodule presence as the
    /// previous census, so callers can reuse its shared directory tree.
    Unchanged,
    /// A new census parsed directly from the index file without spawning Git.
    Built(Census),
}

/// How wide the object IDs in a worktree's index are, by its commit
/// `head_oid`, or by the repository's own configuration for a caller that
/// didn't ask Git for one. `None` leaves the index to Git.
pub(super) fn oid_bytes(head_oid: Option<&str>, common_dir: &Path) -> Option<usize> {
    if let Some(head_oid) = head_oid {
        return match head_oid.len() {
            40 => Some(20),
            64 => Some(32),
            _ => None,
        };
    }
    configured_oid_bytes(&std::fs::read(common_dir.join("config")).ok()?)
}

/// Git reads `extensions.objectFormat` from this one file alone, without what
/// it includes, and takes SHA-1 where it isn't set. Only the line `git init`
/// writes is understood here.
fn configured_oid_bytes(config: &[u8]) -> Option<usize> {
    let config = String::from_utf8_lossy(config).to_ascii_lowercase();
    let mut named = config.lines().filter(|line| line.contains("objectformat"));
    let Some(line) = named.next() else {
        return Some(20);
    };
    if named.next().is_some() {
        return None;
    }
    let (key, format) = line.split_once('=')?;
    match (key.trim(), format.trim()) {
        ("objectformat", "sha1") => Some(20),
        ("objectformat", "sha256") => Some(32),
        _ => None,
    }
}

pub(super) fn read_census(
    path: &Path,
    identity: FileIdentity,
    oid_bytes: usize,
    existing: Option<&Census>,
    directories: &mut Option<Directories>,
    init_directories: impl FnOnce() -> Directories,
) -> Option<IndexCensus> {
    if identity.size > MAX_INDEX_BYTES {
        return None;
    }
    let bytes = read_stable_index(path, identity)?;
    parse_census(&bytes, oid_bytes, existing, directories, init_directories)
}

fn read_stable_index(path: &Path, identity: FileIdentity) -> Option<Vec<u8>> {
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
    Some(bytes)
}

// https://git-scm.com/docs/gitformat-index
fn parse_census(
    bytes: &[u8],
    oid_bytes: usize,
    existing: Option<&Census>,
    directories: &mut Option<Directories>,
    init_directories: impl FnOnce() -> Directories,
) -> Option<IndexCensus> {
    let data = bytes.get(..bytes.len().checked_sub(oid_bytes)?)?;
    let (header, entries) = data.split_first_chunk::<12>()?;
    let version = u32::from_be_bytes(header[4..8].try_into().ok()?);
    let count = u32::from_be_bytes(header[8..12].try_into().ok()?) as usize;
    if &header[..4] != b"DIRC" || !matches!(version, 2..=4) {
        return None;
    }

    // Fast path: when an existing census has the same file count, compare
    // paths in-place without allocating a directory tree. If a path or
    // submodule bit differs, fall through to build from the bytes already
    // in memory rather than re-reading the file or spawning Git.
    if let Some(census) = existing
        && count == census.files
        && matches_entries(entries, version, oid_bytes, census).is_some()
    {
        return Some(IndexCensus::Unchanged);
    }

    let census = build_census(
        entries,
        version,
        count,
        oid_bytes,
        directories,
        init_directories,
    )?;
    Some(IndexCensus::Built(census))
}

/// Validates a regular Git index entry header and returns `(is_gitlink,
/// name_len_hint, path_offset)` relative to `entries`.
fn parse_entry_header(
    entries: &[u8],
    version: u32,
    oid_bytes: usize,
) -> Option<(bool, usize, usize)> {
    let mode = u32::from_be_bytes(entries.get(24..28)?.try_into().ok()?);
    let gitlink = match mode {
        0o100644 | 0o100755 | 0o120000 => false,
        0o160000 => true,
        _ => return None,
    };
    let flags_at = 40 + oid_bytes;
    let flags = u16::from_be_bytes(entries.get(flags_at..flags_at + 2)?.try_into().ok()?);
    // Conflicts can have multiple entries per path. Only interpret indexes
    // with stage-zero entries; let Git collapse conflicts.
    if flags & 0x3000 != 0 {
        return None;
    }
    let mut path_at = flags_at + 2;
    if flags & 0x4000 != 0 {
        let extended = u16::from_be_bytes(entries.get(path_at..path_at + 2)?.try_into().ok()?);
        if version < 3 || extended & !0x6000 != 0 {
            return None;
        }
        path_at += 2;
    }
    Some((gitlink, usize::from(flags & 0x0fff), path_at))
}

/// Decodes Git's bijective base-128 variable-length integer (used by index
/// version 4 for prefix-compression strip counts).
fn decode_varint(bytes: &[u8]) -> Option<(usize, &[u8])> {
    let (&first, mut rest) = bytes.split_first()?;
    let mut value = usize::from(first & 0x7f);
    let mut byte = first;
    while byte & 0x80 != 0 {
        value = value.checked_add(1)?.checked_mul(128)?;
        let (&next, tail) = rest.split_first()?;
        value = value.checked_add(usize::from(next & 0x7f))?;
        byte = next;
        rest = tail;
    }
    Some((value, rest))
}

/// Parses one entry's path and returns the remaining slice after the entry.
/// For versions 2 and 3, the returned slice borrows directly from `entries`.
/// For version 4, `previous` is updated in place to hold the reconstructed
/// path and the caller reads `&previous`.
fn parse_v23_path(entries: &[u8], path_at: usize, name_len: usize) -> Option<(&[u8], &[u8])> {
    let path_len = if name_len < 0x0fff {
        name_len
    } else {
        let nul = entries.get(path_at..)?.iter().position(|byte| *byte == 0)?;
        if nul < 0x0fff {
            return None;
        }
        nul
    };
    let path_end = path_at.checked_add(path_len)?;
    let entry_end = path_end.checked_add(1)?.checked_next_multiple_of(8)?;
    let path = entries.get(path_at..path_end)?;
    if entries
        .get(path_end..entry_end)?
        .iter()
        .any(|byte| *byte != 0)
    {
        return None;
    }
    Some((path, entries.get(entry_end..)?))
}

fn parse_v4_path<'a>(
    entries: &'a [u8],
    path_at: usize,
    name_len: usize,
    previous: &mut Vec<u8>,
) -> Option<&'a [u8]> {
    let (strip, rest) = decode_varint(entries.get(path_at..)?)?;
    let keep = previous.len().checked_sub(strip)?;
    let nul = rest.iter().position(|byte| *byte == 0)?;
    let suffix = &rest[..nul];
    previous.truncate(keep);
    previous.extend_from_slice(suffix);
    if previous.len().min(0x0fff) != name_len {
        return None;
    }
    Some(&rest[nul + 1..])
}

/// Validates trailing index extensions. Split and sparse indexes use required
/// (lowercase) extensions and can represent paths outside the entry list; let
/// Git interpret those.
fn validate_extensions(mut tail: &[u8]) -> Option<()> {
    while !tail.is_empty() {
        let (extension, payload) = tail.split_first_chunk::<8>()?;
        if !extension[0].is_ascii_uppercase() {
            return None;
        }
        let length = u32::from_be_bytes(extension[4..].try_into().ok()?) as usize;
        tail = payload.get(length..)?;
    }
    Some(())
}

fn is_valid_index_path(path: &[u8]) -> bool {
    !path.is_empty()
        && !path.starts_with(b"/")
        && !path.ends_with(b"/")
        && !path.contains(&0)
        && path
            .split(|byte| *byte == b'/')
            .all(|component| !component.is_empty() && component != b"." && component != b"..")
}

fn matches_entries(
    mut entries: &[u8],
    version: u32,
    oid_bytes: usize,
    census: &Census,
) -> Option<()> {
    let mut gitlinks = false;
    let mut previous = Vec::new();
    census.each_file(|expected| {
        let (is_gitlink, name_len, path_at) = parse_entry_header(entries, version, oid_bytes)?;
        gitlinks |= is_gitlink;
        if version == 4 {
            entries = parse_v4_path(entries, path_at, name_len, &mut previous)?;
            if previous.as_slice() != expected {
                return None;
            }
        } else {
            if name_len != expected.len().min(0x0fff) {
                return None;
            }
            let (path, rest) = parse_v23_path(entries, path_at, name_len)?;
            if path != expected {
                return None;
            }
            entries = rest;
        }
        Some(())
    })?;
    validate_extensions(entries)?;
    (gitlinks == census.submodules).then_some(())
}

fn build_census(
    mut entries: &[u8],
    version: u32,
    count: usize,
    oid_bytes: usize,
    directories: &mut Option<Directories>,
    init_directories: impl FnOnce() -> Directories,
) -> Option<Census> {
    // Every entry occupies at least 40 stat bytes + `oid_bytes` + 2 flag bytes
    // + at least 2 bytes of path/NUL (or varint + NUL in v4). Rejecting an
    // impossible header count up front prevents OOM on corrupt/truncated files.
    let min_entry_bytes = 40 + oid_bytes + 4;
    if count > entries.len() / min_entry_bytes {
        return None;
    }
    let mut gitlinks = false;
    if version == 4 {
        // Pack reconstructed v4 paths into one contiguous buffer to avoid
        // per-path heap allocations.
        let mut arena = Vec::with_capacity(entries.len());
        let mut ends = Vec::with_capacity(count);
        let mut previous = Vec::new();
        for _ in 0..count {
            let (is_gitlink, name_len, path_at) = parse_entry_header(entries, version, oid_bytes)?;
            gitlinks |= is_gitlink;
            entries = parse_v4_path(entries, path_at, name_len, &mut previous)?;
            if !is_valid_index_path(&previous) {
                return None;
            }
            if arena.len().checked_add(previous.len())? > MAX_V4_DECODED_BYTES {
                return None;
            }
            arena.extend_from_slice(&previous);
            ends.push(arena.len());
        }
        validate_extensions(entries)?;
        let known = directories.get_or_insert_with(init_directories);
        let mut start = 0;
        let paths = ends.iter().map(|&end| {
            let slice = &arena[start..end];
            start = end;
            slice
        });
        Some(Census::new(paths, gitlinks, known))
    } else {
        let mut paths = Vec::with_capacity(count);
        for _ in 0..count {
            let (is_gitlink, name_len, path_at) = parse_entry_header(entries, version, oid_bytes)?;
            gitlinks |= is_gitlink;
            let (path, rest) = parse_v23_path(entries, path_at, name_len)?;
            if !is_valid_index_path(path) {
                return None;
            }
            paths.push(path);
            entries = rest;
        }
        validate_extensions(entries)?;
        let known = directories.get_or_insert_with(init_directories);
        Some(Census::new(paths, gitlinks, known))
    }
}
