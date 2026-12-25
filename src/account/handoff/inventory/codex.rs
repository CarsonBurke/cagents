use crate::agent::codex::{rollout_ids, thread_index};
use rusqlite::{Connection, OptionalExtension};
use serde::Deserialize;
use std::{
    fs, io,
    io::{BufRead as _, BufReader},
    path::{Path, PathBuf},
};
use uuid::Uuid;

use super::super::{open_transcript, require_regular};

const COMPRESSED: &str = ".zst";
const METADATA_LIMIT: u64 = 1024 * 1024;

// Codex appends an underscore and the immutable rollout ID on revert.
pub(super) fn identity(path: &Path) -> Option<(Uuid, bool)> {
    let plain = plain_sibling(path);
    if plain.extension()? != "jsonl" {
        return None;
    }
    let (thread, rollout) = rollout_ids(plain.file_stem()?.to_str()?)?;
    Some((Uuid::parse_str(thread).ok()?, rollout.is_some()))
}

pub(super) fn plain_sibling(path: &Path) -> PathBuf {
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
struct SessionMeta {
    id: Uuid,
    #[serde(rename = "history_mode")]
    _history_mode: Option<HistoryMode>,
    history_base: Option<serde::de::IgnoredAny>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum HistoryMode {
    Legacy,
    Paginated,
}

pub(super) fn check_metadata(path: &Path, id: Uuid) -> Result<(), String> {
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

fn read_metadata(reader: impl io::Read, id: Uuid) -> Result<(), String> {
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
    if meta.history_base.is_some() {
        return Err("The rollout depends on history in another rollout.".into());
    }
    Ok(())
}

pub(super) fn index(home: &Path) -> Result<Option<Connection>, String> {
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
