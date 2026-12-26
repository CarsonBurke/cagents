//! The fields of a Linux `/proc/<pid>/stat` record, which also describe
//! fixture processes on other systems.

use std::{fs, io, path::Path};

/// A process's group and kernel start time.
pub fn process_identity(stat: &[u8]) -> Option<(i32, u64)> {
    let mut fields = process_stat_fields(stat)?;
    let group = fields.nth(2)?.parse().ok()?;
    Some((group, fields.nth(16)?.parse().ok()?))
}

/// The fields after the command name, starting with the state.
pub fn process_stat_fields(stat: &[u8]) -> Option<std::str::SplitAsciiWhitespace<'_>> {
    // The command name can contain arbitrary bytes, spaces and parentheses
    // included. The fields after it contain the process identity.
    let name_end = stat.iter().rposition(|&byte| byte == b')')?;
    Some(
        std::str::from_utf8(&stat[name_end + 1..])
            .ok()?
            .split_ascii_whitespace(),
    )
}

/// A file of `/proc` that names a process, such as its `status` or `comm`.
///
/// Linux cuts that name at 15 bytes, which can split a character, so such a
/// file isn't always UTF-8. What isn't reads as U+FFFD: every other field is
/// intact, and the name equals none written in valid characters.
///
/// # Errors
///
/// Returns the underlying error when the file cannot be read.
pub fn read_lossy(file: impl AsRef<Path>) -> io::Result<String> {
    Ok(String::from_utf8_lossy(&fs::read(file)?).into_owned())
}

/// The parent of the process whose `/proc` directory is `process`.
pub fn parent_of(process: &Path) -> io::Result<u32> {
    let stat = fs::read(process.join("stat"))?;
    process_stat_fields(&stat)
        .and_then(|mut fields| fields.nth(1)?.parse().ok())
        .ok_or_else(|| io::Error::other("malformed stat"))
}
