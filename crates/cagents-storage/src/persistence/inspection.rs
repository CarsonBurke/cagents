//! Read-only inventories of saved pane ownership and update state.

use super::*;

/// The saved chat descriptors that can still refer to stopped update history.
/// Closing a card or its workspace does not remove it from saved conversations.
/// Unlike navigation, deletion must abort when a descriptor cannot be read.
#[cfg(feature = "host")]
pub fn read_saved_chat_ids_with_budget(
    path: &Path,
    budget: &mut MigrationInspectionBudget,
) -> Result<Vec<TerminalId>> {
    #[derive(serde::Deserialize)]
    struct Identity {
        id: TerminalId,
    }

    budget.check_deadline()?;
    let connection = Connection::open_with_flags(
        crate::secure_file::sqlite_path(path),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    connection.busy_timeout(Duration::from_millis(100))?;
    let mut statement = connection.prepare(
        "SELECT CASE WHEN length(CAST(content_json AS BLOB)) <= 4194304 THEN content_json END
         FROM cards WHERE kind_tag = 'chat'",
    )?;
    let mut rows = statement.query([])?;
    let mut ids = Vec::new();
    while let Some(row) = rows.next()? {
        let content = row
            .get_ref(0)?
            .as_bytes()
            .map_err(|error| StoreError::corrupt_row("saved conversation identity", error))?;
        budget.reserve_bytes(content.len() as u64)?;
        // The floor can match a saved descriptor from before the provider
        // confirmed its conversation ID. The allocation ID is enough to keep it.
        ids.push(from_json_bytes::<Identity>("saved conversation identity", content)?.id);
    }
    budget.check_deadline()?;
    Ok(ids)
}

pub fn add_saved_owners(
    ownership: &mut crate::project_sessions::ProjectSessionOwnership,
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

/// One budget spans all source windows. Per-row bounds alone would allow
/// thousands of individually valid descriptors to exhaust updater memory.
#[cfg(any(feature = "host", test))]
pub struct MigrationInspectionBudget {
    remaining_rows: usize,
    remaining_bytes: u64,
    deadline: Instant,
}

#[cfg(any(feature = "host", test))]
impl MigrationInspectionBudget {
    pub fn new(deadline: Instant) -> Self {
        Self {
            remaining_rows: crate::upgrade::handoff::MAX_SESSIONS,
            remaining_bytes: 64 * 1024 * 1024,
            deadline,
        }
    }

    fn check_deadline(&self) -> Result<()> {
        if Instant::now() >= self.deadline {
            return Err(invalid_state!(
                "Saved pane inspection exceeded its bounded budget"
            ));
        }
        Ok(())
    }

    fn reserve_bytes(&mut self, bytes: u64) -> Result<()> {
        self.check_deadline()?;
        if bytes > self.remaining_bytes {
            return Err(invalid_state!(
                "Saved pane inventory exceeds the migration inspection limit"
            ));
        }
        self.remaining_bytes -= bytes;
        Ok(())
    }

    fn reserve(&mut self, bytes: u64) -> Result<()> {
        self.check_deadline()?;
        if self.remaining_rows == 0 || bytes > self.remaining_bytes {
            return Err(invalid_state!(
                "Saved pane inventory exceeds the migration inspection limit"
            ));
        }
        self.remaining_rows -= 1;
        self.remaining_bytes -= bytes;
        Ok(())
    }
}

#[cfg(test)]
pub(super) fn read_open_migration_sessions(path: &Path) -> Result<Vec<(CardId, CardKind)>> {
    read_open_migration_sessions_with_budget(
        path,
        &mut MigrationInspectionBudget::new(Instant::now() + Duration::from_secs(30)),
    )
}

/// Read exact open descriptors without migrating or writing a source database.
/// Refuse unreadable or over-budget rows instead of omitting recovery work.
#[cfg(test)]
pub(super) fn read_open_migration_sessions_with_budget(
    path: &Path,
    budget: &mut MigrationInspectionBudget,
) -> Result<Vec<(CardId, CardKind)>> {
    Ok(read_labeled_migration_sessions_with_budget(path, budget)?
        .into_iter()
        .filter(|pane| !pane.inert)
        .map(|pane| (pane.card, pane.kind))
        .collect())
}

/// The saved presentation and exact descriptor share one read-only snapshot.
#[cfg(any(feature = "host", test))]
pub struct MigrationPane {
    pub card: CardId,
    pub kind: CardKind,
    pub label: crate::update::source_inspection::PaneLabel,
    pub inert: bool,
}

/// Persisted sidebar roots, bounded independently of the saved pane inventory.
/// Ancestor lookup matches components, so `repo-other` is not inside `repo`.
#[cfg(any(feature = "host", test))]
fn migration_project_roots(
    transaction: &Transaction<'_>,
    budget: &mut MigrationInspectionBudget,
) -> Result<BTreeMap<PathBuf, String>> {
    let mut statement = transaction.prepare(
        "SELECT CASE WHEN length(CAST(p.name AS BLOB)) <= 65536 THEN p.name ELSE NULL END,
                CASE WHEN length(CAST(p.repository_json AS BLOB)) <= 65536 THEN p.repository_json ELSE NULL END,
                CASE WHEN length(CAST(p.existence_json AS BLOB)) <= 4096 THEN p.existence_json ELSE NULL END,
                CASE WHEN length(CAST(p.existence_json AS BLOB)) <= 4096 THEN p.existence_json ELSE NULL END,
                1
         FROM projects p
         UNION ALL
         SELECT CASE WHEN length(CAST(p.name AS BLOB)) <= 65536 THEN p.name ELSE NULL END,
                CASE WHEN length(CAST(w.path_json AS BLOB)) <= 65536 THEN w.path_json ELSE NULL END,
                CASE WHEN length(CAST(p.existence_json AS BLOB)) <= 4096 THEN p.existence_json ELSE NULL END,
                CASE WHEN length(CAST(w.existence_json AS BLOB)) <= 4096 THEN w.existence_json ELSE NULL END,
                0
         FROM worktrees w JOIN projects p ON p.project_id = w.project_id",
    )?;
    let mut rows = statement.query([])?;
    let mut roots = BTreeMap::new();
    let mut count = 0;
    while let Some(row) = rows.next()? {
        budget.check_deadline()?;
        count += 1;
        if count > 16 * 1024 {
            return Err(invalid_state!(
                "Saved project roots exceed the migration inspection limit"
            ));
        }
        let name: String = row.get(0)?;
        let path: String = row.get(1)?;
        let project_existence: String = row.get(2)?;
        let root_existence: String = row.get(3)?;
        budget.reserve_bytes(
            (name.len() + path.len() + project_existence.len() + root_existence.len()) as u64,
        )?;
        if !from_json::<Existence>("project existence", &project_existence)?.is_open()
            || !from_json::<Existence>("worktree existence", &root_existence)?.is_open()
        {
            continue;
        }
        let path: PathBuf = from_json("project root", &path)?;
        let repository: bool = row.get(4)?;
        if repository
            && path.file_name().is_some_and(|name| name == ".git")
            && let Some(parent) = path.parent()
        {
            roots.insert(parent.to_owned(), name.clone());
        }
        roots.insert(path, name);
    }
    Ok(roots)
}

#[cfg(any(feature = "host", test))]
pub fn read_labeled_migration_sessions_with_budget(
    path: &Path,
    budget: &mut MigrationInspectionBudget,
) -> Result<Vec<MigrationPane>> {
    // Local presentation markers are not daemon authority. Read them under
    // the same snapshot and budget as their exact saved source descriptors.
    fn retained_metadata<T: serde::de::DeserializeOwned + Default>(
        transaction: &Transaction<'_>,
        workspace: WorkspaceId,
        name: &str,
        budget: &mut MigrationInspectionBudget,
    ) -> Result<T> {
        budget.check_deadline()?;
        let key = format!("workspace:{workspace}:navigation:{name}");
        let bytes: Option<u64> = transaction
            .query_row(
                "SELECT length(CAST(value AS BLOB)) FROM metadata WHERE key = ?1",
                [&key],
                |row| row.get(0),
            )
            .optional()?;
        let Some(bytes) = bytes else {
            return Ok(T::default());
        };
        if bytes > 4 * 1024 * 1024 {
            return Err(invalid_state!(
                "Saved pane admission metadata exceeds the migration inspection limit"
            ));
        }
        if bytes > budget.remaining_bytes {
            return Err(invalid_state!(
                "Saved pane inventory exceeds the migration inspection limit"
            ));
        }
        budget.remaining_bytes -= bytes;
        let value = metadata(transaction, &key)?
            .ok_or_else(|| invalid_state!("Saved pane admission metadata disappeared"))?;
        let value = from_json("saved pane admission metadata", &value)?;
        budget.check_deadline()?;
        Ok(value)
    }

    budget.check_deadline()?;
    let mut connection = Connection::open_with_flags(
        crate::secure_file::sqlite_path(path),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    connection.busy_timeout(Duration::from_millis(100))?;
    let transaction = connection.transaction()?;
    let version: u32 = transaction.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version > CURRENT_SCHEMA_VERSION {
        return Err(StoreError::UnsupportedSchema {
            found: version,
            supported: CURRENT_SCHEMA_VERSION,
        });
    }
    let (origin, listener, predecessor) = terminal_provenance_columns(version);
    let mut statement = transaction.prepare(&format!(
        "SELECT CASE WHEN length(CAST(c.card_id AS BLOB)) <= 128 THEN c.card_id ELSE NULL END, c.kind_tag,
         CASE WHEN length(CAST(c.content_json AS BLOB)) <= 4194304 THEN c.content_json ELSE NULL END,
         CASE WHEN length(CAST(c.existence_json AS BLOB)) <= 4096 THEN c.existence_json ELSE 'null' END,
         CASE WHEN length(CAST(w.existence_json AS BLOB)) <= 4096 THEN w.existence_json ELSE 'null' END,
         CASE WHEN c.kind_tag = 'chat' THEN length(CAST(c.content_json AS BLOB))
         ELSE (SELECT length(CAST(r.terminal_id AS BLOB)) + length(CAST(r.recipe_json AS BLOB))
                    + length(CAST(r.continuity_json AS BLOB)) + coalesce(length(CAST(r.resume_hint AS BLOB)),0)
                    + coalesce(length(CAST({origin} AS BLOB)),0) + coalesce(length(CAST({listener} AS BLOB)),0)
                    + coalesce(length(CAST({predecessor} AS BLOB)),0) + coalesce(length(CAST(t.path_json AS BLOB)),0)
               FROM terminal_recipes r LEFT JOIN transcript_metadata t ON t.terminal_id=r.terminal_id WHERE r.card_id=c.card_id)
         END,
         CASE WHEN length(CAST(w.workspace_id AS BLOB)) <= 128 THEN w.workspace_id ELSE NULL END,
         CASE WHEN length(CAST(c.title AS BLOB)) <= 65536 THEN c.title ELSE NULL END
         FROM cards c JOIN workspaces w ON w.workspace_id = c.workspace_id
         WHERE c.kind_tag IN ('chat', 'terminal') AND c.workspace_id != ?1 ORDER BY c.card_id"
    ))?;
    let mut rows = statement.query([TRANSCRIPT_ARCHIVE_WORKSPACE])?;
    let mut sessions = Vec::new();
    let mut retained =
        HashMap::<WorkspaceId, (HashSet<CardId>, HashMap<CardId, crate::chat::Session>)>::new();
    let mut channel_names = HashMap::<WorkspaceId, Vec<ProjectChannel>>::new();
    let mut project_names = HashMap::<ProjectId, (String, String)>::new();
    let mut card_scopes = HashMap::<WorkspaceId, HashMap<CardId, PathBuf>>::new();
    let mut project_roots = None;
    while let Some(row) = rows.next()? {
        budget.check_deadline()?;
        let existence: String = row.get(3)?;
        let workspace: String = row.get(4)?;
        if !from_json::<Existence>("migration card existence", &existence)?.is_open()
            || !from_json::<Existence>("migration workspace existence", &workspace)?.is_open()
        {
            continue;
        }
        let bytes: u64 = row.get(5)?;
        // Reserve before allocating the descriptor's JSON or normalized fields.
        budget.reserve(bytes)?;
        let card: String = row.get(0)?;
        let kind: String = row.get(1)?;
        let content: Option<String> = row.get(2)?;
        let card = parse_id("migration card", &card)?;
        let session = read_migration_session_at(&transaction, card, &kind, content.as_deref())?;
        let mut inert = false;
        if let CardKind::Chat(source) = &session {
            let workspace: String = row.get(6)?;
            let workspace = parse_id("migration workspace", &workspace)?;
            let (local, pending) = match retained.entry(workspace) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    let local =
                        retained_metadata(&transaction, workspace, "local_only_cards", budget)?;
                    let pending = retained_metadata(
                        &transaction,
                        workspace,
                        "pending_chat_admissions",
                        budget,
                    )?;
                    entry.insert((local, pending))
                }
            };
            // A shared cache awaiting authority may still name a hosted actor.
            // Only a deliberately retained local copy with an exact source
            // marker is inert text rather than required hosted migration.
            if local.contains(&card) && pending.get(&card) == Some(source) {
                if !source.has_valid_native_continuity()
                    || (source.owned_codex_listener.is_some() && !source.owns_codex_listener())
                {
                    return Err(invalid_state!(
                        "Retained saved pane has invalid native continuity"
                    ));
                }
                inert = true;
            }
        }
        let workspace: String = row.get(6)?;
        let workspace = parse_id("migration workspace", &workspace)?;
        let title: String = row.get(7)?;
        budget.reserve_bytes(title.len() as u64)?;
        if let std::collections::hash_map::Entry::Vacant(entry) = channel_names.entry(workspace) {
            entry.insert(retained_metadata(
                &transaction,
                workspace,
                CHANNELS_FIELD,
                budget,
            )?);
        }
        let channel = channel_names.get(&workspace).and_then(|channels| {
            channels
                .iter()
                .find(|channel| channel.cards.contains(&card))
        });
        let project = if let Some(channel) = channel {
            if let std::collections::hash_map::Entry::Vacant(entry) =
                project_names.entry(channel.project_id)
            {
                let project: Option<(String, String)> = transaction.query_row(
                    "SELECT CASE WHEN length(CAST(name AS BLOB)) <= 65536 THEN name ELSE NULL END,
                     CASE WHEN length(CAST(repository_json AS BLOB)) <= 65536 THEN repository_json ELSE NULL END
                     FROM projects WHERE project_id = ?1",
                    [channel.project_id.to_string()], |row| Ok((row.get(0)?, row.get(1)?)),
                ).optional()?;
                let (name, default_channel) = if let Some((name, repository_json)) = project {
                    budget.reserve_bytes((name.len() + repository_json.len()) as u64)?;
                    let repository: PathBuf = from_json("project repository", &repository_json)?;
                    let primary = if repository.file_name().is_some_and(|name| name == ".git") {
                        repository.parent().unwrap_or(&repository)
                    } else {
                        &repository
                    };
                    let branch: Option<String> = transaction.query_row(
                        "SELECT CASE WHEN length(CAST(branch AS BLOB)) <= 65536 THEN branch ELSE NULL END FROM worktrees
                         WHERE project_id = ?1 AND path_json IN (?2, ?3) LIMIT 1",
                        params![channel.project_id.to_string(), repository_json, to_json(&primary)?],
                        |row| row.get(0),
                    ).optional()?.flatten();
                    if let Some(branch) = &branch {
                        budget.reserve_bytes(branch.len() as u64)?;
                    }
                    let default_channel = branch
                        .map(|branch| {
                            format!(
                                "New channel · {}",
                                branch.strip_prefix("refs/heads/").unwrap_or(&branch)
                            )
                        })
                        .unwrap_or_else(|| "New channel".into());
                    (name, default_channel)
                } else {
                    ("Unknown project".into(), "New channel".into())
                };
                entry.insert((name, default_channel));
            }
            project_names
                .get(&channel.project_id)
                .map(|(name, _)| name.as_str())
                .unwrap_or("Unknown project")
        } else {
            if let std::collections::hash_map::Entry::Vacant(entry) = card_scopes.entry(workspace) {
                entry.insert(retained_metadata(
                    &transaction,
                    workspace,
                    "card_scopes",
                    budget,
                )?);
            }
            if project_roots.is_none() {
                project_roots = Some(migration_project_roots(&transaction, budget)?);
            }
            let roots = project_roots
                .as_ref()
                .expect("project roots were just loaded");
            // An explicit saved scope names the pane's strip even if it was
            // moved there from another cwd. Never use the window's active strip.
            let scope = card_scopes
                .get(&workspace)
                .and_then(|scopes| scopes.get(&card));
            let directory = scope.unwrap_or_else(|| match &session {
                CardKind::Chat(source) => &source.launch.recipe.working_directory,
                CardKind::Terminal(source) => &source.launch.working_directory,
                _ => unreachable!(),
            });
            let project = if scope.is_some() {
                roots.get(directory)
            } else {
                directory
                    .ancestors()
                    .find_map(|ancestor| roots.get(ancestor))
            };
            project.map(String::as_str).unwrap_or_else(|| {
                directory
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("Unknown project")
            })
        };
        #[cfg(feature = "host")]
        let started = match &session {
            CardKind::Chat(source)
                if crate::update::source_inspection::is_untitled(&title, true) =>
            {
                crate::update::source_inspection::conversation_started(source)
            }
            CardKind::Terminal(source)
                if crate::update::source_inspection::is_untitled(&title, false) =>
            {
                crate::update::source_inspection::terminal_started(source)
            }
            _ => None,
        };
        #[cfg(not(feature = "host"))]
        let started = None;
        let label = crate::update::source_inspection::pane_label(
            &title,
            channel.map(|channel| {
                if channel.title.is_empty() {
                    project_names
                        .get(&channel.project_id)
                        .map(|(_, title)| title.as_str())
                        .unwrap_or("New channel")
                } else {
                    &channel.title
                }
            }),
            project,
            matches!(session, CardKind::Chat(_)),
            started,
        );
        sessions.push(MigrationPane {
            card,
            kind: session,
            label,
            inert,
        });
    }
    budget.check_deadline()?;
    Ok(sessions)
}

/// Decode the exact row inside an existing read-only inspection transaction.
/// Terminal ownership lives in normalized tables, not cards.content_json.
/// The caller must read and validate this card's kind/existence in that same
/// transaction; this helper never opens a store or changes its schema/state.
#[cfg(any(feature = "host", test))]
pub(super) fn read_migration_session_at(
    connection: &Connection,
    card: CardId,
    kind: &str,
    content: Option<&str>,
) -> Result<CardKind> {
    const MAX_DESCRIPTOR_BYTES: usize = 4 * 1024 * 1024;
    match kind {
        "terminal" => {
            let version: u32 =
                connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
            if version > CURRENT_SCHEMA_VERSION {
                return Err(StoreError::UnsupportedSchema {
                    found: version,
                    supported: CURRENT_SCHEMA_VERSION,
                });
            }
            let (origin, listener, predecessor) = terminal_provenance_columns(version);
            // Check lengths in SQLite before allocating any descriptor fields
            // in Rust, including the nullable provenance and transcript path.
            let bounded:Option<bool>=connection.query_row(
                &format!("SELECT length(CAST(r.terminal_id AS BLOB)) + length(CAST(r.recipe_json AS BLOB))
                    + length(CAST(r.continuity_json AS BLOB)) + coalesce(length(CAST(r.resume_hint AS BLOB)),0)
                    + coalesce(length(CAST({origin} AS BLOB)),0) + coalesce(length(CAST({listener} AS BLOB)),0)
                    + coalesce(length(CAST({predecessor} AS BLOB)),0) + coalesce(length(CAST(t.path_json AS BLOB)),0) <= ?2
                 FROM terminal_recipes r LEFT JOIN transcript_metadata t ON t.terminal_id=r.terminal_id WHERE r.card_id=?1"),
                params![card.to_string(),MAX_DESCRIPTOR_BYTES as u64],|row|row.get(0)).optional()?;
            if bounded != Some(true) {
                return Err(StoreError::corrupt_row(
                    format!("migration terminal card {card}"),
                    "missing or oversized immutable descriptor",
                ));
            }
            load_terminal_record_at_schema(connection, card, version).map(CardKind::Terminal)
        }
        "chat" => from_json(
            "migration chat",
            content
                .filter(|value| value.len() <= MAX_DESCRIPTOR_BYTES)
                .ok_or_else(|| {
                    StoreError::corrupt_row(
                        format!("migration chat card {card}"),
                        "missing or oversized session descriptor",
                    )
                })?,
        )
        .map(CardKind::Chat),
        _ => Err(invalid_state!(
            "Migration inspection requires a saved native or terminal pane"
        )),
    }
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
