//! The accounts. They are a file of text with the settings, not a database, and
//! its [number](Store::try_out) only changes when a version saves it.
//!
//! The copy in DIR is there if the version that made it could read the
//! original, and is then as that version saves it. It lies in `DIR/data`, since
//! a [start](super) on the copies has its settings there too.

use std::{fs, io, path::Path};

use tempfile::TempDir;

use super::{DATA, Marker, Refusal, no_place, passes, unreadable};
use crate::{account::registry::Store, secure_file};

const FILE: &str = "accounts.toml";

/// Has this version save a copy of the accounts in `config`.
pub(super) fn try_out(config: &Path, directory: &Path) -> Result<(), Refusal> {
    match copy(config, &directory.join(DATA))? {
        Ok(()) => Ok(()),
        // Only the installed version can tell whether it does.
        Err(error) => {
            eprintln!("cagentsd: {}", blamed("open", &error).reason);
            Ok(())
        }
    }
}

/// Has this version save the copy another one left in `directory`.
pub(super) fn try_back(config: &Path, directory: &Path) -> Result<(), Refusal> {
    let copies = directory.join(DATA);
    let left = copies.join(FILE).try_exists().map_err(unreadable)?;
    let error = if left {
        match save(&copies)? {
            Ok(()) => return Ok(()),
            Err(error) => Some(error),
        }
    } else {
        None
    };
    // What this version can't use anyway isn't lost by the update.
    let own = TempDir::with_prefix_in("own-", directory).map_err(no_place)?;
    if copy(config, own.path())?.is_err() {
        return Ok(());
    }
    Err(match error {
        Some(error) => blamed("go on with", &error),
        None => Refusal::lasting(format!(
            "cagents {} can't open your accounts, which cagents {} can.",
            Marker::read(directory)?.version,
            crate::version()
        )),
    })
}

/// Copies the accounts in `config` to `copies` for this version to save, and
/// deletes the copy if it can't.
fn copy(config: &Path, copies: &Path) -> Result<io::Result<()>, Refusal> {
    let copy = copies.join(FILE);
    secure_file::prepare_private_directory(copies).map_err(no_place)?;
    // Whoever saves them replaces the file, so it is always whole.
    match fs::read(config.join(FILE)) {
        Ok(saved) => {
            secure_file::replace_private_file(&copy, &saved).map_err(no_place)?;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) if passes(&error.to_string()) => return Err(unreadable(error)),
        // No version reads them.
        Err(error) => return Ok(Err(error)),
    }
    let saved = save(copies)?;
    if saved.is_err() {
        fs::remove_file(&copy).map_err(no_place)?;
    }
    Ok(saved)
}

/// Whether this version can use the accounts in `copies`, unless this computer
/// is in the way.
fn save(copies: &Path) -> Result<io::Result<()>, Refusal> {
    match Store::at(copies).try_out() {
        Err(error) if error.raw_os_error().is_some() => Err(unreadable(error)),
        saved => Ok(saved),
    }
}

/// The error itself would show the lines it is about.
fn blamed(cant: &str, error: &io::Error) -> Refusal {
    let why = if error.kind() == io::ErrorKind::Unsupported {
        "a later version saved them"
    } else {
        "it can't read them"
    };
    Refusal::lasting(format!(
        "cagents {} can't {cant} your accounts: {why}",
        crate::version()
    ))
}
