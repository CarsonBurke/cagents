use crate::agent::codex::{RolloutHead, rollout_ids, thread_index};
use rusqlite::{Connection, OptionalExtension};
use std::{
    fs, io,
    path::{Path, PathBuf},
};
use uuid::Uuid;

use super::super::{open_transcript, require_regular};

const COMPRESSED: &str = ".zst";
const METADATA_LIMIT: u64 = 1024 * 1024;

// Codex appends an underscore and the immutable rollout ID on revert.
pub(in crate::handoff) fn identity(path: &Path) -> Option<(Uuid, bool)> {
    let plain = plain_sibling(path);
    if plain.extension()? != "jsonl" {
        return None;
    }
    let (thread, rollout) = rollout_ids(plain.file_stem()?.to_str()?)?;
    Some((Uuid::parse_str(thread).ok()?, rollout.is_some()))
}

pub(in crate::handoff) fn plain_sibling(path: &Path) -> PathBuf {
    match path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_suffix(COMPRESSED))
    {
        Some(name) => path.with_file_name(name),
        None => path.to_owned(),
    }
}

pub(super) fn check_metadata(path: &Path, id: Uuid) -> Result<(), String> {
    let metadata = metadata(path, id).map_err(|error| error.to_string())?;
    if metadata.history_base.is_some() {
        return Err("The rollout depends on history in another rollout.".into());
    }
    Ok(())
}

/// What the rollout at `path` says of itself, which is thread `id`'s.
pub(in crate::handoff) fn metadata(path: &Path, id: Uuid) -> io::Result<RolloutHead> {
    let file = open_transcript(path)?;
    require_regular(&file)?;
    let head = if path.extension().is_some_and(|ext| ext == "zst") {
        RolloutHead::try_read(decoder(file)?)
    } else {
        RolloutHead::try_read(file)
    }?;
    if !matches!(
        head.history_mode.as_deref(),
        None | Some("legacy" | "paginated")
    ) {
        return Err(io::Error::other(
            "The rollout keeps its history in an unsupported way.",
        ));
    }
    let thread = head.id.as_deref();
    if thread.and_then(|thread| Uuid::parse_str(thread).ok()) != Some(id) {
        return Err(io::Error::other(
            "The rollout belongs to a different thread.",
        ));
    }
    Ok(head)
}

fn decoder<R: io::Read>(file: R) -> io::Result<impl io::Read> {
    let mut decoder = zstd::Decoder::new(file)?;
    decoder.window_log_max(27)?;
    Ok(decoder)
}

/// Reads a compressed rollout from its start.
pub(in crate::handoff) fn decoded(file: &fs::File) -> io::Result<Box<dyn io::Read + '_>> {
    Ok(Box::new(decoder(file)?))
}

/// Reads the rollout `file` at `path` from its start, compressed or not.
pub fn history<'a>(path: &Path, file: &'a fs::File) -> io::Result<Box<dyn io::Read + 'a>> {
    if plain_sibling(path) == path {
        Ok(Box::new(file))
    } else {
        decoded(file)
    }
}

/// Every rollout of thread `id` under a Codex home: a compressed one, the ones
/// a revert left and an archived one count as well. A plain one is given alone
/// where its compressed copy lies beside it. Which of several Codex goes on with
/// only its thread index tells, so all are given. There are none where Codex
/// saved nothing of the thread.
pub fn histories(home: &Path, id: &str) -> Result<Vec<PathBuf>, String> {
    use crate::agent::codex::{ROLLOUT_SCAN, find_files, rollout};
    let thread = Uuid::parse_str(id).map_err(|_| "Codex thread ID is not an exact UUID")?;
    let home = match home.canonicalize() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        home => home.map_err(|error| format!("The Codex history is unavailable: {error}"))?,
    };
    let text = thread.to_string();
    let named = |name: &str| {
        name.contains(&text) && identity(Path::new(name)).is_some_and(|(id, _)| id == thread)
    };
    let mut budget = ROLLOUT_SCAN;
    let mut found = Vec::new();
    for (folder, depth) in [("sessions", 4), ("archived_sessions", 1)] {
        if let Err(error) = find_files(&home.join(folder), depth, &named, &mut budget, &mut found) {
            // In a history too large to search, the thread's own days still
            // tell.
            return rollout(&home, id)
                .map(|path| vec![path])
                .map_err(|_| error.to_string());
        }
    }
    let plain: Vec<_> = found
        .iter()
        .filter(|path| plain_sibling(path) == **path)
        .cloned()
        .collect();
    found.retain(|path| plain.contains(path) || !plain.contains(&plain_sibling(path)));
    Ok(found)
}

pub(in crate::handoff) fn index(home: &Path) -> Result<Option<Connection>, String> {
    let result = (|| {
        check_index_location(home)?;
        thread_index(home)
    })();
    result.map_err(|error: String| {
        format!(
            "Could not inspect the Codex thread index in {}. {error}",
            home.display()
        )
    })
}

fn check_index_location(home: &Path) -> Result<(), String> {
    let check = |path: &Path| -> Result<(), String> {
        if path.is_absolute() && path.canonicalize().as_deref().ok() == Some(home) {
            Ok(())
        } else {
            Err("Codex uses a SQLite directory outside this account home.".into())
        }
    };
    if let Some(path) = std::env::var_os("CODEX_SQLITE_HOME").filter(|value| !value.is_empty()) {
        check(Path::new(&path))?;
    }
    for config in [
        home.join("config.toml"),
        PathBuf::from("/etc/codex/config.toml"),
        PathBuf::from("/etc/codex/managed_config.toml"),
        PathBuf::from("/etc/codex/requirements.toml"),
    ] {
        if let Some(path) = configured_index_home(&config)? {
            check(&path)?;
        }
    }
    Ok(())
}

fn configured_index_home(config: &Path) -> Result<Option<PathBuf>, String> {
    let path = match config.canonicalize() {
        Ok(path) => path,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    // Managed homes can share this user-authored configuration.
    let mut file = open_transcript(&path).map_err(|error| error.to_string())?;
    require_regular(&file).map_err(|error| error.to_string())?;
    let bytes = crate::fs_safety::read_bounded(&mut file, METADATA_LIMIT)
        .map_err(|error| error.to_string())?;
    if bytes.len() as u64 > METADATA_LIMIT {
        return Err("Codex configuration is too large to inspect.".into());
    }
    let text =
        std::str::from_utf8(&bytes).map_err(|_| "Codex configuration is not valid UTF-8.")?;
    let options = toml::from_str::<toml::Table>(text).map_err(|_| {
        format!(
            "Codex configuration at {} could not be read.",
            config.display()
        )
    })?;
    options
        .get("sqlite_home")
        .map(|value| {
            value
                .as_str()
                .map(PathBuf::from)
                .ok_or_else(|| "Invalid Codex sqlite_home.".into())
        })
        .transpose()
}

pub(in crate::handoff) fn check_pointer(
    index: Option<&Connection>,
    home: &Path,
    id: Uuid,
    relative: &Path,
) -> Result<(), String> {
    let Some(index) = index else { return Ok(()) };
    let query = || {
        index
            .prepare_cached(
                "SELECT rollout_path, archived, archived_at IS NOT NULL FROM threads WHERE id = ?1",
            )?
            .query_row([id.to_string()], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, bool>(1)?,
                    row.get::<_, bool>(2)?,
                ))
            })
            .optional()
    };
    let Some((indexed, archived, has_archived_at)) = query()
        .map_err(|error| format!("Could not verify the Codex thread index for {id}. {error}"))?
    else {
        return Ok(());
    };
    if plain_sibling(Path::new(&indexed)) != plain_sibling(&home.join(relative))
        || archived != relative.starts_with("archived_sessions")
        || archived != has_archived_at
    {
        return Err(format!(
            "The Codex index selects different history for thread {id} in {}. The transfer cannot preserve that selection.",
            home.display()
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_rollout_of_a_thread_is_found_once() {
        let id = "019c0000-0000-7000-8000-000000000001";
        let other = "019c0000-0000-7000-8000-000000000002";
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().canonicalize().unwrap();
        assert!(histories(&home, id).unwrap().is_empty());
        assert!(histories(&home.join("absent"), id).unwrap().is_empty());
        let file = |folder: &str, name: String| {
            let folder = home.join(folder);
            fs::create_dir_all(&folder).unwrap();
            let path = folder.join(name);
            fs::write(&path, "").unwrap();
            path
        };
        let day = "sessions/2026/01/02";
        let time = "rollout-2026-01-02T00-00-00";
        file(day, format!("{time}-{other}.jsonl"));
        // One that was reverted from this thread's is still the other's.
        file(day, format!("{time}-{other}_{id}.jsonl"));
        let packed = file(day, format!("{time}-{id}.jsonl.zst"));
        assert_eq!(histories(&home, id).unwrap(), [packed]);
        let plain = file(day, format!("{time}-{id}.jsonl"));
        assert_eq!(histories(&home, id).unwrap(), std::slice::from_ref(&plain));
        let reverted = file("sessions/2026/03/04", format!("{time}-{id}_{other}.jsonl"));
        let archived = file("archived_sessions", format!("{time}-{id}.jsonl.zst"));
        let mut found = histories(&home, id).unwrap();
        found.sort();
        let mut all = [plain, reverted, archived];
        all.sort();
        assert_eq!(found, all);
    }

    #[test]
    fn a_history_is_read_as_it_is_stored() {
        let directory = tempfile::tempdir().unwrap();
        for (name, stored) in [
            ("plain.jsonl", b"one\n".to_vec()),
            (
                "packed.jsonl.zst",
                zstd::encode_all(&b"one\n"[..], 0).unwrap(),
            ),
        ] {
            let path = directory.path().join(name);
            fs::write(&path, stored).unwrap();
            let file = fs::File::open(&path).unwrap();
            let mut text = String::new();
            io::Read::read_to_string(&mut history(&path, &file).unwrap(), &mut text).unwrap();
            assert_eq!(text, "one\n");
        }
    }
}
