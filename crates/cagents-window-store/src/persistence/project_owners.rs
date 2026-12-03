//! Saved project ownership read from window databases.

use super::*;
use crate::project_sessions::ProjectSessionOwnership;

pub fn add_saved_owners(
    ownership: &mut ProjectSessionOwnership,
    repository: &Path,
    paths: std::io::Result<Vec<PathBuf>>,
    mut was_removed: impl FnMut(ChannelId) -> std::result::Result<bool, String>,
) -> std::result::Result<(), String> {
    let paths = paths.map_err(|error| {
        format!("Could not locate other windows before closing sessions: {error}")
    })?;
    for path in paths {
        if ownership.local_database.as_ref() == Some(&path) {
            continue;
        }
        match std::fs::symlink_metadata(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(format!(
                    "Could not inspect ownership in {}: {error}",
                    path.display()
                ));
            }
            Ok(_) => {}
        }
        let mut owners = read_project_session_owners(&path).map_err(|error| {
            format!("Could not verify ownership in {}: {error}", path.display())
        })?;
        for (_, owner) in &mut owners {
            if let SavedSessionOwner::UnpublishedChannel {
                id,
                repository: path,
            } = owner
                && path == repository
                && was_removed(*id)?
            {
                // The registry committed creation before this close, but the
                // saved flag can still be from before the creation reply.
                *owner = SavedSessionOwner::Project(path.clone());
            }
        }
        ownership.extend_saved(owners, repository);
    }
    Ok(())
}

/// Read one consistent snapshot without migrating or writing another window's
/// database. Only open cards with explicit navigation ownership contribute.
pub fn read_project_session_owners(path: &Path) -> Result<Vec<(TerminalId, SavedSessionOwner)>> {
    let mut connection = Connection::open_with_flags(
        crate::secure_file::sqlite_path(path),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    connection.busy_timeout(DEFAULT_BUSY_TIMEOUT)?;
    let transaction = connection.transaction()?;
    let mut projects = HashMap::<ProjectId, PathBuf>::new();
    let mut statement = transaction.prepare("SELECT project_id, repository_json FROM projects")?;
    for row in statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })? {
        let (id, path) = row?;
        projects.insert(
            parse_id("project", &id)?,
            from_json("project repository", &path)?,
        );
    }
    let mut statement =
        transaction.prepare("SELECT workspace_id FROM workspaces WHERE workspace_id != ?1")?;
    let ids = statement
        .query_map([TRANSCRIPT_ARCHIVE_WORKSPACE], |row| {
            row.get::<_, String>(0)
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut owners = Vec::new();
    for id in ids {
        let Some(manifest) =
            load_workspace_manifest_connection(&transaction, parse_id("workspace", &id)?)?
        else {
            continue;
        };
        if !manifest.existence.is_open() {
            continue;
        }
        // Keep conflicting saved memberships visible. UI restore normalizes
        // them, but removal must retain every foreign ownership claim.
        let channels: Vec<ProjectChannel> = metadata(
            &transaction,
            &format!("workspace:{id}:navigation:{CHANNELS_FIELD}"),
        )?
        .map(|value| from_json("workspace channels", &value))
        .transpose()?
        .unwrap_or_default();
        for card in manifest.cards.iter().filter(|card| {
            card.existence.is_open()
                && matches!(
                    card.kind,
                    PersistedCardKind::Terminal | PersistedCardKind::Chat
                )
        }) {
            let mut card_owners = Vec::new();
            for channel in channels
                .iter()
                .filter(|channel| channel.cards.contains(&card.id))
            {
                let repository = projects.get(&channel.project_id).ok_or_else(|| {
                    invalid_state!(
                        "channel {} refers to missing project {}",
                        channel.id,
                        channel.project_id
                    )
                })?;
                card_owners.push(if channel.shared {
                    SavedSessionOwner::Project(repository.clone())
                } else {
                    SavedSessionOwner::UnpublishedChannel {
                        id: channel.id,
                        repository: repository.clone(),
                    }
                });
            }
            if card_owners.is_empty()
                && let Some(directory) = manifest.card_scopes.get(&card.id)
            {
                card_owners.push(SavedSessionOwner::Directory(directory.clone()));
            }
            if card_owners.is_empty() {
                continue;
            }
            // Identity-only reads keep unopened older window schemas readable
            // when terminal recipes gain new fields in a later migration.
            let ids = match card.kind {
                PersistedCardKind::Terminal => {
                    let id: String = transaction.query_row(
                        "SELECT terminal_id FROM terminal_recipes WHERE card_id = ?1",
                        [card.id.to_string()],
                        |row| row.get(0),
                    )?;
                    vec![parse_id("terminal", &id)?]
                }
                PersistedCardKind::Chat => {
                    #[derive(serde::Deserialize)]
                    struct Identity {
                        id: TerminalId,
                    }
                    #[derive(serde::Deserialize)]
                    struct ChatIdentity {
                        id: TerminalId,
                        terminal: Option<Identity>,
                    }
                    let content: String = transaction.query_row(
                        "SELECT content_json FROM cards WHERE card_id = ?1",
                        [card.id.to_string()],
                        |row| row.get(0),
                    )?;
                    let chat: ChatIdentity = from_json("chat ownership", &content)?;
                    let mut ids = vec![chat.id];
                    if let Some(terminal) = chat.terminal {
                        ids.push(terminal.id);
                    }
                    ids
                }
                _ => unreachable!("only terminal and chat summaries were selected"),
            };
            for id in ids {
                owners.extend(card_owners.iter().cloned().map(|owner| (id, owner)));
            }
        }
    }
    Ok(owners)
}
