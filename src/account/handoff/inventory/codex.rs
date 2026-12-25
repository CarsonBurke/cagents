use crate::{agent::Provider, secure_file};
use rusqlite::{Connection, OpenFlags, OptionalExtension, config::DbConfig};
use serde::Deserialize;
use std::{
    fs, io,
    io::{BufRead as _, BufReader},
    path::{Path, PathBuf},
    time::Duration,
};
use uuid::Uuid;

use super::super::{open_transcript, require_regular};

const COMPRESSED: &str = ".zst";
const STATE_DB: &str = "state_5.sqlite";
const METADATA_LIMIT: u64 = 1024 * 1024;

// Codex appends an underscore and the immutable rollout ID on revert.
pub(in crate::account::handoff) fn identity(path: &Path) -> Option<(Uuid, bool)> {
    let plain = plain_sibling(path);
    let stem = plain.file_stem()?.to_str()?.strip_prefix("rollout-")?;
    if plain.extension()? != "jsonl" {
        return None;
    }
    if let Some(timestamp) = stem.get(..19)
        && let Some((thread, rollout)) = stem
            .get(19..)
            .and_then(|ids| ids.strip_prefix('-'))
            .and_then(|ids| ids.split_once('_'))
        && thread.len() == 36
        && rollout.len() == 36
        && let Ok(thread) = Uuid::parse_str(thread)
        && Uuid::parse_str(rollout).is_ok()
        && jiff::civil::DateTime::strptime("%Y-%m-%dT%H-%M-%S", timestamp).is_ok()
    {
        return Some((thread, true));
    }
    let id = Provider::Codex.session_file_id(&plain)?;
    Some((Uuid::parse_str(&id).ok()?, false))
}

pub(in crate::account::handoff) fn plain_sibling(path: &Path) -> PathBuf {
    match path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_suffix(COMPRESSED))
    {
        Some(name) => path.with_file_name(name),
        None => path.to_owned(),
    }
}

#[derive(Deserialize)]
pub(in crate::account::handoff) struct SessionMeta {
    id: Uuid,
    pub(in crate::account::handoff) history_mode: Option<HistoryMode>,
    /// Where in another rollout this one goes on from.
    pub(in crate::account::handoff) history_base: Option<serde_json::Value>,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(in crate::account::handoff) enum HistoryMode {
    Legacy,
    Paginated,
}

pub(super) fn check_metadata(path: &Path, id: Uuid) -> Result<(), String> {
    if metadata(path, id)?.history_base.is_some() {
        return Err("The rollout depends on history in another rollout.".into());
    }
    Ok(())
}

/// What the rollout at `path` says of itself, which is thread `id`'s.
pub(in crate::account::handoff) fn metadata(path: &Path, id: Uuid) -> Result<SessionMeta, String> {
    let file = open_transcript(path).map_err(|error| error.to_string())?;
    require_regular(&file).map_err(|error| error.to_string())?;
    if path.extension().is_some_and(|ext| ext == "zst") {
        read_metadata(decoder(file).map_err(|error| error.to_string())?, id)
    } else {
        read_metadata(file, id)
    }
}

fn decoder<R: io::Read>(file: R) -> io::Result<impl io::Read> {
    let mut decoder = zstd::Decoder::new(file)?;
    decoder.window_log_max(27)?;
    Ok(decoder)
}

/// Reads a compressed rollout from its start.
pub(super) fn decoded(file: &fs::File) -> io::Result<Box<dyn io::Read + '_>> {
    Ok(Box::new(decoder(file)?))
}

fn read_metadata(reader: impl io::Read, id: Uuid) -> Result<SessionMeta, String> {
    #[derive(Deserialize)]
    #[serde(tag = "type", content = "payload", rename_all = "snake_case")]
    enum Record {
        SessionMeta(SessionMeta),
    }

    let mut reader = BufReader::new(reader.take(METADATA_LIMIT));
    let mut line = String::new();
    loop {
        let length = reader
            .read_line(&mut line)
            .map_err(|error| error.to_string())?;
        if length == 0 || !line.ends_with('\n') {
            return Err("The rollout is missing bounded session metadata.".into());
        }
        if !line.trim().is_empty() {
            break;
        }
        line.clear();
    }
    let Record::SessionMeta(meta) = serde_json::from_str(&line)
        .map_err(|_| "The rollout starts with unsupported session metadata.")?;
    if meta.id != id {
        return Err("The rollout belongs to a different thread.".into());
    }
    Ok(meta)
}

pub(super) fn index(home: &Path) -> Result<Option<Connection>, String> {
    let result = (|| {
        check_index_location(home)?;
        let path = home.join(STATE_DB);
        if !regular_file(&path)? {
            return Ok(None);
        }
        for suffix in ["-wal", "-shm", "-journal"] {
            regular_file(&home.join(format!("{STATE_DB}{suffix}")))?;
        }
        let db = Connection::open_with_flags(
            secure_file::sqlite_path(&path),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(|error| error.to_string())?;
        db.set_db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false)
            .and_then(|_| db.busy_timeout(Duration::from_millis(500)))
            .map_err(|error| error.to_string())?;
        Ok(Some(db))
    })();
    result.map_err(|error: String| {
        format!(
            "Could not inspect the Codex thread index in {}. {error}",
            home.display()
        )
    })
}

fn regular_file(path: &Path) -> Result<bool, String> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Ok(metadata) if metadata.is_file() => Ok(true),
        Ok(_) => Err(format!("{} is not a regular file.", path.display())),
        Err(error) => Err(error.to_string()),
    }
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

pub(super) fn check_pointer(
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
