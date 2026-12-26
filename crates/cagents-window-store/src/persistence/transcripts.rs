use super::*;

/// An attempt that can own both its default log and a separately recorded path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PriorTerminalTranscript {
    pub terminal_id: TerminalId,
    pub path: Option<PathBuf>,
}

#[derive(serde::Deserialize)]
pub(super) struct SavedPriorTerminalOutput {
    pub(super) terminal_id: TerminalId,
    pub(super) paths: BTreeSet<PathBuf>,
}

#[derive(serde::Deserialize)]
pub(super) struct ArchivedTerminalTranscript {
    pub(super) id: TerminalId,
    pub(super) transcript_path: Option<PathBuf>,
}

/// The name pruning knows a transcript by: `<name>` of its `<name>.log` file.
///
/// A terminal's transcript is usually named for the terminal, but not always:
/// a terminal returned from a conversation keeps appending to the transcript
/// of the terminal the conversation started from. So owners claim the names of
/// the files they write, as well as their own ids.
pub fn transcript_name(path: &Path) -> Option<&str> {
    path.file_name()?
        .to_str()?
        .strip_suffix(TRANSCRIPT_SUFFIX)
        .filter(|name| !name.is_empty())
}

pub(super) fn lock_window_snapshots(operation: i32) -> Result<crate::instance::OwnedLock> {
    let primary = crate::instance::window_database_path(crate::instance::PRIMARY_WINDOW)?;
    let directory = primary
        .parent()
        .ok_or_else(|| invalid_state!("window database has no parent"))?;
    prepare_private_directory(directory)?;
    Ok(crate::instance::owned_lock(
        &directory.join("window-snapshot-copy.lock"),
        operation,
    )?)
}

/// An applied close can be acknowledged when no saved window still needs to
/// read its outcome. Exclude snapshot copies until the inventory is complete.
/// A later copy cannot inherit one of the remaining IDs, and new closes use
/// fresh IDs. The client checks this on the machine that owns the windows,
/// including when their daemon runs on another device.
pub fn releasable_chat_close_receipts(
    mut receipts: BTreeSet<uuid::Uuid>,
) -> Result<BTreeSet<uuid::Uuid>> {
    // Serialize concurrent per-device acknowledgement tasks within this
    // process so they do not fail each other's non-blocking file lock while
    // keeping cross-process exclusion against snapshot copies non-blocking.
    static IN_PROCESS_SCAN_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _in_process = IN_PROCESS_SCAN_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let _scan = lock_window_snapshots(libc::LOCK_EX | libc::LOCK_NB)?;
    for path in crate::instance::window_database_paths()? {
        if receipts.is_empty() {
            break;
        }
        exclude_claimed_chat_close_receipts(&path, &mut receipts)?;
    }
    Ok(receipts)
}

pub(super) fn exclude_claimed_chat_close_receipts(
    path: &Path,
    candidates: &mut BTreeSet<uuid::Uuid>,
) -> Result<()> {
    if let Err(error) = std::fs::symlink_metadata(path) {
        return match error.kind() {
            io::ErrorKind::NotFound => Ok(()),
            _ => Err(error.into()),
        };
    }
    let connection = Connection::open_with_flags(
        crate::secure_file::sqlite_path(path),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    // A contended store defers the ACK. Avoid holding up named-window
    // publication behind the ordinary writer's much longer busy timeout.
    connection.busy_timeout(Duration::from_millis(100))?;
    let mut statement = connection.prepare(
        "SELECT value FROM metadata WHERE key GLOB 'workspace:*:navigation:stopping_chats'",
    )?;
    let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
    #[derive(serde::Deserialize)]
    struct PendingClose {
        close_receipt: Option<uuid::Uuid>,
    }
    for row in rows {
        let closes: Vec<PendingClose> = from_json("closed chats still stopping", &row?)?;
        for receipt in closes.into_iter().filter_map(|close| close.close_receipt) {
            candidates.remove(&receipt);
        }
        if candidates.is_empty() {
            break;
        }
    }
    Ok(())
}

/// The transcript names a window database still claims, read without opening
/// a second writable store: terminal IDs and the names of transcript paths
/// recorded by terminals and chats. An unreadable row leaves the claims
/// incomplete, while the claims from other rows remain available.
///
/// Every window has its own database and they all share one transcript
/// directory, so pruning has to ask every database before it can call a
/// transcript orphaned. The connection is read-only and `NOFOLLOW`, exactly
/// like [`StateStore::copy_snapshot`]: it never migrates, reconciles, or
/// writes to a database another window owns.
pub fn read_claimed_transcript_names(path: &Path) -> Result<TranscriptClaims> {
    let connection = Connection::open_with_flags(
        crate::secure_file::sqlite_path(path),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    connection.busy_timeout(DEFAULT_BUSY_TIMEOUT)?;
    collect_claimed_transcript_names(&connection, path)
}

/// Claims for startup pruning, also making prior attempts saved by an
/// intermediate build visible to older pruners. This maintains only the
/// transcript archive and does not reconcile or restore the other window.
pub fn read_claimed_transcript_names_for_pruning(path: &Path) -> Result<TranscriptClaims> {
    let claims = read_claimed_transcript_names(path)?;
    if claims.has_legacy_prior_output
        && let Err(error) = backfill_peer_prior_terminal_output(path)
    {
        tracing::warn!(
            database = %path.display(),
            %error,
            "could not preserve prior terminal output for older builds"
        );
    }
    Ok(claims)
}

/// Read navigation identities without migrating or acquiring another window's
/// writer. Closed chats remain navigable through the conversation resume path.
pub fn read_navigable_session_ids(path: &Path) -> Result<Vec<TerminalId>> {
    let mut connection = Connection::open_with_flags(
        crate::secure_file::sqlite_path(path),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    connection.busy_timeout(DEFAULT_BUSY_TIMEOUT)?;
    let transaction = connection.transaction()?;
    let mut statement = transaction.prepare(
        "SELECT c.kind_tag, c.content_json, c.existence_json, t.terminal_id
         FROM cards c LEFT JOIN terminal_recipes t ON t.card_id = c.card_id
         WHERE c.kind_tag IN ('chat', 'terminal') AND c.workspace_id != ?1",
    )?;
    let rows = statement.query_map([TRANSCRIPT_ARCHIVE_WORKSPACE], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, Option<String>>(3)?,
        ))
    })?;
    let mut ids = Vec::new();
    for row in rows {
        let identity: Result<Option<TerminalId>> = (|| {
            let (kind, content, existence, terminal) = row?;
            let open = from_json::<Existence>("session existence", &existence)?.is_open();
            match kind.as_str() {
                "terminal" if open => terminal.map(|id| parse_id("terminal", &id)).transpose(),
                "chat" => {
                    #[derive(serde::Deserialize)]
                    struct Identity {
                        id: TerminalId,
                        launch: LaunchIdentity,
                    }
                    #[derive(serde::Deserialize)]
                    struct LaunchIdentity {
                        session_id: Option<String>,
                    }
                    let Some(content) = content else {
                        return Ok(None);
                    };
                    let identity = from_json::<Identity>("chat identity", &content)?;
                    Ok((open || identity.launch.session_id.is_some()).then_some(identity.id))
                }
                _ => Ok(None),
            }
        })();
        match identity {
            Ok(Some(id)) => ids.push(id),
            Ok(None) => {}
            Err(error) => tracing::warn!(%error, "Skipping unreadable saved session identity"),
        }
    }
    Ok(ids)
}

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

/// One budget spans all source windows. Per-row bounds alone would allow
/// thousands of individually valid descriptors to exhaust updater memory.
#[cfg(any(feature = "host", test))]
pub struct MigrationInspectionBudget {
    pub(super) remaining_rows: usize,
    pub(super) remaining_bytes: u64,
    pub(super) deadline: Instant,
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
pub(crate) fn read_migration_session_at(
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

/// One window's transcript claims, including whether all rows could be read.
#[derive(Debug, PartialEq, Eq)]
pub struct TranscriptClaims {
    pub(super) names: HashSet<String>,
    pub(super) complete: bool,
    pub(super) has_legacy_prior_output: bool,
}

/// A recipe row can outlive its transcript metadata and vice versa. Read all
/// claims in one SQLite snapshot because a file's claim can move between rows.
pub(super) fn collect_claimed_transcript_names(
    connection: &Connection,
    database: &Path,
) -> Result<TranscriptClaims> {
    let mut claims = TranscriptClaims {
        names: HashSet::new(),
        complete: true,
        has_legacy_prior_output: false,
    };
    let mut statement = connection.prepare(&format!(
        "SELECT 'recipe', terminal_id, NULL FROM terminal_recipes
         UNION ALL
         SELECT 'metadata', terminal_id, path_json FROM transcript_metadata
         UNION ALL
         SELECT CASE WHEN workspace_id = ?2 AND {COMPACT_TERMINAL_ARCHIVE}
                     THEN 'compact_terminal' ELSE kind_tag END,
                card_id, content_json FROM cards
         WHERE kind_tag = 'chat' OR (kind_tag = 'terminal' AND content_json IS NOT NULL)
         UNION ALL
         SELECT 'prior_output', key, value FROM metadata WHERE key GLOB ?1",
    ))?;
    let mut rows = statement.query(params![
        format!("{PRIOR_TERMINAL_OUTPUT_PREFIX}*"),
        TRANSCRIPT_ARCHIVE_WORKSPACE,
    ])?;
    while let Some(row) = rows.next()? {
        let kind: &str = row
            .get_ref(0)?
            .as_str()
            .map_err(|error| StoreError::corrupt_row("transcript claim kind", error))?;
        match claim_transcript_row(&mut claims.names, kind, row) {
            Ok(path) => {
                claims.has_legacy_prior_output |=
                    matches!(kind, "prior_output" | "compact_terminal");
                if let Some(name) = path.as_deref().and_then(transcript_name) {
                    claims.names.insert(name.to_owned());
                }
            }
            Err(_) => {
                claims.complete = false;
                let row_id = row.get::<_, String>(1).ok();
                tracing::warn!(
                    database = %database.display(),
                    kind,
                    ?row_id,
                    "unreadable transcript claim; skipping orphan removal for this pass"
                );
            }
        }
    }
    Ok(claims)
}

pub(super) fn claim_transcript_row(
    claimed: &mut HashSet<String>,
    kind: &str,
    row: &rusqlite::Row<'_>,
) -> Result<Option<PathBuf>> {
    // Only decode ownership fields. Unrelated fields can differ across builds.
    #[derive(serde::Deserialize)]
    struct ConversationTranscript {
        terminal: Option<TerminalTranscript>,
    }
    #[derive(serde::Deserialize)]
    struct TerminalTranscript {
        transcript_path: Option<PathBuf>,
    }
    match kind {
        "recipe" => {
            claimed.insert(row.get(1)?);
            Ok(None)
        }
        "metadata" => {
            claimed.insert(row.get(1)?);
            Ok(Some(from_json_bytes(
                "transcript path",
                &column_bytes(row, 2)?,
            )?))
        }
        "prior_output" => {
            let prior: SavedPriorTerminalOutput =
                from_json_bytes("prior terminal output", &column_bytes(row, 2)?)?;
            claimed.insert(prior.terminal_id.to_string());
            claimed.extend(
                prior
                    .paths
                    .iter()
                    .filter_map(|path| transcript_name(path).map(str::to_owned)),
            );
            Ok(None)
        }
        "terminal" | "compact_terminal" => {
            let terminal: ArchivedTerminalTranscript =
                from_json_bytes("archived terminal", &column_bytes(row, 2)?)?;
            claimed.insert(terminal.id.to_string());
            Ok(terminal.transcript_path)
        }
        "chat" => {
            let conversation: ConversationTranscript =
                from_json_bytes("conversation", &column_bytes(row, 2)?)?;
            Ok(conversation
                .terminal
                .and_then(|terminal| terminal.transcript_path))
        }
        _ => unreachable!("the transcript claim query selects only known kinds"),
    }
}

/// Recently modified transcripts are left alone by production pruning as
/// defense-in-depth alongside the before-and-after daemon census.
pub const TRANSCRIPT_PRUNE_GRACE: Duration = Duration::from_secs(10);

/// Collects transcript claims from every saved window database returned by
/// `window_databases`, optionally skipping `skip_database` when the caller
/// reads its own open store separately.
///
/// A missing database path is skipped once checked for a kept damaged copy,
/// because [`crate::instance::window_database_paths`] always names the
/// primary database even on a computer that has never opened a window. Any
/// kept damaged copy, enumeration failure, or unreadable database clears
/// [`TranscriptOwners::every_window_read`] so unclaimed transcripts are kept.
pub fn collect_window_transcript_owners<E: std::fmt::Display>(
    window_databases: impl FnOnce() -> std::result::Result<Vec<PathBuf>, E>,
    skip_database: Option<&Path>,
) -> TranscriptOwners {
    let mut owners = TranscriptOwners {
        every_window_read: true,
        ..TranscriptOwners::default()
    };
    match window_databases() {
        Ok(paths) => {
            for path in paths {
                // Its damaged copy can name terminals nothing else does.
                if crate::damaged_database::is_kept(&path) {
                    owners.every_window_read = false;
                }
                if skip_database == Some(path.as_path()) {
                    continue;
                }
                match std::fs::symlink_metadata(&path) {
                    Ok(_) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(error) => {
                        tracing::warn!(
                            database = %path.display(),
                            %error,
                            "could not inspect window database; \
                             keeping every unclaimed transcript"
                        );
                        owners.every_window_read = false;
                        continue;
                    }
                }
                match read_claimed_transcript_names_for_pruning(&path) {
                    Ok(claims) => owners.add_window(claims),
                    Err(error) => {
                        tracing::warn!(
                            database = %path.display(),
                            %error,
                            "could not read another window's terminals; \
                             keeping every unclaimed transcript"
                        );
                        owners.every_window_read = false;
                    }
                }
            }
        }
        Err(error) => {
            tracing::warn!(
                %error,
                "could not enumerate window databases; keeping every unclaimed transcript"
            );
            owners.every_window_read = false;
        }
    }
    owners
}

/// What pruning may keep on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TranscriptRetention {
    /// Largest non-resident transcript kept. The default covers the writer's
    /// PTY byte cap plus one truncation marker.
    pub max_file_bytes: u64,
    /// Budget for transcripts the daemon does not hold. Resident transcripts
    /// may still be written and do not compete with saved files for space.
    pub max_total_bytes: u64,
}

impl Default for TranscriptRetention {
    fn default() -> Self {
        Self {
            max_file_bytes: DEFAULT_TRANSCRIPT_MAX_BYTES + TRANSCRIPT_TRUNCATED_MARKER.len() as u64,
            max_total_bytes: 128 << 20,
        }
    }
}

/// Who still needs a transcript, gathered after its directory was listed, as
/// [`transcript_name`]s.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TranscriptOwners {
    /// What the daemon's terminals and conversations hold or are starting.
    /// Their writers may still append, so no rule removes these.
    pub resident: HashSet<String>,
    /// What the window databases record.
    pub saved: HashSet<String>,
    /// Whether `saved` covers every window database. Every window keeps its
    /// own database but they all write into one transcript directory, so if
    /// one could not be read, a transcript nobody else claims may still belong
    /// to a terminal that window owns, and none is removed as orphaned.
    pub every_window_read: bool,
}

impl TranscriptOwners {
    /// Adds a window's claims. An unreadable row can claim any filename in the
    /// shared directory, so an incomplete census cannot prove orphanhood.
    pub fn add_window(&mut self, claims: TranscriptClaims) {
        self.saved.extend(claims.names);
        self.every_window_read &= claims.complete;
    }
}

/// What one pruning pass did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TranscriptPruneReport {
    pub removed_orphaned: usize,
    pub removed_oversized: usize,
    pub removed_for_budget: usize,
    pub retained: usize,
    pub retained_bytes: u64,
    /// Entries refused for being symlinks or otherwise not plain files. They
    /// are never removed and never followed.
    pub refused: usize,
}

impl TranscriptPruneReport {
    pub fn removed(&self) -> usize {
        self.removed_orphaned + self.removed_oversized + self.removed_for_budget
    }
}

/// The transcripts one scan of their directory found, before anyone was asked
/// who owns them; see [`StateStore::prune_transcripts`].
#[derive(Debug, Default)]
pub struct TranscriptListing {
    candidates: Vec<ListedTranscript>,
    /// Entries refused for being symlinks or otherwise not plain files.
    refused: usize,
}

#[derive(Debug)]
struct ListedTranscript {
    name: String,
    path: PathBuf,
    bytes: u64,
    modified: SystemTime,
}

impl TranscriptListing {
    /// Lists the `<terminal-id>.log` files in `directory`. A missing directory
    /// lists nothing: no transcript has been written there yet.
    pub fn scan(directory: &Path) -> Result<Self> {
        let mut listing = Self::default();
        match std::fs::symlink_metadata(directory) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(invalid_state!(
                    "transcript directory {} is a symbolic link",
                    directory.display()
                ));
            }
            Ok(metadata) if !metadata.is_dir() => {
                return Err(invalid_state!(
                    "transcript path {} is not a directory",
                    directory.display()
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(listing),
            Err(error) => return Err(error.into()),
        }

        for entry in std::fs::read_dir(directory)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(transcript) = transcript_name(Path::new(&name)) else {
                continue;
            };
            // `name` is a single component from this directory's own listing,
            // so joining it cannot escape the directory.
            let path = directory.join(&name);
            let metadata = match std::fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => {
                    tracing::warn!(path = %path.display(), %error, "could not inspect transcript");
                    listing.refused += 1;
                    continue;
                }
            };
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                tracing::warn!(
                    path = %path.display(),
                    "refusing to prune a transcript entry that is not a plain file"
                );
                listing.refused += 1;
                continue;
            }
            listing.candidates.push(ListedTranscript {
                name: transcript.to_owned(),
                path,
                bytes: metadata.len(),
                modified: metadata.modified().unwrap_or(UNIX_EPOCH),
            });
        }
        Ok(listing)
    }

    /// Whether the scan found no transcript to judge.
    pub fn is_empty(&self) -> bool {
        self.candidates.is_empty()
    }

    /// Entries the scan refused for being symlinks or otherwise not plain
    /// files, which no pass removes.
    pub fn refused(&self) -> usize {
        self.refused
    }

    pub(super) fn prune(
        self,
        owners: &TranscriptOwners,
        retention: TranscriptRetention,
    ) -> TranscriptPruneReport {
        self.prune_with_grace(owners, retention, Duration::ZERO)
    }

    pub fn prune_with_grace(
        self,
        owners: &TranscriptOwners,
        retention: TranscriptRetention,
        grace: Duration,
    ) -> TranscriptPruneReport {
        let mut report = TranscriptPruneReport {
            refused: self.refused,
            ..TranscriptPruneReport::default()
        };
        let now = SystemTime::now();
        let mut evictable = Vec::new();
        for transcript in self.candidates {
            if owners.resident.contains(&transcript.name) {
                report.retained_bytes += transcript.bytes;
                report.retained += 1;
                continue;
            }
            if !grace.is_zero()
                && !now
                    .duration_since(transcript.modified)
                    .is_ok_and(|age| age >= grace)
            {
                report.retained_bytes += transcript.bytes;
                report.retained += 1;
                continue;
            }
            if owners.every_window_read && !owners.saved.contains(&transcript.name) {
                if remove_transcript(&transcript.path, "its terminal no longer exists") {
                    report.removed_orphaned += 1;
                } else {
                    report.refused += 1;
                }
                continue;
            }
            if transcript.bytes > retention.max_file_bytes {
                if remove_transcript(&transcript.path, "it exceeds the per-transcript cap") {
                    report.removed_oversized += 1;
                } else {
                    report.refused += 1;
                }
                continue;
            }
            evictable.push(transcript);
        }

        let mut total = evictable.iter().map(|entry| entry.bytes).sum::<u64>();
        if total > retention.max_total_bytes {
            evictable.sort_by_key(|entry| entry.modified);
            for entry in &evictable {
                if total <= retention.max_total_bytes {
                    break;
                }
                if remove_transcript(&entry.path, "the transcript directory is over budget") {
                    total -= entry.bytes;
                    report.removed_for_budget += 1;
                } else {
                    report.refused += 1;
                }
            }
        }
        report.retained += evictable.len() - report.removed_for_budget;
        report.retained_bytes += total;
        report
    }
}

/// Unlinks one transcript, reporting whether it is gone.
///
/// A failure here is not fatal: the file simply stays, and the next pass tries
/// again. `remove_file` never follows a final symlink, and the caller has
/// already refused those anyway.
fn remove_transcript(path: &Path, reason: &str) -> bool {
    match std::fs::remove_file(path) {
        Ok(()) => {
            tracing::info!(path = %path.display(), reason, "pruned terminal transcript");
            true
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => true,
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "could not prune terminal transcript");
            false
        }
    }
}
