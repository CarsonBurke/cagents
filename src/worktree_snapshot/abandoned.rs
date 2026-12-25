//! The commits a worktree moved away from, by a reset, a rebase or leaving a
//! detached HEAD. Its own log of HEAD, which goes with it, may be all that
//! still knows them.
use super::{ContentError, Snapshot, answer, checked, git_command, succeeded};
use crate::process::{CancellationToken, CommandSpec, ProcessOutput};
use cagents_os::{
    credentials::without_credentials,
    digest::hex,
    fs_safety::{Root, open_beneath},
};
use flate2::bufread::ZlibDecoder;
use std::{
    collections::{HashMap, HashSet},
    ffi::{OsStr, OsString},
    io::{self, ErrorKind, Read},
    os::unix::ffi::OsStrExt,
    path::Path,
};

/// The placeholder `HEAD` file Git writes for a reftable repository, whose
/// real `HEAD` and reflogs live in its reftable tables.
const REFTABLE_HEAD: &[u8] = b"ref: refs/heads/.invalid";

/// A snapshot has each of them as a parent. So many are nobody's lost work,
/// and need a person to look.
const LIMIT: usize = 1000;

/// The commits that go with the worktree whose Git directory is `admin`, as
/// far as neither HEAD, a branch, a tag, the default branch nor a snapshot
/// reaches them. It names the last ones, whose ancestors include the rest.
///
/// A branch that `stays` keeps its own log, and with it what it moved away
/// from. One that goes takes that along.
pub fn abandoned(
    repository: &Path,
    common: &Path,
    admin: &Path,
    stays: bool,
    cancellation: &CancellationToken,
) -> Result<Vec<String>, ContentError> {
    find(repository, common, admin, stays, cancellation).map_err(|reason| {
        if cancellation.is_cancelled() {
            ContentError::Cancelled
        } else {
            ContentError::Abandoned(reason)
        }
    })
}

/// Deletes the snapshot of a removal that failed, which was taken only for
/// abandoned commits, if the log of the worktree at `admin` still names each
/// of them. Otherwise it stays.
pub fn forget(
    repository: &Path,
    admin: &Path,
    snapshot: &Snapshot,
    cancellation: &CancellationToken,
) -> bool {
    let git = |arguments: &[&str]| checked(&git_command(repository).args(arguments), cancellation);
    let Ok(log) = head_log(admin) else {
        return false;
    };
    git(&["rev-parse", &format!("{}^2^@", snapshot.oid)]).is_ok_and(|kept| {
        kept.trim_ascii_end()
            .split(|byte| *byte == b'\n')
            .all(|commit| log.contains(commit))
    }) && git(&["update-ref", "-d", &snapshot.refname, &snapshot.oid]).is_ok()
}

fn find(
    repository: &Path,
    common: &Path,
    admin: &Path,
    stays: bool,
    cancellation: &CancellationToken,
) -> Result<Vec<String>, String> {
    let head = std::fs::read(admin.join("HEAD")).map_err(|error| format!("HEAD: {error}"))?;
    let reftable = head.trim_ascii_end() == REFTABLE_HEAD;
    let mut kept = HashSet::new();
    let commits = if reftable {
        let mut commits = reftable_logged(&admin.join("reftable"), b"HEAD")?;
        if let Some(branch) = reftable_symbolic_head(admin, cancellation)? {
            let log = reftable_logged(&common.join("reftable"), &branch);
            if stays {
                kept = log.unwrap_or_default();
            } else {
                commits.extend(log?);
            }
        }
        commits
    } else {
        let mut commits = logged(&admin.join("logs/HEAD"))?;
        if let Some(branch) = head.trim_ascii_end().strip_prefix(b"ref: ") {
            let log = logged(&common.join("logs").join(OsStr::from_bytes(branch)));
            if stays {
                // Without its log, it keeps none of them.
                kept = log.unwrap_or_default();
            } else {
                commits.extend(log?);
            }
        }
        commits
    };
    let mut revisions = Vec::new();
    for commit in &commits {
        revisions.extend_from_slice(commit);
        revisions.push(b'\n');
    }
    let mut named = revisions.clone();
    let has_orig_head = if reftable {
        answer(
            &git_in(admin).args(["rev-parse", "-q", "--verify", "ORIG_HEAD"]),
            cancellation,
        )
        .map_err(|error| error.to_string())?
        .is_some()
    } else {
        admin.join("ORIG_HEAD").exists()
    };
    if has_orig_head {
        named.extend_from_slice(b"ORIG_HEAD\n");
    }
    for commit in &kept {
        revisions.push(b'^');
        revisions.extend_from_slice(commit);
        revisions.push(b'\n');
    }
    let keeping = crate::repository::RepositoryService::system("git")
        .keeping_revisions(repository, cancellation)
        .map_err(|error| error.to_string())?;
    let mut directory = OsString::from("--git-dir=");
    directory.push(admin);
    let last = |commit_graph: bool| {
        let command = git_command(admin)
            .args([
                OsString::from("-c"),
                format!("core.commitGraph={commit_graph}").into(),
                directory.clone(),
            ])
            .args([
                "rev-list",
                "--parents",
                // One that Git already dropped can't be kept any more. Nor
                // need there be an ORIG_HEAD, or a commit on HEAD.
                "--ignore-missing",
                "--stdin",
                "ORIG_HEAD",
                "--not",
                "HEAD",
            ])
            .args(keeping.clone())
            .stdin(revisions.clone())
            .env("LC_ALL", "C");
        let output = succeeded(&command, cancellation).map_err(|error| error.to_string())?;
        if let Some(complaint) = complaint(&output, |line| !is_dead_alternate(line)) {
            return Err(complaint);
        }
        Ok(last_of(&String::from_utf8_lossy(&output.stdout)))
    };
    let commits = match last(true) {
        Ok(none) if none.is_empty() => none,
        // The commit graph also lists commits that Git no longer has.
        _ => last(false)?,
    };
    let looked_up = git_command(admin)
        .args([directory.as_os_str(), OsStr::new("cat-file")])
        .arg("--batch-check")
        .stdin(named)
        .env("LC_ALL", "C");
    let found = succeeded(&looked_up, cancellation).map_err(|error| error.to_string())?;
    if found
        .stdout
        .split(|byte| *byte == b'\n')
        .any(|line| line.ends_with(b" missing"))
    {
        // What is missing may be where Git could not look.
        if let Some(complaint) = complaint(&found, |_| true) {
            return Err(complaint);
        }
        match ensure_packs_open(repository, common, cancellation) {
            // A repack replaces packs while they are read.
            Err(error) if error.kind() == ErrorKind::NotFound => {
                ensure_packs_open(repository, common, cancellation)
            }
            opened => opened,
        }
        .map_err(|error| error.to_string())?;
    }
    if commits.len() > LIMIT {
        return Err(format!(
            "there are {}, more than the {LIMIT} a snapshot keeps",
            commits.len()
        ));
    }
    Ok(commits)
}

/// What Git says it had to do without, though it answered, if that `matters`.
fn complaint(output: &ProcessOutput, matters: impl Fn(&str) -> bool) -> Option<String> {
    String::from_utf8_lossy(&output.stderr)
        .lines()
        .find(|line| line.starts_with("error: ") && matters(line))
        .map(without_credentials)
}

/// Whether Git complains only that a repository this one borrows objects from
/// is gone. That matters once an object is missing.
fn is_dead_alternate(complaint: &str) -> bool {
    complaint.starts_with("error: unable to normalize alternate object path: ")
        || (complaint.starts_with("error: object directory ")
            && complaint.ends_with(" does not exist; check .git/objects/info/alternates"))
}

/// Git says nothing about a pack it can't open, and takes what is in there for
/// gone.
fn ensure_packs_open(
    repository: &Path,
    common: &Path,
    cancellation: &CancellationToken,
) -> io::Result<()> {
    let counted = checked(
        &git_command(repository).args(["count-objects", "-v"]),
        cancellation,
    )
    .map_err(io::Error::other)?;
    let borrowed = counted
        .split(|byte| *byte == b'\n')
        .filter_map(|line| line.strip_prefix(b"alternate: "))
        .map(|path| Path::new(OsStr::from_bytes(path)).to_owned());
    for objects in std::iter::once(common.join("objects")).chain(borrowed) {
        let failed = |path: &Path, error: io::Error| {
            io::Error::new(error.kind(), format!("{}: {error}", path.display()))
        };
        // Git quotes an unusual path, which then isn't found here.
        std::fs::metadata(&objects).map_err(|error| failed(&objects, error))?;
        let packs = objects.join("pack");
        let entries = match std::fs::read_dir(&packs) {
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            entries => entries.map_err(|error| failed(&packs, error))?,
        };
        for entry in entries {
            let path = entry.map_err(|error| failed(&packs, error))?.path();
            if path
                .extension()
                .is_some_and(|kind| kind == "idx" || kind == "pack")
            {
                for half in ["idx", "pack"].map(|kind| path.with_extension(kind)) {
                    std::fs::File::open(&half).map_err(|error| failed(&half, error))?;
                }
            }
        }
    }
    Ok(())
}

/// Those of the commits `listed` with their parents that are nobody's parent.
fn last_of(listed: &str) -> Vec<String> {
    let mut commits = Vec::new();
    let mut parents = HashSet::new();
    for line in listed.lines() {
        let mut ids = line.split(' ');
        commits.extend(ids.next());
        parents.extend(ids);
    }
    commits.retain(|commit| !parents.contains(commit));
    commits.into_iter().map(str::to_owned).collect()
}

/// The commits that the worktree whose Git directory is `admin` was at, by its
/// own log.
pub fn been_at(admin: &Path) -> Result<HashSet<Vec<u8>>, String> {
    head_log(admin)
}

fn head_log(admin: &Path) -> Result<HashSet<Vec<u8>>, String> {
    if std::fs::read(admin.join("HEAD")).is_ok_and(|head| head.trim_ascii_end() == REFTABLE_HEAD) {
        reftable_logged(&admin.join("reftable"), b"HEAD")
    } else {
        logged(&admin.join("logs/HEAD"))
    }
}

fn git_in(admin: &Path) -> CommandSpec {
    let mut directory = OsString::from("--git-dir=");
    directory.push(admin);
    git_command(admin).arg(directory)
}

fn reftable_symbolic_head(
    admin: &Path,
    cancellation: &CancellationToken,
) -> Result<Option<Vec<u8>>, String> {
    let command = git_in(admin).args(["symbolic-ref", "-q", "HEAD"]);
    let Some(output) = answer(&command, cancellation).map_err(|error| error.to_string())? else {
        return Ok(None);
    };
    Ok(Some(output.trim_ascii_end().to_vec()))
}

/// Every commit (`old_oid` and `new_oid`) that live reftable reflog entries
/// for `target_ref` name, read directly from `reftable/tables.list` and its
/// `.ref` log blocks without resolving Git objects.
fn reftable_logged(reftable_dir: &Path, target_ref: &[u8]) -> Result<HashSet<Vec<u8>>, String> {
    match read_reftable_stack(reftable_dir, target_ref) {
        // Concurrent auto-compaction can replace a `.ref` table between
        // reading `tables.list` and opening the table; retry once.
        Err(ReftableError::Compacted) => {
            read_reftable_stack(reftable_dir, target_ref).map_err(ReftableError::into_message)
        }
        result => result.map_err(ReftableError::into_message),
    }
}

enum ReftableError {
    Compacted,
    Message(String),
}

impl ReftableError {
    fn into_message(self) -> String {
        match self {
            Self::Compacted => "a reftable table disappeared during compaction".into(),
            Self::Message(message) => message,
        }
    }
}

fn read_reftable_stack(
    reftable_dir: &Path,
    target_ref: &[u8],
) -> Result<HashSet<Vec<u8>>, ReftableError> {
    let root = match Root::open(reftable_dir) {
        Ok(root) => root,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(HashSet::new()),
        Err(error) => {
            return Err(ReftableError::Message(format!(
                "{}: {error}",
                reftable_dir.display()
            )));
        }
    };
    let list_path = reftable_dir.join("tables.list");
    let mut list_file = match open_beneath(&root, Path::new("tables.list")) {
        Ok(file) => file,
        Err(error) if error.is_not_found() => return Ok(HashSet::new()),
        Err(error) => {
            return Err(ReftableError::Message(format!(
                "{}: {error}",
                list_path.display()
            )));
        }
    };
    let mut list = Vec::new();
    list_file
        .read_to_end(&mut list)
        .map_err(|error| ReftableError::Message(format!("{}: {error}", list_path.display())))?;
    // Tables in `tables.list` are ordered oldest to newest; newer log records
    // for the same `(refname, update_index)` shadow older ones, and `0x0`
    // records explicitly delete an earlier log entry.
    let mut entries: HashMap<u64, Option<(Vec<u8>, Vec<u8>)>> = HashMap::new();
    for line in list.split(|byte| *byte == b'\n') {
        let name = line.strip_suffix(b"\r").unwrap_or(line);
        if name.is_empty() {
            continue;
        }
        if name.contains(&b'/') || name == b"." || name == b".." {
            return Err(ReftableError::Message(format!(
                "{}: invalid table name",
                list_path.display()
            )));
        }
        let table_name = OsStr::from_bytes(name);
        let table_path = reftable_dir.join(table_name);
        let mut table_file = match open_beneath(&root, Path::new(table_name)) {
            Ok(file) => file,
            Err(error) if error.is_not_found() => return Err(ReftableError::Compacted),
            Err(error) => {
                return Err(ReftableError::Message(format!(
                    "{}: {error}",
                    table_path.display()
                )));
            }
        };
        let mut data = Vec::new();
        table_file.read_to_end(&mut data).map_err(|error| {
            ReftableError::Message(format!("{}: {error}", table_path.display()))
        })?;
        parse_reftable_log_blocks(&data, target_ref, &mut entries).map_err(|reason| {
            ReftableError::Message(format!("{}: {reason}", table_path.display()))
        })?;
    }
    let mut commits = HashSet::new();
    for (old_oid, new_oid) in entries.into_values().flatten() {
        commits.insert(old_oid);
        commits.insert(new_oid);
    }
    // Stands for the commit before the first one (or a reflog expiry marker).
    commits.retain(|commit| commit.iter().any(|digit| *digit != b'0'));
    Ok(commits)
}

fn parse_reftable_log_blocks(
    data: &[u8],
    target_ref: &[u8],
    entries: &mut HashMap<u64, Option<(Vec<u8>, Vec<u8>)>>,
) -> Result<(), &'static str> {
    if data.len() < 24 || &data[0..4] != b"REFT" {
        return Err("invalid reftable header");
    }
    let (header_len, footer_len, hash_size) = match data[4] {
        1 => (24usize, 68usize, 20usize),
        2 => {
            if data.len() < 28 {
                return Err("truncated reftable v2 header");
            }
            let hash_size = match &data[24..28] {
                b"sha1" => 20usize,
                b"s256" => 32usize,
                _ => return Err("unsupported reftable hash format"),
            };
            (28usize, 72usize, hash_size)
        }
        _ => return Err("unsupported reftable version"),
    };
    if data.len() < header_len + footer_len {
        return Err("truncated reftable table");
    }
    let body_end = data.len() - footer_len;
    let footer = &data[body_end..];
    if footer[..header_len] != data[..header_len] {
        return Err("mismatched reftable footer");
    }
    let read_u64 = |offset: usize| -> Result<u64, &'static str> {
        let slice: [u8; 8] = footer
            .get(offset..offset + 8)
            .and_then(|bytes| bytes.try_into().ok())
            .ok_or("truncated reftable footer")?;
        Ok(u64::from_be_bytes(slice))
    };
    let log_pos = read_u64(header_len + 24)?;
    let log_index_pos = read_u64(header_len + 32)?;
    let mut pos = if log_pos != 0 {
        usize::try_from(log_pos).map_err(|_| "reftable log offset overflow")?
    } else if body_end > header_len && data[header_len] == b'g' {
        // A log-only table (such as one written by `git reflog expire`) leaves
        // `log_pos == 0` and begins its first `'g'` block immediately after the
        // file header.
        header_len
    } else {
        return Ok(());
    };
    let end = if log_index_pos != 0 {
        usize::try_from(log_index_pos).map_err(|_| "reftable log index offset overflow")?
    } else {
        body_end
    };
    if pos < header_len || end < pos || end > body_end {
        return Err("invalid reftable log section bounds");
    }
    while pos < end {
        if pos + 4 > end {
            return Err("truncated reftable log block header");
        }
        if data[pos] != b'g' {
            return Err("unexpected block type in reftable log section");
        }
        let block_len = ((data[pos + 1] as usize) << 16)
            | ((data[pos + 2] as usize) << 8)
            | (data[pos + 3] as usize);
        let header_overhead = if pos == header_len { header_len + 4 } else { 4 };
        if block_len < header_overhead + 2 {
            return Err("invalid reftable log block length");
        }
        let expected_uncompressed = block_len - header_overhead;
        let mut decoder = ZlibDecoder::new(&data[pos + 4..end]);
        let mut block = Vec::with_capacity(expected_uncompressed);
        decoder
            .by_ref()
            .take((expected_uncompressed + 1) as u64)
            .read_to_end(&mut block)
            .map_err(|_| "corrupt reftable log block")?;
        if block.len() != expected_uncompressed {
            return Err("reftable log block size mismatch");
        }
        let consumed = usize::try_from(decoder.total_in())
            .map_err(|_| "reftable log block offset overflow")?;
        if consumed == 0 || pos + 4 + consumed > end {
            return Err("invalid reftable compressed log block length");
        }
        parse_reftable_log_block(&block, hash_size, target_ref, entries)?;
        pos += 4 + consumed;
    }
    Ok(())
}

fn parse_reftable_log_block(
    block: &[u8],
    hash_size: usize,
    target_ref: &[u8],
    entries: &mut HashMap<u64, Option<(Vec<u8>, Vec<u8>)>>,
) -> Result<(), &'static str> {
    if block.len() < 2 {
        return Err("truncated reftable log block trailer");
    }
    let restart_count =
        u16::from_be_bytes([block[block.len() - 2], block[block.len() - 1]]) as usize;
    let trailer_len = restart_count
        .checked_mul(3)
        .and_then(|bytes| bytes.checked_add(2))
        .ok_or("reftable restart table overflow")?;
    if trailer_len > block.len() {
        return Err("invalid reftable restart table");
    }
    let records_end = block.len() - trailer_len;
    let mut cursor = 0usize;
    let mut last_key = Vec::new();
    while cursor < records_end {
        let prefix_len = read_varint_usize(block, &mut cursor, records_end)?;
        let suffix_and_type = read_varint(block, &mut cursor, records_end)?;
        let suffix_len =
            usize::try_from(suffix_and_type >> 3).map_err(|_| "reftable key length overflow")?;
        let value_type = (suffix_and_type & 0x7) as u8;
        if prefix_len > last_key.len() || cursor.saturating_add(suffix_len) > records_end {
            return Err("truncated reftable log key");
        }
        last_key.truncate(prefix_len);
        last_key.extend_from_slice(&block[cursor..cursor + suffix_len]);
        cursor += suffix_len;
        if last_key.len() < 9 {
            return Err("truncated reftable log key index");
        }
        let nul = last_key.len() - 9;
        if last_key[nul] != 0 {
            return Err("malformed reftable log key");
        }
        let refname = &last_key[..nul];
        let inverted: [u8; 8] = last_key[nul + 1..]
            .try_into()
            .map_err(|_| "malformed reftable log update index")?;
        let update_index = u64::MAX - u64::from_be_bytes(inverted);
        match value_type {
            0 => {
                if refname == target_ref {
                    entries.insert(update_index, None);
                }
            }
            1 => {
                let oids_len = hash_size
                    .checked_mul(2)
                    .ok_or("reftable hash size overflow")?;
                if cursor.saturating_add(oids_len) > records_end {
                    return Err("truncated reftable log oids");
                }
                let old_bytes = &block[cursor..cursor + hash_size];
                let new_bytes = &block[cursor + hash_size..cursor + oids_len];
                cursor += oids_len;
                skip_varint_bytes(block, &mut cursor, records_end)?;
                skip_varint_bytes(block, &mut cursor, records_end)?;
                let _time = read_varint(block, &mut cursor, records_end)?;
                if cursor.saturating_add(2) > records_end {
                    return Err("truncated reftable log timezone");
                }
                cursor += 2;
                skip_varint_bytes(block, &mut cursor, records_end)?;
                if refname == target_ref {
                    entries.insert(
                        update_index,
                        Some((hex(old_bytes).into_bytes(), hex(new_bytes).into_bytes())),
                    );
                }
            }
            _ => return Err("unknown reftable log record type"),
        }
    }
    Ok(())
}

fn read_varint(bytes: &[u8], cursor: &mut usize, limit: usize) -> Result<u64, &'static str> {
    if *cursor >= limit {
        return Err("truncated reftable varint");
    }
    let mut byte = bytes[*cursor];
    *cursor += 1;
    let mut value = u64::from(byte & 0x7f);
    while byte & 0x80 != 0 {
        if *cursor >= limit {
            return Err("truncated reftable varint");
        }
        byte = bytes[*cursor];
        *cursor += 1;
        value = value.checked_add(1).ok_or("reftable varint overflow")?;
        if value > (u64::MAX >> 7) {
            return Err("reftable varint overflow");
        }
        value = (value << 7) | u64::from(byte & 0x7f);
    }
    Ok(value)
}

fn read_varint_usize(
    bytes: &[u8],
    cursor: &mut usize,
    limit: usize,
) -> Result<usize, &'static str> {
    usize::try_from(read_varint(bytes, cursor, limit)?).map_err(|_| "reftable length overflow")
}

fn skip_varint_bytes(bytes: &[u8], cursor: &mut usize, limit: usize) -> Result<(), &'static str> {
    let length = read_varint_usize(bytes, cursor, limit)?;
    if cursor.saturating_add(length) > limit {
        return Err("truncated reftable log field");
    }
    *cursor += length;
    Ok(())
}

/// Every commit a ref's `log` names, or none without one.
fn logged(log: &Path) -> Result<HashSet<Vec<u8>>, String> {
    let failed = |reason: &dyn std::fmt::Display| format!("{}: {reason}", log.display());
    let lines = match std::fs::read(log) {
        Ok(lines) => lines,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(HashSet::new()),
        Err(error) => return Err(failed(&error)),
    };
    let mut commits = HashSet::new();
    for line in lines.split_inclusive(|byte| *byte == b'\n') {
        // A crash can leave zeros at the end, where a later line follows them,
        // or cut the last line short.
        let zeros = line.iter().take_while(|byte| **byte == 0).count();
        let line = &line[zeros..];
        let Some(whole) = line.strip_suffix(b"\n") else {
            commits.extend(ids(line).into_iter().flatten().map(<[u8]>::to_vec));
            continue;
        };
        if !whole.is_empty() {
            let ids = ids(whole).ok_or_else(|| failed(&"a line of it is damaged"))?;
            commits.extend(ids.map(<[u8]>::to_vec));
        }
    }
    // Stands for the commit before the first one.
    commits.retain(|commit| commit.iter().any(|digit| *digit != b'0'));
    Ok(commits)
}

/// The commits that a log's line, "<old> <new> <who> <when>\t<why>", names.
fn ids(line: &[u8]) -> Option<[&[u8]; 2]> {
    let mut ids = line.split(|byte| *byte == b' ');
    let mut id = || {
        ids.next()
            .filter(|id| matches!(id.len(), 40 | 64) && id.iter().all(u8::is_ascii_hexdigit))
    };
    Some([id()?, id()?])
}
