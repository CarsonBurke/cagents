use crate::digest::sha256_hex;
use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::PathBuf,
};

use tempfile::tempdir;
use url::Url;

use super::*;

#[cfg(feature = "host")]
#[path = "../../../../tests/support/cleared_claude_recovery.rs"]
mod cleared_claude_recovery;
mod keep_unknown;
mod worktree_setup;

/// The refusal storage attributed to `card`: within a failed snapshot, or
/// within one that committed the rest of the window around that card.
fn card_refusal(result: Result<WorkspaceCommit>, card: CardId) -> StoreError {
    let refused = match result {
        Err(error) => Some(error),
        Ok(commit) => {
            assert_eq!(commit.refused.len(), 1, "{commit:?}");
            commit.refused.into_iter().next()
        }
    };
    match refused {
        Some(StoreError::Card {
            card: refused,
            error,
        }) if refused == card => *error,
        other => panic!("expected storage to refuse card {card}, got {other:?}"),
    }
}
use crate::model::{
    BrowserId, BrowserSession, CardState, HostIncarnation, HostSessionId, LaunchRecipe,
    TerminalSession,
};

fn boot(value: &str) -> BootId {
    BootId::new(value)
}

#[cfg(target_os = "linux")]
const VISITOR_TEST: &str = "persistence::tests::another_process_visits_the_store";
const VISITOR_ENV: &str = "CAGENTS_STORE_VISITOR_DATABASE";

/// Run only as the child of `an_open_store_keeps_its_wal_from_other_processes`:
/// another process - a second window, `sqlite3`, a backup - that opens the
/// store read-write and closes it again.
#[test]
fn another_process_visits_the_store() {
    let Some(path) = std::env::var_os(VISITOR_ENV) else {
        return;
    };
    let path = PathBuf::from(path);
    let connection = Connection::open(&path).unwrap();
    let _: i64 = connection
        .query_row("SELECT count(*) FROM sqlite_master", [], |row| row.get(0))
        .unwrap();
    connection.close().unwrap();
    fs::write(sqlite_sidecar_path(&path, "-visited"), "visited").unwrap();
}

/// SQLite holds a store's POSIX locks for as long as the store is open,
/// which is how a closing connection elsewhere knows it is not the last
/// one and leaves the WAL alone. Opening the store must keep them: closing
/// any descriptor of a file drops every POSIX lock the process holds on it.
#[test]
#[cfg(target_os = "linux")]
fn an_open_store_keeps_its_wal_from_other_processes() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("visited.sqlite3");
    let store = StateStore::open(&path, boot("visited")).unwrap();
    store.save_window_view("before").unwrap();
    let wal = sqlite_sidecar_path(&path, "-wal");
    assert!(wal.exists());

    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", VISITOR_TEST, "--test-threads=1"])
        .env(VISITOR_ENV, &path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    // `--exact` matching nothing also exits zero.
    assert!(sqlite_sidecar_path(&path, "-visited").exists());

    // Taking itself for the last connection, the visitor would have
    // checkpointed the WAL and deleted it, and the store would go on
    // committing into a file nothing reads.
    assert!(wal.exists(), "the visitor deleted the open store's WAL");
    store.save_window_view("after").unwrap();
    let reader = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let view: String = reader
        .query_row(
            "SELECT value FROM metadata WHERE key = 'window_view_v1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(view, "after");
}

fn recipe() -> LaunchRecipe {
    LaunchRecipe {
        unset_environment: Default::default(),
        program: "/usr/bin/fish".into(),
        arguments: vec!["--login".into()],
        working_directory: PathBuf::from("/tmp/project"),
        environment: BTreeMap::from([("TERM".into(), "xterm-256color".into())]),
    }
}

fn workspace_with_terminal(boot_id: &BootId) -> WorkspaceState {
    let launch = recipe();
    let card_id = CardId::new();
    WorkspaceState {
        schema_version: 1,
        id: WorkspaceId::new(),
        generation: 0,
        carried: None,
        existence: Existence::Open,
        cards: vec![CardState {
            id: card_id,
            generation: 0,
            title: "terminal".into(),
            width_fraction: 0.6,
            existence: Existence::Open,
            kind: CardKind::Terminal(TerminalSession {
                owned_codex_listener: None,
                recovery_origin: None,
                predecessor: None,
                id: TerminalId::new(),
                launch: launch.clone(),
                transcript_path: Some(PathBuf::from("/tmp/transcript")),
                resume_hint: Some("provider-session".into()),
                continuity: TerminalContinuity::Live {
                    host_session_id: HostSessionId::new("session-a"),
                    boot_id: boot_id.clone(),
                    host_incarnation: HostIncarnation::new("incarnation-a"),
                },
            }),
        }]
        .into(),
        focused: Some(card_id),
        active_worktree: None,
        worktree_focus: HashMap::new(),
        project_order: Vec::new(),
        channels: Vec::new(),
        active_channel: None,
        card_scopes: Default::default(),
        chat_drafts: HashMap::new(),
        chat_draft_attachments: HashMap::new(),
        chat_draft_deliveries: HashMap::new(),
        chat_drafts_sending: HashMap::new(),
        chat_draft_models: HashMap::new(),
        chat_next_choices: HashMap::new(),
        chat_waiting_messages: HashMap::new(),
        chat_update_held: HashMap::new(),
        chat_unconfirmed: HashMap::new(),
        recovered_chat_prompts: Vec::new(),
        kept_chat_drafts: HashMap::new(),
        unsent_text: Default::default(),
        returned_chat_queues: Default::default(),
        drafted_chat_queues: Default::default(),
        stopping_chats: Vec::new(),
        device_layouts: Default::default(),
        pending_chat_close_acknowledgements: Default::default(),
        closed_card_devices: Default::default(),
        pending_chat_pane_removals: Default::default(),
        pending_pane_closes: Default::default(),
        releasing_terminals: Vec::new(),
        deferred_pane_removals: Default::default(),
        agent_updates: BTreeMap::new(),
        workspace_history: Vec::new(),
        bot_pages: Default::default(),
        bot_runs: Default::default(),
        repository_navigation: HashMap::new(),
        workspace_model_identity: None,
        local_only_cards: HashSet::new(),
        history_chat_readers: Default::default(),
        pending_chat_admissions: Default::default(),
        pending_terminal_creations: HashSet::new(),
    }
}

const RETAINED_UI_DRAFT: &str = "Unsent λ thought\n  café — preserve spacing  ";

fn retained_ui_format_workspace() -> (WorkspaceState, HostSessionProof) {
    let boot_id = boot("retained-ui-format-boot");
    let proof = HostSessionProof {
        host_session_id: "retained-ui-format-host".into(),
        boot_id: boot_id.clone(),
        host_incarnation: "retained-ui-format-incarnation".into(),
    };
    let mut state = workspace_with_terminal(&boot_id);
    state.id = "10000000-0000-4000-8000-000000000001".parse().unwrap();
    state.cards[0].id = "20000000-0000-4000-8000-000000000001".parse().unwrap();
    state.cards[0].title = "Unrelated shell".into();
    let CardKind::Terminal(terminal) = &mut state.cards[0].kind else {
        unreachable!()
    };
    terminal.id = "30000000-0000-4000-8000-000000000001".parse().unwrap();
    terminal.continuity = TerminalContinuity::Live {
        host_session_id: proof.host_session_id.clone(),
        boot_id: proof.boot_id.clone(),
        host_incarnation: proof.host_incarnation.clone(),
    };
    let mut retained = state.cards[0].clone();
    retained.id = "20000000-0000-4000-8000-000000000002".parse().unwrap();
    retained.title = "Retained Claude with unsent draft".into();
    retained.kind = CardKind::Chat(crate::chat::Session {
        id: "30000000-0000-4000-8000-000000000002".parse().unwrap(),
        launch: crate::chat::Launch {
            provider: crate::agent::Provider::Claude,
            recipe: LaunchRecipe {
                program: "claude".into(),
                arguments: vec!["--model".into(), "fixture-model".into()],
                working_directory: "/private/retained-fixture".into(),
                environment: BTreeMap::from([(
                    "CLAUDE_CONFIG_DIR".into(),
                    "/private/retained-account".into(),
                )]),
                unset_environment: ["ANTHROPIC_API_KEY".into()].into(),
            },
            session_id: Some("40000000-0000-4000-8000-000000000002".into()),
            draft_model: None,
        },
        proof: Some(proof.clone()),
        terminal: None,
        owned_codex_listener: None,
        native_continuity: crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 },
    });
    let mut ordinary = retained.clone();
    ordinary.id = "20000000-0000-4000-8000-000000000003".parse().unwrap();
    ordinary.title = "Ordinary Codex conversation".into();
    let CardKind::Chat(chat) = &mut ordinary.kind else {
        unreachable!()
    };
    chat.id = "30000000-0000-4000-8000-000000000003".parse().unwrap();
    chat.launch.provider = crate::agent::Provider::Codex;
    chat.launch.recipe.program = "codex".into();
    chat.launch.recipe.arguments = vec!["--remote".into(), "unix://fixture".into()];
    chat.launch.recipe.environment =
        BTreeMap::from([("CODEX_HOME".into(), "/private/codex-account".into())]);
    chat.launch.recipe.unset_environment.clear();
    chat.launch.session_id = Some("40000000-0000-4000-8000-000000000003".into());
    chat.native_continuity = crate::chat::NativeContinuity::ReconnectOnly;
    let mut browser = retained.clone();
    browser.id = "20000000-0000-4000-8000-000000000004".parse().unwrap();
    browser.title = "Saved browser".into();
    browser.kind = CardKind::Browser(BrowserSession {
        id: "50000000-0000-4000-8000-000000000004".parse().unwrap(),
        current_url: Url::parse("https://example.org/retained-fixture").unwrap(),
        history: vec![
            Url::parse("https://example.org/").unwrap(),
            Url::parse("https://example.org/retained-fixture").unwrap(),
        ],
        history_index: 1,
        scroll_x: 3.0,
        scroll_y: 127.0,
        fidelity: BrowserRestoreFidelity::HistoryAndScroll,
    });
    state.focused = Some(retained.id);
    state
        .chat_drafts
        .insert(retained.id, RETAINED_UI_DRAFT.into());
    state
        .chat_drafts
        .insert(ordinary.id, "ordinary draft".into());
    state.cards.extend([retained, ordinary, browser]);
    (state, proof)
}

fn write_retained_ui_fixture(path: &Path) -> (WorkspaceState, HostSessionProof) {
    let (state, proof) = retained_ui_format_workspace();
    let store = StateStore::open(path, proof.boot_id.clone()).unwrap();
    SaveLane::default().save(&store, &state).unwrap();
    store.save_window_view("unrelated-window-view-λ").unwrap();
    store
        .save_dismissed_update("unrelated-update-marker")
        .unwrap();
    assert_eq!(store.schema_version().unwrap(), CURRENT_SCHEMA_VERSION);
    store.shutdown().unwrap();
    drop(store);
    assert_eq!(
        fs::metadata(sqlite_sidecar_path(path, "-wal"))
            .map(|file| file.len())
            .unwrap_or(0),
        0
    );
    (state, proof)
}

fn assert_retained_ui_fixture(
    store: &StateStore,
    state: &WorkspaceState,
    proof: &HostSessionProof,
) {
    let restored = store
        .load_workspace_restored(state.id, Some(proof))
        .unwrap()
        .unwrap();
    assert!(restored.warnings.is_empty(), "{:?}", restored.warnings);
    assert_eq!(
        restored
            .state
            .cards
            .iter()
            .map(|card| card.id)
            .collect::<Vec<_>>(),
        state.cards.iter().map(|card| card.id).collect::<Vec<_>>()
    );
    for (before, after) in state.cards.iter().zip(&restored.state.cards) {
        assert_eq!(after.kind, before.kind);
        assert_eq!(after.title, before.title);
        assert_eq!(after.existence, before.existence);
    }
    assert_eq!(restored.state.chat_drafts, state.chat_drafts);
    assert_eq!(
        store.load_window_view().unwrap().as_deref(),
        Some("unrelated-window-view-λ")
    );
    assert_eq!(
        store.load_dismissed_update().unwrap().as_deref(),
        Some("unrelated-update-marker")
    );
}

#[test]
fn retained_ui_format_normal_writer_reopens_and_exports_only_when_requested() {
    use std::os::unix::fs::DirBuilderExt;
    let temporary = tempdir().unwrap();
    let export = std::env::var_os("CAGENTS_TEST_RETAINED_UI_EXPORT_DIR").map(PathBuf::from);
    let root = export.as_deref().unwrap_or(temporary.path());
    let head = export.as_ref().map(|_| {
        assert!(
            root.is_absolute(),
            "fixture export requires an absolute private path"
        );
        let head = std::env::var("CAGENTS_TEST_RETAINED_UI_PRODUCER_HEAD")
            .expect("fixture export requires a full producer head pinned by the runner");
        assert!(
            head.len() == 40 && head.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "full producer head required"
        );
        fs::DirBuilder::new().mode(0o700).create(root).expect(
            "fixture export must own a new directory; existing artifacts are never overwritten",
        );
        head
    });
    let path = root.join("state.sqlite3");
    let (state, proof) = write_retained_ui_fixture(&path);
    let reopened = StateStore::open(&path, proof.boot_id.clone()).unwrap();
    assert_retained_ui_fixture(&reopened, &state, &proof);
    reopened.shutdown().unwrap();
    drop(reopened);
    if let Some(head) = head {
        assert_eq!(
            fs::metadata(sqlite_sidecar_path(&path, "-wal"))
                .map(|file| file.len())
                .unwrap_or(0),
            0
        );
        let digest = sha256_hex(fs::read(&path).unwrap());
        let manifest = serde_json::json!({
            "head": head, "schema_version": CURRENT_SCHEMA_VERSION,
            "producer_version": crate::version(),
            "boot_id": proof.boot_id, "workspace_id": state.id,
            "retained_card_id": state.cards[1].id, "ordinary_card_id": state.cards[2].id,
            "retained_draft": RETAINED_UI_DRAFT,
            "card_order": state.cards.iter().map(|card| card.id).collect::<Vec<_>>(),
            "sha256": digest,
        });
        let manifest_path = root.join("manifest.json");
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&manifest_path)
            .unwrap();
        use std::io::Write;
        output
            .write_all(&serde_json::to_vec_pretty(&manifest).unwrap())
            .unwrap();
        output.sync_all().unwrap();
        drop(output);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o400)).unwrap();
        fs::set_permissions(&manifest_path, fs::Permissions::from_mode(0o400)).unwrap();
        File::open(root).unwrap().sync_all().unwrap();
        fs::set_permissions(root, fs::Permissions::from_mode(0o500)).unwrap();
    }
}

fn logical_ui_rows(connection: &Connection) -> BTreeMap<String, Vec<Vec<String>>> {
    let tables = connection.prepare("SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name").unwrap().query_map([], |row| row.get::<_, String>(0)).unwrap().collect::<std::result::Result<Vec<_>, _>>().unwrap();
    let mut result = BTreeMap::new();
    for table in tables {
        let quoted = table.replace('"', "\"\"");
        let mut statement = connection
            .prepare(&format!("SELECT * FROM \"{quoted}\""))
            .unwrap();
        let columns = statement.column_count();
        let mut rows = statement
            .query_map([], |row| {
                (0..columns)
                    .map(|column| row.get_ref(column).map(|value| format!("{value:?}")))
                    .collect::<std::result::Result<Vec<_>, _>>()
            })
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap();
        rows.sort();
        result.insert(table, rows);
    }
    result
}

#[test]
fn synthetic_v11_layout_migration_is_format_only_and_preserves_rows() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("state.sqlite3");
    write_retained_ui_fixture(&path);
    let mut connection = Connection::open(&path).unwrap();
    configure_connection(&connection, DEFAULT_BUSY_TIMEOUT).unwrap();
    // Synthetic layout test only. Exported before/after compatibility
    // fixtures above always use actual normal-writer schema admission.
    connection
        .execute_batch("DROP TABLE returned_chat_queues")
        .unwrap();
    connection.pragma_update(None, "user_version", 11).unwrap();
    let mut before = logical_ui_rows(&connection);
    before.insert("returned_chat_queues".into(), Vec::new());
    let schema = connection.query_row("SELECT group_concat(sql, char(10)) FROM (SELECT sql FROM sqlite_master WHERE sql IS NOT NULL AND name != 'returned_chat_queues' ORDER BY type,name)", [], |row| row.get::<_, String>(0)).unwrap();
    migrate(&mut connection).unwrap();
    assert_eq!(
        connection
            .pragma_query_value::<u32, _>(None, "user_version", |row| row.get(0))
            .unwrap(),
        CURRENT_SCHEMA_VERSION
    );
    assert_eq!(logical_ui_rows(&connection), before);
    assert_eq!(connection.query_row("SELECT group_concat(sql, char(10)) FROM (SELECT sql FROM sqlite_master WHERE sql IS NOT NULL AND name != 'returned_chat_queues' ORDER BY type,name)", [], |row| row.get::<_, String>(0)).unwrap(), schema);
}

#[test]
fn future_ui_format_refuses_before_startup_reconciliation() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("state.sqlite3");
    write_retained_ui_fixture(&path);
    let connection = Connection::open(&path).unwrap();
    connection
        .pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION + 1)
        .unwrap();
    let before = logical_ui_rows(&connection);
    drop(connection);
    assert!(
        matches!(StateStore::open(&path, boot("different-boot")), Err(StoreError::UnsupportedSchema { found, supported }) if found == CURRENT_SCHEMA_VERSION + 1 && supported == CURRENT_SCHEMA_VERSION)
    );
    let connection = Connection::open_with_flags(
        crate::secure_file::sqlite_path(&path),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .unwrap();
    assert_eq!(
        logical_ui_rows(&connection),
        before,
        "refusal precedes logical recovery/load/write effects; SQLite setup may still touch files"
    );
}

#[test]
fn explicit_pending_terminal_creation_survives_store_restore() {
    let directory = tempdir().unwrap();
    let boot_id = boot("pending-creation");
    let store = StateStore::open(directory.path().join("state.sqlite3"), boot_id.clone()).unwrap();
    let mut state = workspace_with_terminal(&boot_id);
    let id = state.cards[0].id;
    state.pending_terminal_creations.insert(id);
    state.card_scopes.insert(id, PathBuf::from("/repo"));
    let mut lane = SaveLane::default();
    lane.save(&store, &state).unwrap();
    let restored = store.load_workspace(state.id, None).unwrap().unwrap();
    assert_eq!(restored.pending_terminal_creations, HashSet::from([id]));
    let (CardKind::Terminal(before), CardKind::Terminal(after)) =
        (&state.cards[0].kind, &restored.cards[0].kind)
    else {
        panic!()
    };
    assert_eq!(after.id, before.id);
    assert_eq!(after.launch, before.launch);
    assert_eq!(restored.card_scopes, state.card_scopes);
}

#[test]
fn closed_terminal_owner_repair_is_narrow_cas_and_idempotent() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("state.sqlite3");
    let boot_id = boot("closed-adoption");
    let store = StateStore::open(&path, boot_id.clone()).unwrap();
    let mut state = workspace_with_terminal(&boot_id);
    let alias = state.cards[0].id;
    let mut canonical = state.cards[0].clone();
    canonical.id = CardId::new();
    let CardKind::Terminal(session) = &canonical.kind else {
        panic!()
    };
    let terminal = session.id;
    let mut lane = SaveLane::default();
    lane.save(&store, &state).unwrap();
    assert!(
        StateStore::repair_closed_terminal_pane_owner(
            &path,
            &boot_id,
            state.id,
            &canonical,
            SnapshotBase {
                workspace: lane.workspace,
                cards: &lane.cards
            }
        )
        .is_err()
    );
    state.cards[0].existence = Existence::Closed {
        tombstone: Tombstone {
            operation_id: None,
            closed_at_unix_ms: 123,
            reason: Some("closed by user".into()),
        },
    };
    state.focused = None;
    state.chat_drafts.insert(alias, "historical draft".into());
    state
        .chat_drafts
        .insert(canonical.id, "unsaved canonical draft".into());
    state.pending_terminal_creations.insert(CardId::new());
    lane.save(&store, &state).unwrap();
    assert_eq!(
        store
            .closed_terminal_pane_adoption(&state, canonical.id, terminal)
            .unwrap(),
        Some(TerminalPaneAdoption {
            alias,
            canonical: canonical.id,
            terminal
        })
    );
    assert!(
        StateStore::repair_closed_terminal_pane_owner(
            &path,
            &boot("other"),
            state.id,
            &canonical,
            SnapshotBase {
                workspace: lane.workspace,
                cards: &lane.cards
            }
        )
        .is_err()
    );
    assert!(
        StateStore::repair_closed_terminal_pane_owner(
            &path,
            &boot_id,
            state.id,
            &canonical,
            SnapshotBase {
                workspace: lane.workspace - 1,
                cards: &lane.cards
            }
        )
        .is_err()
    );
    let mut conflicting = canonical.clone();
    let CardKind::Terminal(conflict) = &mut conflicting.kind else {
        panic!()
    };
    conflict.launch.program = "/unrelated".into();
    assert!(
        StateStore::repair_closed_terminal_pane_owner(
            &path,
            &boot_id,
            state.id,
            &conflicting,
            SnapshotBase {
                workspace: lane.workspace,
                cards: &lane.cards
            }
        )
        .is_err()
    );
    let mut unrelated = workspace_with_terminal(&boot_id);
    unrelated.cards[0].id = canonical.id;
    unrelated.focused = Some(canonical.id);
    let mut unrelated_lane = SaveLane::default();
    unrelated_lane.save(&store, &unrelated).unwrap();
    assert!(
        StateStore::repair_closed_terminal_pane_owner(
            &path,
            &boot_id,
            state.id,
            &canonical,
            SnapshotBase {
                workspace: lane.workspace,
                cards: &lane.cards
            }
        )
        .is_err()
    );
    // Use a fresh canonical id after proving a foreign target stays untouched.
    assert_eq!(
        store.stored_generations(unrelated.id).unwrap().workspace,
        unrelated_lane.workspace
    );
    canonical.id = CardId::new();
    let CardKind::Terminal(session) = &canonical.kind else {
        panic!()
    };
    let before_metadata: Vec<(String, String)> = {
        let inner = store.lock_inner().unwrap();
        inner
            .connection
            .prepare("SELECT key,value FROM metadata ORDER BY key")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap()
    };
    let mut stale_cards = lane.cards.clone();
    stale_cards.insert(alias, 0);
    assert!(
        StateStore::repair_closed_terminal_pane_owner(
            &path,
            &boot_id,
            state.id,
            &canonical,
            SnapshotBase {
                workspace: lane.workspace,
                cards: &stale_cards
            }
        )
        .is_err()
    );
    assert_eq!(
        store.stored_generations(state.id).unwrap().workspace,
        lane.workspace
    );
    let commit = StateStore::repair_closed_terminal_pane_owner(
        &path,
        &boot_id,
        state.id,
        &canonical,
        SnapshotBase {
            workspace: lane.workspace,
            cards: &lane.cards,
        },
    )
    .unwrap()
    .unwrap();
    let archived = store.load_card(alias, None).unwrap().unwrap();
    assert_eq!(archived.existence, state.cards[0].existence);
    assert_eq!(archived.kind, state.cards[0].kind);
    let inner = store.lock_inner().unwrap();
    assert_eq!(
        load_terminal_record(&inner.connection, canonical.id).unwrap(),
        *session
    );
    let after_metadata: Vec<(String, String)> = inner
        .connection
        .prepare("SELECT key,value FROM metadata ORDER BY key")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<std::result::Result<_, _>>()
        .unwrap();
    assert_eq!(after_metadata, before_metadata);
    drop(inner);
    assert!(
        StateStore::repair_closed_terminal_pane_owner(
            &path,
            &boot_id,
            state.id,
            &canonical,
            SnapshotBase {
                workspace: commit.generation,
                cards: &commit.card_generations
            }
        )
        .unwrap()
        .is_none()
    );
    assert_eq!(
        store
            .closed_terminal_pane_adoption(&state, canonical.id, terminal)
            .unwrap(),
        None
    );
    assert_eq!(
        store.stored_generations(state.id).unwrap().workspace,
        commit.generation
    );
}

#[test]
fn closed_terminal_offline_recipe_repair_requires_reviewed_source_and_preserves_history() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("state.sqlite3");
    let boot_id = boot("offline-recipe");
    let store = StateStore::open(&path, boot_id.clone()).unwrap();
    let mut state = workspace_with_terminal(&boot_id);
    let alias = state.cards[0].id;
    let CardKind::Terminal(source) = state.cards[0].kind.clone() else {
        panic!()
    };
    state.cards[0].existence = Existence::Closed {
        tombstone: Tombstone {
            operation_id: None,
            closed_at_unix_ms: 123,
            reason: Some("closed by user".into()),
        },
    };
    state.focused = None;
    let mut lane = SaveLane::default();
    lane.save(&store, &state).unwrap();
    let mut canonical = state.cards[0].clone();
    canonical.id = CardId::new();
    canonical.existence = Existence::Open;
    let CardKind::Terminal(target) = &mut canonical.kind else {
        panic!()
    };
    target.launch.program = "omp".into();
    target.launch.arguments = vec!["--resume".into(), "exact-thread".into()];
    target.continuity = TerminalContinuity::RelaunchAvailable {
        recipe: target.launch.clone(),
        last_exit: None,
    };
    let base = SnapshotBase {
        workspace: lane.workspace,
        cards: &lane.cards,
    };
    assert!(
        StateStore::repair_closed_terminal_pane_owner(&path, &boot_id, state.id, &canonical, base)
            .is_err()
    );
    let mut wrong_source = source.launch.clone();
    wrong_source.arguments.push("unreviewed".into());
    assert!(
        StateStore::repair_closed_terminal_pane_owner_with_offline_recipe(
            &path,
            &boot_id,
            state.id,
            &canonical,
            base,
            &wrong_source
        )
        .is_err()
    );
    let mut wrong_directory = canonical.clone();
    let CardKind::Terminal(target) = &mut wrong_directory.kind else {
        panic!()
    };
    target.launch.working_directory = "/different".into();
    target.continuity = TerminalContinuity::RelaunchAvailable {
        recipe: target.launch.clone(),
        last_exit: None,
    };
    assert!(
        StateStore::repair_closed_terminal_pane_owner_with_offline_recipe(
            &path,
            &boot_id,
            state.id,
            &wrong_directory,
            base,
            &source.launch
        )
        .is_err()
    );
    let mut current = canonical.clone();
    let CardKind::Terminal(target) = &mut current.kind else {
        panic!()
    };
    target.continuity = source.continuity.clone();
    assert!(
        StateStore::repair_closed_terminal_pane_owner_with_offline_recipe(
            &path,
            &boot_id,
            state.id,
            &current,
            base,
            &source.launch
        )
        .is_err()
    );
    StateStore::repair_closed_terminal_pane_owner_with_offline_recipe(
        &path,
        &boot_id,
        state.id,
        &canonical,
        base,
        &source.launch,
    )
    .unwrap()
    .unwrap();
    let archived = store.load_card(alias, None).unwrap().unwrap();
    assert_eq!(archived.kind, CardKind::Terminal(source));
    assert_eq!(archived.existence, state.cards[0].existence);
    let inner = store.lock_inner().unwrap();
    let CardKind::Terminal(target) = &canonical.kind else {
        panic!()
    };
    assert_eq!(
        load_terminal_record(&inner.connection, canonical.id).unwrap(),
        *target
    );
}

#[test]
fn closed_terminal_admission_selects_actual_owner_among_archives() {
    let directory = tempdir().unwrap();
    let boot_id = boot("historical-aliases");
    let store = StateStore::open(directory.path().join("state.sqlite3"), boot_id.clone()).unwrap();
    let mut state = workspace_with_terminal(&boot_id);
    let first = state.cards[0].id;
    let CardKind::Terminal(session) = &state.cards[0].kind else {
        panic!()
    };
    let terminal = session.id;
    let mut lane = SaveLane::default();
    lane.save(&store, &state).unwrap();
    let mut second = state.cards[0].clone();
    second.id = CardId::new();
    state.cards[0].existence = Existence::Closed {
        tombstone: Tombstone {
            operation_id: None,
            closed_at_unix_ms: 1,
            reason: Some("old alias".into()),
        },
    };
    state.cards.push(second.clone());
    state.focused = Some(second.id);
    let commit = store
        .save_workspace_with_terminal_adoptions(
            &state,
            SnapshotBase {
                workspace: lane.workspace,
                cards: &lane.cards,
            },
            &[TerminalPaneAdoption {
                alias: first,
                canonical: second.id,
                terminal,
            }],
        )
        .unwrap();
    lane.workspace = commit.generation;
    lane.cards = commit.card_generations;
    state.cards[1].existence = Existence::Closed {
        tombstone: Tombstone {
            operation_id: None,
            closed_at_unix_ms: 2,
            reason: Some("closed by user".into()),
        },
    };
    state.focused = None;
    lane.save(&store, &state).unwrap();
    let canonical = CardId::new();
    assert_eq!(
        store
            .closed_terminal_pane_adoption(&state, canonical, terminal)
            .unwrap(),
        Some(TerminalPaneAdoption {
            alias: second.id,
            canonical,
            terminal
        })
    );
    state.cards[1].existence = Existence::Open;
    assert_eq!(
        store
            .closed_terminal_pane_adoption(&state, canonical, terminal)
            .unwrap(),
        None
    );
    state.cards[1].existence = Existence::Closed {
        tombstone: Tombstone {
            operation_id: None,
            closed_at_unix_ms: 999,
            reason: Some("changed local closure".into()),
        },
    };
    assert_eq!(
        store
            .closed_terminal_pane_adoption(&state, canonical, terminal)
            .unwrap(),
        None
    );

    // The writer resolves the actual second owner, not the first matching archive.
    state.cards[1].existence = store.load_card(second.id, None).unwrap().unwrap().existence;
    let mut target = second.clone();
    target.id = canonical;
    state.cards.push(target);
    state.focused = Some(canonical);
    store
        .save_workspace_with_terminal_panes(
            &state,
            SnapshotBase {
                workspace: lane.workspace,
                cards: &lane.cards,
            },
            &[],
            &[TerminalPaneRestoration {
                canonical,
                terminal,
                retired_terminal_panes: Default::default(),
            }],
        )
        .unwrap();
    assert!(
        !store
            .load_card(first, None)
            .unwrap()
            .unwrap()
            .existence
            .is_open()
    );
    assert!(
        !store
            .load_card(second.id, None)
            .unwrap()
            .unwrap()
            .existence
            .is_open()
    );
    let inner = store.lock_inner().unwrap();
    let owner: String = inner
        .connection
        .query_row(
            "SELECT card_id FROM terminal_recipes WHERE terminal_id=?1",
            [terminal.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(owner, canonical.to_string());
}

#[test]
fn canonical_terminal_restoration_cannot_take_an_unconfirmed_owner() {
    let directory = tempdir().unwrap();
    let boot_id = boot("terminal-without-close");
    let store = StateStore::open(directory.path().join("state.sqlite3"), boot_id.clone()).unwrap();
    let mut state = workspace_with_terminal(&boot_id);
    let alias = state.cards[0].id;
    let CardKind::Terminal(session) = &state.cards[0].kind else {
        panic!("terminal fixture")
    };
    let terminal = session.id;
    let mut lane = SaveLane::default();
    lane.save(&store, &state).unwrap();

    // Omitting a pane from a snapshot is not a confirmed close.
    let mut canonical = state.cards[0].clone();
    canonical.id = CardId::new();
    state.cards = vec![canonical.clone()].into();
    state.focused = Some(canonical.id);
    let refusal = store
        .save_workspace_with_terminal_panes(
            &state,
            SnapshotBase {
                workspace: lane.workspace,
                cards: &lane.cards,
            },
            &[],
            &[TerminalPaneRestoration {
                canonical: canonical.id,
                terminal,
                retired_terminal_panes: Default::default(),
            }],
        )
        .unwrap_err();
    assert!(matches!(refusal, StoreError::Card { card, .. } if card == canonical.id));
    assert!(
        store
            .load_card(alias, None)
            .unwrap()
            .unwrap()
            .existence
            .is_open()
    );
    assert!(store.load_card(canonical.id, None).unwrap().is_none());
    let inner = store.lock_inner().unwrap();
    let owner: String = inner
        .connection
        .query_row(
            "SELECT card_id FROM terminal_recipes WHERE terminal_id=?1",
            [terminal.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(owner, alias.to_string());
}

#[test]
fn canonical_terminal_restoration_preserves_a_stored_paired_chat() {
    let directory = tempdir().unwrap();
    let store =
        StateStore::open(directory.path().join("state.sqlite3"), boot("chat-boot")).unwrap();
    let (mut state, chat) = agent_workspace(crate::agent::Provider::Codex);
    let alias = state.cards[0].id;
    let mut lane = SaveLane::default();
    lane.save(&store, &state).unwrap();
    state.cards[0].kind = CardKind::Chat(chat.clone());
    lane.save(&store, &state).unwrap();

    // The observer saw the terminal again and its pane retire, while the
    // last checkpoint still holds the paired chat and its terminal recipe.
    state.cards[0].kind = CardKind::Terminal(*chat.terminal.clone().unwrap());
    let mut canonical = state.cards[0].clone();
    canonical.id = CardId::new();
    state.cards[0].existence = Existence::Closed {
        tombstone: Tombstone {
            operation_id: None,
            closed_at_unix_ms: 1,
            reason: Some("pane closed in another client".into()),
        },
    };
    state.cards.push(canonical.clone());
    state.focused = Some(canonical.id);
    let base = SnapshotBase {
        workspace: lane.workspace,
        cards: &lane.cards,
    };
    let refusal = store
        .save_workspace_with_terminal_panes(
            &state,
            base,
            &[],
            &[TerminalPaneRestoration {
                canonical: canonical.id,
                terminal: chat.id,
                retired_terminal_panes: Default::default(),
            }],
        )
        .unwrap_err();
    assert!(matches!(refusal, StoreError::Card { card, .. } if card == canonical.id));
    let refusal = store
        .save_workspace_with_terminal_adoptions(
            &state,
            base,
            &[TerminalPaneAdoption {
                alias,
                canonical: canonical.id,
                terminal: chat.id,
            }],
        )
        .unwrap_err();
    assert!(matches!(refusal, StoreError::InvalidState(_)));
    let original = store.load_card(alias, None).unwrap().unwrap();
    assert!(original.existence.is_open());
    assert_eq!(original.generation, lane.cards[&alias]);
    assert_eq!(original.kind, CardKind::Chat(chat));
    assert!(store.load_card(canonical.id, None).unwrap().is_none());
}

#[test]
fn a_paired_codex_return_and_peer_close_transfer_one_recipe_in_one_checkpoint() {
    for exact_proof in [false, true] {
        let directory = tempdir().unwrap();
        let store =
            StateStore::open(directory.path().join("state.sqlite3"), boot("chat-boot")).unwrap();
        let (mut state, mut chat) = agent_workspace(crate::agent::Provider::Codex);
        let terminal = *chat.terminal.clone().unwrap();
        chat.proof = terminal.continuity.live_proof();
        let alias = state.cards[0].id;
        let mut lane = SaveLane::default();
        lane.save(&store, &state).unwrap();
        state.cards[0].kind = CardKind::Chat(chat.clone());
        lane.save(&store, &state).unwrap();

        let mut returned = terminal.clone();
        if !exact_proof {
            let mut other_daemon = returned.continuity.live_proof().unwrap();
            other_daemon.host_incarnation = HostIncarnation::new("another-daemon");
            returned.continuity = TerminalContinuity::DetachedSameBoot {
                host_session_id: other_daemon.host_session_id,
                boot_id: other_daemon.boot_id,
                host_incarnation: other_daemon.host_incarnation,
            };
        }
        state.cards[0].kind = CardKind::Terminal(returned);
        let mut canonical = state.cards[0].clone();
        canonical.id = CardId::new();
        state.cards[0].existence = Existence::Closed {
            tombstone: Tombstone {
                operation_id: Some(crate::model::OperationId::new()),
                closed_at_unix_ms: 1,
                reason: Some("pane closed in another client".into()),
            },
        };
        state.cards.push(canonical.clone());
        state.focused = Some(canonical.id);
        let result = store.save_workspace_with_terminal_panes(
            &state,
            SnapshotBase {
                workspace: lane.workspace,
                cards: &lane.cards,
            },
            &[],
            &[TerminalPaneRestoration {
                canonical: canonical.id,
                terminal: terminal.id,
                retired_terminal_panes: BTreeSet::from([alias, CardId::new()]),
            }],
        );

        let restored = store.load_workspace(state.id, None).unwrap().unwrap();
        let before = store.load_card(alias, None).unwrap().unwrap();
        let proof = terminal.continuity.live_proof().unwrap();
        let after = store.load_card(canonical.id, Some(&proof)).unwrap();
        if exact_proof {
            let commit = result.unwrap();
            assert!(commit.refused.is_empty());
            assert_eq!(before.existence, state.cards[0].existence);
            assert_eq!(before.kind, CardKind::Terminal(terminal.clone()));
            assert_eq!(after.unwrap().kind, canonical.kind);
            assert_eq!(restored.focused, Some(canonical.id));
        } else {
            assert!(matches!(result, Err(StoreError::InvalidState(_))));
            assert_eq!(before.kind, CardKind::Chat(chat));
            assert!(before.existence.is_open());
            assert_eq!(before.generation, lane.cards[&alias]);
            assert!(after.is_none());
            assert_eq!(restored.focused, Some(alias));
        }
        let inner = store.lock_inner().unwrap();
        let owner: String = inner
            .connection
            .query_row(
                "SELECT card_id FROM terminal_recipes WHERE terminal_id=?1",
                [terminal.id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            owner,
            if exact_proof { canonical.id } else { alias }.to_string()
        );
    }
}

/// A terminal ownership transfer commits with its own two panes or not at
/// all, but another pane storage refuses is set aside as in any snapshot.
/// Refusing the window for it left every other pane unsaved, and every
/// new conversation in the window unable to start, for as long as that
/// one pane stayed as it was.
#[test]
fn an_ownership_transfer_saves_the_window_around_a_refused_bystander() {
    let directory = tempdir().unwrap();
    let boot_id = boot("adoption");
    let store = StateStore::open(directory.path().join("state.sqlite3"), boot_id.clone()).unwrap();
    let mut state = workspace_with_terminal(&boot_id);
    let mut bystander = state.cards[0].clone();
    bystander.id = CardId::new();
    bystander.title = "agy".into();
    let CardKind::Terminal(agent) = &mut bystander.kind else {
        unreachable!()
    };
    agent.id = TerminalId::new();
    let agent = agent.clone();
    state.cards.push(bystander.clone());
    let mut lane = SaveLane::default();
    lane.save(&store, &state).unwrap();
    let stored_bystander = store.load_card(bystander.id, None).unwrap().unwrap().kind;

    let alias = state.cards[0].id;
    let CardKind::Terminal(session) = state.cards[0].kind.clone() else {
        unreachable!()
    };
    let canonical = CardId::new();
    let mut pane = state.cards[0].clone();
    pane.id = canonical;
    state.cards[0].existence = Existence::Closed {
        tombstone: Tombstone {
            operation_id: None,
            closed_at_unix_ms: 1,
            reason: Some("adopted".into()),
        },
    };
    state.cards.push(pane);
    state.focused = Some(canonical);
    state.chat_drafts.insert(canonical, "first message".into());
    // The bystander switched to a chat that names no conversation, which
    // storage refuses as a conversion of its terminal.
    state.cards[1].kind = CardKind::Chat(crate::chat::Session {
        native_continuity: Default::default(),
        owned_codex_listener: None,
        id: agent.id,
        launch: crate::chat::Launch {
            provider: crate::agent::Provider::Antigravity,
            recipe: agent.launch.clone(),
            session_id: None,
            draft_model: None,
        },
        proof: None,
        terminal: Some(Box::new(agent.clone())),
    });
    let adoption = TerminalPaneAdoption {
        alias,
        canonical,
        terminal: session.id,
    };
    let commit = store.save_workspace_with_terminal_adoptions(
        &state,
        SnapshotBase {
            workspace: lane.workspace,
            cards: &lane.cards,
        },
        &[adoption],
    );
    let refusal = card_refusal(commit, bystander.id);
    assert!(
        refusal
            .to_string()
            .contains("invalid chat/terminal conversion"),
        "{refusal}"
    );

    // The transfer and the rest of the window landed; the bystander kept
    // what storage held for it.
    let owner: String = store
        .lock_inner()
        .unwrap()
        .connection
        .query_row(
            "SELECT card_id FROM terminal_recipes WHERE terminal_id=?1",
            [session.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(owner, canonical.to_string());
    let restored = store.load_workspace(state.id, None).unwrap().unwrap();
    assert_eq!(restored.focused, Some(canonical));
    assert_eq!(
        restored.chat_drafts.get(&canonical).map(String::as_str),
        Some("first message")
    );
    assert_eq!(
        store.load_card(bystander.id, None).unwrap().unwrap().kind,
        stored_bystander
    );
}

/// The panes an ownership transfer moves commit together: when storage
/// refuses the canonical pane, the transfer and the rest of the window
/// are refused with it rather than committing an owner whose pane still
/// holds another terminal.
#[test]
fn an_ownership_transfer_is_refused_with_its_canonical_pane() {
    let directory = tempdir().unwrap();
    let boot_id = boot("adoption");
    let store = StateStore::open(directory.path().join("state.sqlite3"), boot_id.clone()).unwrap();
    let mut state = workspace_with_terminal(&boot_id);
    let alias = state.cards[0].id;
    let CardKind::Terminal(session) = state.cards[0].kind.clone() else {
        unreachable!()
    };
    // The canonical pane is already stored as a chat, which storage
    // refuses to turn into a terminal it never ran.
    let mut pane = state.cards[0].clone();
    pane.id = CardId::new();
    pane.kind = CardKind::Chat(crate::chat::Session {
        native_continuity: Default::default(),
        owned_codex_listener: None,
        id: TerminalId::new(),
        launch: crate::chat::Launch {
            provider: crate::agent::Provider::Claude,
            recipe: crate::model::LaunchRecipe {
                program: "claude".into(),
                arguments: Vec::new(),
                ..session.launch.clone()
            },
            session_id: None,
            draft_model: None,
        },
        proof: None,
        terminal: None,
    });
    let canonical = pane.id;
    state.cards.push(pane);
    let mut lane = SaveLane::default();
    lane.save(&store, &state).unwrap();

    state.cards[0].existence = Existence::Closed {
        tombstone: Tombstone {
            operation_id: None,
            closed_at_unix_ms: 1,
            reason: Some("adopted".into()),
        },
    };
    state.cards[1].kind = CardKind::Terminal(session.clone());
    state.focused = Some(canonical);
    let adoption = TerminalPaneAdoption {
        alias,
        canonical,
        terminal: session.id,
    };
    let refused = store
        .save_workspace_with_terminal_adoptions(
            &state,
            SnapshotBase {
                workspace: lane.workspace,
                cards: &lane.cards,
            },
            &[adoption],
        )
        .unwrap_err();
    assert!(
        matches!(&refused, StoreError::Card { card, .. } if *card == canonical),
        "{refused:?}"
    );
    let owner: String = store
        .lock_inner()
        .unwrap()
        .connection
        .query_row(
            "SELECT card_id FROM terminal_recipes WHERE terminal_id=?1",
            [session.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(owner, alias.to_string());
    assert!(
        store
            .load_card(alias, None)
            .unwrap()
            .unwrap()
            .existence
            .is_open()
    );
}

/// A restoration whose pane no longer holds its terminal has nothing left
/// to restore. The window saves without it rather than being refused.
#[test]
fn a_restoration_its_pane_no_longer_holds_does_not_refuse_the_window() {
    let directory = tempdir().unwrap();
    let boot_id = boot("restoration");
    let store = StateStore::open(directory.path().join("state.sqlite3"), boot_id.clone()).unwrap();
    let mut state = workspace_with_terminal(&boot_id);
    let mut lane = SaveLane::default();
    lane.save(&store, &state).unwrap();
    let card = state.cards[0].id;
    state.chat_drafts.insert(card, "kept".into());
    let commit = store
        .save_workspace_with_terminal_panes(
            &state,
            SnapshotBase {
                workspace: lane.workspace,
                cards: &lane.cards,
            },
            &[],
            &[TerminalPaneRestoration {
                canonical: card,
                terminal: TerminalId::new(),
                retired_terminal_panes: Default::default(),
            }],
        )
        .unwrap();
    assert!(commit.refused.is_empty(), "{commit:?}");
    let restored = store.load_workspace(state.id, None).unwrap().unwrap();
    assert_eq!(
        restored.chat_drafts.get(&card).map(String::as_str),
        Some("kept")
    );
}

#[test]
fn canonical_terminal_adoption_is_atomic_and_preserves_history() {
    let directory = tempdir().unwrap();
    let boot_id = boot("adoption");
    let store = StateStore::open(directory.path().join("state.sqlite3"), boot_id.clone()).unwrap();
    let mut state = workspace_with_terminal(&boot_id);
    let mut lane = SaveLane::default();
    lane.save(&store, &state).unwrap();
    let alias = state.cards[0].id;
    let CardKind::Terminal(session) = state.cards[0].kind.clone() else {
        panic!()
    };
    let canonical = CardId::new();
    let mut pane = state.cards[0].clone();
    pane.id = canonical;
    state.cards[0].existence = Existence::Closed {
        tombstone: Tombstone {
            operation_id: None,
            closed_at_unix_ms: 1,
            reason: Some("adopted".into()),
        },
    };
    state.cards.push(pane);
    state.focused = Some(canonical);
    state.chat_drafts.insert(canonical, "draft".into());
    let adoption = TerminalPaneAdoption {
        alias,
        canonical,
        terminal: session.id,
    };
    assert!(
        store
            .save_workspace(
                &state,
                SnapshotBase {
                    workspace: lane.workspace,
                    cards: &lane.cards
                }
            )
            .is_err()
    );
    let stale = store.save_workspace_with_terminal_adoptions(
        &state,
        SnapshotBase {
            workspace: 0,
            cards: &lane.cards,
        },
        &[adoption],
    );
    assert!(stale.is_err());
    assert!(
        store
            .load_card(alias, None)
            .unwrap()
            .unwrap()
            .existence
            .is_open()
    );
    let commit = store
        .save_workspace_with_terminal_adoptions(
            &state,
            SnapshotBase {
                workspace: lane.workspace,
                cards: &lane.cards,
            },
            &[adoption],
        )
        .unwrap();
    lane.workspace = commit.generation;
    lane.cards = commit.card_generations;
    let old = store.load_card(alias, None).unwrap().unwrap();
    assert!(!old.existence.is_open());
    assert!(
        matches!(old.kind,CardKind::Terminal(ref old) if old.id==session.id && old.transcript_path==session.transcript_path)
    );
    let restored = store.load_workspace(state.id, None).unwrap().unwrap();
    assert_eq!(restored.focused, Some(canonical));
    assert_eq!(
        restored.chat_drafts.get(&canonical).map(String::as_str),
        Some("draft")
    );
    let inner = store.lock_inner().unwrap();
    let owner: String = inner
        .connection
        .query_row(
            "SELECT card_id FROM terminal_recipes WHERE terminal_id=?1",
            [session.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(owner, canonical.to_string());
    let transcript: String = inner
        .connection
        .query_row(
            "SELECT path_json FROM transcript_metadata WHERE terminal_id=?1",
            [session.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert!(transcript.contains("transcript"));
    drop(inner);
    let replay = store
        .save_workspace_with_terminal_adoptions(
            &state,
            SnapshotBase {
                workspace: lane.workspace,
                cards: &lane.cards,
            },
            &[adoption],
        )
        .unwrap();
    lane.workspace = replay.generation;
    lane.cards = replay.card_generations;
    lane.save(&store, &state).unwrap();
}

/// Tracks base generations across successive saves the way the writer lane
/// in `session` does, so tests exercise the same call shape production does.
#[derive(Debug, Default)]
struct SaveLane {
    workspace: u64,
    cards: BTreeMap<CardId, u64>,
}

fn refused_terminal_owner_fixture(
    store: &StateStore,
    boot_id: &BootId,
) -> (WorkspaceState, SaveLane, TerminalPaneAdoption) {
    let mut state = workspace_with_terminal(boot_id);
    let mut lane = SaveLane::default();
    lane.save(store, &state).unwrap();
    state.cards[0].title = "Archived shell".into();
    state.cards[0].existence = Existence::Closed {
        tombstone: Tombstone {
            operation_id: None,
            closed_at_unix_ms: 784,
            reason: Some("user closed".into()),
        },
    };
    state.focused = None;
    lane.save(store, &state).unwrap();
    let mut live = state.cards[0].clone();
    live.id = CardId::new();
    live.generation = 0;
    live.title = "Unsaved live shell".into();
    live.existence = Existence::Open;
    let CardKind::Terminal(terminal) = &live.kind else {
        unreachable!()
    };
    let recovery = TerminalPaneAdoption {
        alias: state.cards[0].id,
        canonical: live.id,
        terminal: terminal.id,
    };
    state
        .chat_drafts
        .insert(live.id, "Unsent work that must survive recovery".into());
    state
        .card_scopes
        .insert(live.id, PathBuf::from("/owned-project"));
    state.focused = Some(live.id);
    state.cards.push(live);
    let refusal = card_refusal(lane.save(store, &state), recovery.canonical);
    assert!(refusal.to_string().contains("already belongs to card"));
    (state, lane, recovery)
}

#[test]
fn ownership_recovery_saves_the_new_pane_and_preserves_its_closed_history() {
    let directory = tempdir().unwrap();
    let boot_id = boot("reviewed-recovery");
    let store = StateStore::open(directory.path().join("state.sqlite3"), boot_id.clone()).unwrap();
    let (state, lane, recovery) = refused_terminal_owner_fixture(&store, &boot_id);
    let archived = state.cards[0].clone();
    let commit = store
        .save_workspace_recovering_terminal_owner(
            &state,
            SnapshotBase {
                workspace: lane.workspace,
                cards: &lane.cards,
            },
            recovery,
        )
        .unwrap();
    assert!(commit.card_generations.contains_key(&recovery.canonical));
    let restored = store.load_workspace(state.id, None).unwrap().unwrap();
    assert_eq!(restored.chat_drafts, state.chat_drafts);
    assert_eq!(restored.card_scopes, state.card_scopes);
    assert_eq!(restored.focused, Some(recovery.canonical));
    let old = store.load_card(recovery.alias, None).unwrap().unwrap();
    assert_eq!(old.title, archived.title);
    assert_eq!(old.existence, archived.existence);
    assert_eq!(old.kind, archived.kind);
    let inner = store.lock_inner().unwrap();
    let owner: String = inner
        .connection
        .query_row(
            "SELECT card_id FROM terminal_recipes WHERE terminal_id=?1",
            [recovery.terminal.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(owner, recovery.canonical.to_string());
    assert_eq!(
        load_terminal_record(&inner.connection, recovery.canonical).unwrap(),
        match &state.cards[1].kind {
            CardKind::Terminal(session) => session.clone(),
            _ => unreachable!(),
        }
    );
}

#[test]
fn ownership_recovery_rechecks_closed_owner_evidence_and_new_target() {
    for case in [
        "open owner",
        "changed tombstone",
        "stale source",
        "forged continuity",
        "saved target",
    ] {
        let directory = tempdir().unwrap();
        let boot_id = boot(case);
        let store =
            StateStore::open(directory.path().join("state.sqlite3"), boot_id.clone()).unwrap();
        let (mut state, lane, recovery) = refused_terminal_owner_fixture(&store, &boot_id);
        match case {
            "open owner" | "changed tombstone" => {
                let existence = if case == "open owner" {
                    Existence::Open
                } else {
                    Existence::Closed {
                        tombstone: Tombstone {
                            operation_id: None,
                            closed_at_unix_ms: 999,
                            reason: None,
                        },
                    }
                };
                store
                    .lock_inner()
                    .unwrap()
                    .connection
                    .execute(
                        "UPDATE cards SET existence_json=?1 WHERE card_id=?2",
                        params![to_json(&existence).unwrap(), recovery.alias.to_string()],
                    )
                    .unwrap();
            }
            "stale source" => {
                store
                    .lock_inner()
                    .unwrap()
                    .connection
                    .execute(
                        "UPDATE cards SET generation=generation+1 WHERE card_id=?1",
                        [recovery.alias.to_string()],
                    )
                    .unwrap();
            }
            "forged continuity" => {
                for card in &mut state.cards {
                    let CardKind::Terminal(session) = &mut card.kind else {
                        unreachable!()
                    };
                    session.continuity = TerminalContinuity::Live {
                        boot_id: boot_id.clone(),
                        host_session_id: HostSessionId::new("unreviewed"),
                        host_incarnation: HostIncarnation::new("unreviewed"),
                    };
                }
            }
            "saved target" => {
                let mut saved = state.clone();
                saved.cards[1].kind = CardKind::Settings;
                store
                    .save_workspace(
                        &saved,
                        SnapshotBase {
                            workspace: lane.workspace,
                            cards: &lane.cards,
                        },
                    )
                    .unwrap();
            }
            _ => unreachable!(),
        }
        let before = store.stored_generations(state.id).unwrap();
        assert!(
            store
                .save_workspace_recovering_terminal_owner(
                    &state,
                    SnapshotBase {
                        workspace: lane.workspace,
                        cards: &lane.cards
                    },
                    recovery
                )
                .is_err(),
            "{case}"
        );
        assert_eq!(
            store.stored_generations(state.id).unwrap(),
            before,
            "{case}"
        );
        let owner: String = store
            .lock_inner()
            .unwrap()
            .connection
            .query_row(
                "SELECT card_id FROM terminal_recipes WHERE terminal_id=?1",
                [recovery.terminal.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(owner, recovery.alias.to_string(), "{case}");
    }
}

#[test]
fn ownership_recovery_rolls_back_the_transfer_when_the_full_snapshot_is_refused() {
    let directory = tempdir().unwrap();
    let boot_id = boot("atomic-recovery");
    let store = StateStore::open(directory.path().join("state.sqlite3"), boot_id.clone()).unwrap();
    let (mut state, lane, recovery) = refused_terminal_owner_fixture(&store, &boot_id);
    let mut invalid = state.cards[1].clone();
    invalid.id = CardId::new();
    invalid.kind = CardKind::Settings;
    invalid.width_fraction = 0.0;
    state.cards.push(invalid);
    let before = store.load_card(recovery.alias, None).unwrap().unwrap();
    assert!(
        store
            .save_workspace_recovering_terminal_owner(
                &state,
                SnapshotBase {
                    workspace: lane.workspace,
                    cards: &lane.cards
                },
                recovery
            )
            .is_err()
    );
    assert!(store.load_card(recovery.canonical, None).unwrap().is_none());
    assert_eq!(
        store.load_card(recovery.alias, None).unwrap().unwrap(),
        before
    );
    assert_eq!(
        store.stored_generations(state.id).unwrap().workspace,
        lane.workspace
    );
    assert_eq!(
        load_terminal_record(&store.lock_inner().unwrap().connection, recovery.alias)
            .unwrap()
            .id,
        recovery.terminal
    );
}

impl SaveLane {
    fn save(&mut self, store: &StateStore, state: &WorkspaceState) -> Result<WorkspaceCommit> {
        let commit = store.save_workspace(
            state,
            SnapshotBase {
                workspace: self.workspace,
                cards: &self.cards,
            },
        )?;
        self.workspace = commit.generation;
        self.cards.clone_from(&commit.card_generations);
        Ok(commit)
    }
}

#[test]
fn workspace_history_commits_restores_and_defaults_for_legacy_navigation() {
    let directory = tempdir().unwrap();
    let database = directory.path().join("history.sqlite3");
    let boot_id = boot("history-boot");
    let store = StateStore::open(&database, boot_id.clone()).unwrap();
    let mut workspace = workspace_with_terminal(&boot_id);
    workspace.workspace_history = vec![
        WorkspaceDestination::Channel(ChannelId::new()),
        WorkspaceDestination::Worktree(WorktreeId::new()),
        WorkspaceDestination::Folder(ProjectId::new()),
    ];
    SaveLane::default().save(&store, &workspace).unwrap();
    drop(store);
    let store = StateStore::open(&database, boot_id).unwrap();
    assert_eq!(
        store
            .load_workspace(workspace.id, None)
            .unwrap()
            .unwrap()
            .workspace_history,
        workspace.workspace_history
    );
    assert_eq!(
        store
            .load_workspace_manifest(workspace.id)
            .unwrap()
            .unwrap()
            .workspace_history,
        workspace.workspace_history
    );
    drop(store);
    let db = Connection::open(&database).unwrap();
    db.execute(
        "DELETE FROM metadata WHERE key=?1",
        [format!(
            "workspace:{}:navigation:workspace_history",
            workspace.id
        )],
    )
    .unwrap();
    drop(db);
    let store = StateStore::open(&database, boot("history-boot")).unwrap();
    assert!(
        store
            .load_workspace(workspace.id, None)
            .unwrap()
            .unwrap()
            .workspace_history
            .is_empty()
    );
    let mut legacy = serde_json::to_value(&workspace).unwrap();
    legacy.as_object_mut().unwrap().remove("workspace_history");
    assert!(
        serde_json::from_value::<WorkspaceState>(legacy)
            .unwrap()
            .workspace_history
            .is_empty()
    );
}

#[test]
fn unread_agent_updates_survive_autosave_restore_and_read() {
    let directory = tempdir().unwrap();
    let database = directory.path().join("state.db");
    let boot_id = boot("unread");
    let store = StateStore::open(&database, boot_id.clone()).unwrap();
    let mut workspace = workspace_with_terminal(&boot_id);
    let card = workspace.cards[0].id;
    workspace
        .agent_updates
        .insert(card, Some((ProjectId::new(), WorktreeId::new())));
    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();
    drop(store);
    let store = StateStore::open(&database, boot_id.clone()).unwrap();
    assert_eq!(
        store
            .load_workspace(workspace.id, None)
            .unwrap()
            .unwrap()
            .agent_updates,
        workspace.agent_updates
    );
    assert_eq!(
        store
            .load_workspace_manifest(workspace.id)
            .unwrap()
            .unwrap()
            .agent_updates,
        workspace.agent_updates
    );
    workspace.agent_updates.clear();
    lane.save(&store, &workspace).unwrap();
    drop(store);
    let store = StateStore::open(&database, boot_id).unwrap();
    assert!(
        store
            .load_workspace(workspace.id, None)
            .unwrap()
            .unwrap()
            .agent_updates
            .is_empty()
    );
}

#[test]
fn unread_agent_updates_cold_restore_drops_unreadable_closed_and_missing_owners() {
    let directory = tempdir().unwrap();
    let database = directory.path().join("partial.db");
    let boot_id = boot("partial-unread");
    let store = StateStore::open(&database, boot_id.clone()).unwrap();
    let mut workspace = workspace_with_terminal(&boot_id);
    let survivor = workspace.cards[0].id;
    let survivor_owner = (ProjectId::new(), WorktreeId::new());
    let mut broken = workspace.cards[0].clone();
    broken.id = CardId::new();
    let broken_id = broken.id;
    let broken_terminal = TerminalId::new();
    let CardKind::Terminal(session) = &mut broken.kind else {
        unreachable!()
    };
    session.id = broken_terminal;
    session.transcript_path = None;
    let mut closed = broken.clone();
    closed.id = CardId::new();
    let closed_id = closed.id;
    closed.existence = Existence::Closed {
        tombstone: Tombstone {
            operation_id: None,
            closed_at_unix_ms: 1,
            reason: None,
        },
    };
    let CardKind::Terminal(session) = &mut closed.kind else {
        unreachable!()
    };
    session.id = TerminalId::new();
    workspace.cards.extend([broken, closed]);
    workspace.agent_updates = BTreeMap::from([
        (survivor, Some(survivor_owner)),
        (broken_id, Some((ProjectId::new(), WorktreeId::new()))),
        (closed_id, Some((ProjectId::new(), WorktreeId::new()))),
        (CardId::new(), Some((ProjectId::new(), WorktreeId::new()))),
    ]);
    SaveLane::default().save(&store, &workspace).unwrap();
    drop(store);
    let db = Connection::open(&database).unwrap();
    db.execute(
        "DELETE FROM terminal_recipes WHERE terminal_id=?1",
        [broken_terminal.to_string()],
    )
    .unwrap();
    drop(db);
    let store = StateStore::open(&database, boot_id).unwrap();
    let restored = store
        .load_workspace_restored(workspace.id, None)
        .unwrap()
        .unwrap();
    assert_eq!(restored.warnings.len(), 1);
    assert_eq!(restored.warnings[0].card, broken_id);
    assert!(!restored.state.cards.iter().any(|card| card.id == broken_id));
    assert_eq!(
        restored.state.agent_updates,
        BTreeMap::from([(survivor, Some(survivor_owner))])
    );
}

#[test]
fn unread_agent_updates_legacy_workspace_metadata_defaults_to_read() {
    let directory = tempdir().unwrap();
    let database = directory.path().join("legacy.db");
    let boot_id = boot("unread-legacy");
    let store = StateStore::open(&database, boot_id.clone()).unwrap();
    let mut workspace = workspace_with_terminal(&boot_id);
    workspace.agent_updates.insert(workspace.cards[0].id, None);
    SaveLane::default().save(&store, &workspace).unwrap();
    drop(store);
    let db = Connection::open(&database).unwrap();
    db.execute(
        "DELETE FROM metadata WHERE key=?1",
        [format!(
            "workspace:{}:navigation:agent_updates",
            workspace.id
        )],
    )
    .unwrap();
    drop(db);
    let store = StateStore::open(&database, boot_id).unwrap();
    assert!(
        store
            .load_workspace(workspace.id, None)
            .unwrap()
            .unwrap()
            .agent_updates
            .is_empty()
    );
    let mut legacy = serde_json::to_value(&workspace).unwrap();
    legacy.as_object_mut().unwrap().remove("agent_updates");
    assert!(
        serde_json::from_value::<WorkspaceState>(legacy)
            .unwrap()
            .agent_updates
            .is_empty()
    );
}

#[test]
fn workspace_managed_image_drafts_roundtrip_additive_metadata_and_legacy_absence() {
    let directory = tempdir().unwrap();
    let boot_id = boot("image-draft-boot");
    let store = StateStore::open(
        directory.path().join("image-drafts.sqlite3"),
        boot_id.clone(),
    )
    .unwrap();
    let mut workspace = workspace_with_terminal(&boot_id);
    let card = workspace.cards[0].id;
    let reference = crate::chat::ImageReference {
        id: uuid::Uuid::new_v4(),
        number: 37,
        device: uuid::Uuid::new_v4(),
        name: "literal {draft} *.png".into(),
        sha256: "a".repeat(64),
        extension: "png".into(),
    };
    let image = crate::chat::Attachment {
        path: "/private/owned/image.png".into(),
        reference: Some(reference.clone()),
    };
    workspace
        .chat_drafts
        .insert(card, format!("Keep {}", reference.token()));
    workspace
        .chat_draft_attachments
        .insert(card, vec![image.clone()]);
    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();
    assert_eq!(
        store
            .load_workspace(workspace.id, None)
            .unwrap()
            .unwrap()
            .chat_draft_attachments[&card],
        [image.clone()]
    );
    assert_eq!(
        store
            .load_workspace_manifest(workspace.id)
            .unwrap()
            .unwrap()
            .chat_draft_attachments[&card],
        [image]
    );
    let mut legacy = serde_json::to_value(&workspace).unwrap();
    legacy
        .as_object_mut()
        .unwrap()
        .remove("chat_draft_attachments");
    assert!(
        serde_json::from_value::<WorkspaceState>(legacy)
            .unwrap()
            .chat_draft_attachments
            .is_empty()
    );
    workspace.chat_draft_attachments.clear();
    lane.save(&store, &workspace).unwrap();
    assert!(
        store
            .load_workspace(workspace.id, None)
            .unwrap()
            .unwrap()
            .chat_draft_attachments
            .is_empty()
    );
}

#[test]
fn workspace_chat_drafts_commit_and_restore_with_terminal_cards() {
    let directory = tempdir().unwrap();
    let boot_id = boot("draft-boot");
    let store = StateStore::open(directory.path().join("drafts.sqlite3"), boot_id.clone()).unwrap();
    let mut workspace = workspace_with_terminal(&boot_id);
    let card = workspace.cards[0].id;
    workspace
        .chat_drafts
        .insert(card, "unfinished\nmessage".into());
    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();
    let restored = store.load_workspace(workspace.id, None).unwrap().unwrap();
    assert_eq!(
        restored.chat_drafts.get(&card).unwrap(),
        "unfinished\nmessage"
    );
    assert_eq!(
        store
            .load_workspace_manifest(workspace.id)
            .unwrap()
            .unwrap()
            .chat_drafts,
        workspace.chat_drafts
    );

    workspace.chat_drafts.clear();
    lane.save(&store, &workspace).unwrap();
    assert!(
        store
            .load_workspace(workspace.id, None)
            .unwrap()
            .unwrap()
            .chat_drafts
            .is_empty()
    );
}

/// The cleanup of closed device windows goes by these fields to tell whether
/// a store holds something typed in a chat, so a new one belongs in a list.
#[test]
fn every_saved_chat_field_says_whether_it_holds_what_was_typed() {
    const WITHOUT_TEXT: [&str; 9] = [
        "chat_draft_deliveries",
        "chat_drafts_sending",
        "chat_draft_models",
        "chat_next_choices",
        "stopping_chats",
        "pending_chat_close_acknowledgements",
        "pending_chat_pane_removals",
        "pending_chat_admissions",
        "history_chat_readers",
    ];
    let directory = tempdir().unwrap();
    let boot_id = boot("chat-fields");
    let store = StateStore::open(directory.path().join("fields.sqlite3"), boot_id.clone()).unwrap();
    SaveLane::default()
        .save(&store, &workspace_with_terminal(&boot_id))
        .unwrap();
    let inner = store.lock_inner().unwrap();
    let mut statement = inner
        .connection
        .prepare("SELECT key, value FROM metadata WHERE key LIKE '%:navigation:%'")
        .unwrap();
    let saved = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .unwrap()
        .map(|row| {
            let (key, value) = row.unwrap();
            (key.rsplit(':').next().unwrap().to_owned(), value)
        })
        .collect::<BTreeMap<_, _>>();
    for field in crate::model::UNSENT_CHAT_FIELDS {
        assert!(
            matches!(saved[field].as_str(), "{}" | "[]"),
            "{field} is saved, and empty when nothing was typed"
        );
    }
    for field in saved.keys() {
        assert!(
            !["chat", "draft", "prompt"]
                .iter()
                .any(|word| field.contains(word))
                || crate::model::UNSENT_CHAT_FIELDS.contains(&field.as_str())
                || WITHOUT_TEXT.contains(&field.as_str()),
            "can {field} hold what was typed in a chat?"
        );
    }
}

/// What was typed on a candidate or for a saved command is restored with the
/// window, down to the request nobody confirmed, and goes once it is sent.
#[test]
fn unsent_feedback_and_command_text_survive_a_restart() {
    use crate::{
        candidates::{
            CommentOutcome, Feedback, FeedbackDestination, InlineComment, SentComment,
            UnconfirmedFeedback, UnsentFeedback,
        },
        commands::{RunRequest, SubjectKind, UnsentRun},
        model::{UnsentCommit, UnsentText},
    };
    let directory = tempdir().unwrap();
    let boot_id = boot("unsent-text-boot");
    let store = StateStore::open(directory.path().join("unsent.sqlite3"), boot_id.clone()).unwrap();
    let mut workspace = workspace_with_terminal(&boot_id);
    let command = uuid::Uuid::from_u128(2);
    let destination = FeedbackDestination::NewSession {
        provider: Some(crate::agent::Provider::Claude),
        account: None,
    };
    let unsent = UnsentText {
        feedback: BTreeMap::from([(
            uuid::Uuid::from_u128(1),
            UnsentFeedback {
                comment: "Split this function".into(),
                destination: Some(destination.clone()),
                review: vec![InlineComment {
                    file: "src/lib.rs".into(),
                    line: 3,
                    commit: "a".repeat(40),
                    text: "Rename this".into(),
                }],
                unconfirmed: Some(UnconfirmedFeedback {
                    id: uuid::Uuid::from_u128(3),
                    feedback: Feedback::Comment("Split this function".into()),
                    destination,
                    failure: None,
                }),
            },
        )]),
        comments: vec![
            SentComment {
                id: uuid::Uuid::from_u128(5),
                pull_request: "https://github.com/o/r/pull/7".into(),
                text: "Split this function".into(),
                outcome: CommentOutcome::NotSent("no agent".into()),
            },
            SentComment {
                id: uuid::Uuid::from_u128(6),
                pull_request: "https://github.com/o/r/pull/8".into(),
                text: "Rename this".into(),
                outcome: CommentOutcome::Sending,
            },
        ],
        comment_chats: BTreeMap::from([(
            "https://github.com/o/r/pull/9".into(),
            vec!["cagents-pull-request-comment:9".into()],
        )]),
        agreed_bots: BTreeMap::from([(uuid::Uuid::from_u128(11), "ab12".into())]),
        runs: BTreeMap::from([(
            command,
            UnsentRun {
                subject: Some((SubjectKind::Issue, "42".into())),
                held: false,
                input: "why is CI red".into(),
                project: Some("/work/app".into()),
                unconfirmed: Some(RunRequest {
                    command,
                    revision: 1,
                    subject: None,
                    input: Some("why is CI red".into()),
                    project: None,
                    agent: None,
                    idempotency_key: uuid::Uuid::from_u128(4),
                    account: None,
                }),
            },
        )]),
        commits: BTreeMap::from([(
            "/work/app".into(),
            UnsentCommit {
                message: "Fix startup\n\nThe daemon answers first.".into(),
                amend: true,
                amends: Some("a".repeat(40)),
                prepared: None,
            },
        )]),
        device_commits: vec![crate::model::UnsentDeviceCommit {
            device: Some("workstation".into()),
            directory: "/remote/kernel".into(),
            message: "Tune the kernel".into(),
        }],
        pull_requests: vec![crate::model::UnsentPullRequest {
            project: crate::model::ProjectId::new(),
            worktree: Some("/work/app".into()),
            branch: "topic".into(),
            base: "main".into(),
            head: "topic".into(),
            title: "Fix startup".into(),
            body: "The daemon answers first.".into(),
            draft: true,
            candidate: None,
            sent: true,
        }],
        merges: vec![crate::model::UnsentMerge {
            pull_request: crate::github::PullRequestKey::from_url(
                "https://github.com/acme/app/pull/7",
            )
            .unwrap(),
            suggested: crate::github::merging::MergeMessage {
                title: "Fix startup (#7)".into(),
                body: String::new(),
            },
            message: crate::github::merging::MergeMessage {
                title: "Answer before the window opens (#7)".into(),
                body: "The daemon answers first.".into(),
            },
            earlier: vec![crate::model::MergeEdit {
                suggested: crate::github::merging::MergeMessage::default(),
                message: crate::github::merging::MergeMessage {
                    title: "Start faster (#7)".into(),
                    body: String::new(),
                },
            }],
        }],
        answers: vec![crate::model::UnsentAnswer {
            chat: TerminalId::new(),
            request: "1".into(),
            field: "report".into(),
            asked: "Which report?".into(),
            values: vec!["The second".into()],
            typed: Some(0),
            sent: true,
        }],
        automations: vec![
            crate::automations::UnsentAutomation {
                base: Some((uuid::Uuid::from_u128(5), 2)),
                saved: crate::automations::builtin::default(
                    crate::automations::builtin::MERGED_WORKTREES,
                    crate::agent_execution::Target {
                        repository: "/work/app".into(),
                        directory: "/work/app".into(),
                        placement: None,
                    },
                )
                .map(Box::new),
                replaces: true,
                builtin: None,
                name: "Morning review".into(),
                prompt: "Read the failed checks.".into(),
                command: Some(crate::automations::CommandChoice {
                    id: uuid::Uuid::from_u128(7),
                    name: "Ask the codebase".into(),
                    revision: None,
                    input: Some("Which checks fail?".into()),
                    question: Some("Question".into()),
                }),
                agent: crate::commands::UnsentAgent {
                    provider: crate::agent::Provider::Claude,
                    model: "opus".into(),
                    custom_model: false,
                    effort: Some("high".into()),
                    permission: String::new(),
                },
                account: None,
                account_chosen: false,
                target: Some(crate::agent_execution::Target {
                    repository: "/work/app".into(),
                    directory: "/work/app".into(),
                    placement: None,
                }),
                trigger: "On a schedule".into(),
                schedule: "Every day".into(),
                scope: crate::automations::PromptScope::Everywhere,
                at_once: 1,
                timezone: "UTC".into(),
                time: "09:".into(),
                minute: "0".into(),
                cron: String::new(),
                weekday: 0,
                visibility: crate::automations::Visibility::Headfull,
                reuse: true,
                reuse_minutes: Some(30),
                precheck: false,
                shell: String::new(),
                timeout: "30".into(),
                pinned: false,
                project_agnostic: false,
                extra_triggers: Vec::new(),
                trigger_ids: Vec::new(),
                last_trigger_id: 0,
                trigger_label: String::new(),
                trigger_command: String::new(),
                trigger_interval: String::new(),
                trigger_timeout: String::new(),
                devices: Some(crate::automations::UnsentDevices {
                    every: false,
                    devices: vec!["laptop".into()],
                    by_hand: vec!["laptop".into()],
                }),
            },
            crate::automations::UnsentAutomation {
                base: None,
                saved: None,
                replaces: false,
                builtin: None,
                name: "WhatsApp Bot".into(),
                prompt: "Triage incoming messages.".into(),
                command: None,
                agent: crate::commands::UnsentAgent {
                    provider: crate::agent::Provider::Claude,
                    model: "sonnet".into(),
                    custom_model: false,
                    effort: None,
                    permission: String::new(),
                },
                account: None,
                account_chosen: false,
                target: None,
                trigger: "External".into(),
                schedule: String::new(),
                scope: crate::automations::PromptScope::Everywhere,
                at_once: 1,
                timezone: "UTC".into(),
                time: String::new(),
                minute: String::new(),
                cron: String::new(),
                weekday: 0,
                visibility: crate::automations::Visibility::Headless,
                reuse: true,
                reuse_minutes: Some(60),
                precheck: false,
                shell: String::new(),
                timeout: "30".into(),
                pinned: true,
                project_agnostic: true,
                extra_triggers: vec![
                    crate::automations::When::External {
                        label: Some("wacli-ai".into()),
                    },
                    crate::automations::When::ShellCommand {
                        command: "wacli-ai poll".into(),
                        interval_seconds: 60,
                        timeout_seconds: 15,
                    },
                ],
                trigger_ids: vec![1, 3, 4],
                last_trigger_id: 5,
                trigger_label: "wacli-ai".into(),
                trigger_command: "wacli-ai poll".into(),
                trigger_interval: "60".into(),
                trigger_timeout: "15".into(),
                devices: None,
            },
        ],
        commands: vec![crate::commands::UnsentCommand {
            base: None,
            name: "Triage".into(),
            description: String::new(),
            accepts: crate::commands::Accepts::Issue,
            asks: false,
            input_label: String::new(),
            prompt: "Sort {{issue.url}}".into(),
            agents: vec![crate::commands::UnsentAgent {
                provider: crate::agent::Provider::Claude,
                model: "opus".into(),
                custom_model: false,
                effort: Some("high".into()),
                permission: String::new(),
            }],
            automatic: true,
            pinned: Vec::new(),
            background: false,
            request: uuid::Uuid::from_u128(6),
            attempted: None,
        }],
        chat: None,
        chat_picture: Some("b".repeat(64)),
        page_chats: BTreeMap::new(),
    };
    workspace.unsent_text = unsent.clone();
    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();
    let restored = store.load_workspace(workspace.id, None).unwrap().unwrap();
    assert_eq!(restored.unsent_text, unsent);

    // A new window starts from a copy of this one, without what only one of
    // them may send.
    let copy = directory.path().join("window/copy.sqlite3");
    StateStore::copy_snapshot(&directory.path().join("unsent.sqlite3"), &copy).unwrap();
    let copied = StateStore::open(&copy, boot_id)
        .unwrap()
        .load_workspace(workspace.id, None)
        .unwrap()
        .unwrap();
    assert!(copied.unsent_text.is_empty());
    assert_eq!(copied.cards.len(), workspace.cards.len());

    workspace.unsent_text = UnsentText::default();
    lane.save(&store, &workspace).unwrap();
    let restored = store.load_workspace(workspace.id, None).unwrap().unwrap();
    assert!(restored.unsent_text.is_empty());
}

/// A message waiting in a chat goes by itself, so only the window it was
/// written in keeps it waiting. A copy that had it too would send what that
/// window's reader took back.
#[test]
fn a_copied_window_leaves_waiting_messages_to_the_window_they_were_written_in() {
    use crate::model::{HeldFor, HeldPromptAnchor, UpdateHeldPrompt};

    let directory = tempdir().unwrap();
    let path = directory.path().join("source.sqlite3");
    let store = StateStore::open(&path, boot("chat-boot")).unwrap();
    let (mut workspace, source) = agent_workspace(crate::agent::Provider::Claude);
    let chat = workspace.cards[0].id;
    let anchor = HeldPromptAnchor::new(&source, Some("u-1".into()));
    assert!(anchor.is_some());
    workspace.cards[0].kind = CardKind::Chat(source);
    let prompt = |text: &str, anchor| UpdateHeldPrompt {
        text: text.into(),
        anchor,
        held_for: HeldFor::Turn,
        unsent: true,
        ..Default::default()
    };
    let queue = vec![
        prompt("then run the tests", anchor),
        prompt("place unknown", None),
    ];
    workspace.chat_update_held.insert(chat, queue.clone());
    workspace.chat_drafts.insert(chat, "typed since".into());
    SaveLane::default().save(&store, &workspace).unwrap();

    let copy = directory.path().join("window/copy.sqlite3");
    StateStore::copy_snapshot(&path, &copy).unwrap();
    let copied = StateStore::open(&copy, boot("chat-boot"))
        .unwrap()
        .load_workspace(workspace.id, None)
        .unwrap()
        .unwrap();
    assert!(
        copied.chat_update_held.is_empty(),
        "{:?}",
        copied.chat_update_held
    );
    assert_eq!(
        copied.chat_drafts[&chat], "place unknown\ntyped since",
        "a draft goes only when its reader sends it"
    );

    let kept = store.load_workspace(workspace.id, None).unwrap().unwrap();
    assert_eq!(kept.chat_update_held[&chat], queue);
    assert_eq!(kept.chat_drafts[&chat], "typed since");
}

/// Unsent text in a form this build doesn't know costs the window nothing
/// else, and stays for the build that wrote it.
#[test]
fn unsent_text_this_build_cannot_read_does_not_keep_the_window_from_loading() {
    let directory = tempdir().unwrap();
    let boot_id = boot("unread-text-boot");
    let path = directory.path().join("unread.sqlite3");
    let store = StateStore::open(&path, boot_id.clone()).unwrap();
    let workspace = workspace_with_terminal(&boot_id);
    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();
    let key = unsent_text_key(&workspace.id.to_string());
    let newer = r#"{"feedback":"written another way"}"#;
    Connection::open(&path)
        .unwrap()
        .execute(
            "UPDATE metadata SET value = ?2 WHERE key = ?1",
            [key.as_str(), newer],
        )
        .unwrap();
    let restored = store.load_workspace(workspace.id, None).unwrap().unwrap();
    assert!(restored.unsent_text.is_empty());
    assert_eq!(restored.cards.len(), workspace.cards.len());

    lane.save(&store, &restored).unwrap();
    let kept: String = Connection::open(&path)
        .unwrap()
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            [key.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(kept, newer);
}

/// A closed chat's draft is restored for reopening its conversation,
/// after a restart too, however many others the window keeps.
#[test]
fn kept_chat_drafts_survive_a_restart() {
    use crate::model::{KeptChatDraft, SentAfter};
    let directory = tempdir().unwrap();
    let boot_id = boot("closed-draft-boot");
    let store = StateStore::open(directory.path().join("closed.sqlite3"), boot_id.clone()).unwrap();
    let mut workspace = workspace_with_terminal(&boot_id);
    let closed = CardId::new();
    let CardKind::Terminal(terminal) = &workspace.cards[0].kind else {
        unreachable!();
    };
    let returned_terminal = terminal.id;
    let (_, source) = agent_workspace(crate::agent::Provider::Claude);
    let now = now_unix_ms();
    workspace.cards.push(CardState {
        id: closed,
        kind: CardKind::Chat(source.clone()),
        existence: Existence::Closed {
            tombstone: crate::model::Tombstone {
                closed_at_unix_ms: now,
                operation_id: None,
                reason: None,
            },
        },
        ..workspace.cards[0].clone()
    });
    let draft = |text: &str, at: i64| KeptChatDraft {
        text: text.into(),
        attachments: Vec::new(),
        waiting: vec![crate::chat::QueuedMessage {
            id: "queued-1".into(),
            text: "queued".into(),
            editable: true,
            delivery: Default::default(),
            attachments: Vec::new(),
        }],
        confirmed_waiting: None,
        restored_queue: None,
        sending: true,
        sent_after: SentAfter::Same("user-1".into()),
        closed_at_unix_ms: at,
        returned_terminal: None,
        unconfirmed: Vec::new(),
        unsent_attachments: false,
    };
    let returned = KeptChatDraft {
        returned_terminal: Some(returned_terminal),
        ..draft("unsent", now)
    };
    workspace.kept_chat_drafts.insert(closed, returned.clone());
    let others = 2 * KeptChatDraft::RECEIPT_LIMIT;
    for index in 0..others {
        workspace
            .kept_chat_drafts
            .insert(CardId::new(), draft("older", now - 1 - index as i64));
    }
    let expired = CardId::new();
    workspace.kept_chat_drafts.insert(
        expired,
        draft("expired", now - KeptChatDraft::RETENTION_MS - 60_000),
    );
    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();
    let restored = store.load_workspace(workspace.id, None).unwrap().unwrap();
    assert_eq!(restored.kept_chat_drafts.len(), others + 1);
    assert_eq!(restored.kept_chat_drafts[&closed], returned);
    let saved = store.saved_conversations().unwrap();
    assert_eq!(saved[0].card, closed);
    assert_eq!(saved[0].session, source);
    assert!(!saved[0].open);
    assert!(
        !restored.kept_chat_drafts.contains_key(&expired),
        "a draft past its retention is not kept"
    );

    workspace.kept_chat_drafts.clear();
    lane.save(&store, &workspace).unwrap();
    assert!(
        store
            .load_workspace(workspace.id, None)
            .unwrap()
            .unwrap()
            .kept_chat_drafts
            .is_empty()
    );
}

/// A build from before messages could be kept as not confirmed drops them
/// from a closed chat as it saves. They are still there for the next build
/// that knows of them, until one lets them go.
#[test]
fn a_closed_chats_unconfirmed_messages_outlive_an_older_builds_save() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("unconfirmed.sqlite3");
    let store = StateStore::open(&path, boot("chat-boot")).unwrap();
    let (mut workspace, _) = agent_workspace(crate::agent::Provider::Claude);
    let closed = CardId::new();
    let kept = KeptChatDraft {
        unconfirmed: vec![crate::model::UnconfirmedMessage {
            text: "run the migration".into(),
            attachments: Vec::new(),
            mode: crate::chat::PromptMode::Send,
            sending: crate::model::MessageSending {
                key: crate::chat::DeliveryKey::new_v4(),
                service: None,
                lost: false,
            },
            distinct: false,
            earlier: Vec::new(),
        }],
        closed_at_unix_ms: now_unix_ms(),
        ..KeptChatDraft::default()
    };
    workspace.kept_chat_drafts.insert(closed, kept.clone());
    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();
    // Such a build finds nothing it knows in the draft, and saves none.
    let changed = Connection::open(&path)
        .unwrap()
        .execute(
            "UPDATE metadata SET value = '{}' WHERE key = ?1",
            [format!(
                "workspace:{}:navigation:kept_chat_drafts",
                workspace.id
            )],
        )
        .unwrap();
    assert_eq!(changed, 1);
    let load = || store.load_workspace(workspace.id, None).unwrap().unwrap();
    assert_eq!(load().kept_chat_drafts[&closed], kept);

    let mut let_go = workspace.clone();
    let_go.kept_chat_drafts.clear();
    lane.save(&store, &let_go).unwrap();
    assert!(load().kept_chat_drafts.is_empty());
}

/// A chat closed before the daemon answered for it, or that the daemon
/// refused to stop, is still known after a restart, so its outcome is
/// reported then rather than lost with the window.
#[test]
fn chats_still_stopping_survive_a_restart() {
    use crate::model::StoppingChat;
    let directory = tempdir().unwrap();
    let store =
        StateStore::open(directory.path().join("stopping.sqlite3"), boot("chat-boot")).unwrap();
    let (mut workspace, chat) = agent_workspace(crate::agent::Provider::Claude);
    let pending = StoppingChat {
        session: chat.clone(),
        card: CardId::new(),
        title: "Plan the release".into(),
        close_receipt: Some(uuid::Uuid::new_v4()),
        refused: None,
        dismissed: false,
        stopped: false,
        device: None,
        kept_running: false,
    };
    let refused = StoppingChat {
        refused: Some("the provider did not exit".into()),
        dismissed: true,
        card: CardId::new(),
        ..pending.clone()
    };
    let stopped = StoppingChat {
        stopped: true,
        card: CardId::new(),
        ..pending.clone()
    };
    workspace.stopping_chats = vec![pending, refused, stopped];
    workspace
        .pending_chat_pane_removals
        .insert(workspace.cards[0].id, chat);
    // A closed pane on another device keeps that device across a restart.
    workspace.closed_card_devices.insert(
        workspace.cards[0].id,
        "6affbec6-604a-4dab-a8fe-ec78ba8ab341".parse().unwrap(),
    );
    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();
    let restored = store.load_workspace(workspace.id, None).unwrap().unwrap();
    assert_eq!(restored.stopping_chats, workspace.stopping_chats);
    assert_eq!(restored.closed_card_devices, workspace.closed_card_devices);
    assert_eq!(
        restored.pending_chat_pane_removals,
        workspace.pending_chat_pane_removals
    );

    workspace.stopping_chats.clear();
    workspace.pending_chat_pane_removals.clear();
    workspace.closed_card_devices.clear();
    lane.save(&store, &workspace).unwrap();
    let restored = store.load_workspace(workspace.id, None).unwrap().unwrap();
    assert!(restored.stopping_chats.is_empty());
    assert!(restored.pending_chat_pane_removals.is_empty());
    assert!(restored.closed_card_devices.is_empty());
}

/// What a window shows of another device survives a restart under a key of
/// its own, which no navigation read or older build sees; a window that
/// shows one device writes no such key. A layout that can't be read costs
/// only that device's panes, not the window or other devices', and stays
/// stored for a build that can read it.
#[test]
fn another_devices_layout_survives_a_restart_apart_from_this_windows() {
    use crate::model::{DeviceLayout, ProjectChannel};
    let directory = tempdir().unwrap();
    let path = directory.path().join("layouts.sqlite3");
    let store = StateStore::open(&path, boot("chat-boot")).unwrap();
    let (mut workspace, _) = agent_workspace(crate::agent::Provider::Claude);
    let key = format!("workspace:{}:device_layouts", workspace.id);
    let stored = || -> Option<String> {
        Connection::open(&path)
            .unwrap()
            .query_row("SELECT value FROM metadata WHERE key = ?1", [&key], |row| {
                row.get(0)
            })
            .optional()
            .unwrap()
    };
    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();
    assert_eq!(stored(), None, "one device writes nothing");

    let device: crate::device::DeviceId = uuid::Uuid::new_v4().to_string().parse().unwrap();
    let mut card = workspace.cards[0].clone();
    card.id = CardId::new();
    let channel = ProjectChannel {
        id: crate::model::ChannelId::new(),
        project_id: crate::model::ProjectId::new(),
        title: "On the studio".into(),
        title_source: Default::default(),
        ordinal: 1,
        checkout: None,
        shared: true,
        cards: vec![card.id],
        focused: Some(card.id),
    };
    let channels = workspace.channels.clone();
    workspace.device_layouts.insert(
        device,
        DeviceLayout {
            channels: vec![channel],
            cards: vec![card],
        },
    );
    lane.save(&store, &workspace).unwrap();
    let restored = store.load_workspace(workspace.id, None).unwrap().unwrap();
    assert_eq!(restored.device_layouts, workspace.device_layouts);
    assert_eq!(
        restored.channels, channels,
        "this window's channels are its own"
    );
    assert_eq!(restored.cards.len(), workspace.cards.len());
    assert!(
        !key.contains(":navigation:"),
        "outside the navigation fields"
    );

    // An emptied layout is not stored.
    let emptied: crate::device::DeviceId = uuid::Uuid::new_v4().to_string().parse().unwrap();
    workspace
        .device_layouts
        .insert(emptied, DeviceLayout::default());
    lane.save(&store, &workspace).unwrap();
    assert!(!stored().unwrap().contains(&emptied.to_string()));
    let restored = store.load_workspace(workspace.id, None).unwrap().unwrap();
    assert!(!restored.device_layouts.contains_key(&emptied));
    workspace.device_layouts.remove(&emptied);

    // A layout this build can't read, such as a newer build's, is left out of
    // the window, reported, and kept as stored until the window holds a
    // layout of that device itself. An entry that names no device is no
    // build's, and is dropped.
    let newer: crate::device::DeviceId = uuid::Uuid::new_v4().to_string().parse().unwrap();
    let newer_layout = serde_json::json!({ "channels": [{ "kind": "from a newer build" }] });
    let mut value: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(&stored().unwrap()).unwrap();
    value.insert(newer.to_string(), newer_layout.clone());
    value.insert("not a device".into(), serde_json::json!({}));
    let write = |value: &str| {
        Connection::open(&path)
            .unwrap()
            .execute(
                "UPDATE metadata SET value = ?2 WHERE key = ?1",
                [key.as_str(), value],
            )
            .unwrap();
    };
    write(&serde_json::to_string(&value).unwrap());
    let restored = store
        .load_workspace_restored(workspace.id, None)
        .unwrap()
        .unwrap();
    assert_eq!(restored.state.device_layouts, workspace.device_layouts);
    assert_eq!(
        restored.unread_device_layouts, 1,
        "what names no device isn't counted"
    );
    lane.save(&store, &workspace).unwrap();
    let kept: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(&stored().unwrap()).unwrap();
    assert_eq!(kept.get(&newer.to_string()), Some(&newer_layout));
    assert!(!kept.contains_key("not a device"), "nor kept");
    assert!(kept.contains_key(&device.to_string()));
    let layout = workspace.device_layouts.remove(&device).unwrap();
    workspace.device_layouts.insert(newer, layout);
    lane.save(&store, &workspace).unwrap();
    let replaced: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(&stored().unwrap()).unwrap();
    assert_ne!(replaced.get(&newer.to_string()), Some(&newer_layout));
    assert!(!replaced.contains_key(&device.to_string()), "let go of");
    let restored = store
        .load_workspace_restored(workspace.id, None)
        .unwrap()
        .unwrap();
    assert_eq!(restored.state.device_layouts, workspace.device_layouts);
    assert_eq!(restored.unread_device_layouts, 0);

    // A layout that shares a pane or channel with the window, or with another
    // device's, would make either look like the other's: it can't be saved,
    // and one found in storage is left out.
    let mut colliding = workspace.clone();
    colliding.device_layouts.get_mut(&newer).unwrap().cards[0].id = workspace.cards[0].id;
    let channel = &mut colliding.device_layouts.get_mut(&newer).unwrap().channels[0];
    channel.cards = vec![workspace.cards[0].id];
    channel.focused = None;
    assert!(validate_workspace(&colliding).is_err());
    let mut shared = workspace.clone();
    let mut again = shared.device_layouts[&newer].clone();
    again.cards[0].id = CardId::new();
    again.channels[0].cards = vec![again.cards[0].id];
    again.channels[0].focused = None;
    shared.device_layouts.insert(device, again);
    assert!(
        validate_workspace(&shared).is_err(),
        "a channel in two layouts"
    );
    let mut unfiled = workspace.clone();
    unfiled.device_layouts.get_mut(&newer).unwrap().channels[0]
        .cards
        .clear();
    unfiled.device_layouts.get_mut(&newer).unwrap().channels[0].focused = None;
    assert!(
        validate_workspace(&unfiled).is_err(),
        "a pane in no channel"
    );
    write(
        &serde_json::to_string(&BTreeMap::from([(
            newer,
            &colliding.device_layouts[&newer],
        )]))
        .unwrap(),
    );
    let restored = store
        .load_workspace_restored(workspace.id, None)
        .unwrap()
        .unwrap();
    assert!(restored.state.device_layouts.is_empty());
    assert_eq!(restored.unread_device_layouts, 1);
    assert_eq!(restored.state.cards.len(), workspace.cards.len());

    // A value that is no map of layouts is no build's: the window opens
    // without it, reports it, and the next save replaces it.
    write("'not a layout'");
    let restored = store
        .load_workspace_restored(workspace.id, None)
        .unwrap()
        .unwrap();
    assert!(
        restored.state.device_layouts.is_empty(),
        "the window still opens"
    );
    assert_eq!(restored.unread_device_layouts, 1);
    lane.save(&store, &workspace).unwrap();
    let restored = store.load_workspace(workspace.id, None).unwrap().unwrap();
    assert_eq!(restored.device_layouts, workspace.device_layouts);

    workspace.device_layouts.clear();
    lane.save(&store, &workspace).unwrap();
    assert_eq!(stored(), None, "forgetting the last layout removes the key");
}

#[test]
fn a_named_window_snapshot_keeps_a_chat_close_receipt_needed() {
    use crate::model::StoppingChat;
    let directory = tempdir().unwrap();
    let primary = directory.path().join("primary.sqlite3");
    let copy = directory.path().join("named.sqlite3");
    let store = StateStore::open(&primary, boot("chat-boot")).unwrap();
    let (mut workspace, chat) = agent_workspace(crate::agent::Provider::Claude);
    let receipt = uuid::Uuid::new_v4();
    workspace.stopping_chats.push(StoppingChat {
        session: chat,
        card: CardId::new(),
        title: String::new(),
        close_receipt: Some(receipt),
        refused: None,
        dismissed: false,
        stopped: false,
        device: None,
        kept_running: false,
    });
    let mut lane = SaveLane::default();
    let before_copy = lane.save(&store, &workspace).unwrap();
    StateStore::copy_snapshot(&primary, &copy).unwrap();

    workspace.stopping_chats.clear();
    workspace
        .pending_chat_close_acknowledgements
        .insert(receipt, crate::device::DeviceKey::Primary);
    lane.save(&store, &workspace).unwrap();
    let restored = store.load_workspace(workspace.id, None).unwrap().unwrap();
    assert!(restored.stopping_chats.is_empty());
    assert_eq!(
        restored.pending_chat_close_acknowledgements,
        [(receipt, crate::device::DeviceKey::Primary)]
            .into_iter()
            .collect()
    );

    let other = uuid::Uuid::new_v4();
    let mut candidates = [receipt, other].into();
    exclude_claimed_chat_close_receipts(&primary, &mut candidates).unwrap();
    assert_eq!(candidates, [receipt, other].into());
    exclude_claimed_chat_close_receipts(&copy, &mut candidates).unwrap();
    assert_eq!(candidates, [other].into());

    let copy_store = StateStore::open(&copy, boot("chat-boot")).unwrap();
    let mut copy_lane = SaveLane {
        workspace: before_copy.generation,
        cards: before_copy.card_generations,
    };
    copy_lane.save(&copy_store, &workspace).unwrap();
    let mut candidates = [receipt].into();
    exclude_claimed_chat_close_receipts(&copy, &mut candidates).unwrap();
    assert_eq!(candidates, [receipt].into());
}

#[test]
fn pending_chat_close_acknowledgements_keep_their_device_and_read_legacy_rows() {
    use crate::device::{DeviceId, DeviceKey};

    let directory = tempdir().unwrap();
    let database = directory.path().join("acks.sqlite3");
    let store = StateStore::open(&database, boot("chat-boot")).unwrap();
    let (mut workspace, _) = agent_workspace(crate::agent::Provider::Claude);
    let primary_receipt = uuid::Uuid::new_v4();
    let remote_receipt = uuid::Uuid::new_v4();
    let remote_device: DeviceId = "8e1d7f26-3c0a-4f59-b2d4-6a9b0c1e5f73".parse().unwrap();

    workspace
        .pending_chat_close_acknowledgements
        .insert(primary_receipt, DeviceKey::Primary);
    workspace
        .pending_chat_close_acknowledgements
        .insert(remote_receipt, DeviceKey::Device(remote_device));
    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();

    let restored = store.load_workspace(workspace.id, None).unwrap().unwrap();
    assert_eq!(
        restored
            .pending_chat_close_acknowledgements
            .device(&primary_receipt),
        Some(DeviceKey::Primary)
    );
    assert_eq!(
        restored
            .pending_chat_close_acknowledgements
            .device(&remote_receipt),
        Some(DeviceKey::Device(remote_device))
    );

    // Overwrite the metadata row with the pre-#7729 bare-UUID JSON array and
    // verify it loads back as Primary receipts.
    let legacy_receipt = uuid::Uuid::new_v4();
    let key = format!(
        "workspace:{}:navigation:pending_chat_close_acknowledgements",
        workspace.id
    );
    let connection = rusqlite::Connection::open(&database).unwrap();
    connection
        .execute(
            "UPDATE metadata SET value = ?1 WHERE key = ?2",
            rusqlite::params![serde_json::to_string(&[legacy_receipt]).unwrap(), key],
        )
        .unwrap();
    drop(connection);

    let legacy_restored = store.load_workspace(workspace.id, None).unwrap().unwrap();
    assert_eq!(
        legacy_restored.pending_chat_close_acknowledgements,
        [(legacy_receipt, DeviceKey::Primary)].into_iter().collect()
    );
}

#[test]
fn a_pending_pane_close_is_saved_with_its_tombstone_until_settled() {
    use crate::workspace_model::views::{Change, Pane, PendingPaneClose, Scope};

    let directory = tempdir().unwrap();
    let store =
        StateStore::open(directory.path().join("close.sqlite3"), boot("chat-boot")).unwrap();
    let (mut workspace, _) = agent_workspace(crate::agent::Provider::Claude);
    let before = Pane::from_card(&workspace.cards[0], None).unwrap();
    let repository = directory.path().to_owned();
    let registry = uuid::Uuid::new_v4();
    let operation = OperationId::new();
    workspace.cards[0].existence = Existence::Closed {
        tombstone: Tombstone {
            operation_id: Some(operation),
            closed_at_unix_ms: 1,
            reason: None,
        },
    };
    workspace.focused = None;
    let card = before.id;
    workspace.pending_pane_closes.insert(
        card,
        PendingPaneClose {
            registry,
            scope: Scope::Worktree {
                repository: repository.clone(),
                path: repository.clone(),
            },
            revision: 12,
            operation,
            change: Change::RemoveSource {
                registry,
                repository,
                before,
                terminal: None,
                capture: None,
            },
            placement: None,
        },
    );
    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();
    let load = || store.load_workspace(workspace.id, None).unwrap().unwrap();
    let restored = load();
    assert_eq!(restored.pending_pane_closes, workspace.pending_pane_closes);
    assert_eq!(restored.cards[0].existence, workspace.cards[0].existence);

    workspace.pending_pane_closes.clear();
    lane.save(&store, &workspace).unwrap();
    let restored = load();
    assert!(restored.pending_pane_closes.is_empty());
    assert_eq!(restored.cards[0].existence, workspace.cards[0].existence);
}

/// A closed pane's owed terminal release, and its removal waiting for the
/// views to answer, are saved with the workspace until paid, so a restart
/// still pays them.
#[test]
fn owed_terminal_releases_and_deferred_removals_are_saved_until_paid() {
    use crate::model::{DeferredPaneRemoval, ReleasingTerminal};
    use crate::workspace_model::removal::TerminalCleanupAuthority;
    use crate::workspace_model::views::Pane;

    let directory = tempdir().unwrap();
    let store = StateStore::open(
        directory.path().join("release.sqlite3"),
        boot("release-boot"),
    )
    .unwrap();
    let mut workspace = workspace_with_terminal(&boot("release-boot"));
    let pane = Pane::from_card(&workspace.cards[0], None).unwrap();
    let CardKind::Terminal(source) = workspace.cards[0].kind.clone() else {
        unreachable!()
    };
    let card = workspace.cards[0].id;
    let operation = OperationId::new();
    workspace.cards[0].existence = Existence::Closed {
        tombstone: Tombstone {
            operation_id: Some(operation),
            closed_at_unix_ms: 1,
            reason: None,
        },
    };
    workspace.focused = None;
    workspace.releasing_terminals = vec![
        ReleasingTerminal {
            card,
            source: source.clone(),
            proof: None,
            authority: None,
            last_worker: None,
            probe_only: false,
            allow_active: false,
            leave: Vec::new(),
            device: None,
        },
        ReleasingTerminal {
            card: CardId::new(),
            source,
            proof: None,
            authority: Some(TerminalCleanupAuthority::Local),
            last_worker: None,
            probe_only: true,
            allow_active: true,
            leave: Vec::new(),
            device: None,
        },
    ];
    workspace
        .deferred_pane_removals
        .insert(card, DeferredPaneRemoval { pane, operation });
    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();
    let load = || store.load_workspace(workspace.id, None).unwrap().unwrap();
    let restored = load();
    assert_eq!(restored.releasing_terminals, workspace.releasing_terminals);
    assert_eq!(
        restored.deferred_pane_removals,
        workspace.deferred_pane_removals
    );

    workspace.releasing_terminals.clear();
    workspace.deferred_pane_removals.clear();
    lane.save(&store, &workspace).unwrap();
    let restored = load();
    assert!(restored.releasing_terminals.is_empty());
    assert!(restored.deferred_pane_removals.is_empty());
}

fn agent_workspace(provider: crate::agent::Provider) -> (WorkspaceState, crate::chat::Session) {
    let mut workspace = workspace_with_terminal(&boot("chat-boot"));
    let CardKind::Terminal(source) = &mut workspace.cards[0].kind else {
        unreachable!()
    };
    let id = "77777777-1111-4111-8111-111111111111";
    source.launch.program = provider.executable().into();
    source.launch.arguments = vec![
        if provider == crate::agent::Provider::Codex {
            "resume"
        } else {
            "--resume"
        }
        .into(),
        id.into(),
    ];
    source.resume_hint = crate::model::agent_recovery::hint_from_launch(&source.launch);
    let chat = crate::chat::Session {
        native_continuity: Default::default(),
        owned_codex_listener: None,
        id: source.id,
        launch: crate::chat::Launch {
            provider,
            recipe: source.launch.clone(),
            session_id: Some(id.into()),
            draft_model: None,
        },
        proof: None,
        terminal: Some(Box::new(source.clone())),
    };
    (workspace, chat)
}

fn retained_image_fixture(number: u64) -> crate::chat::Attachment {
    crate::chat::Attachment {
        path: format!("/private/owned/image-{number}.png").into(),
        reference: Some(crate::chat::ImageReference {
            id: uuid::Uuid::from_u128(u128::from(number) + 1000),
            number,
            device: uuid::Uuid::from_u128(77),
            name: format!("Image {number}"),
            sha256: "a".repeat(64),
            extension: "png".into(),
        }),
    }
}

#[cfg(feature = "host")]
#[test]
fn migration_labels_distinguish_untitled_console_terminals_by_recorded_start() {
    let root = crate::test_fixture::tempdir().unwrap();
    let selected_root = fs::canonicalize(std::env::temp_dir()).unwrap();
    assert_eq!(
        fs::canonicalize(root.path()).unwrap().parent(),
        Some(selected_root.as_path())
    );
    let path = root.path().join("window.sqlite");
    let store = StateStore::open(&path, boot("chat-boot")).unwrap();
    let config = root.path().join("claude-fixture");
    let transcripts = config.join("projects/-alpha");
    std::fs::create_dir_all(&transcripts).unwrap();
    let (mut workspace, _) = agent_workspace(crate::agent::Provider::Claude);
    let template = workspace.cards[0].clone();
    workspace.cards.clear();
    for (id, timestamp) in [
        (
            "77777777-1111-4111-8111-111111111111",
            "2026-11-09T14:02:00Z",
        ),
        (
            "77777777-2222-4222-8222-222222222222",
            "2026-11-09T14:17:00Z",
        ),
    ] {
        let mut card = template.clone();
        card.id = CardId::new();
        card.title = "Claude Code".into();
        let CardKind::Terminal(terminal) = &mut card.kind else {
            unreachable!()
        };
        terminal.id = TerminalId::new();
        terminal.launch.working_directory = "/alpha".into();
        terminal.launch.arguments = vec!["--resume".into(), id.into()];
        terminal
            .launch
            .environment
            .insert("HOME".into(), root.path().display().to_string());
        terminal
            .launch
            .environment
            .insert("CLAUDE_CONFIG_DIR".into(), config.display().to_string());
        terminal.resume_hint = crate::model::agent_recovery::hint_from_launch(&terminal.launch);
        // Accepted consoles launch the companion; their exact provider
        // identity remains in the saved resume hint.
        terminal.launch.program = "/fixture/bin/cagents".into();
        terminal.launch.arguments = vec![
            "agent".into(),
            "console".into(),
            crate::model::AgentId::new().to_string(),
        ];
        std::fs::write(
            transcripts.join(format!("{id}.jsonl")),
            format!("{{\"timestamp\":\"{timestamp}\"}}\n"),
        )
        .unwrap();
        workspace.cards.push(card);
    }
    workspace.focused = Some(workspace.cards[0].id);
    SaveLane::default().save(&store, &workspace).unwrap();
    let mut budget = MigrationInspectionBudget::new(Instant::now() + Duration::from_secs(30));
    let panes = read_labeled_migration_sessions_with_budget(&path, &mut budget).unwrap();
    assert_eq!(panes.len(), 2);
    assert_ne!(panes[0].label, panes[1].label);
    for pane in panes {
        assert!(
            pane.label.starts_with("New chat in alpha, started "),
            "{}",
            pane.label
        );
        assert!(!pane.label.contains("unavailable"));
    }
}

/// What a provider held is kept with the open chat that showed it, and
/// a store written before the key existed reads as holding nothing (#2208).
#[test]
fn waiting_messages_are_saved_for_open_chats_and_absent_keys_read_empty() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("waiting.sqlite3");
    let store = StateStore::open(&path, boot("chat-boot")).unwrap();
    let (mut workspace, source) = agent_workspace(crate::agent::Provider::Claude);
    let chat = workspace.cards[0].id;
    workspace.cards[0].kind = CardKind::Chat(source);
    let mut message =
        crate::chat::QueuedMessage::new("queued-1".into(), "Then run the tests".into());
    message.attachments = vec![crate::chat::Attachment::file("/project/notes.txt")];
    let queue = crate::model::SavedQueue {
        host: Some(HostSessionProof {
            host_session_id: "daemon".into(),
            boot_id: "chat-boot".into(),
            host_incarnation: "1".into(),
        }),
        messages: vec![message],
        stopped: false,
        returning: vec!["asked back".into()],
        restored: None,
    };
    workspace.chat_waiting_messages.insert(chat, queue.clone());
    // A card this workspace no longer holds keeps nothing.
    workspace
        .chat_waiting_messages
        .insert(CardId::new(), queue.clone());
    SaveLane::default().save(&store, &workspace).unwrap();
    drop(store);
    let reopened = StateStore::open(&path, boot("chat-boot")).unwrap();
    let saved = reopened
        .load_workspace(workspace.id, None)
        .unwrap()
        .unwrap();
    assert_eq!(saved.chat_waiting_messages, HashMap::from([(chat, queue)]));
    reopened
        .lock_inner()
        .unwrap()
        .connection
        .execute(
            "DELETE FROM metadata WHERE key LIKE '%:navigation:chat_waiting_messages'",
            [],
        )
        .unwrap();
    drop(reopened);
    let older = StateStore::open(&path, boot("chat-boot")).unwrap();
    assert!(
        older
            .load_workspace(workspace.id, None)
            .unwrap()
            .unwrap()
            .chat_waiting_messages
            .is_empty()
    );
}

/// A version that knows only `chat_update_held` sends all of it. So what
/// waits for the reader is stored in the draft, and comes back to its place in
/// the queue unless another version showed that draft since.
#[test]
fn messages_only_the_reader_sends_are_stored_as_a_draft() {
    use crate::model::{HeldFor, HeldPromptAnchor, UpdateHeldPrompt};

    let directory = tempdir().unwrap();
    let path = directory.path().join("reader-held.sqlite3");
    let store = StateStore::open(&path, boot("chat-boot")).unwrap();
    let (mut workspace, source) = agent_workspace(crate::agent::Provider::Claude);
    let chat = workspace.cards[0].id;
    let anchor = HeldPromptAnchor::new(&source, Some("u-1".into()));
    assert!(anchor.is_some());
    workspace.cards[0].kind = CardKind::Chat(source);
    let prompt = |text: &str, held_for| UpdateHeldPrompt {
        text: text.into(),
        anchor: anchor.clone(),
        held_for,
        ..Default::default()
    };
    let mut checked = prompt("may be sent", HeldFor::Check);
    checked.attachments = vec![crate::chat::Attachment::file("/project/notes.txt")];
    let queue = vec![
        prompt("goes", HeldFor::Turn),
        checked,
        UpdateHeldPrompt {
            anchor: None,
            ..prompt("place unknown", HeldFor::Turn)
        },
        prompt("goes too", HeldFor::Update),
    ];
    workspace.chat_update_held.insert(chat, queue.clone());
    workspace.chat_drafts.insert(chat, "typed since".into());
    SaveLane::default().save(&store, &workspace).unwrap();

    let stored = |key: &str| -> serde_json::Value {
        let value: String = store
            .lock_inner()
            .unwrap()
            .connection
            .query_row(
                "SELECT value FROM metadata WHERE key LIKE '%:navigation:' || ?1",
                [key],
                |row| row.get(0),
            )
            .unwrap();
        serde_json::from_str(&value).unwrap()
    };
    let id = serde_json::to_value(chat).unwrap();
    let id = id.as_str().unwrap();
    assert_eq!(
        stored("chat_drafts")[id],
        "may be sent\nplace unknown\ntyped since"
    );
    assert_eq!(
        stored("chat_update_held")[id]
            .as_array()
            .unwrap()
            .iter()
            .map(|prompt| prompt["text"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["goes", "goes too"]
    );
    let saved = store.load_workspace(workspace.id, None).unwrap().unwrap();
    assert_eq!(saved.chat_update_held[&chat], queue);
    assert_eq!(saved.chat_drafts[&chat], "typed since");
    assert!(!saved.chat_draft_attachments.contains_key(&chat));
    assert!(!saved.chat_drafts_sending.contains_key(&chat));

    // An older version sends the draft, and saves what it knows.
    store
        .lock_inner()
        .unwrap()
        .connection
        .execute(
            "UPDATE metadata SET value = '{}' WHERE key LIKE '%:navigation:chat_drafts'",
            [],
        )
        .unwrap();
    let saved = store.load_workspace(workspace.id, None).unwrap().unwrap();
    assert_eq!(
        saved.chat_update_held[&chat],
        [queue[0].clone(), queue[3].clone()]
    );
    assert!(!saved.chat_drafts.contains_key(&chat));
}

#[test]
fn submitted_messages_keep_waiting_queues_and_closed_drafts_readable_by_older_windows() {
    use crate::chat::{QueueDelivery, QueuedMessage};

    #[derive(Debug, PartialEq, Eq, serde::Deserialize)]
    enum OlderDelivery {
        NextStep,
        NextTurn,
    }
    #[derive(serde::Deserialize)]
    struct OlderMessage {
        id: String,
        text: String,
        editable: bool,
        delivery: OlderDelivery,
    }
    #[derive(serde::Deserialize)]
    struct OlderQueue {
        messages: Vec<OlderMessage>,
    }
    #[derive(serde::Deserialize)]
    struct OlderDraft {
        text: String,
        waiting: Vec<OlderMessage>,
        returned_terminal: Option<TerminalId>,
    }

    let directory = tempdir().unwrap();
    let path = directory.path().join("waiting-downgrade.sqlite3");
    let store = StateStore::open(&path, boot("chat-boot")).unwrap();
    let (mut workspace, source) = agent_workspace(crate::agent::Provider::Antigravity);
    let card = workspace.cards[0].id;
    let closed_card = CardId::new();
    workspace.cards[0].kind = CardKind::Chat(source.clone());
    let mut submitted = QueuedMessage::new("submitted".into(), "Already with the agent".into());
    submitted.delivery = QueueDelivery::WithAgent;
    let mut preview = QueuedMessage::new(submitted.id.clone(), "Earlier preview".into());
    preview.delivery = QueueDelivery::NextStep;
    preview.editable = false;
    let waiting = QueuedMessage::new("waiting".into(), "Run the tests next".into());
    let queue = crate::model::SavedQueue {
        messages: vec![preview, submitted, waiting],
        ..Default::default()
    };
    let draft = KeptChatDraft {
        text: "Retained draft text".into(),
        waiting: queue.messages.clone(),
        confirmed_waiting: Some(Box::new(crate::model::ConfirmedQueueSource {
            source: source.clone(),
            account_scope: None,
            confirmed_session: source.launch.session_id.clone(),
            fingerprint: Some([1; 32]),
            direct_queue_ids: None,
        })),
        returned_terminal: Some(TerminalId::new()),
        closed_at_unix_ms: now_unix_ms(),
        ..Default::default()
    };
    workspace.chat_waiting_messages.insert(card, queue.clone());
    workspace
        .kept_chat_drafts
        .insert(closed_card, draft.clone());
    SaveLane::default().save(&store, &workspace).unwrap();
    drop(store);
    let store = StateStore::open(&path, boot("chat-boot")).unwrap();

    let waiting_key = format!(
        "workspace:{}:navigation:chat_waiting_messages",
        workspace.id
    );
    let draft_key = format!("workspace:{}:navigation:kept_chat_drafts", workspace.id);
    let read = |key: &str| {
        metadata(&store.lock_inner().unwrap().connection, key)
            .unwrap()
            .unwrap()
    };
    let older_queues: HashMap<CardId, OlderQueue> =
        serde_json::from_str(&read(&waiting_key)).unwrap();
    let older_drafts: HashMap<CardId, OlderDraft> =
        serde_json::from_str(&read(&draft_key)).unwrap();
    assert_eq!(older_drafts[&closed_card].text, draft.text);
    assert_eq!(
        older_drafts[&closed_card].returned_terminal,
        draft.returned_terminal
    );
    for older in [
        &older_queues[&card].messages,
        &older_drafts[&closed_card].waiting,
    ] {
        assert_eq!(older.len(), 3);
        assert_eq!(older[0].id, "submitted");
        assert_eq!(older[0].text, "Earlier preview");
        assert_eq!(older[0].delivery, OlderDelivery::NextStep);
        assert!(!older[0].editable);
        assert_eq!(older[1].id, "submitted");
        assert_eq!(older[1].text, "Already with the agent");
        assert_eq!(older[1].delivery, OlderDelivery::NextStep);
        assert!(!older[1].editable);
        assert_eq!(older[2].id, "waiting");
        assert_eq!(older[2].text, "Run the tests next");
        assert_eq!(older[2].delivery, OlderDelivery::NextTurn);
        assert!(older[2].editable);
    }
    let reloaded = store.load_workspace(workspace.id, None).unwrap().unwrap();
    assert_eq!(reloaded.chat_waiting_messages[&card], queue);
    assert_eq!(reloaded.kept_chat_drafts[&closed_card], draft);

    // A row saved before adding the compatibility form can already contain
    // the explicit WithAgent value. Current readers still recover that row.
    for (key, existing) in [
        (
            waiting_key,
            ordered_map_json(&workspace.chat_waiting_messages).unwrap(),
        ),
        (
            draft_key,
            ordered_map_json(&workspace.kept_chat_drafts).unwrap(),
        ),
    ] {
        store
            .lock_inner()
            .unwrap()
            .connection
            .execute(
                "UPDATE metadata SET value = ?1 WHERE key = ?2",
                params![existing, key],
            )
            .unwrap();
    }
    drop(store);
    let store = StateStore::open(&path, boot("chat-boot")).unwrap();
    let reloaded = store.load_workspace(workspace.id, None).unwrap().unwrap();
    assert_eq!(reloaded.chat_waiting_messages[&card], queue);
    assert_eq!(reloaded.kept_chat_drafts[&closed_card], draft);
}

#[test]
fn an_exit_queue_receipt_is_saved_with_only_its_source_draft() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("restored-queue.sqlite3");
    let store = StateStore::open(&path, boot("chat-boot")).unwrap();
    let (mut workspace, mut source) = agent_workspace(crate::agent::Provider::Claude);
    let chat = workspace.cards[0].id;
    workspace.cards[0].kind = CardKind::Chat(source.clone());
    workspace.chat_drafts.insert(chat, "returned prompt".into());
    let queue = crate::model::SavedQueue {
        restored: Some(crate::model::RestoredQueue {
            source: source.id,
            ids: vec!["prompt-1".into()],
        }),
        ..Default::default()
    };
    workspace.chat_waiting_messages.insert(chat, queue.clone());
    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();
    let saved = store.load_workspace(workspace.id, None).unwrap().unwrap();
    assert_eq!(saved.chat_drafts[&chat], "returned prompt");
    assert_eq!(saved.chat_waiting_messages[&chat], queue);

    source.id = TerminalId::new();
    workspace.cards[0].kind = CardKind::Chat(source);
    lane.save(&store, &workspace).unwrap();
    let saved = store.load_workspace(workspace.id, None).unwrap().unwrap();
    assert_eq!(saved.chat_drafts[&chat], "returned prompt");
    assert!(!saved.chat_waiting_messages.contains_key(&chat));
}

#[test]
fn chat_draft_models_are_saved_for_unstarted_chats_and_absent_keys_read_empty() {
    for started in [false, true] {
        let directory = tempdir().unwrap();
        let path = directory.path().join("draft-models.sqlite3");
        let store = StateStore::open(&path, boot("chat-boot")).unwrap();
        let (mut workspace, mut source) = agent_workspace(crate::agent::Provider::Claude);
        if !started {
            source.launch.session_id = None;
        }
        source.terminal = None;
        let chat = workspace.cards[0].id;
        let model = crate::model::ChatDraftModel {
            session: source.id,
            provider: crate::agent::Provider::Claude,
            model: Some("other-model".into()),
            reasoning: Some("low".into()),
        };
        workspace.cards[0].kind = CardKind::Chat(source);
        workspace.chat_draft_models.insert(chat, model.clone());
        workspace
            .chat_draft_models
            .insert(CardId::new(), model.clone());
        SaveLane::default().save(&store, &workspace).unwrap();
        drop(store);
        let reopened = StateStore::open(&path, boot("chat-boot")).unwrap();
        let saved = reopened
            .load_workspace(workspace.id, None)
            .unwrap()
            .unwrap();
        let expected = if started {
            HashMap::new()
        } else {
            HashMap::from([(chat, model)])
        };
        assert_eq!(saved.chat_draft_models, expected);
        reopened
            .lock_inner()
            .unwrap()
            .connection
            .execute(
                "DELETE FROM metadata WHERE key LIKE '%:navigation:chat_draft_models'",
                [],
            )
            .unwrap();
        drop(reopened);
        let older = StateStore::open(&path, boot("chat-boot")).unwrap();
        assert!(
            older
                .load_workspace(workspace.id, None)
                .unwrap()
                .unwrap()
                .chat_draft_models
                .is_empty()
        );
    }
}

/// What was chosen for a chat's next message is saved with the window, but not
/// for another conversation than the one it was chosen in.
#[test]
fn choices_for_a_chats_next_message_are_saved_with_its_conversation() {
    for same_conversation in [true, false] {
        let directory = tempdir().unwrap();
        let path = directory.path().join("next-choices.sqlite3");
        let store = StateStore::open(&path, boot("chat-boot")).unwrap();
        let (mut workspace, mut source) = agent_workspace(crate::agent::Provider::Claude);
        source.terminal = None;
        let next = crate::model::ChatNextChoices {
            provider: crate::agent::Provider::Claude,
            conversation: if same_conversation {
                source.launch.session_id.clone().unwrap()
            } else {
                "another".into()
            },
            after: Some("message".into()),
            over: Some("manual".into()),
            account: Some(crate::model::ChatNextAccount {
                account: crate::account::Account::system(crate::agent::Provider::Claude),
                label: "Work".into(),
            }),
            settings: vec![crate::model::ChatNextSetting {
                command: crate::chat::Command::SetPermissionMode {
                    mode: "plan".into(),
                },
                terms: crate::model::ChatSettingTerms::Remember,
            }],
        };
        let chat = workspace.cards[0].id;
        workspace.cards[0].kind = CardKind::Chat(source);
        workspace.chat_next_choices.insert(chat, next.clone());
        SaveLane::default().save(&store, &workspace).unwrap();
        drop(store);
        let reopened = StateStore::open(&path, boot("chat-boot")).unwrap();
        let saved = reopened
            .load_workspace(workspace.id, None)
            .unwrap()
            .unwrap();
        let expected = if same_conversation {
            HashMap::from([(chat, next)])
        } else {
            HashMap::new()
        };
        assert_eq!(saved.chat_next_choices, expected);
    }
}

#[test]
fn an_adopted_replacement_does_not_reopen_on_the_drafts_choice() {
    let directory = crate::test_fixture::tempdir().unwrap();
    let path = directory.path().join("adopted-model.sqlite3");
    let store = StateStore::open(&path, boot("chat-boot")).unwrap();
    let (mut workspace, mut source) = agent_workspace(crate::agent::Provider::Claude);
    source.launch.session_id = None;
    source.terminal = None;
    let card = workspace.cards[0].id;
    workspace.cards[0].kind = CardKind::Chat(source.clone());
    workspace.chat_draft_models.insert(
        card,
        crate::model::ChatDraftModel {
            session: source.id,
            provider: crate::agent::Provider::Claude,
            model: Some("haiku".into()),
            reasoning: Some("low".into()),
        },
    );
    SaveLane::default().save(&store, &workspace).unwrap();
    // A peer's unstarted draft of the same provider is adopted, and the
    // process ends before the snapshot that would drop the choice.
    let mut replacement = source.clone();
    replacement.id = TerminalId::new();
    assert!(replacement.is_unstarted());
    store
        .adopt_chat_identity(card, source.id, &replacement)
        .unwrap();
    drop(store);
    let reopened = StateStore::open(&path, boot("chat-boot")).unwrap();
    let saved = reopened
        .load_workspace(workspace.id, None)
        .unwrap()
        .unwrap();
    assert_eq!(
        saved
            .cards
            .iter()
            .find(|state| state.id == card)
            .unwrap()
            .kind,
        CardKind::Chat(replacement)
    );
    assert!(saved.chat_draft_models.is_empty());
}

#[test]
fn workspace_state_without_draft_models_deserializes() {
    let mut value = serde_json::to_value(WorkspaceState::default()).unwrap();
    value.as_object_mut().unwrap().remove("chat_draft_models");
    let restored = serde_json::from_value::<WorkspaceState>(value).unwrap();
    assert!(restored.chat_draft_models.is_empty());
}

#[test]
fn retained_chat_copy_is_atomic_idempotent_and_never_rewrites_canonical() {
    for stage in ["source", "upgraded", "replaced"] {
        let directory = tempdir().unwrap();
        let path = directory.path().join("copy.sqlite3");
        let store = StateStore::open(&path, boot("chat-boot")).unwrap();
        let (mut workspace, mut source) = agent_workspace(crate::agent::Provider::Claude);
        source.terminal = None;
        source.proof = Some(HostSessionProof {
            host_session_id: "old".into(),
            boot_id: boot("chat-boot"),
            host_incarnation: "old".into(),
        });
        let original = workspace.cards[0].id;
        workspace.cards[0].kind = CardKind::Chat(source.clone());
        workspace
            .chat_drafts
            .insert(original, "Canonical draft untouched".into());
        workspace.agent_updates.insert(original, None);
        workspace
            .chat_draft_attachments
            .insert(original, vec![retained_image_fixture(13)]);
        let mut lane = SaveLane::default();
        lane.save(&store, &workspace).unwrap();
        let mut canonical = source.clone();
        if stage != "source" {
            canonical.proof.as_mut().unwrap().host_incarnation = "new".into();
            store
                .rebind_chat_upgrade(original, &source, &canonical)
                .unwrap();
        }
        if stage == "replaced" {
            let expected = canonical.id;
            canonical.id = TerminalId::new();
            // An explicit replacement first installs an unstarted
            // conversation; its first confirmed snapshot names the thread.
            let proof = canonical.proof.take();
            canonical.launch.session_id = None;
            canonical.launch.recipe.arguments = vec!["--verbose".into()];
            store
                .replace_chat_identity(original, expected, &canonical)
                .unwrap();
            canonical.launch.session_id = Some("replacement-thread".into());
            canonical.proof = proof;
            let mut started = workspace.clone();
            started.cards[0].kind = CardKind::Chat(canonical.clone());
            lane.save(&store, &started).unwrap();
        }
        let before = store.load_card(original, None).unwrap().unwrap();
        let mut card = workspace.cards[0].clone();
        card.id = CardId::new();
        let copy = RetainedChatCopy {
            workspace: workspace.id,
            source_card: original,
            source: source.clone(),
            copy: card,
            draft: "Exact saved text  \nsecond line 🦀".into(),
            // A chosen file is kept beside the managed image (#2202).
            attachments: vec![
                retained_image_fixture(29),
                crate::chat::Attachment::file("/project/notes.txt"),
            ],
            draft_model: None,
            scope: None,
            channel: None,
        };
        let committed = store.preserve_chat_copy(&copy).unwrap();
        let retry = store.preserve_chat_copy(&copy).unwrap();
        assert_eq!(
            (retry.generation, retry.card_generations),
            (committed.generation, committed.card_generations),
            "{stage}"
        );
        assert_eq!(
            store.load_card(original, None).unwrap().unwrap(),
            before,
            "{stage}"
        );
        for mutation in [
            "text",
            "images",
            "image-path",
            "image-label",
            "image-duplicate",
            "file-path",
            "source",
            "descriptor",
            "origin",
            "occupied",
        ] {
            let mut changed = copy.clone();
            match mutation {
                "text" => changed.draft.push('!'),
                "images" => changed.attachments.clear(),
                "image-path" => changed.attachments[0].path = "/other/image.png".into(),
                "image-label" => changed.attachments[0].reference.as_mut().unwrap().number += 1,
                "image-duplicate" => changed.attachments.push(changed.attachments[0].clone()),
                "file-path" => changed.attachments[1].path = "/project/other.txt".into(),
                "source" => {
                    changed
                        .source
                        .launch
                        .recipe
                        .arguments
                        .push("--changed".into());
                    changed.copy.kind = CardKind::Chat(changed.source.clone());
                }
                "descriptor" => changed.source.id = TerminalId::new(),
                "origin" => changed.source_card = CardId::new(),
                "occupied" => changed.copy.id = original,
                _ => unreachable!(),
            }
            assert!(
                store.preserve_chat_copy(&changed).is_err(),
                "{stage}: {mutation}"
            );
            assert_eq!(
                store.stored_generations(workspace.id).unwrap().workspace,
                committed.generation
            );
        }
        let mut projected = workspace.clone();
        copy.project(&mut projected).unwrap();
        assert_eq!(
            projected.chat_draft_attachments[&copy.copy.id],
            copy.attachments
        );
        assert_eq!(
            projected.chat_draft_attachments[&original],
            workspace.chat_draft_attachments[&original]
        );
        projected
            .chat_draft_attachments
            .insert(copy.copy.id, vec![retained_image_fixture(42)]);
        assert!(
            copy.project(&mut projected).is_err(),
            "projection cannot reinterpret accepted image metadata"
        );
        drop(store);
        let reopened = StateStore::open(&path, boot("chat-boot")).unwrap();
        let saved = reopened
            .load_workspace(workspace.id, None)
            .unwrap()
            .unwrap();
        assert_eq!(
            saved
                .cards
                .iter()
                .find(|card| card.id == copy.copy.id)
                .unwrap()
                .kind,
            CardKind::Chat(source.clone())
        );
        assert_eq!(saved.chat_drafts[&copy.copy.id], copy.draft);
        assert_eq!(
            saved.chat_draft_attachments[&copy.copy.id],
            copy.attachments
        );
        assert_eq!(
            saved.chat_draft_attachments[&original],
            workspace.chat_draft_attachments[&original]
        );
        assert_eq!(saved.chat_drafts[&original], "Canonical draft untouched");
        assert_eq!(saved.agent_updates, workspace.agent_updates);
        assert!(saved.local_only_cards.contains(&copy.copy.id));
        assert_eq!(saved.pending_chat_admissions[&copy.copy.id], source);
        assert_eq!(
            saved.card_scopes[&copy.copy.id],
            source.launch.recipe.working_directory
        );
        let inner = reopened.lock_inner().unwrap();
        let receipt = metadata(
            &inner.connection,
            &format!(
                "workspace:{}:retained_chat_copy:{}",
                workspace.id, copy.copy.id
            ),
        )
        .unwrap()
        .unwrap();
        assert_eq!(receipt.len(), 64);
        assert!(!receipt.contains("Exact saved text"));
    }
}

#[test]
fn retained_chat_copy_checkpoint_keeps_model_without_workspace_snapshot() {
    let directory = crate::test_fixture::tempdir().unwrap();
    let path = directory.path().join("model-copy.sqlite3");
    let store = StateStore::open(&path, boot("chat-boot")).unwrap();
    let (mut workspace, mut source) = agent_workspace(crate::agent::Provider::Claude);
    source.launch.session_id = None;
    source.terminal = None;
    let original = workspace.cards[0].id;
    workspace.cards[0].kind = CardKind::Chat(source.clone());
    let model = crate::model::ChatDraftModel {
        session: source.id,
        provider: crate::agent::Provider::Claude,
        model: Some("haiku".into()),
        reasoning: Some("low".into()),
    };
    workspace.chat_draft_models.insert(original, model.clone());
    SaveLane::default().save(&store, &workspace).unwrap();
    let mut replacement = source.clone();
    replacement.id = TerminalId::new();
    store
        .replace_chat_identity(original, source.id, &replacement)
        .unwrap();
    let mut card = workspace.cards[0].clone();
    card.id = CardId::new();
    let copy = RetainedChatCopy {
        workspace: workspace.id,
        source_card: original,
        source,
        copy: card,
        draft: "Keep this draft's text and choice".into(),
        attachments: Vec::new(),
        draft_model: None,
        scope: None,
        channel: None,
    };
    // A serialized request exercises the standalone checkpoint payload.
    let mut request = serde_json::to_value(copy).unwrap();
    request["draft_model"] = serde_json::to_value(&model).unwrap();
    let copy: RetainedChatCopy = serde_json::from_value(request).unwrap();
    let committed = store.preserve_chat_copy(&copy).unwrap();
    drop(store);
    // No full workspace snapshot follows the independent checkpoint.
    let reopened = StateStore::open(&path, boot("chat-boot")).unwrap();
    let replayed = reopened.preserve_chat_copy(&copy).unwrap();
    assert_eq!(replayed.generation, committed.generation);
    let saved = reopened
        .load_workspace(workspace.id, None)
        .unwrap()
        .unwrap();
    assert_eq!(saved.chat_drafts[&copy.copy.id], copy.draft);
    assert_eq!(saved.chat_draft_models.get(&copy.copy.id), Some(&model));
    // The replacement now on the original card is another draft.
    assert_eq!(saved.chat_draft_models.get(&original), None);
    assert_eq!(
        reopened.load_card(original, None).unwrap().unwrap().kind,
        CardKind::Chat(replacement)
    );
}

#[test]
fn retained_image_copy_rolls_back_all_fields_when_image_metadata_cannot_commit() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("copy-failure.sqlite3");
    let store = StateStore::open(&path, boot("chat-boot")).unwrap();
    let (mut workspace, source) = agent_workspace(crate::agent::Provider::Claude);
    let original = workspace.cards[0].id;
    workspace.cards[0].kind = CardKind::Chat(source.clone());
    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();
    let before = store.load_workspace(workspace.id, None).unwrap().unwrap();
    let mut card = workspace.cards[0].clone();
    card.id = CardId::new();
    let copy = RetainedChatCopy {
        workspace: workspace.id,
        source_card: original,
        source,
        copy: card,
        draft: String::new(),
        attachments: vec![retained_image_fixture(29)],
        draft_model: None,
        scope: None,
        channel: None,
    };
    store
        .lock_inner()
        .unwrap()
        .connection
        .execute_batch(
            "CREATE TRIGGER refuse_retained_images BEFORE INSERT ON metadata
         WHEN NEW.key LIKE '%:navigation:chat_draft_attachments'
         BEGIN SELECT RAISE(ABORT, 'fixture refuses image metadata'); END;",
        )
        .unwrap();
    assert!(store.preserve_chat_copy(&copy).is_err());
    assert!(store.load_card(copy.copy.id, None).unwrap().is_none());
    assert_eq!(
        store.load_workspace(workspace.id, None).unwrap().unwrap(),
        before
    );
    store
        .lock_inner()
        .unwrap()
        .connection
        .execute_batch("DROP TRIGGER refuse_retained_images")
        .unwrap();
    store.preserve_chat_copy(&copy).unwrap();
    drop(store);
    let reopened = StateStore::open(&path, boot("chat-boot")).unwrap();
    let saved = reopened
        .load_workspace(workspace.id, None)
        .unwrap()
        .unwrap();
    assert!(saved.chat_drafts[&copy.copy.id].is_empty());
    assert_eq!(
        saved.chat_draft_attachments[&copy.copy.id],
        copy.attachments
    );
}

#[test]
fn empty_retained_image_metadata_preserves_legacy_receipt_bytes_and_replay_defaults() {
    #[derive(Serialize)]
    struct LegacyCopy<'a> {
        workspace: WorkspaceId,
        source_card: CardId,
        source: &'a crate::chat::Session,
        copy: &'a CardState,
        draft: &'a str,
        scope: &'a Option<PathBuf>,
        channel: Option<crate::model::ChannelId>,
    }
    let (workspace, source) = agent_workspace(crate::agent::Provider::Claude);
    let mut card = workspace.cards[0].clone();
    card.id = CardId::new();
    card.kind = CardKind::Chat(source.clone());
    let copy = RetainedChatCopy {
        workspace: workspace.id,
        source_card: workspace.cards[0].id,
        source,
        copy: card,
        draft: "Legacy exact bytes \n🦀".into(),
        attachments: Vec::new(),
        draft_model: None,
        scope: None,
        channel: None,
    };
    let legacy = LegacyCopy {
        workspace: copy.workspace,
        source_card: copy.source_card,
        source: &copy.source,
        copy: &copy.copy,
        draft: &copy.draft,
        scope: &copy.scope,
        channel: copy.channel,
    };
    let old_bytes = to_json(&legacy).unwrap();
    assert_eq!(
        to_json(&copy).unwrap(),
        old_bytes,
        "old receipt SHA256 input is byte-identical"
    );
    let old_request = serde_json::from_str::<RetainedChatCopy>(&old_bytes).unwrap();
    assert_eq!(old_request, copy);
    assert!(old_request.draft_model.is_none());
    let directory = tempdir().unwrap();
    let path = directory.path().join("legacy-copy.sqlite3");
    let store = StateStore::open(&path, boot("chat-boot")).unwrap();
    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();
    let committed = store.preserve_chat_copy(&old_request).unwrap();
    drop(store);
    let reopened = StateStore::open(&path, boot("chat-boot")).unwrap();
    let replayed = reopened.preserve_chat_copy(&copy).unwrap();
    assert_eq!(
        (replayed.generation, replayed.card_generations),
        (committed.generation, committed.card_generations),
        "legacy receipt remains replayable after reopening"
    );
}

#[test]
fn migration_inspection_names_saved_panes_without_splitting_details() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("labels.sqlite3");
    let store = StateStore::open(&path, boot("chat-boot")).unwrap();
    let project = ProjectState {
        id: ProjectId::new(),
        generation: 0,
        name: "alpha".into(),
        repository: "/alpha".into(),
        kind: Default::default(),
        existence: Existence::Open,
    };
    store.save_project(&project).unwrap();
    let (mut workspace, source) = agent_workspace(crate::agent::Provider::Claude);
    let card = workspace.cards[0].id;
    workspace.cards[0].title = "Pane Details: keep verbatim".into();
    workspace.cards[0].kind = CardKind::Chat(source.clone());
    workspace.channels.push(ProjectChannel {
        id: ChannelId::new(),
        project_id: project.id,
        title: "Release Details: rollout".into(),
        title_source: Default::default(),
        ordinal: 1,
        shared: false,
        cards: vec![card],
        focused: Some(card),
        checkout: None,
    });
    SaveLane::default().save(&store, &workspace).unwrap();
    let original = std::fs::read(&path).unwrap();
    let mut budget = MigrationInspectionBudget::new(Instant::now() + Duration::from_secs(30));
    budget.remaining_rows = 1;
    let panes = read_labeled_migration_sessions_with_budget(&path, &mut budget).unwrap();
    assert_eq!(panes.len(), 1);
    assert_eq!(
        panes[0].label,
        "Pane Details: keep verbatim · Release Details: rollout · alpha"
    );
    assert!(!panes[0].inert);
    assert_eq!(
        budget.remaining_rows, 0,
        "labels consume bytes, not another pane row"
    );
    assert_eq!(std::fs::read(&path).unwrap(), original);
}

#[test]
fn migration_inspection_names_unchanneled_panes_by_their_saved_sidebar_project() {
    for mode in ["subdirectory", "explicit-scope", "component-prefix"] {
        let directory = tempdir().unwrap();
        let path = directory.path().join("scoped-labels.sqlite3");
        let store = StateStore::open(&path, boot("chat-boot")).unwrap();
        let project = ProjectState {
            id: ProjectId::new(),
            generation: 0,
            name: "Custom cagents name".into(),
            repository: "/projects/cagents".into(),
            kind: Default::default(),
            existence: Existence::Open,
        };
        store.save_project(&project).unwrap();
        store
            .save_project(&ProjectState {
                id: ProjectId::new(),
                generation: 0,
                name: "Parent workspace".into(),
                repository: "/projects".into(),
                kind: Default::default(),
                existence: Existence::Open,
            })
            .unwrap();
        let root = PathBuf::from("/projects/cagents/.worktrees/update-outcomes");
        store
            .save_worktree(&WorktreeState {
                id: WorktreeId::new(),
                project_id: project.id,
                generation: 0,
                path: root.clone(),
                branch: Some("feat/update-outcomes".into()),
                existence: Existence::Open,
            })
            .unwrap();
        let (mut workspace, mut source) = agent_workspace(crate::agent::Provider::Claude);
        source.terminal = None;
        source.launch.recipe.working_directory = match mode {
            "explicit-scope" => "/tmp/unrelated-launch".into(),
            "component-prefix" => "/projects/cagents-other/src".into(),
            _ => root.join("src"),
        };
        let card = workspace.cards[0].id;
        workspace.cards[0].title = "Inspect Details: scope".into();
        workspace.cards[0].kind = CardKind::Chat(source);
        if mode == "explicit-scope" {
            workspace.card_scopes.insert(card, root);
        }
        SaveLane::default().save(&store, &workspace).unwrap();
        let before = std::fs::read(&path).unwrap();
        let mut budget = MigrationInspectionBudget::new(Instant::now() + Duration::from_secs(30));
        budget.remaining_rows = 1;
        let panes = read_labeled_migration_sessions_with_budget(&path, &mut budget).unwrap();
        assert_eq!(panes.len(), 1);
        assert_eq!(
            panes[0].label,
            if mode == "component-prefix" {
                "Inspect Details: scope · Parent workspace"
            } else {
                "Inspect Details: scope · Custom cagents name"
            },
            "{mode}"
        );
        assert_eq!(budget.remaining_rows, 0);
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }
}

#[test]
fn migration_inspection_omits_only_exact_retained_local_chat_sources() {
    for mode in [
        "retained",
        "shared",
        "unmarked",
        "wrong-source",
        "wrong-card",
        "legacy",
    ] {
        let directory = tempdir().unwrap();
        let path = directory.path().join("source.sqlite3");
        let store = StateStore::open(&path, boot("chat-boot")).unwrap();
        let (mut workspace, source) = agent_workspace(crate::agent::Provider::Codex);
        let card = workspace.cards[0].id;
        workspace.cards[0].kind = CardKind::Chat(source.clone());
        workspace.chat_drafts.insert(card, "Saved text only".into());
        if mode != "shared" {
            workspace.local_only_cards.insert(card);
        }
        if mode != "unmarked" {
            workspace
                .pending_chat_admissions
                .insert(card, source.clone());
        }
        SaveLane::default().save(&store, &workspace).unwrap();
        // Valid writers prune mismatched markers. Model damaged/stale
        // metadata internally to prove the read-only intake also refuses
        // to infer inertness from a different source or card identity.
        if matches!(mode, "wrong-source" | "wrong-card" | "legacy") {
            let mut inner = store.lock_inner().unwrap();
            let transaction = inner.connection.transaction().unwrap();
            let key = format!(
                "workspace:{}:navigation:pending_chat_admissions",
                workspace.id
            );
            if mode == "legacy" {
                transaction
                    .execute("DELETE FROM metadata WHERE key = ?1", [&key])
                    .unwrap();
                transaction
                    .execute(
                        "DELETE FROM metadata WHERE key = ?1",
                        [format!(
                            "workspace:{}:navigation:local_only_cards",
                            workspace.id
                        )],
                    )
                    .unwrap();
            } else {
                let mut marked = source.clone();
                let marked_card = if mode == "wrong-card" {
                    CardId::new()
                } else {
                    marked.launch.recipe.arguments.push("--different".into());
                    card
                };
                set_metadata(
                    &transaction,
                    &key,
                    &to_json(&HashMap::from([(marked_card, marked)])).unwrap(),
                )
                .unwrap();
            }
            transaction.commit().unwrap();
        }
        drop(store);
        let before = std::fs::read(&path).unwrap();
        let sessions = read_open_migration_sessions(&path).unwrap();
        if mode == "retained" {
            assert!(sessions.is_empty());
        } else {
            assert_eq!(sessions, vec![(card, CardKind::Chat(source))], "{mode}");
        }
        assert_eq!(std::fs::read(&path).unwrap(), before, "{mode}");
    }
}

#[test]
fn migration_inspection_retained_metadata_is_bounded_and_fail_closed() {
    for value in ["not JSON".to_owned(), " ".repeat(4 * 1024 * 1024 + 1)] {
        let directory = tempdir().unwrap();
        let path = directory.path().join("source.sqlite3");
        let store = StateStore::open(&path, boot("chat-boot")).unwrap();
        let (mut workspace, source) = agent_workspace(crate::agent::Provider::Codex);
        let card = workspace.cards[0].id;
        workspace.cards[0].kind = CardKind::Chat(source.clone());
        workspace.local_only_cards.insert(card);
        workspace.pending_chat_admissions.insert(card, source);
        SaveLane::default().save(&store, &workspace).unwrap();
        let mut inner = store.lock_inner().unwrap();
        let transaction = inner.connection.transaction().unwrap();
        set_metadata(
            &transaction,
            &format!(
                "workspace:{}:navigation:pending_chat_admissions",
                workspace.id
            ),
            &value,
        )
        .unwrap();
        transaction.commit().unwrap();
        drop(inner);
        drop(store);
        let before = std::fs::read(&path).unwrap();
        assert!(read_open_migration_sessions(&path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }
}

#[test]
fn migration_session_inventory_budget_spans_windows_and_precedes_json_decode() {
    let directory = tempdir().unwrap();
    let mut paths = Vec::new();
    for index in 0..2 {
        let path = directory.path().join(format!("source-{index}.sqlite3"));
        let store = StateStore::open(&path, boot("chat-boot")).unwrap();
        let (mut workspace, source) = agent_workspace(crate::agent::Provider::Codex);
        workspace.cards[0].kind = CardKind::Chat(source);
        SaveLane::default().save(&store, &workspace).unwrap();
        drop(store);
        paths.push(path);
    }
    let before = paths
        .iter()
        .map(std::fs::read)
        .collect::<std::io::Result<Vec<_>>>()
        .unwrap();
    let connection =
        Connection::open_with_flags(&paths[0], OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let inspection_bytes: u64 = connection
        .query_row(
            "SELECT length(CAST(content_json AS BLOB)) + length(CAST(title AS BLOB)) +
             (SELECT coalesce(sum(length(CAST(value AS BLOB))), 0) FROM metadata
              WHERE key LIKE '%:navigation:local_only_cards'
                 OR key LIKE '%:navigation:pending_chat_admissions'
                 OR key LIKE '%:navigation:threads'
                 OR key LIKE '%:navigation:card_scopes')
             FROM cards WHERE kind_tag='chat'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    drop(connection);
    for row_limited in [false, true] {
        let mut budget = MigrationInspectionBudget::new(Instant::now() + Duration::from_secs(30));
        if row_limited {
            budget.remaining_rows = 1;
        } else {
            budget.remaining_bytes = inspection_bytes;
        }
        assert_eq!(
            read_open_migration_sessions_with_budget(&paths[0], &mut budget)
                .unwrap()
                .len(),
            1
        );
        assert!(
            read_open_migration_sessions_with_budget(&paths[1], &mut budget)
                .unwrap_err()
                .to_string()
                .contains("inventory exceeds")
        );
    }
    for (path, original) in paths.iter().zip(before) {
        assert_eq!(std::fs::read(path).unwrap(), original);
    }

    let connection = Connection::open(&paths[1]).unwrap();
    connection
        .execute(
            "UPDATE cards SET content_json='not valid JSON' WHERE kind_tag='chat'",
            [],
        )
        .unwrap();
    drop(connection);
    let mut budget = MigrationInspectionBudget::new(Instant::now() + Duration::from_secs(30));
    budget.remaining_bytes = 0;
    assert!(
        read_open_migration_sessions_with_budget(&paths[1], &mut budget)
            .unwrap_err()
            .to_string()
            .contains("inventory exceeds"),
        "budget must refuse before decoding the oversized inventory"
    );
    let missing = directory.path().join("must-not-open.sqlite3");
    let mut expired = MigrationInspectionBudget::new(Instant::now());
    assert!(
        read_open_migration_sessions_with_budget(&missing, &mut expired)
            .unwrap_err()
            .to_string()
            .contains("bounded budget")
    );
    assert!(!missing.exists());
}

#[test]
fn migration_session_inspection_refuses_future_window_schema_without_writing() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("future-source.sqlite3");
    let store = StateStore::open(&path, boot("chat-boot")).unwrap();
    let workspace = workspace_with_terminal(&boot("chat-boot"));
    SaveLane::default().save(&store, &workspace).unwrap();
    drop(store);
    let connection = Connection::open(&path).unwrap();
    connection
        .pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION + 1)
        .unwrap();
    drop(connection);
    let before = std::fs::read(&path).unwrap();
    let error = read_open_migration_sessions(&path).unwrap_err();
    assert!(
        matches!(error, StoreError::UnsupportedSchema { found, supported }
        if found == CURRENT_SCHEMA_VERSION + 1 && supported == CURRENT_SCHEMA_VERSION)
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[test]
fn migration_inspection_reads_schema4_without_migrating_and_open_migrates_it() {
    let directory = tempdir().unwrap();
    let fixture = directory.path().join("current.sqlite3");
    let path = directory.path().join("september-window.sqlite3");
    let store = StateStore::open(&fixture, boot("recorded-boot")).unwrap();
    let mut workspace = workspace_with_terminal(&boot("recorded-boot"));
    let card = workspace.cards[0].id;
    workspace
        .chat_drafts
        .insert(card, "unsent retained draft".into());
    SaveLane::default().save(&store, &workspace).unwrap();
    drop(store);
    let mut connection = Connection::open(&path).unwrap();
    let transaction = connection.transaction().unwrap();
    migrate_to_v1(&transaction).unwrap();
    migrate_to_v2(&transaction).unwrap();
    migrate_to_v3(&transaction).unwrap();
    migrate_to_v4(&transaction).unwrap();
    transaction.pragma_update(None, "user_version", 4).unwrap();
    transaction.commit().unwrap();
    connection
        .execute("ATTACH DATABASE ?1 AS fixture", [fixture.to_str().unwrap()])
        .unwrap();
    connection.execute_batch(
        "INSERT INTO workspaces SELECT * FROM fixture.workspaces;
         INSERT INTO cards SELECT * FROM fixture.cards;
         INSERT INTO terminal_recipes SELECT terminal_id,card_id,generation,recipe_json,continuity_json,resume_hint,updated_at_unix_ms FROM fixture.terminal_recipes;
         INSERT INTO transcript_metadata SELECT * FROM fixture.transcript_metadata;
         INSERT INTO metadata SELECT * FROM fixture.metadata;
         DETACH DATABASE fixture;"
    ).unwrap();
    drop(connection);
    let bytes = std::fs::read(&path).unwrap();
    assert_eq!(
        read_open_migration_sessions(&path).unwrap(),
        vec![(card, workspace.cards[0].kind.clone())]
    );
    assert_eq!(
        std::fs::read(&path).unwrap(),
        bytes,
        "preview must leave the historical store byte-for-byte intact"
    );
    let reopened = StateStore::open(&path, boot("recorded-boot")).unwrap();
    assert_eq!(reopened.schema_version().unwrap(), CURRENT_SCHEMA_VERSION);
    let loaded = reopened
        .load_workspace(workspace.id, None)
        .unwrap()
        .unwrap();
    assert_eq!(
        loaded.chat_drafts.get(&card),
        Some(&"unsent retained draft".to_owned())
    );
    assert_eq!(loaded.cards[0].id, card);
}

#[test]
fn migration_session_sql_bounds_all_normalized_fields_before_decoding() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("bounded-source.sqlite3");
    let store = StateStore::open(&path, boot("chat-boot")).unwrap();
    let workspace = workspace_with_terminal(&boot("chat-boot"));
    let card = workspace.cards[0].id;
    SaveLane::default().save(&store, &workspace).unwrap();
    drop(store);
    let connection = Connection::open(&path).unwrap();
    assert!(
        connection
            .query_row(
                "SELECT content_json IS NULL FROM cards WHERE card_id=?1",
                [card.to_string()],
                |row| row.get::<_, bool>(0)
            )
            .unwrap()
    );
    assert_eq!(
        read_migration_session_at(&connection, card, "terminal", None).unwrap(),
        workspace.cards[0].kind
    );
    // Non-ASCII forces a byte limit rather than a character-count limit.
    let oversized = "🦀".repeat(1024 * 1024 + 1);
    // Deliberately corrupt a referenced terminal identity only inside this
    // rollback-only fixture transaction. Otherwise SQLite correctly refuses
    // the UPDATE before the read-only allocation guard can inspect it.
    connection
        .execute_batch("BEGIN; PRAGMA defer_foreign_keys=ON;")
        .unwrap();
    for column in [
        "terminal_id",
        "recipe_json",
        "continuity_json",
        "resume_hint",
        "recovery_origin",
        "owned_codex_listener",
        "predecessor",
    ] {
        let original: Option<String> = connection
            .query_row(
                &format!("SELECT {column} FROM terminal_recipes WHERE card_id=?1"),
                [card.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        connection
            .execute(
                &format!("UPDATE terminal_recipes SET {column}=?2 WHERE card_id=?1"),
                params![card.to_string(), &oversized],
            )
            .unwrap();
        let error = read_migration_session_at(&connection, card, "terminal", None)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("oversized immutable descriptor"),
            "field {column}: {error}"
        );
        connection
            .execute(
                &format!("UPDATE terminal_recipes SET {column}=?2 WHERE card_id=?1"),
                params![card.to_string(), original],
            )
            .unwrap();
    }
    let original:String=connection.query_row("SELECT path_json FROM transcript_metadata WHERE terminal_id=(SELECT terminal_id FROM terminal_recipes WHERE card_id=?1)",[card.to_string()],|row|row.get(0)).unwrap();
    connection.execute("UPDATE transcript_metadata SET path_json=?2 WHERE terminal_id=(SELECT terminal_id FROM terminal_recipes WHERE card_id=?1)",params![card.to_string(),&oversized]).unwrap();
    assert!(
        read_migration_session_at(&connection, card, "terminal", None)
            .unwrap_err()
            .to_string()
            .contains("oversized immutable descriptor")
    );
    connection.execute("UPDATE transcript_metadata SET path_json=?2 WHERE terminal_id=(SELECT terminal_id FROM terminal_recipes WHERE card_id=?1)",params![card.to_string(),original]).unwrap();
    assert_eq!(
        read_migration_session_at(&connection, card, "terminal", None).unwrap(),
        workspace.cards[0].kind
    );
    connection.execute_batch("ROLLBACK;").unwrap();
}

#[test]
fn migration_session_inspection_is_read_only_and_reconstructs_exact_terminal_and_chat_rows() {
    for chat in [false, true] {
        let directory = tempdir().unwrap();
        let path = directory.path().join("migration-source.sqlite3");
        let store = StateStore::open(&path, boot("chat-boot")).unwrap();
        let (mut workspace, source) = agent_workspace(crate::agent::Provider::Codex);
        if chat {
            workspace.cards[0].kind = CardKind::Chat(source);
        }
        let expected = (workspace.cards[0].id, workspace.cards[0].kind.clone());
        let mut lane = SaveLane::default();
        lane.save(&store, &workspace).unwrap();
        drop(store);
        let before = std::fs::read(&path).unwrap();
        assert_eq!(read_open_migration_sessions(&path).unwrap(), vec![expected]);
        assert_eq!(
            std::fs::read(&path).unwrap(),
            before,
            "inspection cannot migrate or update the database"
        );
        let store = StateStore::open(&path, boot("chat-boot")).unwrap();
        workspace.cards[0].existence = Existence::Closed {
            tombstone: Tombstone {
                operation_id: None,
                closed_at_unix_ms: 1,
                reason: Some("fixture closed".into()),
            },
        };
        workspace.focused = None;
        lane.save(&store, &workspace).unwrap();
        assert!(read_open_migration_sessions(&path).unwrap().is_empty());
    }
}

#[test]
fn editor_navigation_is_window_local_and_legacy_metadata_defaults_empty() {
    use crate::model::{RepositoryNavigation, RepositoryView};
    use std::os::unix::ffi::OsStringExt;
    let directory = tempdir().unwrap();
    let boot_id = boot("editor-navigation");
    let store =
        StateStore::open(directory.path().join("editors.sqlite3"), boot_id.clone()).unwrap();
    let mut first = workspace_with_terminal(&boot_id);
    let card = first.cards[0].id;
    let view = RepositoryView {
        project: ProjectId::new(),
        repository: "/repo/.git".into(),
        worktree: "/repo".into(),
        selected_file: None,
        reveal: None,
    };
    first.cards[0].kind = CardKind::Repository(view.clone());
    first.workspace_history = vec![WorkspaceDestination::Folder(view.project)];
    let raw_path = PathBuf::from(std::ffi::OsString::from_vec(b"file-\xff.txt".to_vec()));
    first.repository_navigation.insert(
        card,
        RepositoryNavigation {
            project: view.project,
            worktree: view.worktree.clone(),
            selected_file: Some(raw_path.clone()),
            editor: None,
        },
    );
    let mut second = first.clone();
    second.id = WorkspaceId::new();
    second.workspace_history.clear();
    second
        .repository_navigation
        .get_mut(&card)
        .unwrap()
        .selected_file = Some("different.txt".into());
    let mut lane = SaveLane::default();
    lane.save(&store, &first).unwrap();
    // Each window owns its storage while projecting the same shared pane.
    let second_store = StateStore::open(
        directory.path().join("second-window.sqlite3"),
        boot_id.clone(),
    )
    .unwrap();
    let mut second_lane = SaveLane::default();
    second_lane.save(&second_store, &second).unwrap();
    assert_eq!(
        store
            .load_workspace(first.id, None)
            .unwrap()
            .unwrap()
            .workspace_history,
        first.workspace_history
    );
    assert!(
        second_store
            .load_workspace(second.id, None)
            .unwrap()
            .unwrap()
            .workspace_history
            .is_empty()
    );
    assert_eq!(
        store
            .load_workspace(first.id, None)
            .unwrap()
            .unwrap()
            .repository_navigation[&card]
            .selected_file,
        Some(raw_path)
    );
    assert_eq!(
        second_store
            .load_workspace(second.id, None)
            .unwrap()
            .unwrap()
            .repository_navigation[&card]
            .selected_file,
        Some("different.txt".into())
    );
    let mut legacy = serde_json::to_value(&first).unwrap();
    legacy
        .as_object_mut()
        .unwrap()
        .remove("repository_navigation");
    let restored: WorkspaceState = serde_json::from_value(legacy).unwrap();
    assert!(restored.repository_navigation.is_empty());
    let empty = workspace_with_terminal(&boot_id);
    let mut lane = SaveLane::default();
    lane.save(&store, &empty).unwrap();
    store
        .lock_inner()
        .unwrap()
        .connection
        .execute(
            "DELETE FROM metadata WHERE key = ?1",
            [format!(
                "workspace:{}:navigation:repository_navigation",
                empty.id
            )],
        )
        .unwrap();
    assert!(
        store
            .load_workspace_manifest(empty.id)
            .unwrap()
            .unwrap()
            .repository_navigation
            .is_empty()
    );
}

#[test]
fn session_navigation_reads_open_terminals_and_closed_conversations_without_writing() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("navigation.sqlite3");
    let (mut workspace, session) = agent_workspace(crate::agent::Provider::Claude);
    let store = StateStore::open(&path, boot("navigation")).unwrap();
    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();
    let CardKind::Terminal(terminal) = &workspace.cards[0].kind else {
        panic!("terminal fixture");
    };
    assert_eq!(
        read_navigable_session_ids(&path).unwrap(),
        vec![terminal.id]
    );
    workspace.cards[0].kind = CardKind::Chat(session.clone());
    workspace.cards[0].existence = Existence::Closed {
        tombstone: crate::model::Tombstone {
            operation_id: None,
            closed_at_unix_ms: 1,
            reason: None,
        },
    };
    workspace.focused = None;
    lane.save(&store, &workspace).unwrap();
    let before = store.stored_generations(workspace.id).unwrap().workspace;
    assert_eq!(read_navigable_session_ids(&path).unwrap(), vec![session.id]);
    assert_eq!(
        store.stored_generations(workspace.id).unwrap().workspace,
        before
    );
}

fn drafted_queue_for(session: &crate::chat::Session, id: &str) -> crate::model::DraftedQueue {
    let mut draft =
        crate::model::DraftedQueue::new(crate::model::QueueConversation::of(session).unwrap());
    draft.remember(id.into());
    draft
}

#[test]
fn a_saved_draft_keeps_the_latest_two_exit_queues() {
    let directory = tempdir().unwrap();
    let store =
        StateStore::open(directory.path().join("bounded.sqlite3"), boot("chat-boot")).unwrap();
    let (mut workspace, session) = agent_workspace(crate::agent::Provider::Codex);
    let chat = workspace.cards[0].id;
    workspace.cards[0].kind = CardKind::Chat(session.clone());
    workspace.chat_drafts.insert(chat, "Edited request".into());
    let mut receipt = drafted_queue_for(&session, "oldest");
    let limit = 2 * crate::chat::QueuedMessage::LIMIT;
    for index in 1..=limit {
        receipt.remember(index.to_string());
    }
    workspace.drafted_chat_queues = HashMap::from([(chat, receipt)]).into();
    SaveLane::default().save(&store, &workspace).unwrap();
    let read = store.load_workspace(workspace.id, None).unwrap().unwrap();
    let ids = &read.drafted_chat_queues[&chat].ids;
    assert_eq!(ids.len(), limit);
    assert_eq!(ids[0], "1");
    assert_eq!(ids[limit - 1], limit.to_string());
}

#[test]
fn a_drafted_message_needs_its_recipient_and_the_exact_saved_draft() {
    let directory = tempdir().unwrap();
    let store =
        StateStore::open(directory.path().join("drafted.sqlite3"), boot("chat-boot")).unwrap();
    let (mut workspace, session) = agent_workspace(crate::agent::Provider::Claude);
    let chat = workspace.cards[0].id;
    workspace.cards[0].kind = CardKind::Chat(session.clone());
    let mut lane = SaveLane::default();
    let id = workspace.id;
    let read = || store.load_workspace(id, None).unwrap().unwrap();
    let receipt = drafted_queue_for(&session, "accepted");
    workspace.drafted_chat_queues = HashMap::from([(chat, receipt)]).into();
    workspace.chat_waiting_messages.insert(
        chat,
        SavedQueue {
            messages: vec![crate::chat::QueuedMessage::new(
                "waiting".into(),
                "Still queued".into(),
            )],
            ..Default::default()
        },
    );
    lane.save(&store, &workspace).unwrap();
    assert!(
        read().drafted_chat_queues.is_empty(),
        "a queue alone proves nothing"
    );

    workspace.chat_draft_attachments.insert(
        chat,
        vec![crate::chat::Attachment::file("/project/review.txt")],
    );
    let saved = lane.save(&store, &workspace).unwrap();
    assert_eq!(
        lane.save(&store, &workspace).unwrap().generation,
        saved.generation
    );
    let restored = read();
    assert_eq!(restored.drafted_chat_queues[&chat].ids, ["accepted"]);
    assert_eq!(
        restored.chat_waiting_messages[&chat].messages[0].id,
        "waiting"
    );

    // A compatible writer refreshes the binding when text and files change.
    workspace.chat_draft_attachments.clear();
    workspace.chat_drafts.insert(chat, "Revised request".into());
    lane.save(&store, &workspace).unwrap();
    let saved = read();
    assert_eq!(saved.drafted_chat_queues[&chat].ids, ["accepted"]);
    let key = drafted_queues_key(&id.to_string());
    let proof = metadata(&store.lock_inner().unwrap().connection, &key)
        .unwrap()
        .unwrap();
    assert!(!proof.contains("Revised request"));
    assert!(!proof.contains("waiting"));

    // Removing just the receipt must also work when the draft is unchanged.
    let receipts = std::mem::take(&mut workspace.drafted_chat_queues);
    lane.save(&store, &workspace).unwrap();
    assert_eq!(read().chat_drafts[&chat], "Revised request");
    assert!(read().drafted_chat_queues.is_empty());
    workspace.drafted_chat_queues = receipts;
    lane.save(&store, &workspace).unwrap();
    assert_eq!(read().drafted_chat_queues[&chat].ids, ["accepted"]);

    // An older writer knows only the text and files. It can change either,
    // remove them, or leave a different conversation in this pane.
    let overwrite = |field: &str, json: &str| {
        store
            .lock_inner()
            .unwrap()
            .connection
            .execute(
                "UPDATE metadata SET value = ?1 WHERE key = ?2",
                params![json, format!("workspace:{id}:navigation:{field}")],
            )
            .unwrap();
    };
    let files = HashMap::from([(
        chat,
        vec![crate::chat::Attachment::file("/project/added.txt")],
    )]);
    overwrite("chat_draft_attachments", &to_json(&files).unwrap());
    assert!(read().drafted_chat_queues.is_empty());
    overwrite("chat_draft_attachments", "{}");
    assert_eq!(read().drafted_chat_queues[&chat].ids, ["accepted"]);
    for draft in [HashMap::from([(chat, "Different text")]), HashMap::new()] {
        overwrite("chat_drafts", &to_json(&draft).unwrap());
        assert!(read().drafted_chat_queues.is_empty());
    }
    overwrite("chat_drafts", &to_json(&workspace.chat_drafts).unwrap());
    assert_eq!(read().drafted_chat_queues[&chat].ids, ["accepted"]);
    let mut other = workspace.clone();
    let CardKind::Chat(replacement) = &mut other.cards[0].kind else {
        unreachable!()
    };
    replacement.id = TerminalId::new();
    assert!(
        saved.drafted_chat_queues[&chat]
            .opened(&other, &other.cards[0])
            .is_none()
    );

    // No record, or a record the current version cannot decode, must not
    // strand the window or turn a reconciliation record into a draft receipt.
    for value in ["{}", "not json"] {
        overwrite("drafted_chat_queues", value);
        assert!(read().drafted_chat_queues.is_empty());
    }
}

#[test]
fn a_refused_recipient_cannot_checkpoint_drafted_messages_even_when_closed() {
    let directory = tempdir().unwrap();
    let store =
        StateStore::open(directory.path().join("refused.sqlite3"), boot("chat-boot")).unwrap();
    let (mut workspace, session) = agent_workspace(crate::agent::Provider::Claude);
    let card = workspace.cards[0].id;
    workspace.cards[0].kind = CardKind::Chat(session.clone());
    let mut sibling = workspace.cards[0].clone();
    sibling.id = CardId::new();
    let other = sibling.id;
    let second = crate::chat::Session {
        id: TerminalId::new(),
        terminal: None,
        ..session.clone()
    };
    sibling.kind = CardKind::Chat(second.clone());
    workspace.cards.push(sibling);
    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();

    let mut rebound = session;
    rebound.launch.provider = crate::agent::Provider::Codex;
    workspace.cards[0].kind = CardKind::Chat(rebound.clone());
    workspace.chat_drafts.insert(card, "Refused".into());
    workspace.chat_drafts.insert(other, "Accepted".into());
    workspace.drafted_chat_queues = HashMap::from([
        (card, drafted_queue_for(&rebound, "refused-id")),
        (other, drafted_queue_for(&second, "accepted-id")),
    ])
    .into();
    let commit = lane.save(&store, &workspace).unwrap();
    assert_eq!(commit.refused.len(), 1);
    let id = workspace.id;
    let check = || {
        let read = store.load_workspace(id, None).unwrap().unwrap();
        assert_eq!(read.drafted_chat_queues.len(), 1);
        assert_eq!(read.drafted_chat_queues[&other].ids, ["accepted-id"]);
        let proof = metadata(
            &store.lock_inner().unwrap().connection,
            &drafted_queues_key(&id.to_string()),
        )
        .unwrap()
        .unwrap();
        assert!(
            !proof.contains("refused-id"),
            "never even write the refused proof"
        );
    };
    check();
    workspace.cards[0].existence = closed_by_user();
    workspace.focused = Some(other);
    workspace.chat_drafts.remove(&card);
    workspace.kept_chat_drafts.insert(
        card,
        KeptChatDraft {
            text: "Refused".into(),
            closed_at_unix_ms: now_unix_ms(),
            ..Default::default()
        },
    );
    lane.save(&store, &workspace).unwrap();
    check();
}

#[test]
fn returned_chat_queue_checkpoint_requires_saved_composer_and_exact_history() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("queue-checkpoint.sqlite3");
    let (mut workspace, session) = agent_workspace(crate::agent::Provider::Claude);
    let origin = workspace.cards[0].id;
    workspace.cards[0].kind = CardKind::Chat(session.clone());
    workspace.cards[0].existence = Existence::Closed {
        tombstone: crate::model::Tombstone {
            operation_id: None,
            closed_at_unix_ms: 1,
            reason: None,
        },
    };
    workspace.focused = None;
    let mut recipient_card = workspace.cards[0].clone();
    let recipient = CardId::new();
    recipient_card.id = recipient;
    recipient_card.existence = Existence::Open;
    recipient_card.kind = CardKind::Chat(crate::chat::Session {
        id: TerminalId::new(),
        terminal: None,
        ..session.clone()
    });
    workspace.cards.push(recipient_card);
    let fingerprint = crate::chat::exited_queue_fingerprint(["one"]);
    let key = (session.id, fingerprint);
    let wrong_source = (TerminalId::new(), fingerprint);
    let next_key = (session.id, crate::chat::exited_queue_fingerprint(["two"]));
    workspace.returned_chat_queues.insert(
        origin,
        BTreeMap::from([(key, Some(recipient)), (wrong_source, Some(recipient))]),
    );

    let store = StateStore::open(&path, boot("queue-checkpoint")).unwrap();
    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();
    let workspace_id = workspace.id;
    let read = || store.load_workspace(workspace_id, None).unwrap().unwrap();
    assert!(read().returned_chat_queues.is_empty());
    assert!(!store.has_returned_chat_queue(origin, key).unwrap());
    workspace
        .chat_drafts
        .insert(recipient, "recovered queue".into());
    let receipts = std::mem::take(&mut workspace.returned_chat_queues);
    let composer = lane.save(&store, &workspace).unwrap();
    assert!(read().returned_chat_queues.is_empty());

    workspace.returned_chat_queues = receipts;
    let checkpoint = lane.save(&store, &workspace).unwrap();
    assert_eq!(checkpoint.generation, composer.generation + 1);
    assert_eq!(checkpoint.card_generations, composer.card_generations);
    let replay = lane.save(&store, &workspace).unwrap();
    assert_eq!(replay.generation, checkpoint.generation);
    assert_eq!(
        read().returned_chat_queues,
        BTreeMap::from([(origin, BTreeMap::from([(key, None)]))])
    );
    assert!(store.has_returned_chat_queue(origin, key).unwrap());
    assert!(!store.has_returned_chat_queue(origin, wrong_source).unwrap());
    assert!(!store.has_returned_chat_queue(origin, next_key).unwrap());
    let file = crate::chat::Attachment::file("/project/notes.txt");
    workspace.kept_chat_drafts.insert(
        origin,
        crate::model::KeptChatDraft {
            text: "independently typed".into(),
            attachments: vec![file.clone()],
            waiting: vec![crate::chat::QueuedMessage::new(
                "one".into(),
                "already returned".into(),
            )],
            confirmed_waiting: Some(Box::new(crate::model::ConfirmedQueueSource {
                source: session.clone(),
                account_scope: None,
                confirmed_session: session.launch.session_id.clone(),
                fingerprint: Some(fingerprint),
                direct_queue_ids: None,
            })),
            closed_at_unix_ms: now_unix_ms(),
            ..Default::default()
        },
    );
    workspace.returned_chat_queues.clear();
    lane.save(&store, &workspace).unwrap();
    let restored = read();
    let draft = &restored.kept_chat_drafts[&origin];
    assert_eq!(draft.text, "independently typed");
    assert_eq!(draft.attachments, [file]);
    assert!(draft.waiting.is_empty());
    assert!(draft.confirmed_waiting.is_none());
    assert!(read().returned_chat_queues[&origin].contains_key(&key));

    let inner = store.lock_inner().unwrap();
    inner
        .connection
        .execute("DELETE FROM cards WHERE card_id = ?1", [origin.to_string()])
        .unwrap();
    drop(inner);
    assert!(read().returned_chat_queues.is_empty());
    assert!(!store.has_returned_chat_queue(origin, key).unwrap());
}

#[test]
fn saved_conversations_retain_closed_chats_after_restart_and_omit_drafts() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("resume.sqlite3");
    let (mut workspace, session) = agent_workspace(crate::agent::Provider::Claude);
    let card = workspace.cards[0].id;
    workspace.cards[0].kind = CardKind::Chat(session.clone());
    let store = StateStore::open(&path, boot("resume-boot")).unwrap();
    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();
    workspace.cards[0].existence = Existence::Closed {
        tombstone: crate::model::Tombstone {
            operation_id: None,
            closed_at_unix_ms: 1,
            reason: Some("closed by user".into()),
        },
    };
    workspace.focused = None;
    lane.save(&store, &workspace).unwrap();
    drop(store);
    let store = StateStore::open(&path, boot("next-boot")).unwrap();
    let saved = store.saved_conversations().unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].card, card);
    assert!(!saved[0].open);
    assert_eq!(saved[0].session, session);
    let mut draft = session;
    draft.launch.session_id = None;
    workspace.cards = vec![CardState {
        id: CardId::new(),
        existence: Existence::Open,
        kind: CardKind::Chat(draft),
        ..workspace.cards[0].clone()
    }]
    .into();
    let base = store.stored_generations(workspace.id).unwrap();
    store
        .save_workspace(
            &workspace,
            SnapshotBase {
                workspace: base.workspace,
                cards: &base.cards,
            },
        )
        .unwrap();
    assert_eq!(store.saved_conversations().unwrap().len(), 1);
    store
        .lock_inner()
        .unwrap()
        .connection
        .execute(
            "UPDATE cards SET content_json = '{invalid' WHERE card_id = ?1",
            [workspace.cards[0].id.to_string()],
        )
        .unwrap();
    assert_eq!(store.saved_conversations().unwrap().len(), 1);
    assert_eq!(
        read_navigable_session_ids(&path).unwrap(),
        vec![saved[0].session.id]
    );
}

#[test]
fn saved_session_ownership_reads_channels_and_scopes_without_changing_the_window() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("other-window.sqlite3");
    let store = StateStore::open(&path, boot("owner")).unwrap();
    let project = ProjectState {
        id: ProjectId::new(),
        generation: 0,
        name: "Child".into(),
        repository: directory.path().join("parent/child"),
        kind: crate::model::ProjectKind::Folder,
        existence: Existence::Open,
    };
    store.save_project(&project).unwrap();
    let mut workspace = workspace_with_terminal(&boot("owner"));
    let card = workspace.cards[0].id;
    let CardKind::Terminal(terminal) = &workspace.cards[0].kind else {
        unreachable!()
    };
    let terminal_id = terminal.id;
    workspace.channels.push(ProjectChannel {
        title_source: Default::default(),
        id: ChannelId::new(),
        project_id: project.id,
        title: "Owned outside cwd".into(),
        ordinal: 0,
        shared: true,
        cards: vec![card],
        focused: Some(card),
        checkout: None,
    });
    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();
    let before = store
        .load_workspace_manifest(workspace.id)
        .unwrap()
        .unwrap();
    assert_eq!(
        read_project_session_owners(&path).unwrap(),
        vec![(
            terminal_id,
            SavedSessionOwner::Project(project.repository.clone())
        )]
    );
    assert_eq!(
        store
            .load_workspace_manifest(workspace.id)
            .unwrap()
            .unwrap()
            .generation,
        before.generation
    );
    let channel = workspace.channels[0].id;
    workspace.channels[0].shared = false;
    lane.save(&store, &workspace).unwrap();
    assert_eq!(
        read_project_session_owners(&path).unwrap(),
        vec![(
            terminal_id,
            SavedSessionOwner::UnpublishedChannel {
                id: channel,
                repository: project.repository.clone(),
            }
        )]
    );
    for registered in [false, true] {
        let mut ownership = crate::project_sessions::ProjectSessionOwnership::default();
        add_saved_owners(
            &mut ownership,
            &project.repository,
            Ok(vec![path.clone()]),
            |id| Ok(registered && id == channel),
        )
        .unwrap();
        let scope = crate::project_sessions::ProjectSessionScope::new(
            vec![project.repository.clone()],
            Vec::new(),
        );
        assert_eq!(
            ownership.contains(terminal_id, &project.repository, &scope),
            registered
        );
    }
    workspace.channels[0].shared = true;
    let mut channels = workspace.channels.clone();
    workspace.channels.clear();
    workspace
        .card_scopes
        .insert(card, directory.path().join("parent/child"));
    lane.save(&store, &workspace).unwrap();
    assert_eq!(
        read_project_session_owners(&path).unwrap(),
        vec![(
            terminal_id,
            SavedSessionOwner::Directory(directory.path().join("parent/child"))
        )]
    );
    let other = ProjectState {
        id: ProjectId::new(),
        repository: directory.path().join("parent"),
        ..project.clone()
    };
    store.save_project(&other).unwrap();
    channels.push(ProjectChannel {
        title_source: Default::default(),
        id: ChannelId::new(),
        project_id: other.id,
        ..channels[0].clone()
    });
    let connection = Connection::open(&path).unwrap();
    connection
        .execute(
            "UPDATE metadata SET value = ?1 WHERE key = ?2",
            params![
                to_json(&channels).unwrap(),
                format!("workspace:{}:navigation:{CHANNELS_FIELD}", workspace.id)
            ],
        )
        .unwrap();
    // Ownership must not need to restore a recipe or normalize away a
    // contradictory claim in an older or damaged saved window.
    connection
        .execute("UPDATE terminal_recipes SET recipe_json = 'invalid'", [])
        .unwrap();
    assert_eq!(
        read_project_session_owners(&path).unwrap(),
        vec![
            (terminal_id, SavedSessionOwner::Project(project.repository)),
            (terminal_id, SavedSessionOwner::Project(other.repository)),
        ]
    );
}

#[test]
fn project_channels_round_trip_and_invalid_ownership_is_atomic() {
    let directory = tempdir().unwrap();
    let store =
        StateStore::open(directory.path().join("channels.sqlite3"), boot("boot-a")).unwrap();
    let mut workspace = workspace_with_terminal(&boot("boot-a"));
    let card = workspace.cards[0].id;
    let unrelated = workspace_with_terminal(&boot("boot-a")).cards.remove(0);
    let unrelated_id = unrelated.id;
    workspace.cards.push(unrelated);
    let project_id = ProjectId::new();
    let id = ChannelId::new();
    workspace.channels.push(ProjectChannel {
        title_source: Default::default(),
        id,
        project_id,
        title: "Investigate startup".into(),
        ordinal: 0,
        // Both halves of the join rule have to survive a restart. If they
        // did not, a reopened window would treat every channel as unshared
        // and republish the ones that were deleted while it was closed.
        shared: true,
        cards: vec![card],
        focused: Some(card),
        checkout: None,
    });
    workspace.active_channel = Some(id);
    workspace.active_worktree = Some("/tmp".into());
    let identity = uuid::Uuid::new_v4();
    workspace.workspace_model_identity = Some(identity);
    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();
    let manifest = store
        .load_workspace_manifest(workspace.id)
        .unwrap()
        .unwrap();
    assert_eq!(manifest.channels, workspace.channels);
    assert_eq!(manifest.active_channel, Some(id));
    let restored = store.load_workspace(workspace.id, None).unwrap().unwrap();
    assert_eq!(restored.channels, workspace.channels);
    assert_eq!(restored.active_channel, Some(id));
    assert_eq!(restored.focused, Some(card));
    assert_eq!(restored.workspace_model_identity, Some(identity));
    assert_eq!(
        restored
            .cards
            .iter()
            .map(|card| card.id)
            .collect::<Vec<_>>(),
        vec![card, unrelated_id]
    );
    workspace.channels.push(ProjectChannel {
        title_source: Default::default(),
        id: ChannelId::new(),
        project_id,
        title: "Conflicting owner".into(),
        ordinal: 0,
        shared: false,
        cards: vec![card],
        focused: Some(card),
        checkout: None,
    });
    workspace.active_channel = None;
    let refuses = |lane: &mut SaveLane, workspace: &WorkspaceState, check| {
        let error = lane.save(&store, workspace).unwrap_err();
        assert!(
            matches!(&error, StoreError::InvalidState(violation) if violation.check() == check),
            "{error}"
        );
    };
    refuses(
        &mut lane,
        &workspace,
        "channel {} references missing or multiply owned card {id}",
    );
    workspace.channels[1].cards = vec![unrelated_id];
    refuses(&mut lane, &workspace, "channel {} has invalid focus");

    workspace.channels[1].focused = Some(unrelated_id);
    workspace.cards[1].existence = Existence::Closing {
        operation_id: OperationId::new(),
    };
    refuses(&mut lane, &workspace, "channel {} has invalid focus");

    workspace.focused = Some(unrelated_id);
    refuses(
        &mut lane,
        &workspace,
        "workspace {} focuses missing or closed card {}",
    );
    let after = store
        .load_workspace_manifest(workspace.id)
        .unwrap()
        .unwrap();
    assert_eq!(after.channels, manifest.channels);
    assert_eq!(after.active_channel, Some(id));
    assert_eq!(after.generation, manifest.generation);
}

#[test]
fn chat_conversion_round_trip_preserves_transcript_and_rejects_stale_card_cas() {
    let directory = tempdir().unwrap();
    let store = StateStore::open(directory.path().join("chat.sqlite3"), boot("chat-boot")).unwrap();
    let (mut workspace, chat) = agent_workspace(crate::agent::Provider::Omp);
    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();
    let terminal_generation = lane.cards.clone();
    let metadata = TranscriptMetadata {
        path: chat
            .terminal
            .as_ref()
            .unwrap()
            .transcript_path
            .clone()
            .unwrap(),
        byte_len: 128,
        durable_offset: 96,
        updated_at_unix_ms: 1,
        location: None,
    };
    store
        .save_transcript_metadata(chat.id, &metadata, 0)
        .unwrap();
    workspace.cards[0].kind = CardKind::Chat(chat.clone());
    lane.save(&store, &workspace).unwrap();
    let restored = store.load_workspace(workspace.id, None).unwrap().unwrap();
    assert_eq!(restored.cards[0].kind, CardKind::Chat(chat.clone()));
    let mut terminal = chat.terminal.as_deref().cloned().unwrap();
    terminal.id = TerminalId::new();
    terminal.continuity = TerminalContinuity::RelaunchAvailable {
        recipe: terminal.launch.clone(),
        last_exit: None,
    };
    workspace.cards[0].kind = CardKind::Terminal(terminal.clone());
    assert!(matches!(
        store.save_workspace(
            &workspace,
            SnapshotBase {
                workspace: lane.workspace,
                cards: &terminal_generation,
            }
        ),
        Err(StoreError::StaleGeneration { .. })
    ));
    assert_eq!(
        store
            .load_card(workspace.cards[0].id, None)
            .unwrap()
            .unwrap()
            .kind,
        CardKind::Chat(chat.clone())
    );
    lane.save(&store, &workspace).unwrap();
    assert_eq!(
        store
            .load_card(workspace.cards[0].id, None)
            .unwrap()
            .unwrap()
            .kind,
        CardKind::Terminal(terminal.clone())
    );
    let (_, restored_metadata) = store
        .load_transcript_metadata(terminal.id)
        .unwrap()
        .unwrap();
    assert_eq!(restored_metadata.path, metadata.path);
    assert_eq!(restored_metadata.byte_len, 128);
    assert_eq!(restored_metadata.durable_offset, 96);
    assert!(store.load_transcript_metadata(chat.id).unwrap().is_none());
}

fn descriptor_admission_fixture(
    path: &Path,
) -> (
    StateStore,
    CardId,
    crate::chat::Session,
    crate::chat::Session,
) {
    let store = StateStore::open(path, boot("chat-boot")).unwrap();
    let (mut workspace, source) = agent_workspace(crate::agent::Provider::Claude);
    let card = workspace.cards[0].id;
    workspace.cards[0].kind = CardKind::Chat(source.clone());
    SaveLane::default().save(&store, &workspace).unwrap();
    let mut replacement = source.clone();
    replacement
        .launch
        .recipe
        .environment
        .insert("DESCRIPTOR_TEST".into(), "replacement".into());
    (store, card, source, replacement)
}

#[test]
fn descriptor_writer_admission_preserves_exact_cas_and_idempotent_current_profile() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("state.sqlite3");
    let (store, card, source, replacement) = descriptor_admission_fixture(&path);
    let mut stale = source.clone();
    stale
        .launch
        .recipe
        .environment
        .insert("DESCRIPTOR_TEST".into(), "stale".into());
    assert!(
        store
            .rebind_chat_descriptor(card, &stale, &replacement)
            .is_err()
    );
    assert_eq!(
        store.load_card(card, None).unwrap().unwrap().kind,
        CardKind::Chat(source.clone())
    );
    store
        .rebind_chat_descriptor(card, &source, &replacement)
        .unwrap();
    let changes = store.lock_inner().unwrap().connection.total_changes();
    store
        .rebind_chat_descriptor(card, &source, &replacement)
        .unwrap();
    assert_eq!(
        store.lock_inner().unwrap().connection.total_changes(),
        changes,
        "idempotence still writes nothing"
    );
    assert_eq!(
        store.load_card(card, None).unwrap().unwrap().kind,
        CardKind::Chat(replacement)
    );
}

#[test]
fn descriptor_writer_refuses_old_schema_and_changed_connection_without_repair() {
    for refusal in ["old-schema", "foreign-keys", "synchronous", "journal"] {
        let directory = tempdir().unwrap();
        let path = directory.path().join("state.sqlite3");
        let (store, card, source, replacement) = descriptor_admission_fixture(&path);
        let changes = {
            let inner = store.lock_inner().unwrap();
            match refusal {
                "old-schema" => inner
                    .connection
                    .pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION - 1)
                    .unwrap(),
                "foreign-keys" => inner
                    .connection
                    .pragma_update(None, "foreign_keys", false)
                    .unwrap(),
                "synchronous" => inner
                    .connection
                    .pragma_update(None, "synchronous", 0)
                    .unwrap(),
                "journal" => inner
                    .connection
                    .pragma_update(None, "journal_mode", "DELETE")
                    .unwrap(),
                _ => unreachable!(),
            }
            inner.connection.total_changes()
        };
        assert!(
            matches!(
                store.rebind_chat_descriptor(card, &source, &replacement),
                Err(StoreError::InvalidState(_))
            ),
            "{refusal}"
        );
        assert!(
            store
                .rebind_chat_descriptor(card, &source, &source)
                .is_err(),
            "even idempotent return requires admission: {refusal}"
        );
        let inner = store.lock_inner().unwrap();
        assert_eq!(
            inner.connection.total_changes(),
            changes,
            "refusal must not mutate card/hash: {refusal}"
        );
        let stored: String = inner
            .connection
            .query_row(
                "SELECT content_json FROM cards WHERE card_id=?1",
                [card.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            from_json::<crate::chat::Session>("chat card", &stored).unwrap(),
            source
        );
        match refusal {
            "old-schema" => assert_eq!(
                inner
                    .connection
                    .pragma_query_value::<u32, _>(None, "user_version", |row| row.get(0))
                    .unwrap(),
                CURRENT_SCHEMA_VERSION - 1
            ),
            "foreign-keys" => assert_eq!(
                inner
                    .connection
                    .pragma_query_value::<i64, _>(None, "foreign_keys", |row| row.get(0))
                    .unwrap(),
                0
            ),
            "synchronous" => assert_eq!(
                inner
                    .connection
                    .pragma_query_value::<i64, _>(None, "synchronous", |row| row.get(0))
                    .unwrap(),
                0
            ),
            "journal" => assert_eq!(
                inner
                    .connection
                    .pragma_query_value::<String, _>(None, "journal_mode", |row| row.get(0))
                    .unwrap(),
                "delete"
            ),
            _ => unreachable!(),
        }
    }
}

std::thread_local! {
    // This connection's real busy callback fences a second connection's
    // pending writer; no timing assertion stands in for actual contention.
    static DESCRIPTOR_BUSY_GATE: std::cell::RefCell<Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>> = const { std::cell::RefCell::new(None) };
}
fn descriptor_busy_gate(attempt: i32) -> bool {
    if let Some((entered, proceed)) = DESCRIPTOR_BUSY_GATE.with(|gate| gate.borrow_mut().take())
        && (entered.send(()).is_err() || proceed.recv_timeout(Duration::from_secs(5)).is_err())
    {
        return false;
    }
    std::thread::sleep(Duration::from_millis(1));
    attempt < 5000
}

#[test]
fn descriptor_writer_readmits_future_schema_after_actual_second_connection_wait() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("state.sqlite3");
    let (store, card, source, replacement) = descriptor_admission_fixture(&path);
    let observed = store.schema_version().unwrap();
    assert_eq!(observed, CURRENT_SCHEMA_VERSION);
    let changes = store.lock_inner().unwrap().connection.total_changes();
    let mut winner = Connection::open(&path).unwrap();
    configure_connection(&winner, DEFAULT_BUSY_TIMEOUT).unwrap();
    let transaction = winner
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    transaction.execute_batch("CREATE TABLE future_descriptor_owner (evidence TEXT NOT NULL) STRICT; INSERT INTO future_descriptor_owner VALUES ('keep future bytes');").unwrap();
    transaction
        .pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION + 1)
        .unwrap();
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (proceed_tx, proceed_rx) = std::sync::mpsc::channel();
    let delayed = std::thread::spawn(move || {
        DESCRIPTOR_BUSY_GATE.with(|gate| *gate.borrow_mut() = Some((entered_tx, proceed_rx)));
        store
            .lock_inner()
            .unwrap()
            .connection
            .busy_handler(Some(descriptor_busy_gate))
            .unwrap();
        let result = store.rebind_chat_descriptor(card, &source, &replacement);
        (store, card, source, result)
    });
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    transaction.commit().unwrap();
    let database_before = std::fs::read(&path).unwrap();
    let wal_path = path.with_file_name("state.sqlite3-wal");
    let wal_before = std::fs::read(&wal_path).unwrap();
    let schema_before: Vec<(String, Option<String>)> = winner
        .prepare("SELECT name, sql FROM sqlite_schema ORDER BY type, name")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    proceed_tx.send(()).unwrap();
    let (store, card, source, result) = delayed.join().unwrap();
    assert!(
        matches!(result, Err(StoreError::UnsupportedSchema {found, supported}) if found == CURRENT_SCHEMA_VERSION + 1 && supported == CURRENT_SCHEMA_VERSION)
    );
    assert!(
        matches!(
            store.rebind_chat_descriptor(card, &source, &source),
            Err(StoreError::UnsupportedSchema { .. })
        ),
        "future schema refuses idempotent return too"
    );
    assert_eq!(
        store.lock_inner().unwrap().connection.total_changes(),
        changes
    );
    assert_eq!(
        std::fs::read(&path).unwrap(),
        database_before,
        "refusal must not write database bytes"
    );
    assert_eq!(
        std::fs::read(&wal_path).unwrap(),
        wal_before,
        "refusal must not append WAL frames"
    );
    let schema_after: Vec<(String, Option<String>)> = winner
        .prepare("SELECT name, sql FROM sqlite_schema ORDER BY type, name")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(schema_before, schema_after);
    assert_eq!(
        winner
            .query_row("SELECT evidence FROM future_descriptor_owner", [], |row| {
                row.get::<_, String>(0)
            })
            .unwrap(),
        "keep future bytes"
    );
    let stored: String = winner
        .query_row(
            "SELECT content_json FROM cards WHERE card_id=?1",
            [card.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        from_json::<crate::chat::Session>("chat card", &stored).unwrap(),
        source
    );
}

#[test]
fn codex_resume_normalization_is_transactional_and_ordinary_saves_stay_strict() {
    let directory = tempdir().unwrap();
    let store = StateStore::open(directory.path().join("chat.sqlite3"), boot("chat-boot")).unwrap();
    let (mut workspace, mut source) = agent_workspace(crate::agent::Provider::Codex);
    let previous = source
        .terminal
        .as_ref()
        .unwrap()
        .continuity
        .live_proof()
        .unwrap();
    let conversation = source.launch.session_id.take();
    source.proof = Some(previous.clone());
    source.terminal = None;
    source.launch.recipe.arguments = vec!["--remote".into(), "unix://".into()];
    assert!(source.claim_owned_codex_listener(Path::new("/run/test-native"), &previous));
    source.launch.session_id = conversation;
    source.native_continuity = crate::chat::NativeContinuity::Durable {
        provider_version: "0.100.0".into(),
    };
    let card = workspace.cards[0].id;
    workspace.cards[0].kind = CardKind::Chat(source.clone());
    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();
    let mut replacement = source.clone();
    replacement.proof.as_mut().unwrap().host_incarnation = "next-daemon".into();
    replacement.launch.recipe.arguments.splice(
        0..0,
        [
            "resume".into(),
            replacement.launch.session_id.clone().unwrap(),
        ],
    );
    workspace.cards[0].kind = CardKind::Chat(replacement.clone());
    assert!(matches!(
        card_refusal(lane.save(&store, &workspace), workspace.cards[0].id),
        StoreError::InvalidState(_)
    ));
    let mut stale = source.clone();
    stale
        .launch
        .recipe
        .environment
        .insert("ACCOUNT_HOME".into(), "/other".into());
    assert!(
        store
            .rebind_chat_upgrade(card, &stale, &replacement)
            .is_err()
    );
    assert_eq!(
        store.load_card(card, None).unwrap().unwrap().kind,
        CardKind::Chat(source.clone())
    );
    store
        .rebind_chat_upgrade(card, &source, &replacement)
        .unwrap();
    store
        .rebind_chat_upgrade(card, &source, &replacement)
        .unwrap();
    lane.save(&store, &workspace).unwrap();
    drop(store);
    let reopened =
        StateStore::open(directory.path().join("chat.sqlite3"), boot("chat-boot")).unwrap();
    assert_eq!(
        reopened.load_card(card, None).unwrap().unwrap().kind,
        CardKind::Chat(replacement)
    );
}

#[test]
fn legacy_and_durable_codex_hundred_panes_save_reopen_across_three_generations() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("migration.sqlite3");
    let boot_id = boot("chat-boot");
    let store = StateStore::open(&path, boot_id.clone()).unwrap();
    let (mut workspace, template) = agent_workspace(crate::agent::Provider::Codex);
    let card_template = workspace.cards[0].clone();
    let proof = template
        .terminal
        .as_ref()
        .unwrap()
        .continuity
        .live_proof()
        .unwrap();
    workspace.cards.clear();
    for index in 0..100 {
        let mut source = template.clone();
        source.id = TerminalId::new();
        source.proof = Some(proof.clone());
        source.terminal = None;
        source.launch.session_id = None;
        source.launch.recipe.arguments = vec![
            "--remote".into(),
            "unix://".into(),
            "--model".into(),
            "fixture-luna".into(),
        ];
        source.launch.recipe.environment.insert(
            "CODEX_HOME".into(),
            format!(
                "/fixture/{}/account-{index}",
                if index % 2 == 0 { "system" } else { "managed" }
            ),
        );
        source
            .launch
            .recipe
            .unset_environment
            .insert("OPENAI_API_KEY".into());
        assert!(source.claim_owned_codex_listener(Path::new("/fixture/listeners"), &proof));
        source.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        if index % 3 == 0 {
            source.native_continuity = crate::chat::NativeContinuity::Durable {
                provider_version: "0.162.0".into(),
            };
        }
        if index % 5 == 0 {
            let mut terminal = template.terminal.clone().unwrap();
            terminal.id = source.id;
            terminal.launch = source.launch.terminal_recipe().unwrap();
            source.terminal = Some(terminal);
        }
        let mut card = card_template.clone();
        card.id = CardId::new();
        card.kind = CardKind::Chat(source);
        workspace
            .chat_drafts
            .insert(card.id, format!("Unsent draft for pane {index}"));
        workspace.cards.push(card);
    }
    workspace.focused = Some(workspace.cards[0].id);
    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();
    for generation in 1..=3 {
        for card in &mut workspace.cards {
            let CardKind::Chat(source) = &card.kind else {
                unreachable!()
            };
            let mut replacement = source.clone();
            replacement.proof.as_mut().unwrap().host_incarnation =
                format!("migration-{generation}").into();
            if let Some(terminal) = replacement.terminal.as_mut() {
                terminal.continuity = TerminalContinuity::Live {
                    host_session_id: proof.host_session_id.clone(),
                    boot_id: proof.boot_id.clone(),
                    host_incarnation: format!("migration-{generation}").into(),
                };
            }
            assert!(crate::chat::is_upgrade_recovery(source, &replacement));
            store
                .rebind_chat_upgrade(card.id, source, &replacement)
                .unwrap();
            card.kind = CardKind::Chat(replacement);
        }
        lane.save(&store, &workspace).unwrap();
        let reopened = StateStore::open(&path, boot_id.clone()).unwrap();
        let restored = reopened
            .load_workspace(workspace.id, None)
            .unwrap()
            .unwrap();
        assert_eq!(restored.cards.len(), 100);
        assert_eq!(restored.chat_drafts, workspace.chat_drafts);
        for (expected, actual) in workspace.cards.iter().zip(&restored.cards) {
            assert_eq!(actual.kind, expected.kind);
        }
    }
}

#[test]
fn authenticated_upgrade_identity_learning_is_transactional_and_keeps_pair_and_account_exact() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("identity-learning.sqlite3");
    let store = StateStore::open(&path, boot("chat-boot")).unwrap();
    let (mut workspace, mut source) = agent_workspace(crate::agent::Provider::Codex);
    source.proof = source.terminal.as_ref().unwrap().continuity.live_proof();
    let conversation = source.launch.session_id.take().unwrap();
    let mut replacement = source.clone();
    replacement.launch.session_id = Some(conversation);
    replacement.proof.as_mut().unwrap().host_incarnation = "learned-daemon".into();
    let proof = replacement.proof.as_ref().unwrap();
    replacement.terminal.as_mut().unwrap().continuity = TerminalContinuity::Live {
        host_session_id: proof.host_session_id.clone(),
        boot_id: proof.boot_id.clone(),
        host_incarnation: proof.host_incarnation.clone(),
    };
    assert!(!crate::chat::is_upgrade_recovery(&source, &replacement));
    assert!(crate::chat::is_upgrade_identity_learning(
        &source,
        &replacement
    ));
    let card = workspace.cards[0].id;
    workspace.cards[0].kind = CardKind::Chat(source.clone());
    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();
    for mutation in 0..9 {
        let mut changed = replacement.clone();
        match mutation {
            0 => {
                changed
                    .launch
                    .recipe
                    .environment
                    .insert("CODEX_HOME".into(), "/different-account".into());
            }
            1 => {
                changed
                    .launch
                    .recipe
                    .unset_environment
                    .insert("CHANGED_SETTING".into());
            }
            2 => changed
                .launch
                .recipe
                .arguments
                .push("--different-options".into()),
            3 => changed.launch.recipe.working_directory = "/different-project".into(),
            4 => changed.proof = source.proof.clone(),
            5 => changed.proof.as_mut().unwrap().boot_id = boot("another-boot"),
            6 => changed.terminal.as_mut().unwrap().resume_hint = Some("another-thread".into()),
            7 => changed
                .terminal
                .as_mut()
                .unwrap()
                .launch
                .arguments
                .push("--different-listener".into()),
            _ => changed.terminal.as_mut().unwrap().id = TerminalId::new(),
        }
        assert!(
            !crate::chat::is_upgrade_identity_learning(&source, &changed),
            "mutation {mutation}"
        );
        assert!(store.rebind_chat_upgrade(card, &source, &changed).is_err());
    }
    workspace.cards[0].kind = CardKind::Chat(replacement.clone());
    assert!(
        matches!(
            card_refusal(lane.save(&store, &workspace), workspace.cards[0].id),
            StoreError::InvalidState(_)
        ),
        "ordinary save cannot learn a paired upgrade identity"
    );
    store
        .rebind_chat_upgrade(card, &source, &replacement)
        .unwrap();
    lane.save(&store, &workspace).unwrap();
    drop(store);
    let reopened = StateStore::open(path, boot("chat-boot")).unwrap();
    assert_eq!(
        reopened.load_card(card, None).unwrap().unwrap().kind,
        CardKind::Chat(replacement)
    );
}

#[test]
fn upgrade_recovery_requires_exact_lineage_and_keeps_snapshots_strict() {
    let directory = tempdir().unwrap();
    let store = StateStore::open(directory.path().join("chat.sqlite3"), boot("chat-boot")).unwrap();
    let (mut workspace, mut source) = agent_workspace(crate::agent::Provider::Omp);
    source.proof = source.terminal.as_ref().unwrap().continuity.live_proof();
    source.terminal = None;
    let card = workspace.cards[0].id;
    workspace.cards[0].kind = CardKind::Chat(source.clone());
    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();

    // Restarting the same provider conversation with its issued recipe
    // remains an ordinary save; an explicit upgrade still preserves its known ID.
    source.proof.as_mut().unwrap().host_incarnation = "second-daemon".into();
    workspace.cards[0].kind = CardKind::Chat(source.clone());
    lane.save(&store, &workspace).unwrap();
    let mut replacement = source.clone();
    replacement.proof.as_mut().unwrap().host_incarnation = "third-daemon".into();
    let mut wrong_thread = replacement.clone();
    wrong_thread.launch.session_id = Some("00000000-0000-4000-8000-000000000002".into());
    workspace.cards[0].kind = CardKind::Chat(wrong_thread.clone());
    assert!(matches!(
        card_refusal(lane.save(&store, &workspace), workspace.cards[0].id),
        StoreError::InvalidState(_)
    ));
    assert!(
        store
            .rebind_chat_upgrade(card, &source, &wrong_thread)
            .is_err()
    );
    assert_eq!(
        store.load_card(card, None).unwrap().unwrap().kind,
        CardKind::Chat(source.clone())
    );
    workspace.cards[0].kind = CardKind::Chat(replacement.clone());
    for altered in 0..8 {
        let mut refused = replacement.clone();
        match altered {
            0 => refused.id = TerminalId::new(),
            1 => refused.launch.provider = crate::agent::Provider::Claude,
            2 => refused.launch.recipe.program = "other-provider".into(),
            3 => {
                refused
                    .launch
                    .recipe
                    .environment
                    .insert("ACCOUNT_HOME".into(), "/other".into());
            }
            4 => refused.proof = None,
            5 => refused.proof = source.proof.clone(),
            6 => refused.launch.session_id = None,
            _ => refused.proof.as_mut().unwrap().host_incarnation = "".into(),
        }
        assert!(
            store.rebind_chat_upgrade(card, &source, &refused).is_err(),
            "alteration {altered}"
        );
    }
    let mut stale = source.clone();
    stale.launch.recipe.arguments.push("--stale".into());
    let mut stale_replacement = replacement.clone();
    stale_replacement.launch.recipe = stale.launch.recipe.clone();
    assert!(
        store
            .rebind_chat_upgrade(card, &stale, &stale_replacement)
            .is_err()
    );
    assert_eq!(
        store.load_card(card, None).unwrap().unwrap().kind,
        CardKind::Chat(source.clone())
    );
    store
        .rebind_chat_upgrade(card, &source, &replacement)
        .unwrap();
    store
        .rebind_chat_upgrade(card, &source, &replacement)
        .unwrap();
    lane.save(&store, &workspace).unwrap();
    let reopened =
        StateStore::open(directory.path().join("chat.sqlite3"), boot("chat-boot")).unwrap();
    assert_eq!(
        reopened.load_card(card, None).unwrap().unwrap().kind,
        CardKind::Chat(replacement)
    );
}

#[test]
fn raw_retained_upgrade_rebind_cannot_replace_authenticated_actor_evidence() {
    for known in [false, true] {
        let directory = tempdir().unwrap();
        let store = StateStore::open(
            directory.path().join("retained-upgrade.sqlite3"),
            boot("chat-boot"),
        )
        .unwrap();
        let (mut workspace, mut source) = agent_workspace(crate::agent::Provider::Claude);
        source.proof = source.terminal.as_ref().unwrap().continuity.live_proof();
        source.terminal = None;
        source.launch.recipe.arguments.clear();
        if !known {
            source.launch.session_id = None;
        }
        source.native_continuity =
            crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
        let card = workspace.cards[0].id;
        workspace.cards[0].kind = CardKind::Chat(source.clone());
        workspace
            .chat_drafts
            .insert(card, "Keep this unsent draft".into());
        let mut lane = SaveLane::default();
        lane.save(&store, &workspace).unwrap();
        for learn_or_replace in [false, true] {
            let mut replacement = source.clone();
            replacement.proof.as_mut().unwrap().host_incarnation = "successor".into();
            if learn_or_replace {
                replacement.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
            }
            assert!(
                store
                    .rebind_chat_upgrade(card, &source, &replacement)
                    .is_err(),
                "descriptor-only rebind must require the authenticated retained witness"
            );
            assert_eq!(
                store.load_card(card, None).unwrap().unwrap().kind,
                CardKind::Chat(source.clone())
            );
            assert_eq!(
                store
                    .load_workspace(workspace.id, None)
                    .unwrap()
                    .unwrap()
                    .chat_drafts,
                workspace.chat_drafts,
                "a refused transition preserves the committed draft"
            );
        }
    }
}

#[test]
fn account_recovery_rebinds_only_the_exact_saved_conversation() {
    let directory = tempdir().unwrap();
    let store = StateStore::open(directory.path().join("chat.sqlite3"), boot("chat-boot")).unwrap();
    let (mut workspace, mut source) = agent_workspace(crate::agent::Provider::Codex);
    source.proof = source.terminal.as_ref().unwrap().continuity.live_proof();
    source.terminal = None;
    source
        .launch
        .recipe
        .environment
        .insert("CODEX_HOME".into(), "/accounts/removed".into());
    let card = workspace.cards[0].id;
    workspace.cards[0].kind = CardKind::Chat(source.clone());
    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();
    let mut replacement = source.clone();
    replacement.id = TerminalId::new();
    replacement
        .launch
        .recipe
        .environment
        .insert("CODEX_HOME".into(), "/accounts/selected".into());
    replacement.launch.recipe.unset_environment.extend(
        crate::account::credential_overrides(crate::agent::Provider::Codex)
            .iter()
            .map(|name| (*name).to_owned()),
    );
    workspace.cards[0].kind = CardKind::Chat(replacement.clone());
    assert!(
        matches!(
            card_refusal(lane.save(&store, &workspace), workspace.cards[0].id),
            StoreError::InvalidState(_)
        ),
        "ordinary snapshots cannot rebind an account"
    );
    for altered in 0..5 {
        let mut refused = replacement.clone();
        match altered {
            0 => refused.launch.session_id = Some("different-conversation".into()),
            1 => refused.proof = None,
            2 => refused
                .launch
                .recipe
                .arguments
                .push("--different-option".into()),
            3 => refused.launch.provider = crate::agent::Provider::Claude,
            _ => {
                refused
                    .launch
                    .recipe
                    .environment
                    .insert("OPENAI_API_KEY".into(), "fixture".into());
            }
        }
        assert!(store.rebind_chat_account(card, &source, &refused).is_err());
    }
    let mut stale = source.clone();
    stale
        .launch
        .recipe
        .environment
        .insert("OTHER".into(), "stale".into());
    let mut stale_replacement = replacement.clone();
    stale_replacement
        .launch
        .recipe
        .environment
        .insert("OTHER".into(), "stale".into());
    assert!(
        store
            .rebind_chat_account(card, &stale, &stale_replacement)
            .is_err()
    );
    assert_eq!(
        store.load_card(card, None).unwrap().unwrap().kind,
        CardKind::Chat(source.clone())
    );
    store
        .rebind_chat_account(card, &source, &replacement)
        .unwrap();
    store
        .rebind_chat_account(card, &source, &replacement)
        .unwrap();
    lane.save(&store, &workspace).unwrap();
    let reopened =
        StateStore::open(directory.path().join("chat.sqlite3"), boot("chat-boot")).unwrap();
    assert_eq!(
        reopened.load_card(card, None).unwrap().unwrap().kind,
        CardKind::Chat(replacement)
    );
}

/// A window that follows a shared view takes the conversation another
/// client started in a chat card's place, begun or not, through an
/// explicit adoption of exactly the conversation it last saved (#2176).
#[test]
fn a_chat_card_adopts_the_conversation_its_shared_view_started() {
    let directory = tempdir().unwrap();
    let store = StateStore::open(directory.path().join("chat.sqlite3"), boot("chat-boot")).unwrap();
    let (mut workspace, begun) = agent_workspace(crate::agent::Provider::Claude);
    let draft = crate::chat::Session {
        native_continuity: Default::default(),
        owned_codex_listener: None,
        id: TerminalId::new(),
        launch: crate::chat::Launch {
            session_id: None,
            ..begun.launch.clone()
        },
        proof: None,
        terminal: None,
    };
    assert!(draft.is_unstarted());
    let card = workspace.cards[0].id;
    workspace.cards[0].kind = CardKind::Chat(draft.clone());
    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();

    let started = crate::chat::Session {
        id: TerminalId::new(),
        launch: crate::chat::Launch {
            session_id: Some(uuid::Uuid::new_v4().to_string()),
            ..draft.launch.clone()
        },
        ..draft.clone()
    };
    workspace.cards[0].kind = CardKind::Chat(started.clone());
    // On its own, the snapshot showing it is a re-pointed card.
    assert!(matches!(
        card_refusal(lane.save(&store, &workspace), card),
        StoreError::InvalidState(_)
    ));
    // Only from the conversation this store holds.
    assert!(matches!(
        store.adopt_chat_identity(card, TerminalId::new(), &started),
        Err(StoreError::InvalidState(_))
    ));
    let mut invalid = started.clone();
    invalid.terminal = begun.terminal.clone();
    assert!(matches!(
        store.adopt_chat_identity(card, draft.id, &invalid),
        Err(StoreError::InvalidState(_))
    ));
    store.adopt_chat_identity(card, draft.id, &started).unwrap();
    // Retried, or already reached through this window's own writes.
    store.adopt_chat_identity(card, draft.id, &started).unwrap();
    lane.save(&store, &workspace).unwrap();
    assert_eq!(
        store.load_card(card, None).unwrap().unwrap().kind,
        CardKind::Chat(started)
    );
}

/// A chat card takes a new provider, account, or conversation only through
/// explicit replacement, never through an ordinary workspace snapshot.
#[test]
fn a_chat_card_takes_a_new_conversation_only_through_its_replacement() {
    let directory = tempdir().unwrap();
    let store = StateStore::open(directory.path().join("chat.sqlite3"), boot("chat-boot")).unwrap();
    let (mut workspace, begun) = agent_workspace(crate::agent::Provider::Codex);
    let source = begun.terminal.clone().unwrap();
    let proof = source.continuity.live_proof();
    let fresh = |provider: crate::agent::Provider, id: TerminalId, home: Option<&str>| {
        let mut recipe = begun.launch.recipe.clone();
        recipe.program = provider.executable().into();
        recipe.arguments.clear();
        if let Some(home) = home {
            recipe
                .environment
                .insert("CLAUDE_CONFIG_DIR".into(), home.into());
        }
        crate::chat::Session {
            native_continuity: Default::default(),
            owned_codex_listener: None,
            id,
            launch: crate::chat::Launch {
                provider,
                recipe,
                session_id: None,
                draft_model: None,
            },
            proof: None,
            terminal: None,
        }
    };
    // A thread the daemon started already names its conversation, which
    // is why the store cannot tell on its own that it is empty.
    let started = |session: &crate::chat::Session| crate::chat::Session {
        launch: crate::chat::Launch {
            session_id: Some(uuid::Uuid::new_v4().to_string()),
            ..session.launch.clone()
        },
        proof: proof.clone(),
        ..session.clone()
    };
    let codex = started(&fresh(
        crate::agent::Provider::Codex,
        TerminalId::new(),
        None,
    ));
    let card = workspace.cards[0].id;
    workspace.cards[0].kind = CardKind::Chat(codex.clone());
    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();

    // Another provider under the same identity.
    let claude = fresh(crate::agent::Provider::Claude, codex.id, None);
    workspace.cards[0].kind = CardKind::Chat(claude.clone());
    assert!(matches!(
        card_refusal(lane.save(&store, &workspace), workspace.cards[0].id),
        StoreError::InvalidState(_)
    ));
    store
        .replace_chat_identity(card, codex.id, &claude)
        .unwrap();
    // A retried replacement that already landed is not an error.
    store
        .replace_chat_identity(card, codex.id, &claude)
        .unwrap();
    lane.save(&store, &workspace).unwrap();
    // The new thread then names its conversation through the proof check.
    let claude = started(&claude);
    workspace.cards[0].kind = CardKind::Chat(claude.clone());
    lane.save(&store, &workspace).unwrap();

    // Another account, which also renews the identity.
    let managed = fresh(
        crate::agent::Provider::Claude,
        TerminalId::new(),
        Some("/accounts/claude/a"),
    );
    assert!(matches!(
        store.replace_chat_identity(card, TerminalId::new(), &managed),
        Err(StoreError::InvalidState(_))
    ));
    // Only a conversation that has not begun takes a card's place: a
    // replacement cannot smuggle in a native session the proof check
    // would have refused.
    assert!(matches!(
        store.replace_chat_identity(card, claude.id, &started(&managed)),
        Err(StoreError::InvalidState(_))
    ));
    store
        .replace_chat_identity(card, claude.id, &managed)
        .unwrap();
    workspace.cards[0].kind = CardKind::Chat(managed.clone());
    lane.save(&store, &workspace).unwrap();
    assert_eq!(
        store.load_card(card, None).unwrap().unwrap().kind,
        CardKind::Chat(managed.clone())
    );
    // What the next launch restores is the new conversation.
    drop(store);
    let reopened =
        StateStore::open(directory.path().join("chat.sqlite3"), boot("chat-boot")).unwrap();
    assert_eq!(
        reopened.load_card(card, None).unwrap().unwrap().kind,
        CardKind::Chat(managed.clone())
    );

    // A replacement never gives a card a source it did not have.
    let mut paired = fresh(crate::agent::Provider::Claude, managed.id, None);
    paired.terminal = Some(source);
    assert!(matches!(
        reopened.replace_chat_identity(card, managed.id, &paired),
        Err(StoreError::InvalidState(_))
    ));
}

/// A chat that has not begun has only launch options to change: its
/// account, model or permissions. A snapshot saves those over the stored
/// draft like any other pane edit, together with the rest of the window,
/// while a started conversation and the draft's own identity stay fenced.
#[test]
fn an_unstarted_chat_saves_new_launch_options_with_the_window() {
    let directory = tempdir().unwrap();
    let database = directory.path().join("chat.sqlite3");
    let store = StateStore::open(&database, boot("chat-boot")).unwrap();
    let (mut workspace, begun) = agent_workspace(crate::agent::Provider::Claude);
    let mut draft = begun.clone();
    draft.id = TerminalId::new();
    draft.launch.recipe.arguments.clear();
    draft
        .launch
        .recipe
        .environment
        .insert("CLAUDE_CONFIG_DIR".into(), "/accounts/claude/a".into());
    draft.launch.session_id = None;
    draft.proof = None;
    draft.terminal = None;
    assert!(draft.is_unstarted());
    let mut sibling = workspace.cards[0].clone();
    sibling.id = CardId::new();
    sibling.title = "sibling".into();
    workspace.cards[0].kind = CardKind::Chat(draft.clone());
    workspace.cards.push(sibling);
    let card = workspace.cards[0].id;
    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();

    let mut retargeted = draft.clone();
    retargeted
        .launch
        .recipe
        .environment
        .insert("CLAUDE_CONFIG_DIR".into(), "/accounts/claude/b".into());
    crate::chat::apply_claude_permission_mode(&mut retargeted.launch.recipe, "plan");
    retargeted
        .launch
        .recipe
        .arguments
        .extend(["--model".into(), "fixture-model".into()]);
    workspace.cards[0].kind = CardKind::Chat(retargeted.clone());
    workspace.cards[1].title = "sibling renamed".into();
    workspace.focused = Some(workspace.cards[1].id);
    lane.save(&store, &workspace).unwrap();
    drop(store);
    let reopened = StateStore::open(&database, boot("chat-boot")).unwrap();
    let saved = reopened
        .load_workspace(workspace.id, None)
        .unwrap()
        .unwrap();
    assert_eq!(saved.cards[0].kind, CardKind::Chat(retargeted.clone()));
    assert_eq!(saved.cards[1].title, "sibling renamed");
    assert_eq!(saved.focused, Some(workspace.cards[1].id));

    // Its identity and provider still change only through replacement.
    let refused = |lane: &mut SaveLane, workspace: &WorkspaceState, session| {
        let mut workspace = workspace.clone();
        workspace.cards[0].kind = CardKind::Chat(session);
        match card_refusal(lane.save(&reopened, &workspace), card) {
            StoreError::InvalidState(violation) => violation.message().to_owned(),
            other => panic!("expected a refused identity, got {other:?}"),
        }
    };
    let renewed = crate::chat::Session {
        id: TerminalId::new(),
        ..retargeted.clone()
    };
    assert!(refused(&mut lane, &workspace, renewed).contains("(identity)"));
    let mut codex = retargeted.clone();
    codex.launch.provider = crate::agent::Provider::Codex;
    assert!(refused(&mut lane, &workspace, codex).contains("(provider)"));

    // Once begun, the conversation keeps the launch it began with: a
    // started descriptor neither takes nor leaves another account.
    let mut started = retargeted.clone();
    started.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
    started.proof = begun.terminal.as_ref().unwrap().continuity.live_proof();
    workspace.cards[0].kind = CardKind::Chat(started.clone());
    lane.save(&reopened, &workspace).unwrap();
    let other_account = |mut session: crate::chat::Session| {
        session
            .launch
            .recipe
            .environment
            .insert("CLAUDE_CONFIG_DIR".into(), "/accounts/claude/a".into());
        session
    };
    assert!(
        refused(&mut lane, &workspace, other_account(started.clone())).contains("(launch recipe)")
    );
    assert!(refused(&mut lane, &workspace, other_account(retargeted)).contains("(launch recipe)"));

    // Closing a pane whose recipe storage refuses stores its tombstone
    // over the recipe storage holds.
    workspace.cards[0].kind = CardKind::Chat(other_account(started.clone()));
    workspace.cards[0].existence = Existence::Closed {
        tombstone: Tombstone {
            operation_id: None,
            closed_at_unix_ms: 785,
            reason: Some("user closed".into()),
        },
    };
    assert!(lane.save(&reopened, &workspace).unwrap().refused.is_empty());
    let closed = reopened.load_card(card, None).unwrap().unwrap();
    assert!(matches!(closed.existence, Existence::Closed { .. }));
    assert_eq!(closed.kind, CardKind::Chat(started));
}

/// One pane storage refuses does not strand the rest of its window. The
/// refused pane keeps exactly what storage held for it while every other
/// change commits, and the refusal is returned so the writer goes on
/// reporting the pane. Closing it stores its tombstone.
#[test]
fn a_refused_pane_keeps_its_stored_content_while_the_window_saves() {
    let directory = tempdir().unwrap();
    let database = directory.path().join("chat.sqlite3");
    let store = StateStore::open(&database, boot("chat-boot")).unwrap();
    let (mut workspace, begun) = agent_workspace(crate::agent::Provider::Claude);
    let mut draft = begun.clone();
    draft.id = TerminalId::new();
    draft.launch.session_id = None;
    draft.proof = None;
    draft.terminal = None;
    let mut sibling = workspace.cards[0].clone();
    sibling.id = CardId::new();
    workspace.cards[0].kind = CardKind::Chat(draft.clone());
    workspace.cards.push(sibling);
    let (card, sibling) = (workspace.cards[0].id, workspace.cards[1].id);
    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();
    let held = store.load_card(card, None).unwrap().unwrap();

    // A conversation re-pointed without its replacement, beside ordinary
    // edits to the window and another pane.
    workspace.cards[0].kind = CardKind::Chat(crate::chat::Session {
        id: TerminalId::new(),
        ..draft.clone()
    });
    workspace.cards[0].title = "re-pointed".into();
    workspace.cards[1].title = "sibling renamed".into();
    workspace.focused = Some(sibling);
    workspace.chat_drafts.insert(card, "unsent text".into());
    let previous = lane.workspace;
    let commit = lane.save(&store, &workspace).unwrap();
    assert!(commit.generation > previous);
    assert_eq!(commit.card_generations[&card], held.generation);
    assert!(matches!(
        commit.refused.as_slice(),
        [StoreError::Card { card: refused, error }]
            if *refused == card
                && matches!(&**error, StoreError::InvalidState(violation)
                    if violation.message().contains("(identity)"))
    ));
    drop(store);
    let store = StateStore::open(&database, boot("chat-boot")).unwrap();
    assert_eq!(store.load_card(card, None).unwrap().unwrap(), held);
    let saved = store.load_workspace(workspace.id, None).unwrap().unwrap();
    assert_eq!(saved.cards[1].title, "sibling renamed");
    assert_eq!(saved.focused, Some(sibling));
    assert_eq!(saved.chat_drafts[&card], "unsent text");

    // A terminal re-pointed without its relaunch is refused only after
    // its row is written, and the row comes back exactly as stored.
    let kept = store.load_card(sibling, None).unwrap().unwrap();
    let mut repointed = workspace.clone();
    let CardKind::Terminal(terminal) = &mut repointed.cards[1].kind else {
        unreachable!()
    };
    terminal.id = TerminalId::new();
    repointed.cards[1].title = "relaunch renamed".into();
    repointed.chat_drafts.insert(card, "later text".into());
    let commit = lane.save(&store, &repointed).unwrap();
    assert!(matches!(
        commit.refused.as_slice(),
        [StoreError::Card { card, .. }, StoreError::Card { card: other, .. }]
            if (*card, *other) == (workspace.cards[0].id, sibling)
    ));
    assert_eq!(commit.card_generations[&sibling], kept.generation);
    assert_eq!(store.load_card(sibling, None).unwrap().unwrap(), kept);
    let saved = store.load_workspace(workspace.id, None).unwrap().unwrap();
    assert_eq!(saved.chat_drafts[&card], "later text");
    let repeated = lane.save(&store, &repointed).unwrap();
    assert_eq!(repeated.refused.len(), 2);
    assert_eq!(repeated.generation, commit.generation);

    // A card storage never held has nothing to keep, so refusing it still
    // refuses the window.
    let mut unsaved = workspace.clone();
    let mut fresh = unsaved.cards[1].clone();
    fresh.id = CardId::new();
    let CardKind::Terminal(source) = &fresh.kind else {
        unreachable!()
    };
    fresh.kind = CardKind::Chat(crate::chat::Session {
        id: TerminalId::new(),
        terminal: Some(Box::new(source.clone())),
        ..draft.clone()
    });
    let fresh_id = fresh.id;
    unsaved.cards.push(fresh);
    unsaved.cards[1].title = "not saved".into();
    assert!(matches!(
        lane.save(&store, &unsaved),
        Err(StoreError::Card { card, .. }) if card == fresh_id
    ));
    assert_eq!(
        store.load_card(sibling, None).unwrap().unwrap().title,
        "sibling renamed"
    );

    // Closing the refused pane is the remedy, and storage takes it.
    workspace.cards[0].existence = Existence::Closed {
        tombstone: Tombstone {
            operation_id: None,
            closed_at_unix_ms: 784,
            reason: Some("user closed".into()),
        },
    };
    let commit = lane.save(&store, &workspace).unwrap();
    assert!(commit.refused.is_empty());
    assert!(matches!(
        store.load_card(card, None).unwrap().unwrap().existence,
        Existence::Closed { .. }
    ));
}

/// A new Codex thread asks for a listener of its own with a bare
/// `unix://` remote, and the daemon starts it on that thread's socket.
/// The card is saved before the start completes, so the started thread
/// must save over it; that used to be refused as a changed launch, which
/// failed every later save and left the card with no conversation to
/// restore.
#[test]
fn a_new_codex_thread_saves_as_the_daemon_started_it() {
    let directory = tempdir().unwrap();
    let store = StateStore::open(directory.path().join("chat.sqlite3"), boot("chat-boot")).unwrap();
    let (mut workspace, begun) = agent_workspace(crate::agent::Provider::Codex);
    let proof = begun.terminal.as_ref().unwrap().continuity.live_proof();
    let mut asked = begun.clone();
    asked.launch.recipe.arguments = vec!["--remote".into(), "unix://".into()];
    asked.launch.session_id = None;
    asked.proof = None;
    asked.terminal = None;
    asked.id = TerminalId::new();
    workspace.cards[0].kind = CardKind::Chat(asked.clone());
    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();
    let started = |remote: String| {
        let mut session = asked.clone();
        session.launch.recipe.arguments[1] = remote;
        session.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        session.proof = proof.clone();
        session
    };
    let daemon_root = directory.path().join("daemon-tmp");
    assert_ne!(daemon_root, std::env::temp_dir());
    let mut own = asked.clone();
    assert!(own.claim_owned_codex_listener(&daemon_root, proof.as_ref().unwrap()));
    own.proof = proof.clone();
    own.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
    let mut save = |session: &crate::chat::Session| {
        let mut workspace = workspace.clone();
        workspace.cards[0].kind = CardKind::Chat(session.clone());
        lane.save(&store, &workspace)
    };

    // Any other endpoint is a different launch.
    let elsewhere = crate::chat::Session {
        native_continuity: Default::default(),
        owned_codex_listener: None,
        id: TerminalId::new(),
        ..asked.clone()
    };
    for remote in [
        "unix:///tmp/elsewhere/control.sock".to_owned(),
        format!(
            "unix://{}/cagents-codex-{}/control.sock",
            daemon_root.display(),
            elsewhere.id
        ),
    ] {
        assert!(matches!(
            card_refusal(save(&started(remote)), workspace.cards[0].id),
            StoreError::InvalidState(violation) if violation.message().contains("launch recipe")
        ));
    }
    let mut other_option = own.clone();
    other_option.launch.recipe.arguments.push("--search".into());
    assert!(matches!(
        card_refusal(save(&other_option), workspace.cards[0].id),
        StoreError::InvalidState(_)
    ));

    assert!(own.owns_codex_listener());
    save(&own).unwrap();
    let reopened =
        StateStore::open(directory.path().join("chat.sqlite3"), boot("chat-boot")).unwrap();
    match reopened.load_card(workspace.cards[0].id, None).unwrap() {
        Some(CardState {
            kind: CardKind::Chat(stored),
            ..
        }) => assert_eq!(stored, own),
        other => panic!("the card is stored as the started thread: {other:?}"),
    }
    // Once begun, the thread keeps that endpoint.
    let mut rewound = own.clone();
    rewound.launch.recipe.arguments[1] = "unix://".into();
    assert!(matches!(
        card_refusal(save(&rewound), workspace.cards[0].id),
        StoreError::InvalidState(_)
    ));
    let mut changed_allocator = own.clone();
    changed_allocator
        .owned_codex_listener
        .as_mut()
        .unwrap()
        .allocator
        .host_incarnation = "unrelated".into();
    assert!(matches!(
        card_refusal(save(&changed_allocator), workspace.cards[0].id),
        StoreError::InvalidState(_)
    ));
    let mut next_host = own.clone();
    next_host.proof.as_mut().unwrap().host_incarnation = "next-host".into();
    save(&next_host).unwrap();
}

/// Resume conversation reopens a saved Codex thread with a bare `unix://`
/// remote, and the daemon gives it a listener of its own when no shared
/// daemon serves it. The started thread saves over the reopened card; any
/// other change to its launch is still refused.
#[test]
fn a_reopened_codex_thread_saves_as_the_daemon_started_it() {
    let directory = tempdir().unwrap();
    let store = StateStore::open(directory.path().join("chat.sqlite3"), boot("chat-boot")).unwrap();
    let (mut workspace, begun) = agent_workspace(crate::agent::Provider::Codex);
    let proof = begun.terminal.as_ref().unwrap().continuity.live_proof();
    let mut reopened = begun.clone();
    reopened
        .launch
        .recipe
        .arguments
        .extend(["--remote".into(), "unix://".into()]);
    reopened.proof = None;
    reopened.terminal = None;
    reopened.id = TerminalId::new();
    workspace.cards[0].kind = CardKind::Chat(reopened.clone());
    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();
    let mut save = |session: &crate::chat::Session| {
        let mut workspace = workspace.clone();
        workspace.cards[0].kind = CardKind::Chat(session.clone());
        lane.save(&store, &workspace)
    };

    let daemon_root = directory.path().join("daemon-tmp");
    let mut own = reopened.clone();
    assert!(
        own.claim_owned_codex_listener_for_unserved_thread(&daemon_root, proof.as_ref().unwrap())
    );
    own.proof = proof.clone();
    let mut other_thread = own.clone();
    other_thread.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
    assert!(matches!(
        card_refusal(save(&other_thread), workspace.cards[0].id),
        StoreError::InvalidState(_)
    ));
    let mut other_option = own.clone();
    other_option.launch.recipe.arguments.push("--search".into());
    assert!(matches!(
        card_refusal(save(&other_option), workspace.cards[0].id),
        StoreError::InvalidState(violation) if violation.message().contains("launch recipe")
    ));
    save(&own).unwrap();
    let stored =
        StateStore::open(directory.path().join("chat.sqlite3"), boot("chat-boot")).unwrap();
    match stored.load_card(workspace.cards[0].id, None).unwrap() {
        Some(CardState {
            kind: CardKind::Chat(stored),
            ..
        }) => assert_eq!(stored, own),
        other => panic!("the card is stored as the started thread: {other:?}"),
    }
}

#[test]
fn terminal_listener_evidence_survives_legacy_migration_and_restore() {
    let directory = tempdir().unwrap();
    let database = directory.path().join("terminal.sqlite3");
    let store = StateStore::open(&database, boot("chat-boot")).unwrap();
    let (mut workspace, mut chat) = agent_workspace(crate::agent::Provider::Codex);
    let card = workspace.cards[0].id;
    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();
    drop(store);
    let connection = Connection::open(&database).unwrap();
    connection
        .execute_batch(
            "ALTER TABLE terminal_recipes DROP COLUMN owned_codex_listener;
             ALTER TABLE terminal_recipes DROP COLUMN predecessor;
             DROP TABLE review_cache_files;
             DROP TABLE review_cache;
             DROP TABLE returned_chat_queues;
             PRAGMA user_version = 7;",
        )
        .unwrap();
    drop(connection);
    let store = StateStore::open(&database, boot("chat-boot")).unwrap();
    let restored = store.load_card(card, None).unwrap().unwrap();
    let CardKind::Terminal(legacy) = restored.kind else {
        panic!("terminal")
    };
    assert!(legacy.owned_codex_listener.is_none());
    assert!(legacy.predecessor.is_none());
    let CardKind::Terminal(original) = &workspace.cards[0].kind else {
        panic!("terminal")
    };
    assert_eq!(legacy.launch, original.launch);

    let proof = original.continuity.live_proof().unwrap();
    chat.terminal = None;
    chat.launch.session_id = None;
    chat.launch.recipe.arguments = vec!["--remote".into(), "unix://".into()];
    assert!(chat.claim_owned_codex_listener(&directory.path().join("daemon-tmp"), &proof));
    chat.launch.session_id = Some("77777777-1111-4111-8111-111111111111".into());
    let CardKind::Terminal(terminal) = &mut workspace.cards[0].kind else {
        panic!("terminal")
    };
    terminal.launch = chat.launch.terminal_recipe().unwrap();
    terminal.resume_hint = None;
    terminal.owned_codex_listener = chat.owned_codex_listener.clone();
    lane.save(&store, &workspace).unwrap();
    let restored = store.load_card(card, None).unwrap().unwrap();
    let CardKind::Terminal(restored) = restored.kind else {
        panic!("terminal")
    };
    assert!(restored.owns_codex_listener());
    assert_eq!(restored.owned_codex_listener, chat.owned_codex_listener);
    assert_eq!(store.schema_version().unwrap(), CURRENT_SCHEMA_VERSION);
    let mut corrupt = chat.owned_codex_listener.unwrap();
    corrupt.socket = PathBuf::from("relative.sock");
    store
        .lock_inner()
        .unwrap()
        .connection
        .execute(
            "UPDATE terminal_recipes SET owned_codex_listener = ?1 WHERE card_id = ?2",
            [serde_json::to_string(&corrupt).unwrap(), card.to_string()],
        )
        .unwrap();
    let error = store.load_card(card, None).unwrap_err();
    assert!(matches!(error, StoreError::CorruptRow { .. }));
    assert!(!error.refuses_content());
}

#[test]
fn chat_conversion_rejects_wrong_conversation_and_allows_codex_live_return() {
    let directory = tempdir().unwrap();
    let store = StateStore::open(directory.path().join("chat.sqlite3"), boot("chat-boot")).unwrap();
    let (mut workspace, chat) = agent_workspace(crate::agent::Provider::Codex);
    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();
    let mut wrong = chat.clone();
    wrong.launch.session_id = Some("88888888-1111-4111-8111-111111111111".into());
    workspace.cards[0].kind = CardKind::Chat(wrong);
    assert!(matches!(
        card_refusal(lane.save(&store, &workspace), workspace.cards[0].id),
        StoreError::InvalidState(_)
    ));
    workspace.cards[0].kind = CardKind::Chat(chat.clone());
    lane.save(&store, &workspace).unwrap();
    let mut wrong = chat.clone();
    wrong.id = TerminalId::new();
    workspace.cards[0].kind = CardKind::Chat(wrong);
    assert!(matches!(
        card_refusal(lane.save(&store, &workspace), workspace.cards[0].id),
        StoreError::InvalidState(_)
    ));
    let terminal = *chat.terminal.unwrap();
    workspace.cards[0].kind = CardKind::Terminal(terminal.clone());
    lane.save(&store, &workspace).unwrap();
    let proof = terminal.continuity.live_proof().unwrap();
    assert_eq!(
        store
            .load_card(workspace.cards[0].id, Some(&proof))
            .unwrap()
            .unwrap()
            .kind,
        CardKind::Terminal(terminal)
    );
}

#[test]
fn a_retained_claude_round_trip_saves_without_a_live_terminal_pair() {
    use crate::{agent::Provider, chat::NativeContinuity, model::agent_recovery::resume_recipe};

    let directory = tempdir().unwrap();
    let store = StateStore::open(directory.path().join("chat.sqlite3"), boot("chat-boot")).unwrap();
    let (mut workspace, mut chat) = agent_workspace(Provider::Claude);
    let CardKind::Terminal(source) = &mut workspace.cards[0].kind else {
        unreachable!()
    };
    source
        .launch
        .arguments
        .extend(["--permission-mode".into(), "manual".into()]);
    source.launch.environment.extend([
        ("CLAUDE_CONFIG_DIR".into(), "/fixture/claude".into()),
        ("PATH".into(), "/launcher/bin".into()),
    ]);
    let proof = source.continuity.live_proof().unwrap();
    chat.proof = Some(proof.clone());
    chat.launch.recipe = resume_recipe(&source.launch).unwrap();
    chat.launch.recipe.environment.extend([
        ("PATH".into(), "/foreground/bin".into()),
        ("SHELL".into(), "/bin/sh".into()),
    ]);
    chat.terminal = None;
    chat.native_continuity = NativeContinuity::RetainedClaudeActor { protocol: 2 };

    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();
    for mismatch in [
        "thread",
        "daemon",
        "account",
        "directory",
        "permission",
        "prompt",
    ] {
        let mut wrong = chat.clone();
        match mismatch {
            "thread" => wrong.launch.session_id = Some(uuid::Uuid::new_v4().to_string()),
            "daemon" => {
                wrong.proof.as_mut().unwrap().host_incarnation =
                    crate::model::HostIncarnation::new("other-daemon")
            }
            "account" => {
                wrong
                    .launch
                    .recipe
                    .environment
                    .insert("CLAUDE_CONFIG_DIR".into(), "/other".into());
            }
            "directory" => wrong.launch.recipe.working_directory = "/other".into(),
            "permission" => wrong.launch.recipe.arguments[1] = "auto".into(),
            "prompt" => wrong.launch.recipe.arguments.push("Another prompt".into()),
            _ => unreachable!(),
        }
        workspace.cards[0].kind = CardKind::Chat(wrong);
        assert!(
            matches!(
                card_refusal(lane.save(&store, &workspace), workspace.cards[0].id),
                StoreError::InvalidState(_)
            ),
            "{mismatch}"
        );
    }
    workspace.cards[0].kind = CardKind::Chat(chat.clone());
    let commit = lane.save(&store, &workspace).unwrap();
    assert!(commit.refused.is_empty(), "{:?}", commit.refused);
    assert_eq!(
        store
            .load_card(workspace.cards[0].id, Some(&proof))
            .unwrap()
            .unwrap()
            .kind,
        CardKind::Chat(chat)
    );
}

#[test]
fn a_retained_claude_handoff_saves_after_its_terminal_exit() {
    use crate::{agent::Provider, chat::NativeContinuity, model::TerminalExit};

    let directory = tempdir().unwrap();
    let store = StateStore::open(directory.path().join("chat.sqlite3"), boot("chat-boot")).unwrap();
    let (mut workspace, mut chat) = agent_workspace(Provider::Claude);
    let CardKind::Terminal(mut source) = workspace.cards[0].kind.clone() else {
        unreachable!()
    };
    let proof = source.continuity.live_proof().unwrap();
    chat.proof = Some(proof.clone());
    chat.terminal = None;
    chat.native_continuity = NativeContinuity::RetainedClaudeActor { protocol: 2 };
    let mut lane = SaveLane::default();
    assert!(lane.save(&store, &workspace).unwrap().refused.is_empty());

    // Before the daemon answers, the terminal's exit is saved by the window.
    let card = workspace.cards[0].id;
    source.continuity = TerminalContinuity::RelaunchAvailable {
        recipe: source.launch.clone(),
        last_exit: Some(TerminalExit {
            code: Some(0),
            signal: None,
            occurred_at_unix_ms: 1,
        }),
    };
    workspace.cards[0].kind = CardKind::Terminal(source);
    assert!(lane.save(&store, &workspace).unwrap().refused.is_empty());

    let mut other = chat.clone();
    other.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
    workspace.cards[0].kind = CardKind::Chat(other);
    assert!(matches!(
        card_refusal(lane.save(&store, &workspace), card),
        StoreError::InvalidState(_)
    ));
    workspace.cards[0].kind = CardKind::Chat(chat.clone());
    assert!(lane.save(&store, &workspace).unwrap().refused.is_empty());
    assert_eq!(
        store.load_card(card, Some(&proof)).unwrap().unwrap().kind,
        CardKind::Chat(chat)
    );
}

/// What an agent's pane shows: its chat, the console the daemon opened for
/// that chat, under the same ID, or the provider's own CLI.
#[derive(Clone, Copy, Debug)]
enum AgentPane {
    Chat(TerminalId),
    Console(TerminalId),
    Cli(TerminalId),
}

/// A window with one agent's pane, a proof of the host that runs the agent,
/// and what the pane's card holds for each thing the pane can show.
fn agent_pane() -> (
    WorkspaceState,
    HostSessionProof,
    impl Fn(AgentPane) -> CardKind,
) {
    let (workspace, mut chat) = agent_workspace(crate::agent::Provider::Claude);
    let agent = crate::model::AgentId::from_uuid(workspace.cards[0].id.as_uuid());
    let cli = *chat.terminal.take().unwrap();
    let proof = cli.continuity.live_proof().unwrap();
    chat.proof = Some(proof.clone());
    chat.native_continuity = crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
    let mut console = cli.clone();
    console.resume_hint = None;
    console.launch.program = "/fixture/bin/cagents".into();
    console.launch.arguments = vec!["agent".into(), "console".into(), agent.to_string()];
    let terminal = |id: TerminalId, terminal: &TerminalSession| {
        CardKind::Terminal(TerminalSession {
            id,
            transcript_path: Some(format!("/transcripts/{id}.log").into()),
            ..terminal.clone()
        })
    };
    let shown = move |pane: AgentPane| match pane {
        AgentPane::Chat(id) => CardKind::Chat(crate::chat::Session { id, ..chat.clone() }),
        AgentPane::Console(id) => terminal(id, &console),
        AgentPane::Cli(id) => terminal(id, &cli),
    };
    (workspace, proof, shown)
}

/// An agent's pane follows the agent: the daemon puts an ended console away
/// and opens another, and the chat gets another ID whenever the agent goes on
/// in a new process. Refusing any of it left the pane unsaved for good, and
/// its window could then not be closed. A card that is not that agent's own
/// follows nothing.
#[test]
fn an_agents_pane_saves_the_console_and_the_chat_its_agent_went_on_in() {
    use AgentPane::{Chat, Cli, Console};

    let [first, next] = [TerminalId::new(), TerminalId::new()];
    let mut wrong = Vec::new();
    for own in [true, false] {
        for (before, after) in [
            (Console(first), Chat(first)),
            (Console(first), Chat(next)),
            (Chat(first), Console(first)),
            (Chat(first), Console(next)),
            (Console(first), Console(next)),
            (Cli(first), Console(next)),
        ] {
            let directory = tempdir().unwrap();
            let store = StateStore::open(directory.path().join("agent.sqlite3"), boot("chat-boot"))
                .unwrap();
            let (mut workspace, proof, shown) = agent_pane();
            if !own {
                let another = CardId::new();
                workspace.cards[0].id = another;
                workspace.focused = Some(another);
            }
            let card = workspace.cards[0].id;
            let mut lane = SaveLane::default();
            workspace.cards[0].kind = shown(before);
            assert!(lane.save(&store, &workspace).unwrap().refused.is_empty());
            workspace.cards[0].kind = shown(after);
            let refused = lane.save(&store, &workspace).unwrap().refused;
            let stored = store.load_card(card, Some(&proof)).unwrap().unwrap().kind;
            if refused.is_empty() != own || stored != shown(if own { after } else { before }) {
                wrong.push(format!("own {own}, {before:?} to {after:?}: {refused:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// However often the agent goes on, its pane holds one terminal, and what each
/// of its consoles wrote stays claimed.
#[test]
fn an_agents_pane_keeps_the_output_of_every_console_it_went_through() {
    use AgentPane::{Chat, Console};

    let directory = tempdir().unwrap();
    let path = directory.path().join("agent.sqlite3");
    let store = StateStore::open(&path, boot("chat-boot")).unwrap();
    let (mut workspace, proof, shown) = agent_pane();
    let card = workspace.cards[0].id;
    let mut lane = SaveLane::default();
    let [first, second, third, fourth]: [TerminalId; 4] =
        std::array::from_fn(|_| TerminalId::new());
    let mut showed = first;
    for pane in [
        Console(first),
        // The window can follow the chat to another ID before it has saved
        // that the console ended.
        Chat(second),
        Chat(third),
        Console(third),
        Console(fourth),
        Chat(fourth),
        Console(fourth),
    ] {
        let kind = shown(pane);
        // A window that follows a chat to another ID says so first.
        if let CardKind::Chat(chat) = &kind {
            store.adopt_chat_identity(card, showed, chat).unwrap();
        }
        workspace.cards[0].kind = kind.clone();
        let commit = lane.save(&store, &workspace).unwrap();
        assert!(commit.refused.is_empty(), "{pane:?}: {:?}", commit.refused);
        assert_eq!(
            store.load_card(card, Some(&proof)).unwrap().unwrap().kind,
            kind
        );
        let (Chat(id) | Console(id) | AgentPane::Cli(id)) = pane;
        showed = id;
    }

    let claimed = store.claimed_transcript_names().unwrap();
    assert!(claimed.complete);
    for console in [first, third, fourth] {
        assert!(
            claimed.names.contains(&console.to_string()),
            "{console}: {claimed:?}"
        );
    }
    drop(store);
    assert_eq!(read_navigable_session_ids(&path).unwrap(), [fourth]);
}

/// A chat keeps the row of the terminal it came from, also once it was resumed
/// under another ID, and that row must not keep it from returning to a
/// terminal.
#[test]
fn a_claude_chat_resumed_under_another_id_returns_to_a_terminal() {
    let directory = tempdir().unwrap();
    let store = StateStore::open(directory.path().join("chat.sqlite3"), boot("chat-boot")).unwrap();
    let (mut workspace, mut chat) = agent_workspace(crate::agent::Provider::Claude);
    let card = workspace.cards[0].id;
    let source = *chat.terminal.take().unwrap();
    let proof = source.continuity.live_proof().unwrap();
    chat.proof = Some(proof.clone());
    chat.native_continuity = crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
    let mut lane = SaveLane::default();
    assert!(lane.save(&store, &workspace).unwrap().refused.is_empty());
    workspace.cards[0].kind = CardKind::Chat(chat.clone());
    assert!(lane.save(&store, &workspace).unwrap().refused.is_empty());

    let resumed = crate::chat::Session {
        id: TerminalId::new(),
        ..chat.clone()
    };
    store.rebind_chat_resume(card, &chat, &resumed).unwrap();
    let launch = resumed.launch.terminal_recipe().unwrap();
    let terminal = TerminalSession {
        id: TerminalId::new(),
        launch: launch.clone(),
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe: launch,
            last_exit: None,
        },
        transcript_path: None,
        ..source.clone()
    };
    workspace.cards[0].kind = CardKind::Terminal(terminal.clone());
    let commit = lane.save(&store, &workspace).unwrap();

    assert!(commit.refused.is_empty(), "{:?}", commit.refused);
    assert_eq!(
        store.load_card(card, Some(&proof)).unwrap().unwrap().kind,
        CardKind::Terminal(terminal.clone())
    );
    let claimed = store.claimed_transcript_names().unwrap();
    for terminal in [source.id, terminal.id] {
        assert!(claimed.names.contains(&terminal.to_string()));
    }
}

/// The daemon opens the CLI of a native Codex thread under the chat's own ID,
/// so there the terminal from before the resume is the only one with another.
#[test]
fn a_codex_chat_resumed_under_another_id_returns_to_its_cli() {
    // The app records the CLI as the chat's source before it converts the
    // card, but the writer may coalesce the two into one write.
    for paired_first in [true, false] {
        let directory = tempdir().unwrap();
        let store =
            StateStore::open(directory.path().join("chat.sqlite3"), boot("chat-boot")).unwrap();
        let (mut workspace, chat) = agent_workspace(crate::agent::Provider::Codex);
        let card = workspace.cards[0].id;
        let source = chat.terminal.as_deref().unwrap().clone();
        let proof = source.continuity.live_proof().unwrap();
        let mut lane = SaveLane::default();
        assert!(lane.save(&store, &workspace).unwrap().refused.is_empty());
        workspace.cards[0].kind = CardKind::Chat(chat.clone());
        assert!(lane.save(&store, &workspace).unwrap().refused.is_empty());

        let resumed = crate::chat::Session {
            id: TerminalId::new(),
            proof: Some(proof.clone()),
            terminal: None,
            ..chat.clone()
        };
        store.adopt_chat_identity(card, chat.id, &resumed).unwrap();
        let view = TerminalSession {
            id: resumed.id,
            launch: resumed
                .launch
                .terminal_recipe_with_permission_mode(None)
                .unwrap(),
            transcript_path: None,
            resume_hint: None,
            ..source.clone()
        };
        if paired_first {
            workspace.cards[0].kind = CardKind::Chat(crate::chat::Session {
                terminal: Some(Box::new(view.clone())),
                ..resumed
            });
            assert!(lane.save(&store, &workspace).unwrap().refused.is_empty());
        }
        workspace.cards[0].kind = CardKind::Terminal(view.clone());
        let commit = lane.save(&store, &workspace).unwrap();

        assert!(commit.refused.is_empty(), "{:?}", commit.refused);
        assert_eq!(
            store.load_card(card, Some(&proof)).unwrap().unwrap().kind,
            CardKind::Terminal(view.clone())
        );
        let claimed = store.claimed_transcript_names().unwrap();
        for terminal in [source.id, view.id] {
            assert!(claimed.names.contains(&terminal.to_string()));
        }
    }
}

/// The daemon resumes a Claude chat's terminal under the mode the provider
/// last confirmed. Refusing that recipe left the window on a terminal
/// while storage kept the retired chat, for every mode Claude can report.
#[test]
fn a_claude_chat_converts_to_its_terminal_under_the_confirmed_permission_mode() {
    for mode in [
        None,
        Some("manual"),
        Some("default"),
        Some("auto"),
        Some("acceptEdits"),
        Some("plan"),
        Some("dontAsk"),
        Some("bypassPermissions"),
    ] {
        let directory = tempdir().unwrap();
        let path = directory.path().join("chat.sqlite3");
        let store = StateStore::open(&path, boot("chat-boot")).unwrap();
        let (mut workspace, chat) = agent_workspace(crate::agent::Provider::Claude);
        workspace.cards[0].kind = CardKind::Chat(chat.clone());
        let mut lane = SaveLane::default();
        lane.save(&store, &workspace).unwrap();

        let recipe = chat
            .launch
            .terminal_recipe_with_permission_mode(mode)
            .unwrap();
        let terminal = TerminalSession {
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            id: TerminalId::new(),
            launch: recipe.clone(),
            continuity: TerminalContinuity::RelaunchAvailable {
                recipe,
                last_exit: None,
            },
            resume_hint: None,
            transcript_path: chat.terminal.as_ref().unwrap().transcript_path.clone(),
        };
        workspace.cards[0].kind = CardKind::Terminal(terminal.clone());
        lane.save(&store, &workspace).unwrap();
        drop(store);

        // A reopen restores the terminal, and the card can go back to
        // chat from it with the mode still in force.
        let store = StateStore::open(&path, boot("chat-boot")).unwrap();
        assert_eq!(
            store
                .load_card(workspace.cards[0].id, None)
                .unwrap()
                .unwrap()
                .kind,
            CardKind::Terminal(terminal.clone())
        );
        let resumed = terminal.agent_resume_recipe().unwrap();
        assert_eq!(
            mode.is_some(),
            resumed
                .arguments
                .windows(2)
                .any(|pair| pair[0] == "--permission-mode" && Some(pair[1].as_str()) == mode)
        );
        let again = crate::chat::Session {
            native_continuity: Default::default(),
            owned_codex_listener: None,
            id: terminal.id,
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Claude,
                recipe: resumed,
                session_id: chat.launch.session_id.clone(),
                draft_model: None,
            },
            proof: None,
            terminal: Some(Box::new(terminal.clone())),
        };
        workspace.cards[0].kind = CardKind::Chat(again.clone());
        lane.save(&store, &workspace).unwrap();

        // The next return carries whatever mode the chat confirmed since.
        let recipe = again
            .launch
            .terminal_recipe_with_permission_mode(Some("plan"))
            .unwrap();
        workspace.cards[0].kind = CardKind::Terminal(TerminalSession {
            id: TerminalId::new(),
            launch: recipe.clone(),
            continuity: TerminalContinuity::RelaunchAvailable {
                recipe,
                last_exit: None,
            },
            ..terminal
        });
        lane.save(&store, &workspace).unwrap();
    }
}

/// The mode is the only thing a handoff may add to the exact resume.
#[test]
fn a_chat_refuses_a_terminal_that_differs_from_its_resume_by_more_than_its_mode() {
    let (workspace, chat) = agent_workspace(crate::agent::Provider::Claude);
    drop(workspace);
    let launch = &chat.launch;
    let confirmed = launch
        .terminal_recipe_with_permission_mode(Some("plan"))
        .unwrap();
    assert!(launch.resumes_in_terminal(&confirmed));
    let mut other_conversation = launch.clone();
    other_conversation.session_id = Some("88888888-1111-4111-8111-111111111111".into());
    let mut extra_argument = confirmed.clone();
    extra_argument
        .arguments
        .splice(0..0, ["--dangerously-skip-permissions".to_owned()]);
    let mut unknown_mode = confirmed.clone();
    *unknown_mode.arguments.last_mut().unwrap() = "anything".into();
    let mut other_directory = confirmed.clone();
    other_directory.working_directory = "/elsewhere".into();
    let mut other_program = confirmed.clone();
    other_program.program = "codex".into();
    let mut other_environment = confirmed.clone();
    other_environment
        .environment
        .insert("CLAUDE_CONFIG_DIR".into(), "/another-account".into());
    for wrong in [
        extra_argument,
        unknown_mode,
        other_directory,
        other_program,
        other_environment,
    ] {
        assert!(!launch.resumes_in_terminal(&wrong), "{wrong:?}");
    }
    assert!(!other_conversation.resumes_in_terminal(&confirmed));

    // Codex's terminal has no such option.
    let (_, codex) = agent_workspace(crate::agent::Provider::Codex);
    let mut with_mode = codex.launch.terminal_recipe().unwrap();
    with_mode
        .arguments
        .extend(["--permission-mode".into(), "plan".into()]);
    assert!(!codex.launch.resumes_in_terminal(&with_mode));
}

/// A native Codex thread returns through a CLI view the daemon opens
/// under the chat's own identity; refusing it left every later save of
/// the window failing as refused by storage.
#[test]
fn a_native_codex_thread_converts_to_the_cli_view_the_daemon_opened_for_it() {
    // The app records the view as the chat's source before it converts
    // the card, but the writer may coalesce the two into one write.
    // The view names no permissions, as the thread keeps its own; one an
    // older daemon opened names those the chat was launched with.
    for (paired_first, older) in [(true, false), (false, false), (true, true), (false, true)] {
        let directory = tempdir().unwrap();
        let store =
            StateStore::open(directory.path().join("chat.sqlite3"), boot("chat-boot")).unwrap();
        let (mut workspace, paired) = agent_workspace(crate::agent::Provider::Codex);
        let source = paired.terminal.unwrap();
        let proof = source.continuity.live_proof().unwrap();
        let mut native = crate::chat::Session {
            native_continuity: Default::default(),
            owned_codex_listener: None,
            id: TerminalId::new(),
            launch: paired.launch,
            proof: Some(proof.clone()),
            terminal: None,
        };
        native.launch.recipe.arguments = vec![
            "--remote".into(),
            "unix://".into(),
            "--dangerously-bypass-approvals-and-sandbox".into(),
        ];
        let conversation = native.launch.session_id.take();
        assert!(native.claim_owned_codex_listener(&directory.path().join("daemon-tmp"), &proof));
        native.launch.session_id = conversation;
        workspace.cards[0].kind = CardKind::Chat(native.clone());
        let mut lane = SaveLane::default();
        lane.save(&store, &workspace).unwrap();

        let view = TerminalSession {
            owned_codex_listener: native.owned_codex_listener.clone(),
            recovery_origin: None,
            predecessor: None,
            id: native.id,
            // An older daemon kept the options the chat was launched with.
            launch: if older {
                native.launch.terminal_recipe().unwrap()
            } else {
                native
                    .launch
                    .terminal_recipe_with_permission_mode(None)
                    .unwrap()
            },
            transcript_path: None,
            resume_hint: None,
            continuity: source.continuity.clone(),
        };
        let mut other_host = view.clone();
        other_host.continuity = TerminalContinuity::DetachedSameBoot {
            host_session_id: "another-host".into(),
            boot_id: proof.boot_id.clone(),
            host_incarnation: proof.host_incarnation.clone(),
        };
        let mut other_command = view.clone();
        other_command.launch.arguments.push("--yolo".into());
        let mut unproven = view.clone();
        unproven.continuity = TerminalContinuity::RelaunchAvailable {
            recipe: view.launch.clone(),
            last_exit: None,
        };
        for wrong in [other_host, other_command, unproven] {
            workspace.cards[0].kind = CardKind::Terminal(wrong.clone());
            assert!(matches!(
                card_refusal(lane.save(&store, &workspace), workspace.cards[0].id),
                StoreError::InvalidState(_)
            ));
            let mut paired = native.clone();
            paired.terminal = Some(Box::new(wrong));
            workspace.cards[0].kind = CardKind::Chat(paired);
            assert!(matches!(
                card_refusal(lane.save(&store, &workspace), workspace.cards[0].id),
                StoreError::InvalidState(_)
            ));
        }
        if paired_first {
            let mut paired = native.clone();
            paired.terminal = Some(Box::new(view.clone()));
            workspace.cards[0].kind = CardKind::Chat(paired);
            lane.save(&store, &workspace).unwrap();
        }
        workspace.cards[0].kind = CardKind::Terminal(view.clone());
        lane.save(&store, &workspace).unwrap();
        assert_eq!(
            store
                .load_card(workspace.cards[0].id, Some(&proof))
                .unwrap()
                .unwrap()
                .kind,
            CardKind::Terminal(view.clone())
        );
        // And the CLI switches back to the chat it came from.
        let mut paired = native.clone();
        paired.terminal = Some(Box::new(view));
        workspace.cards[0].kind = CardKind::Chat(paired.clone());
        lane.save(&store, &workspace).unwrap();
        let restored = store
            .load_card(workspace.cards[0].id, Some(&proof))
            .unwrap()
            .unwrap();
        assert_eq!(restored.kind, CardKind::Chat(paired));
    }
}

#[test]
fn durable_native_adoption_persists_exact_pair_and_allows_continuity_transitions() {
    let directory = tempdir().unwrap();
    let store =
        StateStore::open(directory.path().join("native.sqlite3"), boot("chat-boot")).unwrap();
    let (mut workspace, mut chat) = agent_workspace(crate::agent::Provider::Codex);
    let mut terminal = chat.terminal.take().unwrap();
    let proof = terminal.continuity.live_proof().unwrap();
    chat.proof = Some(proof.clone());
    let conversation = chat.launch.session_id.take();
    chat.launch.recipe.arguments = vec!["--remote".into(), "unix://".into()];
    assert!(chat.claim_owned_codex_listener(&directory.path().join("daemon-tmp"), &proof));
    chat.launch.session_id = conversation;
    chat.native_continuity = crate::chat::NativeContinuity::Durable {
        provider_version: "0.157.1".into(),
    };
    terminal.launch = chat.launch.terminal_recipe().unwrap();
    terminal.owned_codex_listener = chat.owned_codex_listener.clone();
    chat.terminal = Some(terminal);
    workspace.cards[0].kind = CardKind::Chat(chat.clone());
    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();

    let mut successor = chat.clone();
    let mut next_proof = proof.clone();
    next_proof.host_incarnation = "next-daemon".into();
    successor.proof = Some(next_proof.clone());
    successor.terminal.as_mut().unwrap().continuity = TerminalContinuity::Live {
        host_session_id: next_proof.host_session_id.clone(),
        boot_id: next_proof.boot_id.clone(),
        host_incarnation: next_proof.host_incarnation.clone(),
    };
    workspace.cards[0].kind = CardKind::Chat(successor.clone());
    lane.save(&store, &workspace).unwrap();
    assert_eq!(
        store
            .load_card(workspace.cards[0].id, Some(&next_proof))
            .unwrap()
            .unwrap()
            .kind,
        CardKind::Chat(successor.clone())
    );
    let mut current = successor.clone();
    for continuity in [
        crate::chat::NativeContinuity::Durable {
            provider_version: "0.158.0".into(),
        },
        crate::chat::NativeContinuity::ReconnectOnly,
    ] {
        current.native_continuity = continuity;
        workspace.cards[0].kind = CardKind::Chat(current.clone());
        lane.save(&store, &workspace).unwrap();
        assert_eq!(
            store
                .load_card(workspace.cards[0].id, Some(&next_proof))
                .unwrap()
                .unwrap()
                .kind,
            CardKind::Chat(current.clone())
        );
    }
    let mut wrong = current.clone();
    wrong
        .terminal
        .as_mut()
        .unwrap()
        .launch
        .arguments
        .push("--yolo".into());
    workspace.cards[0].kind = CardKind::Chat(wrong);
    assert!(matches!(
        card_refusal(lane.save(&store, &workspace), workspace.cards[0].id),
        StoreError::InvalidState(_)
    ));
    assert_eq!(
        store
            .load_card(workspace.cards[0].id, Some(&next_proof))
            .unwrap()
            .unwrap()
            .kind,
        CardKind::Chat(current)
    );
}

#[test]
fn v4_migration_preserves_populated_terminal_and_browser_children() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("legacy.sqlite3");
    let mut connection = Connection::open(&path).unwrap();
    configure_connection(&connection, DEFAULT_BUSY_TIMEOUT).unwrap();
    let transaction = connection.transaction().unwrap();
    migrate_to_v1(&transaction).unwrap();
    migrate_to_v2(&transaction).unwrap();
    migrate_to_v3(&transaction).unwrap();
    // Use the current writer to populate the fixture, then restore the
    // historical schema before exercising the real migration chain.
    transaction
        .execute_batch(
            "ALTER TABLE terminal_recipes ADD COLUMN recovery_origin TEXT;
             ALTER TABLE terminal_recipes ADD COLUMN owned_codex_listener TEXT;
             ALTER TABLE terminal_recipes ADD COLUMN predecessor TEXT;",
        )
        .unwrap();
    let (mut workspace, chat) = agent_workspace(crate::agent::Provider::Omp);
    let mut browser = workspace.cards[0].clone();
    browser.id = CardId::new();
    let url = Url::parse("https://example.com/retained").unwrap();
    browser.kind = CardKind::Browser(BrowserSession {
        id: BrowserId::new(),
        current_url: url.clone(),
        history: vec![url],
        history_index: 0,
        scroll_x: 12.0,
        scroll_y: 90.0,
        fidelity: BrowserRestoreFidelity::HistoryAndScroll,
    });
    workspace.cards.push(browser.clone());
    let commit = save_workspace_transaction(
        &transaction,
        &workspace,
        SnapshotBase {
            workspace: 0,
            cards: &BTreeMap::new(),
        },
        &mut OfferedCards::default(),
        false,
        false,
        &HashMap::new(),
    )
    .unwrap();
    transaction.pragma_update(None, "user_version", 3).unwrap();
    transaction
        .execute_batch(
            "ALTER TABLE terminal_recipes DROP COLUMN recovery_origin;
             ALTER TABLE terminal_recipes DROP COLUMN owned_codex_listener;
             ALTER TABLE terminal_recipes DROP COLUMN predecessor;",
        )
        .unwrap();
    transaction.commit().unwrap();
    drop(connection);
    let store = StateStore::open(&path, boot("chat-boot")).unwrap();
    let restored = store.load_workspace(workspace.id, None).unwrap().unwrap();
    assert_eq!(restored.cards[1].kind, browser.kind);
    assert_eq!(
        store
            .load_transcript_metadata(chat.id)
            .unwrap()
            .unwrap()
            .1
            .path,
        chat.terminal
            .as_ref()
            .unwrap()
            .transcript_path
            .clone()
            .unwrap()
    );
    let mut lane = SaveLane {
        workspace: commit.generation,
        cards: commit.card_generations,
    };
    workspace.cards[0].kind = CardKind::Chat(chat.clone());
    lane.save(&store, &workspace).unwrap();
    assert_eq!(
        store
            .load_card(workspace.cards[0].id, None)
            .unwrap()
            .unwrap()
            .kind,
        CardKind::Chat(chat)
    );
}

#[test]
fn v6_migration_preserves_cards_and_admits_utility_panes() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("v5.sqlite3");
    let mut connection = Connection::open(&path).unwrap();
    configure_connection(&connection, DEFAULT_BUSY_TIMEOUT).unwrap();
    let transaction = connection.transaction().unwrap();
    migrate_to_v1(&transaction).unwrap();
    migrate_to_v2(&transaction).unwrap();
    migrate_to_v3(&transaction).unwrap();
    migrate_to_v4(&transaction).unwrap();
    transaction
        .execute_batch(
            "ALTER TABLE terminal_recipes ADD COLUMN recovery_origin TEXT;
             ALTER TABLE terminal_recipes ADD COLUMN owned_codex_listener TEXT;
             ALTER TABLE terminal_recipes ADD COLUMN predecessor TEXT;",
        )
        .unwrap();
    let (mut workspace, chat) = agent_workspace(crate::agent::Provider::Omp);
    let mut browser = workspace.cards[0].clone();
    browser.id = CardId::new();
    let url = Url::parse("https://example.com/kept").unwrap();
    browser.kind = CardKind::Browser(BrowserSession {
        id: BrowserId::new(),
        current_url: url.clone(),
        history: vec![url],
        history_index: 0,
        scroll_x: 0.0,
        scroll_y: 40.0,
        fidelity: BrowserRestoreFidelity::HistoryAndScroll,
    });
    workspace.cards.push(browser.clone());
    let commit = save_workspace_transaction(
        &transaction,
        &workspace,
        SnapshotBase {
            workspace: 0,
            cards: &BTreeMap::new(),
        },
        &mut OfferedCards::default(),
        false,
        false,
        &HashMap::new(),
    )
    .unwrap();
    // The v5 table must refuse the new kinds, or this test proves nothing.
    assert!(
        transaction
            .execute(
                "UPDATE cards SET kind_tag = 'settings' WHERE card_id = ?1",
                [browser.id.to_string()],
            )
            .is_err()
    );
    transaction.pragma_update(None, "user_version", 5).unwrap();
    transaction
        .execute_batch(
            "ALTER TABLE terminal_recipes DROP COLUMN owned_codex_listener;
             ALTER TABLE terminal_recipes DROP COLUMN predecessor;",
        )
        .unwrap();
    transaction.commit().unwrap();
    drop(connection);

    let store = StateStore::open(&path, boot("v6-boot")).unwrap();
    assert_eq!(store.schema_version().unwrap(), CURRENT_SCHEMA_VERSION);
    let restored = store.load_workspace(workspace.id, None).unwrap().unwrap();
    assert_eq!(
        restored
            .cards
            .iter()
            .map(|card| card.id)
            .collect::<Vec<_>>(),
        workspace
            .cards
            .iter()
            .map(|card| card.id)
            .collect::<Vec<_>>()
    );
    assert_eq!(restored.cards[1].kind, browser.kind);
    assert_eq!(
        store
            .load_transcript_metadata(chat.id)
            .unwrap()
            .unwrap()
            .1
            .path,
        chat.terminal
            .as_ref()
            .unwrap()
            .transcript_path
            .clone()
            .unwrap()
    );

    let mut lane = SaveLane {
        workspace: commit.generation,
        cards: commit.card_generations,
    };
    for kind in [
        CardKind::Settings,
        CardKind::Accounts,
        CardKind::Automations,
        CardKind::Work,
    ] {
        let mut card = workspace.cards[1].clone();
        card.id = CardId::new();
        card.title = "Utility".into();
        card.kind = kind;
        workspace.cards.push(card);
    }
    lane.save(&store, &workspace).unwrap();
    let restored = store.load_workspace(workspace.id, None).unwrap().unwrap();
    assert_eq!(
        restored
            .cards
            .iter()
            .map(|card| card.kind.clone())
            .skip(2)
            .collect::<Vec<_>>(),
        vec![
            CardKind::Settings,
            CardKind::Accounts,
            CardKind::Automations,
            CardKind::Work
        ]
    );
    let inner = store.lock_inner().unwrap();
    assert!(
        inner
            .connection
            .execute(
                "UPDATE cards SET kind_tag = 'unknown' WHERE card_id = ?1",
                [browser.id.to_string()],
            )
            .is_err(),
        "the rebuilt table still checks its kinds"
    );
    let index_count: i64 = inner
        .connection
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master
             WHERE type = 'index' AND name = 'cards_workspace_order_idx'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(index_count, 1);
}

fn stored_card_row(store: &StateStore, card_id: CardId) -> (i64, i64, Option<i64>) {
    let inner = store.lock_inner().unwrap();
    inner
        .connection
        .query_row(
            "SELECT generation, updated_at_unix_ms, content_hash
             FROM cards WHERE card_id = ?1",
            [card_id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap()
}

fn stored_continuity_json(store: &StateStore, terminal_id: TerminalId) -> String {
    let inner = store.lock_inner().unwrap();
    inner
        .connection
        .query_row(
            "SELECT continuity_json FROM terminal_recipes WHERE terminal_id = ?1",
            [terminal_id.to_string()],
            |row| row.get(0),
        )
        .unwrap()
}

#[test]
fn unchanged_catalog_records_write_no_rows() {
    let directory = tempdir().unwrap();
    let store =
        StateStore::open(directory.path().join("catalog.sqlite3"), boot("catalog")).unwrap();
    let mut project = ProjectState {
        id: ProjectId::new(),
        generation: 0,
        name: "Repository".into(),
        repository: directory.path().join("repository/.git"),
        kind: crate::model::ProjectKind::Git,
        existence: Existence::Open,
    };
    let mut worktree = WorktreeState {
        id: WorktreeId::new(),
        project_id: project.id,
        generation: 0,
        path: directory.path().join("repository"),
        branch: None,
        existence: Existence::Open,
    };
    project.generation = store.save_project(&project).unwrap();
    worktree.generation = store.save_worktree(&worktree).unwrap();
    let before = store.lock_inner().unwrap().connection.total_changes();
    assert_eq!(store.save_project(&project).unwrap(), project.generation);
    assert_eq!(store.save_worktree(&worktree).unwrap(), worktree.generation);
    assert_eq!(
        store.lock_inner().unwrap().connection.total_changes(),
        before
    );

    project.name = "Renamed".into();
    worktree.branch = Some("main".into());
    project.generation = store.save_project(&project).unwrap();
    worktree.generation = store.save_worktree(&worktree).unwrap();
    assert_eq!(store.load_project(project.id).unwrap(), Some(project));
    assert_eq!(store.load_worktree(worktree.id).unwrap(), Some(worktree));
}

#[test]
fn project_kind_migration_preserves_git_and_round_trips_folders() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("state.sqlite3");
    let project = ProjectState {
        id: ProjectId::new(),
        generation: 0,
        name: "Existing repository".into(),
        repository: directory.path().join("repository/.git"),
        kind: crate::model::ProjectKind::Git,
        existence: Existence::Open,
    };
    let store = StateStore::open(&path, boot("before")).unwrap();
    store.save_project(&project).unwrap();
    drop(store);
    let connection = Connection::open(&path).unwrap();
    connection
        .execute_batch(
            "ALTER TABLE projects DROP COLUMN kind_json;
             ALTER TABLE terminal_recipes DROP COLUMN owned_codex_listener;
             ALTER TABLE terminal_recipes DROP COLUMN predecessor;
             DROP TABLE review_cache_files;
             DROP TABLE review_cache;
             DROP TABLE returned_chat_queues;
             PRAGMA user_version = 6;",
        )
        .unwrap();
    drop(connection);

    let store = StateStore::open(&path, boot("after")).unwrap();
    let restored = store.load_project(project.id).unwrap().unwrap();
    assert_eq!(restored.kind, crate::model::ProjectKind::Git);
    assert_eq!(restored.repository, project.repository);
    let folder = ProjectState {
        id: ProjectId::new(),
        name: "Folder".into(),
        repository: directory.path().join("plain"),
        kind: crate::model::ProjectKind::Folder,
        ..project
    };
    store.save_project(&folder).unwrap();
    drop(store);
    let store = StateStore::open(&path, boot("restored")).unwrap();
    assert_eq!(
        store.load_project(folder.id).unwrap().unwrap().kind,
        crate::model::ProjectKind::Folder
    );
    assert!(store.list_projects().unwrap().iter().any(
        |project| project.id == folder.id && project.kind == crate::model::ProjectKind::Folder
    ));
}

#[test]
fn store_creates_new_storage_with_private_modes() {
    let root = tempdir().unwrap();
    let directory = root.path().join("new-storage");
    let path = directory.join("state.sqlite3");

    let _store = StateStore::open(&path, boot("boot-new-private")).unwrap();

    assert_eq!(
        fs::metadata(&directory).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[test]
fn store_migrates_existing_storage_to_private_modes() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("state.sqlite3");
    let connection = Connection::open(&path).unwrap();
    connection
        .execute_batch("CREATE TABLE existing_data (value INTEGER);")
        .unwrap();
    drop(connection);
    fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();

    let _store = StateStore::open(&path, boot("boot-private")).unwrap();

    assert_eq!(
        fs::metadata(directory.path()).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    for suffix in ["-wal", "-shm"] {
        let sidecar = sqlite_sidecar_path(&path, suffix);
        if sidecar.exists() {
            assert_eq!(
                fs::metadata(sidecar).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }
}

#[test]
fn store_rejects_database_and_sidecar_symlinks() {
    let directory = tempdir().unwrap();
    let target = directory.path().join("target.sqlite3");
    drop(Connection::open(&target).unwrap());
    let database_link = directory.path().join("database-link.sqlite3");
    symlink(&target, &database_link).unwrap();

    assert!(matches!(
        StateStore::open(&database_link, boot("boot-link")),
        Err(StoreError::Io(error)) if error.kind() == io::ErrorKind::PermissionDenied
    ));

    let path = directory.path().join("state.sqlite3");
    drop(Connection::open(&path).unwrap());
    let victim = directory.path().join("victim");
    fs::write(&victim, b"unchanged").unwrap();
    symlink(&victim, sqlite_sidecar_path(&path, "-wal")).unwrap();

    assert!(matches!(
        StateStore::open(&path, boot("boot-sidecar-link")),
        Err(StoreError::Io(error)) if error.kind() == io::ErrorKind::PermissionDenied
    ));
    assert_eq!(fs::read(&victim).unwrap(), b"unchanged");
}

#[test]
fn store_rejects_symlinked_storage_directory() {
    let directory = tempdir().unwrap();
    let real = directory.path().join("real");
    fs::create_dir(&real).unwrap();
    let linked = directory.path().join("linked");
    symlink(&real, &linked).unwrap();

    assert!(matches!(
        StateStore::open(linked.join("state.sqlite3"), boot("boot-directory-link")),
        Err(StoreError::Io(error)) if error.kind() == io::ErrorKind::PermissionDenied
    ));
}

#[test]
fn migration_is_transactional_and_reaches_current_version() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("state.sqlite3");
    let mut connection = Connection::open(&path).unwrap();
    configure_connection(&connection, DEFAULT_BUSY_TIMEOUT).unwrap();
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    migrate_to_v1(&transaction).unwrap();
    transaction.pragma_update(None, "user_version", 1).unwrap();
    transaction.commit().unwrap();
    drop(connection);

    let store = StateStore::open(&path, boot("boot-a")).unwrap();
    assert_eq!(store.schema_version().unwrap(), CURRENT_SCHEMA_VERSION);
    let inner = store.lock_inner().unwrap();
    let index_count: i64 = inner
        .connection
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master
             WHERE type = 'index' AND name = 'cards_workspace_order_idx'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(index_count, 1);
    let hash_columns: i64 = inner
        .connection
        .query_row(
            "SELECT COUNT(*) FROM pragma_table_info('cards') WHERE name = 'content_hash'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(hash_columns, 1);
}

#[test]
fn workspace_round_trip_derives_runtime_observations() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("state.sqlite3");
    let boot_id = boot("boot-a");
    let store = StateStore::open(&path, boot_id.clone()).unwrap();
    let mut workspace = workspace_with_terminal(&boot_id);
    let browser_card = CardState {
        id: CardId::new(),
        generation: 0,
        title: "browser".into(),
        width_fraction: 0.4,
        existence: Existence::Open,
        kind: CardKind::Browser(BrowserSession {
            id: BrowserId::new(),
            current_url: Url::parse("https://example.com/two").unwrap(),
            history: vec![
                Url::parse("https://example.com/one").unwrap(),
                Url::parse("https://example.com/two").unwrap(),
            ],
            history_index: 1,
            scroll_x: 12.0,
            scroll_y: 450.0,
            fidelity: BrowserRestoreFidelity::ExactLive,
        }),
    };
    workspace.active_worktree = Some(PathBuf::from("/tmp/worktree-b"));
    workspace
        .worktree_focus
        .insert(PathBuf::from("/tmp/worktree-b"), workspace.cards[0].id);
    workspace.focused = Some(browser_card.id);
    workspace.cards.push(browser_card);
    workspace.project_order = vec![ProjectId::new(), ProjectId::new()];
    let mut lane = SaveLane::default();
    assert_eq!(lane.save(&store, &workspace).unwrap().generation, 1);

    let restored = store.load_workspace(workspace.id, None).unwrap().unwrap();
    assert_eq!(restored.generation, 1);
    assert_eq!(restored.focused, workspace.focused);
    assert_eq!(restored.active_worktree, workspace.active_worktree);
    assert_eq!(restored.worktree_focus, workspace.worktree_focus);
    assert_eq!(restored.project_order, workspace.project_order);
    let CardKind::Browser(browser) = &restored.cards[1].kind else {
        panic!("browser card expected");
    };
    assert_eq!(browser.fidelity, BrowserRestoreFidelity::HistoryAndScroll);
    assert_eq!(browser.history_index, 1);
    assert_eq!(browser.scroll_y, 450.0);

    let card_generations = lane.cards.clone();
    workspace.active_worktree = Some(PathBuf::from("/tmp/empty-worktree"));
    workspace
        .worktree_focus
        .insert(PathBuf::from("/tmp/worktree-b"), workspace.cards[1].id);
    workspace.project_order.reverse();
    let commit = lane.save(&store, &workspace).unwrap();
    assert_eq!(commit.card_generations, card_generations);
    let restored = store.load_workspace(workspace.id, None).unwrap().unwrap();
    assert_eq!(restored.focused, workspace.focused);
    assert_eq!(restored.active_worktree, workspace.active_worktree);
    assert_eq!(restored.worktree_focus, workspace.worktree_focus);
    assert_eq!(restored.project_order, workspace.project_order);
    assert_eq!(restored.generation, 2);
}

#[test]
fn missing_navigation_metadata_restores_legacy_defaults() {
    let directory = tempdir().unwrap();
    let store = StateStore::open(directory.path().join("legacy.sqlite3"), boot("boot-a")).unwrap();
    let mut workspace = workspace_with_terminal(&boot("boot-a"));
    workspace.active_worktree = Some(PathBuf::from("/tmp/worktree-b"));
    workspace
        .worktree_focus
        .insert(PathBuf::from("/tmp/worktree-b"), workspace.cards[0].id);
    workspace.project_order = vec![ProjectId::new()];
    let channel_id = ChannelId::new();
    workspace.channels.push(ProjectChannel {
        title_source: Default::default(),
        id: channel_id,
        project_id: workspace.project_order[0],
        title: "Legacy".into(),
        ordinal: 0,
        shared: false,
        cards: vec![workspace.cards[0].id],
        focused: workspace.focused,
        checkout: None,
    });
    workspace.active_channel = Some(channel_id);
    SaveLane::default().save(&store, &workspace).unwrap();
    {
        let inner = store.lock_inner().unwrap();
        inner
            .connection
            .execute(
                "DELETE FROM metadata WHERE key IN (?1, ?2, ?3, ?4, ?5)",
                params![
                    format!("workspace:{}:navigation:active_worktree", workspace.id),
                    format!("workspace:{}:navigation:worktree_focus", workspace.id),
                    format!("workspace:{}:navigation:project_order", workspace.id),
                    format!("workspace:{}:navigation:{CHANNELS_FIELD}", workspace.id),
                    format!(
                        "workspace:{}:navigation:{ACTIVE_CHANNEL_FIELD}",
                        workspace.id
                    ),
                ],
            )
            .unwrap();
    }
    let restored = store.load_workspace(workspace.id, None).unwrap().unwrap();
    assert_eq!(restored.active_worktree, None);
    assert!(restored.worktree_focus.is_empty());
    assert!(restored.project_order.is_empty());
    assert!(restored.channels.is_empty());
    assert_eq!(restored.active_channel, None);
    assert_eq!(restored.cards[0].id, workspace.cards[0].id);
}

/// Restores the navigation rows a build from before the rename left on
/// disk.
///
/// The metadata keys and their JSON are written here by hand, exactly as
/// the earlier build spelled them, so this fails if the durable
/// representation ever drifts from what existing installations hold. An
/// installed workspace has to come back with the same channel identity,
/// chats, focused chat, title, and selection, and stay savable afterwards.
#[test]
fn workspace_stored_before_the_channel_rename_restores_every_channel_field() {
    let directory = tempdir().unwrap();
    let store = StateStore::open(
        directory.path().join("legacy-channels.sqlite3"),
        boot("boot-a"),
    )
    .unwrap();
    let mut workspace = workspace_with_terminal(&boot("boot-a"));
    let planner = workspace.cards[0].id;
    let reader = workspace_with_terminal(&boot("boot-a")).cards.remove(0);
    let reader_id = reader.id;
    workspace.cards.push(reader);
    let project_id = ProjectId::new();
    workspace.project_order = vec![project_id];
    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();

    let channel_id = ChannelId::new();
    {
        let mut inner = store.lock_inner().unwrap();
        let transaction = inner.connection.transaction().unwrap();
        set_metadata(
            &transaction,
            &format!("workspace:{}:navigation:threads", workspace.id),
            &format!(
                r#"[{{"id":"{channel_id}","project_id":"{project_id}","title":"Investigate startup","cards":["{planner}","{reader_id}"],"focused":"{reader_id}"}}]"#
            ),
        )
        .unwrap();
        set_metadata(
            &transaction,
            &format!("workspace:{}:navigation:active_thread", workspace.id),
            &format!("\"{channel_id}\""),
        )
        .unwrap();
        transaction.commit().unwrap();
    }

    let restored = store.load_workspace(workspace.id, None).unwrap().unwrap();
    assert_eq!(restored.active_channel, Some(channel_id));
    assert_eq!(restored.channels.len(), 1);
    assert_eq!(restored.channels[0].id, channel_id);
    assert_eq!(restored.channels[0].project_id, project_id);
    assert_eq!(restored.channels[0].title, "Investigate startup");
    assert_eq!(restored.channels[0].cards, vec![planner, reader_id]);
    assert_eq!(restored.channels[0].focused, Some(reader_id));

    lane.save(&store, &restored).unwrap();
    let stored = {
        let inner = store.lock_inner().unwrap();
        metadata(
            &inner.connection,
            &format!("workspace:{}:navigation:threads", workspace.id),
        )
        .unwrap()
    };
    assert_eq!(
        stored,
        Some(to_json(&restored.channels).unwrap()),
        "saving must keep writing the durable spelling an older build reads"
    );
    let reloaded = store.load_workspace(workspace.id, None).unwrap().unwrap();
    assert_eq!(reloaded.channels, restored.channels);
    assert_eq!(reloaded.active_channel, Some(channel_id));
}

#[test]
fn corrupt_navigation_metadata_is_not_treated_as_missing() {
    let directory = tempdir().unwrap();
    let store = StateStore::open(directory.path().join("corrupt.sqlite3"), boot("boot-a")).unwrap();
    let workspace = WorkspaceState::default();
    SaveLane::default().save(&store, &workspace).unwrap();
    for (field, value) in [
        ("active_worktree", "{"),
        ("active_worktree", "42"),
        ("worktree_focus", r#"{"/tmp/worktree-b":"not-a-card-id"}"#),
    ] {
        {
            let mut inner = store.lock_inner().unwrap();
            let transaction = inner.connection.transaction().unwrap();
            set_metadata(
                &transaction,
                &format!("workspace:{}:navigation:active_worktree", workspace.id),
                "null",
            )
            .unwrap();
            set_metadata(
                &transaction,
                &format!("workspace:{}:navigation:{field}", workspace.id),
                value,
            )
            .unwrap();
            transaction.commit().unwrap();
        }
        assert!(matches!(
            store.load_workspace(workspace.id, None),
            Err(StoreError::CorruptRow { .. })
        ));
    }
}

#[test]
fn dirty_shutdown_marks_pending_operations_for_reconciliation() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("state.sqlite3");
    let boot_id = boot("boot-a");
    {
        let store = StateStore::open(&path, boot_id.clone()).unwrap();
        let operation = PendingOperation {
            id: OperationId::new(),
            entity_kind: "card".into(),
            entity_id: CardId::new().to_string(),
            action: "close".into(),
            base_generation: 1,
            payload: serde_json::json!({"reason": "user"}),
            status: PendingOperationStatus::Pending,
            created_at_unix_ms: now_unix_ms(),
            updated_at_unix_ms: now_unix_ms(),
        };
        store.begin_operation(&operation).unwrap();
    }

    let recovered = StateStore::open(&path, boot_id).unwrap();
    assert!(recovered.recovery_report().dirty_shutdown);
    assert_eq!(
        recovered.operations_requiring_reconciliation().unwrap()[0].status,
        PendingOperationStatus::NeedsReconciliation
    );
}

/// Only an applied creation gives up its identity; one still unresolved
/// keeps it, as the lease that stops a second creation racing its effects.
#[test]
fn only_an_applied_worktree_creation_is_released() {
    let directory = tempdir().unwrap();
    let store = StateStore::open(directory.path().join("state.sqlite3"), boot("boot-a")).unwrap();
    let creation = |entity_id: &str| PendingOperation {
        id: OperationId::new(),
        entity_kind: "worktree_creation".into(),
        entity_id: entity_id.into(),
        action: "create".into(),
        base_generation: 1,
        payload: serde_json::json!({}),
        status: PendingOperationStatus::Pending,
        created_at_unix_ms: now_unix_ms(),
        updated_at_unix_ms: now_unix_ms(),
    };
    let applied = creation("created");
    store.begin_operation(&applied).unwrap();
    store
        .resolve_operation(applied.id, PendingOperationStatus::Applied)
        .unwrap();
    let running = creation("running");
    store.begin_operation(&running).unwrap();

    assert!(store.release_worktree_creation(running.id).is_err());
    assert!(store.begin_operation(&creation("running")).is_err());

    assert!(store.begin_operation(&creation("created")).is_err());
    store.release_worktree_creation(applied.id).unwrap();
    assert!(store.release_worktree_creation(applied.id).is_err());
    store.begin_operation(&creation("created")).unwrap();
}

#[test]
fn stale_workspace_generation_is_rejected() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("state.sqlite3");
    let boot_id = boot("boot-a");
    let store = StateStore::open(&path, boot_id.clone()).unwrap();
    let workspace = workspace_with_terminal(&boot_id);
    let base = BTreeMap::new();
    let stale = SnapshotBase {
        workspace: 0,
        cards: &base,
    };
    store.save_workspace(&workspace, stale).unwrap();
    let error = store.save_workspace(&workspace, stale).unwrap_err();
    assert!(matches!(
        error,
        StoreError::StaleGeneration {
            expected: 0,
            actual: 1,
            ..
        }
    ));
}

#[test]
fn normal_snapshot_cannot_replace_stable_terminal_identity() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("state.sqlite3");
    let boot_id = boot("boot-a");
    let store = StateStore::open(&path, boot_id.clone()).unwrap();
    let workspace = workspace_with_terminal(&boot_id);
    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();

    let mut next = store.load_workspace(workspace.id, None).unwrap().unwrap();
    let CardKind::Terminal(session) = &mut next.cards[0].kind else {
        panic!("expected terminal card");
    };
    session.id = TerminalId::new();
    let error = card_refusal(lane.save(&store, &next), next.cards[0].id);

    assert!(matches!(error, StoreError::InvalidState(_)));
}

/// Restart gives a terminal another ID. A window where nobody pressed it only
/// finds the new terminal in its pane, perhaps after several restarts, and has
/// to save it over the one it holds. One from before that, or from another
/// pane, is still refused.
#[test]
fn a_terminal_restarted_in_another_window_saves_over_the_one_before() {
    let directory = tempdir().unwrap();
    let boot_id = boot("boot-a");
    let store = StateStore::open(directory.path().join("state.sqlite3"), boot_id.clone()).unwrap();
    let mut workspace = workspace_with_terminal(&boot_id);
    let card = workspace.cards[0].id;
    let CardKind::Terminal(first) = workspace.cards[0].kind.clone() else {
        panic!("expected terminal card");
    };
    let restarted = |before: &TerminalSession| {
        let id = TerminalId::new();
        TerminalSession {
            id,
            recovery_origin: Some(before.recovery_origin.unwrap_or(before.id)),
            predecessor: Some(before.id),
            transcript_path: Some(format!("/transcripts/{id}.log").into()),
            ..before.clone()
        }
    };
    let second = restarted(&first);
    let third = restarted(&second);
    let fourth = restarted(&third);
    let unrelated = restarted(&TerminalSession {
        id: TerminalId::new(),
        ..first.clone()
    });
    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();

    for (shown, stored) in [
        (&second, &second),
        (&fourth, &fourth),
        (&third, &fourth),
        (&first, &fourth),
        (&unrelated, &fourth),
    ] {
        workspace.cards[0].kind = CardKind::Terminal(shown.clone());
        let refused = lane.save(&store, &workspace).unwrap().refused;
        assert_eq!(refused.is_empty(), shown.id == stored.id, "{refused:?}");
        let held = store.load_card(card, None).unwrap().unwrap().kind;
        assert!(
            matches!(&held, CardKind::Terminal(held) if held.id == stored.id),
            "{held:?}"
        );
    }

    let claimed = store.claimed_transcript_names().unwrap();
    for terminal in [&first, &second, &fourth] {
        assert!(
            claimed.names.contains(&terminal.id.to_string()),
            "{}: {claimed:?}",
            terminal.id
        );
    }
}

#[test]
fn explicit_terminal_relaunch_atomically_replaces_identity_and_transcript() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("state.sqlite3");
    let boot_id = boot("boot-a");
    let store = StateStore::open(&path, boot_id.clone()).unwrap();
    let workspace = workspace_with_terminal(&boot_id);
    let card_id = workspace.cards[0].id;
    let CardKind::Terminal(original) = &workspace.cards[0].kind else {
        panic!("expected terminal card");
    };
    let original_id = original.id;
    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();

    let replacement_id = TerminalId::new();
    let launch = recipe();
    let replacement = TerminalSession {
        owned_codex_listener: None,
        recovery_origin: Some(original_id),
        predecessor: Some(original_id),
        id: replacement_id,
        launch: launch.clone(),
        transcript_path: Some(PathBuf::from("/tmp/relaunched-transcript")),
        resume_hint: None,
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe: launch,
            last_exit: None,
        },
    };
    store
        .replace_terminal_identity(card_id, original_id, &replacement)
        .unwrap();

    let loaded = store.load_workspace(workspace.id, None).unwrap().unwrap();
    let CardKind::Terminal(loaded_terminal) = &loaded.cards[0].kind else {
        panic!("expected terminal card");
    };
    assert_eq!(loaded_terminal, &replacement);

    let inner = store.lock_inner().unwrap();
    let old_recipe_count: i64 = inner
        .connection
        .query_row(
            "SELECT COUNT(*) FROM terminal_recipes WHERE terminal_id = ?1",
            [original_id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    let old_transcript_count: i64 = inner
        .connection
        .query_row(
            "SELECT COUNT(*) FROM transcript_metadata WHERE terminal_id = ?1",
            [original_id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(old_recipe_count, 0);
    assert_eq!(old_transcript_count, 0);
    drop(inner);

    // The relaunch cleared the card's fingerprint, so this snapshot takes
    // the full write path and re-establishes it.
    assert_eq!(stored_card_row(&store, card_id).2, None);
    lane.save(&store, &loaded).unwrap();
    assert!(stored_card_row(&store, card_id).2.is_some());
}

#[test]
fn recovered_identity_transfers_from_closed_card_without_losing_history() {
    let directory = tempdir().unwrap();
    let boot_id = boot("boot-a");
    let store = StateStore::open(directory.path().join("state.sqlite3"), boot_id.clone()).unwrap();
    let mut workspace = workspace_with_terminal(&boot_id);
    let original_card = workspace.cards[0].id;
    let CardKind::Terminal(original) = workspace.cards[0].kind.clone() else {
        panic!();
    };
    let mut history = workspace.cards[0].clone();
    history.id = CardId::new();
    let mut replacement = original.clone();
    replacement.id = TerminalId::new();
    replacement.recovery_origin = Some(original.id);
    replacement.continuity = TerminalContinuity::RelaunchAvailable {
        recipe: replacement.launch.clone(),
        last_exit: None,
    };
    history.kind = CardKind::Terminal(replacement.clone());
    let history_card = history.id;
    workspace.cards.push(history);
    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();
    // An open card's identity remains exclusive.
    assert!(
        store
            .replace_terminal_identity(original_card, original.id, &replacement)
            .is_err()
    );
    workspace.cards[1].existence = Existence::Closing {
        operation_id: OperationId::new(),
    };
    lane.save(&store, &workspace).unwrap();
    assert!(
        store
            .replace_terminal_identity(original_card, original.id, &replacement)
            .is_err()
    );
    workspace.cards[1].existence = Existence::Closed {
        tombstone: Tombstone {
            operation_id: None,
            closed_at_unix_ms: 123,
            reason: Some("closed by user".into()),
        },
    };
    lane.save(&store, &workspace).unwrap();
    // A stale source cannot archive or transfer the closed owner's payload.
    assert!(
        store
            .replace_terminal_identity(CardId::new(), original.id, &replacement)
            .is_err()
    );
    assert!(
        store
            .replace_terminal_identity(original_card, TerminalId::new(), &replacement)
            .is_err()
    );
    assert!(
        store
            .lock_inner()
            .unwrap()
            .connection
            .query_row(
                "SELECT content_json IS NULL FROM cards WHERE card_id = ?1",
                [history_card.to_string()],
                |row| row.get::<_, bool>(0),
            )
            .unwrap()
    );
    store
        .save_transcript_metadata(
            replacement.id,
            &TranscriptMetadata {
                path: replacement.transcript_path.clone().unwrap(),
                byte_len: 123,
                durable_offset: 100,
                updated_at_unix_ms: 42,
                location: None,
            },
            0,
        )
        .unwrap();
    let transcript_before = store.load_transcript_metadata(replacement.id).unwrap();
    store
        .replace_terminal_identity(original_card, original.id, &replacement)
        .unwrap();
    assert_eq!(
        store
            .load_transcript_metadata(replacement.id)
            .unwrap()
            .map(|(_, metadata)| (metadata.byte_len, metadata.durable_offset)),
        transcript_before.map(|(_, metadata)| (metadata.byte_len, metadata.durable_offset))
    );
    let restored = store.load_workspace(workspace.id, None).unwrap().unwrap();
    assert_eq!(
        restored.cards[0].kind,
        CardKind::Terminal(replacement.clone())
    );
    assert_eq!(
        restored.cards[1].kind,
        CardKind::Terminal(replacement.clone())
    );
    assert_eq!(restored.cards[1].existence, workspace.cards[1].existence);
    workspace.cards[0].kind = CardKind::Terminal(replacement.clone());
    lane.save(&store, &workspace).unwrap();
    // Even after active ownership is released, an old closed snapshot
    // must not reclaim the payload identity or erase its archived history.
    {
        let inner = store.lock_inner().unwrap();
        inner
            .connection
            .execute(
                "DELETE FROM transcript_metadata WHERE terminal_id = ?1",
                [replacement.id.to_string()],
            )
            .unwrap();
        inner
            .connection
            .execute(
                "DELETE FROM terminal_recipes WHERE terminal_id = ?1",
                [replacement.id.to_string()],
            )
            .unwrap();
    }
    let claimed = store.claimed_transcript_names().unwrap();
    assert!(claimed.complete);
    assert!(claimed.names.contains(&replacement.id.to_string()));
    // Save just the closed card: the active card has been deliberately
    // removed from this fixture's snapshot and becomes a tombstone.
    workspace.cards.remove(0);
    workspace.focused = None;
    lane.save(&store, &workspace).unwrap();
    assert_eq!(
        store.load_card(history_card, None).unwrap().unwrap().kind,
        CardKind::Terminal(replacement)
    );
    let inner = store.lock_inner().unwrap();
    assert_eq!(
        inner
            .connection
            .query_row(
                "SELECT count(*) FROM terminal_recipes WHERE card_id = ?1",
                [history_card.to_string()],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
        0
    );
}

#[test]
fn failed_terminal_identity_replacement_leaves_original_payload_intact() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("state.sqlite3");
    let boot_id = boot("boot-a");
    let store = StateStore::open(&path, boot_id.clone()).unwrap();
    let workspace = workspace_with_terminal(&boot_id);
    let card_id = workspace.cards[0].id;
    let CardKind::Terminal(original) = &workspace.cards[0].kind else {
        panic!("expected terminal card");
    };
    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();

    let launch = recipe();
    let replacement = TerminalSession {
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        id: TerminalId::new(),
        launch: launch.clone(),
        transcript_path: None,
        resume_hint: None,
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe: launch,
            last_exit: None,
        },
    };
    let error = store
        .replace_terminal_identity(card_id, TerminalId::new(), &replacement)
        .unwrap_err();
    assert!(matches!(error, StoreError::InvalidState(_)));

    let loaded = store.load_workspace(workspace.id, None).unwrap().unwrap();
    let CardKind::Terminal(loaded_terminal) = &loaded.cards[0].kind else {
        panic!("expected terminal card");
    };
    assert_eq!(loaded_terminal.id, original.id);
    assert_eq!(
        loaded_terminal.transcript_path,
        Some(PathBuf::from("/tmp/transcript"))
    );
}

#[test]
fn missing_terminal_payload_does_not_refuse_identity_replacement() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("state.sqlite3");
    let boot_id = boot("boot-a");
    let store = StateStore::open(&path, boot_id.clone()).unwrap();
    let workspace = workspace_with_terminal(&boot_id);
    let card_id = workspace.cards[0].id;
    let CardKind::Terminal(original) = &workspace.cards[0].kind else {
        panic!("expected terminal card");
    };
    SaveLane::default().save(&store, &workspace).unwrap();
    // Simulate damage outside the validated writer, including the now
    // orphaned transcript row, which normal foreign-key checks forbid.
    let damaged = Connection::open(&path).unwrap();
    damaged.pragma_update(None, "foreign_keys", false).unwrap();
    damaged
        .execute(
            "DELETE FROM terminal_recipes WHERE card_id = ?1",
            [card_id.to_string()],
        )
        .unwrap();
    let mut replacement = original.clone();
    replacement.id = TerminalId::new();
    replacement.continuity = TerminalContinuity::RelaunchAvailable {
        recipe: replacement.launch.clone(),
        last_exit: None,
    };
    let error = store
        .replace_terminal_identity(card_id, original.id, &replacement)
        .unwrap_err();
    assert!(matches!(error, StoreError::CorruptRow { .. }));
    assert!(!error.refuses_content());
}

/// Counts how often `body` reports a closed card's final content as
/// refused, on this thread only.
fn closed_card_refusals(body: impl FnOnce()) -> usize {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use tracing::field::{Field, Visit};
    use tracing_subscriber::{Layer, layer::SubscriberExt};

    struct IsRefusal(bool);
    impl Visit for IsRefusal {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            self.0 |= field.name() == "message"
                && format!("{value:?}").contains("refused a closed card's final content");
        }
    }
    struct Count(Arc<AtomicUsize>);
    impl<S: tracing::Subscriber> Layer<S> for Count {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _: tracing_subscriber::layer::Context<'_, S>,
        ) {
            let mut refusal = IsRefusal(false);
            event.record(&mut refusal);
            if refusal.0 {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    let seen = Arc::new(AtomicUsize::new(0));
    let subscriber = tracing_subscriber::registry().with(Count(seen.clone()));
    crate::test_tracing::with_thread_subscriber(subscriber, body);
    seen.load(Ordering::Relaxed)
}

fn closed_by_user() -> Existence {
    Existence::Closed {
        tombstone: Tombstone {
            operation_id: None,
            closed_at_unix_ms: 1,
            reason: Some("closed by user".into()),
        },
    }
}

/// A window offers the cards it closed in every snapshot it saves. One
/// whose final content storage refused is settled by its tombstone, so
/// offering it again must neither repeat the write nor the report.
#[test]
fn refused_closed_card_content_is_offered_to_storage_once() {
    let directory = tempdir().unwrap();
    let (mut workspace, session) = agent_workspace(crate::agent::Provider::Claude);
    let card = workspace.cards[0].id;
    workspace.cards[0].kind = CardKind::Chat(session.clone());
    let store = StateStore::open(directory.path().join("state.sqlite3"), boot("boot")).unwrap();
    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();

    // The card closes holding a conversation storage will not let it
    // become, which is the refusal closing is the remedy for.
    let mut rebound = session.clone();
    rebound.launch.provider = crate::agent::Provider::Codex;
    workspace.cards[0].kind = CardKind::Chat(rebound);
    workspace.cards[0].existence = closed_by_user();
    workspace.focused = None;
    let refusals = closed_card_refusals(|| {
        lane.save(&store, &workspace).unwrap();
    });
    assert_eq!(refusals, 1, "the refusal is reported when it happens");
    let closed = stored_card_row(&store, card);
    let stored = store.load_card(card, None).unwrap().unwrap();
    assert_eq!(stored.existence, closed_by_user());
    assert_eq!(stored.kind, CardKind::Chat(session.clone()));

    // Every later save of the window carries the same closed card.
    let refusals = closed_card_refusals(|| {
        for _ in 0..3 {
            let commit = lane.save(&store, &workspace).unwrap();
            assert_eq!(commit.card_generations[&card], closed.0.cast_unsigned());
        }
    });
    assert_eq!(refusals, 0, "a settled refusal is not attempted again");
    assert_eq!(stored_card_row(&store, card), closed);

    // Different content is a different offer, and is tried on its merits.
    workspace.cards[0].title = "renamed after closing".into();
    let refusals = closed_card_refusals(|| {
        lane.save(&store, &workspace).unwrap();
        lane.save(&store, &workspace).unwrap();
    });
    assert_eq!(
        refusals, 1,
        "a new offer is refused once more, then settled"
    );

    // Content storage accepts is written, and forgets the refusal.
    workspace.cards[0].kind = CardKind::Chat(session.clone());
    let refusals = closed_card_refusals(|| {
        lane.save(&store, &workspace).unwrap();
    });
    assert_eq!(refusals, 0);
    let stored = store.load_card(card, None).unwrap().unwrap();
    assert_eq!(stored.title, "renamed after closing");
    assert!(stored_card_row(&store, card).2.is_some());
}

/// A closed card storage never held has no row to tombstone, so the
/// refusal of its content is the whole outcome and is settled the same way.
#[test]
fn refused_closed_card_storage_never_held_is_offered_once() {
    let directory = tempdir().unwrap();
    let (mut workspace, mut session) = agent_workspace(crate::agent::Provider::Claude);
    let card = workspace.cards[0].id;
    // A source terminal that is not the conversation's own is refused
    // whatever storage holds.
    session.id = TerminalId::new();
    workspace.cards[0].kind = CardKind::Chat(session);
    workspace.cards[0].existence = closed_by_user();
    workspace.focused = None;
    let store = StateStore::open(directory.path().join("state.sqlite3"), boot("boot")).unwrap();
    let mut lane = SaveLane::default();

    let refusals = closed_card_refusals(|| {
        for _ in 0..3 {
            let commit = lane.save(&store, &workspace).unwrap();
            assert_eq!(commit.card_generations[&card], 0);
        }
    });
    assert_eq!(refusals, 1);
    assert!(store.load_card(card, None).unwrap().is_none());
}

#[test]
fn omitted_cards_become_tombstones_and_cannot_resurrect() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("state.sqlite3");
    let boot_id = boot("boot-a");
    let store = StateStore::open(&path, boot_id.clone()).unwrap();
    let original = workspace_with_terminal(&boot_id);
    let card_id = original.cards[0].id;
    let mut lane = SaveLane::default();
    lane.save(&store, &original).unwrap();

    let mut next = store.load_workspace(original.id, None).unwrap().unwrap();
    next.cards.clear();
    next.focused = None;
    let commit = lane.save(&store, &next).unwrap();
    assert_eq!(commit.card_generations.get(&card_id), Some(&2));
    let tombstoned = store.load_card(card_id, None).unwrap().unwrap();
    assert!(matches!(tombstoned.existence, Existence::Closed { .. }));

    let mut resurrection = store.load_workspace(original.id, None).unwrap().unwrap();
    let mut old_card = original.cards[0].clone();
    old_card.generation = resurrection.generation;
    resurrection.cards.push(old_card);
    let error = lane.save(&store, &resurrection).unwrap_err();
    assert!(matches!(error, StoreError::InvalidState(_)));
}

#[cfg(feature = "host")]
#[test]
fn reboot_does_not_reauthorize_the_conversation_cleared_by_claude() {
    use crate::model::agent_recovery::picker_recipe;
    use cleared_claude_recovery::{launch, recognized_hint};

    let directory = tempdir().unwrap();
    let recipe = launch(directory.path());
    let hint = recognized_hint(&recipe);
    let boot = BootId::new("before-reboot");
    let card = CardState {
        id: CardId::new(),
        generation: 0,
        title: "Claude".into(),
        width_fraction: 0.6,
        existence: Existence::Open,
        kind: CardKind::Terminal(TerminalSession {
            id: TerminalId::new(),
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            launch: recipe.clone(),
            transcript_path: None,
            resume_hint: Some(hint.clone()),
            continuity: TerminalContinuity::Live {
                host_session_id: HostSessionId::new("old-host"),
                boot_id: boot.clone(),
                host_incarnation: HostIncarnation::new("old-incarnation"),
            },
        }),
    };
    let workspace = WorkspaceState {
        focused: Some(card.id),
        cards: vec![card].into(),
        ..WorkspaceState::default()
    };
    let path = directory.path().join("state.sqlite3");
    {
        let store = StateStore::open(&path, boot).unwrap();
        store
            .save_workspace(
                &workspace,
                SnapshotBase {
                    workspace: 0,
                    cards: &BTreeMap::new(),
                },
            )
            .unwrap();
        store.shutdown().unwrap();
    }
    let store = StateStore::open(&path, BootId::new("after-reboot")).unwrap();
    assert!(store.recovery_report().boot_changed);
    let restored = store.load_workspace(workspace.id, None).unwrap().unwrap();
    let CardKind::Terminal(session) = &restored.cards[0].kind else {
        panic!("saved terminal expected");
    };
    assert!(matches!(
        &session.continuity,
        TerminalContinuity::RelaunchAvailable { recipe: saved, .. } if saved == &recipe
    ));
    assert_eq!(session.resume_hint.as_ref(), Some(&hint));
    assert_eq!(session.agent_resume_recipe(), None);
    assert_eq!(
        crate::upgrade::recovery_plan(session).unwrap(),
        (
            picker_recipe(&recipe).unwrap(),
            crate::upgrade::RecoveryKind::Picker
        )
    );
}

#[test]
fn reboot_offers_relaunch_and_never_claims_live_resume() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("state.sqlite3");
    let boot_a = boot("boot-a");
    let workspace = workspace_with_terminal(&boot_a);
    let workspace_id = workspace.id;
    {
        let store = StateStore::open(&path, boot_a.clone()).unwrap();
        SaveLane::default().save(&store, &workspace).unwrap();
        store.shutdown().unwrap();
    }

    let store = StateStore::open(&path, boot("boot-b")).unwrap();
    assert!(store.recovery_report().boot_changed);
    let restored = store.load_workspace(workspace_id, None).unwrap().unwrap();
    let CardKind::Terminal(terminal) = &restored.cards[0].kind else {
        panic!("terminal card expected");
    };
    assert!(matches!(
        terminal.continuity,
        TerminalContinuity::RelaunchAvailable { .. }
    ));
}

#[test]
fn same_boot_live_continuity_requires_complete_matching_host_proof() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("state.sqlite3");
    let boot_id = boot("boot-a");
    let workspace = workspace_with_terminal(&boot_id);
    let workspace_id = workspace.id;
    let store = StateStore::open(&path, boot_id.clone()).unwrap();
    SaveLane::default().save(&store, &workspace).unwrap();

    let without_proof = store.load_workspace(workspace_id, None).unwrap().unwrap();
    let CardKind::Terminal(terminal) = &without_proof.cards[0].kind else {
        panic!("terminal card expected");
    };
    assert!(matches!(
        terminal.continuity,
        TerminalContinuity::DetachedSameBoot { .. }
    ));

    let proof = HostSessionProof {
        host_session_id: HostSessionId::new("session-a"),
        boot_id,
        host_incarnation: HostIncarnation::new("incarnation-a"),
    };
    let with_proof = store
        .load_workspace(workspace_id, Some(&proof))
        .unwrap()
        .unwrap();
    let CardKind::Terminal(terminal) = &with_proof.cards[0].kind else {
        panic!("terminal card expected");
    };
    assert!(matches!(
        terminal.continuity,
        TerminalContinuity::Live { .. }
    ));
}

#[test]
fn recovery_downgrade_cannot_be_masked_by_an_unchanged_card_fingerprint() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("state.sqlite3");
    let boot_id = boot("boot-a");
    let workspace = workspace_with_terminal(&boot_id);
    let workspace_id = workspace.id;
    let card_id = workspace.cards[0].id;
    {
        // Dropped without `shutdown`, so the next open sees a dirty
        // shutdown and downgrades the stored `Live` continuity.
        let store = StateStore::open(&path, boot_id.clone()).unwrap();
        SaveLane::default().save(&store, &workspace).unwrap();
    }

    let store = StateStore::open(&path, boot_id.clone()).unwrap();
    assert!(store.recovery_report().dirty_shutdown);
    assert_eq!(store.recovery_report().terminals_downgraded, 1);
    assert_eq!(
        stored_card_row(&store, card_id).2,
        None,
        "the recovery pass rewrote continuity, so the card fingerprint must \
         no longer claim to describe the stored row"
    );

    // The app reattaches to the same host session, so the restored card
    // carries exactly the `Live` triple the pre-crash snapshot did and
    // fingerprints identically to what storage was last written with.
    let proof = HostSessionProof {
        host_session_id: HostSessionId::new("session-a"),
        boot_id: boot_id.clone(),
        host_incarnation: HostIncarnation::new("incarnation-a"),
    };
    let reattached = store
        .load_workspace(workspace_id, Some(&proof))
        .unwrap()
        .unwrap();
    let CardKind::Terminal(terminal) = &reattached.cards[0].kind else {
        panic!("terminal card expected");
    };
    assert!(matches!(
        terminal.continuity,
        TerminalContinuity::Live { .. }
    ));

    let mut lane = SaveLane {
        workspace: reattached.generation,
        cards: reattached
            .cards
            .iter()
            .map(|card| (card.id, card.generation))
            .collect(),
    };
    lane.save(&store, &reattached).unwrap();

    assert_eq!(
        stored_continuity_json(&store, terminal.id),
        to_json(&terminal.continuity).unwrap(),
        "the snapshot must not be skipped over the downgraded continuity \
         the recovery pass left behind"
    );
}

/// One terminal row that no longer decodes must not stop the store from
/// opening after an unclean shutdown or reboot. The healthy terminal is
/// still reconciled and restored, the broken one is reported as a lost
/// card, and its row is left on disk exactly as written.
#[test]
fn startup_recovery_isolates_an_unreadable_terminal_row() {
    struct Corruption {
        column: &'static str,
        /// An SQL expression for the stored value.
        value: &'static str,
        reopen_boot: &'static str,
    }
    let cases = [
        Corruption {
            column: "continuity_json",
            value: "'{not json'",
            reopen_boot: "boot-a",
        },
        Corruption {
            column: "recipe_json",
            value: r#"'{"program":7}'"#,
            reopen_boot: "boot-b",
        },
        // SQLite does not check that TEXT is UTF-8.
        Corruption {
            column: "continuity_json",
            value: "CAST(x'7b22ff' AS TEXT)",
            reopen_boot: "boot-a",
        },
    ];
    for case in cases {
        let directory = tempdir().unwrap();
        let path = directory.path().join("state.sqlite3");
        let boot_id = boot("boot-a");
        let mut workspace = workspace_with_terminal(&boot_id);
        let mut broken = workspace.cards[0].clone();
        broken.id = CardId::new();
        broken.title = "broken terminal".into();
        let CardKind::Terminal(terminal) = &mut broken.kind else {
            unreachable!()
        };
        terminal.id = TerminalId::new();
        let broken_terminal = terminal.id;
        workspace.cards.push(broken.clone());
        let healthy = workspace.cards[0].id;
        {
            // Dropped without `shutdown`, so the reopen runs recovery.
            let store = StateStore::open(&path, boot_id.clone()).unwrap();
            SaveLane::default().save(&store, &workspace).unwrap();
        }
        Connection::open(&path)
            .unwrap()
            .execute(
                &format!(
                    "UPDATE terminal_recipes SET {} = {} WHERE terminal_id = ?1",
                    case.column, case.value
                ),
                [broken_terminal.to_string()],
            )
            .unwrap();

        let store = StateStore::open(&path, boot(case.reopen_boot))
            .unwrap_or_else(|error| panic!("{}: store failed to open: {error}", case.column));
        assert_eq!(store.recovery_report().terminals_downgraded, 1);
        assert_eq!(store.recovery_report().terminals_unreadable, 1);

        let restored = store
            .load_workspace_restored(workspace.id, None)
            .unwrap()
            .unwrap();
        assert_eq!(
            restored
                .state
                .cards
                .iter()
                .map(|card| card.id)
                .collect::<Vec<_>>(),
            [healthy]
        );
        assert_eq!(restored.warnings.len(), 1, "{:?}", restored.warnings);
        assert_eq!(restored.warnings[0].card, broken.id);

        // The window keeps saving around the lost card, which the next
        // snapshot leaves as stored, and a further unclean reopen still
        // recovers.
        let mut lane = SaveLane {
            workspace: restored.state.generation,
            cards: restored
                .state
                .cards
                .iter()
                .map(|card| (card.id, card.generation))
                .collect(),
        };
        lane.save(&store, &restored.state).unwrap();
        drop(store);
        let store = StateStore::open(&path, boot(case.reopen_boot)).unwrap();
        assert_eq!(store.recovery_report().terminals_unreadable, 1);
        assert_eq!(
            store
                .load_workspace_restored(workspace.id, None)
                .unwrap()
                .unwrap()
                .state
                .cards
                .iter()
                .map(|card| card.id)
                .collect::<Vec<_>>(),
            [healthy]
        );

        let inner = store.lock_inner().unwrap();
        let preserved: bool = inner
            .connection
            .query_row(
                &format!(
                    "SELECT CAST({} AS BLOB) = CAST({} AS BLOB)
                     FROM terminal_recipes WHERE terminal_id = ?1",
                    case.column, case.value
                ),
                [broken_terminal.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            preserved,
            "{}: the unreadable row must be left as written",
            case.value
        );
    }
}

#[test]
fn wal_is_paired_with_normal_synchronous() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("state.sqlite3");
    let store = StateStore::open(&path, boot("boot-pragmas")).unwrap();
    let inner = store.lock_inner().unwrap();
    let journal_mode: String = inner
        .connection
        .pragma_query_value(None, "journal_mode", |row| row.get(0))
        .unwrap();
    let synchronous: i64 = inner
        .connection
        .pragma_query_value(None, "synchronous", |row| row.get(0))
        .unwrap();
    assert_eq!(journal_mode.to_ascii_lowercase(), "wal");
    // 1 == NORMAL. FULL would fsync with the store locked; the writer lane
    // syncs the log on its own after each flush.
    assert_eq!(synchronous, 1);
}

#[test]
fn the_log_is_synced_with_and_without_anything_in_it() {
    let directory = tempdir().unwrap();
    let boot_id = boot("sync-log");
    let store = StateStore::open(directory.path().join("state.sqlite3"), boot_id.clone()).unwrap();
    SaveLane::default()
        .save(&store, &workspace_with_terminal(&boot_id))
        .unwrap();
    // Whoever reads or writes meanwhile isn't kept waiting.
    let reading = store.lock_inner().unwrap();
    store.sync_log().unwrap();
    drop(reading);
    store.shutdown().unwrap();
    store.sync_log().unwrap();
}

#[test]
fn direct_writers_sync_the_log_and_track_wal_inode_changes() {
    use std::os::unix::fs::MetadataExt;

    let directory = tempdir().unwrap();
    let path = directory.path().join("state.sqlite3");
    let wal = sqlite_sidecar_path(&path, "-wal");
    let store = StateStore::open(&path, boot("sync-direct")).unwrap();
    assert!(store.synced_wal_inode.lock().unwrap().is_none());

    let operation = PendingOperation {
        id: OperationId::new(),
        entity_kind: "worktree_creation".into(),
        entity_id: "entity-sync".into(),
        action: "create".into(),
        base_generation: 1,
        payload: serde_json::json!({"step": 1}),
        status: PendingOperationStatus::Pending,
        created_at_unix_ms: now_unix_ms(),
        updated_at_unix_ms: now_unix_ms(),
    };
    store.begin_operation(&operation).unwrap();
    let wal_id = {
        let metadata = fs::symlink_metadata(&wal).unwrap();
        (metadata.dev(), metadata.ino())
    };
    assert_eq!(*store.synced_wal_inode.lock().unwrap(), Some(wal_id));

    *store.synced_wal_inode.lock().unwrap() = None;
    let updated_payload = serde_json::json!({"step": 2});
    store
        .update_operation(
            operation.id,
            &operation.payload,
            &updated_payload,
            PendingOperationStatus::NeedsReconciliation,
        )
        .unwrap();
    assert_eq!(*store.synced_wal_inode.lock().unwrap(), Some(wal_id));

    *store.synced_wal_inode.lock().unwrap() = None;
    store
        .resolve_operation(operation.id, PendingOperationStatus::Applied)
        .unwrap();
    assert_eq!(*store.synced_wal_inode.lock().unwrap(), Some(wal_id));

    *store.synced_wal_inode.lock().unwrap() = None;
    store.release_worktree_creation(operation.id).unwrap();
    assert_eq!(*store.synced_wal_inode.lock().unwrap(), Some(wal_id));

    // A rotated WAL inode triggers a fresh parent-directory sync and updates the cache.
    *store.synced_wal_inode.lock().unwrap() = Some((wal_id.0, wal_id.1.wrapping_add(1)));
    store.sync_log().unwrap();
    assert_eq!(*store.synced_wal_inode.lock().unwrap(), Some(wal_id));

    // A symlinked WAL is rejected without recording a synced inode.
    let symlink_dir = tempdir().unwrap();
    let symlink_path = symlink_dir.path().join("state.sqlite3");
    let symlink_wal = sqlite_sidecar_path(&symlink_path, "-wal");
    let symlink_store = StateStore::open(&symlink_path, boot("sync-symlink")).unwrap();
    symlink_store.shutdown().unwrap();
    let _ = fs::remove_file(&symlink_wal);
    let target = symlink_dir.path().join("target.wal");
    fs::write(&target, b"target").unwrap();
    symlink(&target, &symlink_wal).unwrap();
    *symlink_store.synced_wal_inode.lock().unwrap() = None;
    assert!(matches!(symlink_store.sync_log(), Err(StoreError::Io(_))));
    assert!(symlink_store.synced_wal_inode.lock().unwrap().is_none());
}

#[test]
fn busy_checkpoint_shutdown_syncs_uncheckpointed_wal() {
    use std::os::unix::fs::MetadataExt;

    let directory = tempdir().unwrap();
    let path = directory.path().join("state.sqlite3");
    let wal = sqlite_sidecar_path(&path, "-wal");
    let boot_id = boot("sync-busy-shutdown");
    let store = StateStore::open_with_options(
        &path,
        boot_id.clone(),
        StoreOptions {
            busy_timeout: Duration::from_millis(20),
        },
    )
    .unwrap();
    SaveLane::default()
        .save(&store, &workspace_with_terminal(&boot_id))
        .unwrap();
    assert!(store.synced_wal_inode.lock().unwrap().is_none());

    // Hold a WAL read snapshot so `PRAGMA wal_checkpoint(TRUNCATE)` returns busy.
    let reader = Connection::open(&path).unwrap();
    reader.execute_batch("BEGIN DEFERRED").unwrap();
    let _: i64 = reader
        .query_row("SELECT count(*) FROM workspaces", [], |row| row.get(0))
        .unwrap();

    store.shutdown().unwrap();
    let metadata = fs::symlink_metadata(&wal).unwrap();
    assert_eq!(
        *store.synced_wal_inode.lock().unwrap(),
        Some((metadata.dev(), metadata.ino()))
    );

    reader.execute_batch("ROLLBACK").unwrap();
    drop(reader);
    drop(store);
    let reopened = StateStore::open(&path, boot_id).unwrap();
    assert!(!reopened.recovery_report().dirty_shutdown);
}

#[test]
fn unchanged_cards_are_left_alone_while_changed_cards_advance() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("state.sqlite3");
    let boot_id = boot("boot-a");
    let store = StateStore::open(&path, boot_id.clone()).unwrap();
    let mut workspace = workspace_with_terminal(&boot_id);
    let quiet_card = CardState {
        id: CardId::new(),
        generation: 0,
        title: "browser".into(),
        width_fraction: 0.4,
        existence: Existence::Open,
        kind: CardKind::Browser(BrowserSession {
            id: BrowserId::new(),
            current_url: Url::parse("https://example.com/one").unwrap(),
            history: vec![Url::parse("https://example.com/one").unwrap()],
            history_index: 0,
            scroll_x: 0.0,
            scroll_y: 0.0,
            fidelity: BrowserRestoreFidelity::HistoryAndScroll,
        }),
    };
    let quiet_id = quiet_card.id;
    let busy_id = workspace.cards[0].id;
    workspace.cards.push(quiet_card);

    let mut lane = SaveLane::default();
    assert_eq!(lane.save(&store, &workspace).unwrap().generation, 1);
    let quiet_after_first = stored_card_row(&store, quiet_id);
    let busy_after_first = stored_card_row(&store, busy_id);
    assert_eq!(quiet_after_first.0, 1);
    assert!(quiet_after_first.2.is_some());

    // A snapshot that changes nothing leaves all generations in place.
    let commit = lane.save(&store, &workspace).unwrap();
    assert_eq!(commit.generation, 1);
    assert_eq!(commit.card_generations[&quiet_id], 1);
    assert_eq!(commit.card_generations[&busy_id], 1);
    assert_eq!(stored_card_row(&store, quiet_id), quiet_after_first);
    assert_eq!(stored_card_row(&store, busy_id), busy_after_first);

    // Changing one card advances only that card.
    let mut changed = workspace.clone();
    changed.cards[0].title = "renamed".into();
    let commit = lane.save(&store, &changed).unwrap();
    assert_eq!(commit.generation, 2);
    assert_eq!(commit.card_generations[&busy_id], 2);
    assert_eq!(commit.card_generations[&quiet_id], 1);
    assert_eq!(stored_card_row(&store, quiet_id), quiet_after_first);

    changed.focused = Some(quiet_id);
    let focused = lane.save(&store, &changed).unwrap();
    assert_eq!(focused.generation, commit.generation + 1);
    assert_eq!(focused.card_generations, commit.card_generations);
    let manifest = store
        .load_workspace_manifest(workspace.id)
        .unwrap()
        .unwrap();
    assert_eq!(manifest.focused, changed.focused);
    assert_eq!(
        lane.save(&store, &changed).unwrap().generation,
        focused.generation
    );
    assert_eq!(stored_card_row(&store, busy_id).0, 2);

    // And a change confined to a side-table payload is still detected.
    let mut relaunch_ready = changed.clone();
    let CardKind::Terminal(session) = &mut relaunch_ready.cards[0].kind else {
        panic!("expected terminal card");
    };
    session.continuity = TerminalContinuity::RelaunchAvailable {
        recipe: session.launch.clone(),
        last_exit: None,
    };
    let commit = lane.save(&store, &relaunch_ready).unwrap();
    assert_eq!(commit.card_generations[&busy_id], 3);
    assert_eq!(commit.card_generations[&quiet_id], 1);

    let restored = store.load_workspace(workspace.id, None).unwrap().unwrap();
    let CardKind::Terminal(terminal) = &restored.cards[0].kind else {
        panic!("expected terminal card");
    };
    assert!(matches!(
        terminal.continuity,
        TerminalContinuity::RelaunchAvailable { .. }
    ));
    assert_eq!(restored.cards[0].title, "renamed");
    assert_eq!(restored.cards[0].generation, 3);
    assert_eq!(restored.cards[1].generation, 1);
}

/// How many cards `body` serialized to offer to storage, on this thread.
fn card_writes_built(body: impl FnOnce()) -> usize {
    let before = CARD_WRITES_BUILT.with(std::cell::Cell::get);
    body();
    CARD_WRITES_BUILT.with(std::cell::Cell::get) - before
}

fn closed_browser(page: &str) -> CardState {
    let url = Url::parse(&format!("https://example.com/{page}")).unwrap();
    CardState {
        id: CardId::new(),
        generation: 0,
        title: page.into(),
        width_fraction: 0.5,
        existence: closed_by_user(),
        kind: CardKind::Browser(BrowserSession {
            id: BrowserId::new(),
            current_url: url.clone(),
            history: vec![url],
            history_index: 0,
            scroll_x: 0.0,
            scroll_y: 0.0,
            fidelity: BrowserRestoreFidelity::HistoryAndScroll,
        }),
    }
}

/// A window with one open terminal and three closed panes, saved until
/// storage has settled every closed one.
fn settled_closed_history(store: &StateStore, boot_id: &BootId) -> (WorkspaceState, SaveLane) {
    let mut workspace = workspace_with_terminal(boot_id);
    workspace
        .cards
        .extend(["one", "two", "three"].map(closed_browser));
    let mut lane = SaveLane::default();
    assert_eq!(
        card_writes_built(|| {
            lane.save(store, &workspace).unwrap();
        }),
        4
    );
    (workspace, lane)
}

#[test]
fn unchanged_closed_cards_are_settled_once() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("state.sqlite3");
    let boot_id = boot("boot-a");
    let store = StateStore::open(&path, boot_id.clone()).unwrap();
    let (workspace, mut lane) = settled_closed_history(&store, &boot_id);
    let rows = workspace
        .cards
        .iter()
        .skip(1)
        .map(|card| stored_card_row(&store, card.id))
        .collect::<Vec<_>>();

    let changes = store.lock_inner().unwrap().connection.total_changes();
    let built = card_writes_built(|| {
        for _ in 0..3 {
            lane.save(&store, &workspace).unwrap();
        }
    });
    assert_eq!(built, 0, "#2629: no unchanged card is serialized again");
    assert_eq!(
        store.lock_inner().unwrap().connection.total_changes() - changes,
        0,
        "repeated flushes write no rows"
    );
    for (card, row) in workspace.cards.iter().skip(1).zip(&rows) {
        assert_eq!(&stored_card_row(&store, card.id), row);
        assert_eq!(lane.cards[&card.id], row.0.cast_unsigned());
    }

    // A restarted window remembers nothing, so its first flush offers
    // every card once more, and leaves each as it is.
    store.shutdown().unwrap();
    let store = StateStore::open(&path, boot_id).unwrap();
    assert_eq!(
        card_writes_built(|| {
            lane.save(&store, &workspace).unwrap();
        }),
        4
    );
    assert_eq!(
        card_writes_built(|| {
            lane.save(&store, &workspace).unwrap();
        }),
        0
    );
    for (card, row) in workspace.cards.iter().skip(1).zip(&rows) {
        assert_eq!(&stored_card_row(&store, card.id), row);
    }
}

/// #2629: an open card offered as storage already holds it is passed over
/// without being serialized again, and each change to it is written, the
/// latest last, whichever flush carries it.
#[test]
fn an_open_card_is_serialized_only_when_it_changes() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("state.sqlite3");
    let boot_id = boot("boot-a");
    let store = StateStore::open(&path, boot_id.clone()).unwrap();
    let (mut workspace, mut lane) = settled_closed_history(&store, &boot_id);
    let card = workspace.cards[0].id;
    let settled = stored_card_row(&store, card);
    let changes = store.lock_inner().unwrap().connection.total_changes();
    assert_eq!(
        card_writes_built(|| {
            lane.save(&store, &workspace).unwrap();
        }),
        0
    );
    assert_eq!(
        store.lock_inner().unwrap().connection.total_changes() - changes,
        0,
        "an unchanged flush writes no rows"
    );
    assert_eq!(stored_card_row(&store, card), settled);

    for (round, title) in ["first", "second", "third"].into_iter().enumerate() {
        workspace.cards[0].title = title.into();
        assert_eq!(
            card_writes_built(|| {
                lane.save(&store, &workspace).unwrap();
            }),
            1,
            "only the changed card is serialized"
        );
        assert_eq!(
            stored_card_row(&store, card).0,
            settled.0 + 1 + round as i64
        );
    }
    // Back to a content an earlier write stored: still a change to write.
    workspace.cards[0].title = "second".into();
    assert_eq!(
        card_writes_built(|| {
            lane.save(&store, &workspace).unwrap();
        }),
        1
    );
    workspace.cards[0].title = "latest".into();
    lane.save(&store, &workspace).unwrap();
    assert_eq!(
        card_writes_built(|| {
            lane.save(&store, &workspace).unwrap();
        }),
        0
    );
    store.shutdown().unwrap();
    let store = StateStore::open(&path, boot_id).unwrap();
    let restored = store.load_card(card, None).unwrap().unwrap();
    assert_eq!(restored.title, "latest", "the latest content wins");
    assert_eq!(restored.generation, settled.0.cast_unsigned() + 5);
}

/// #2872: a card the window stops offering leaves what the connection
/// remembers, even when no tombstone is written for it because storage no
/// longer lists it under this workspace.
#[test]
fn a_card_the_window_stops_offering_is_forgotten() {
    let directory = tempdir().unwrap();
    let boot_id = boot("boot-a");
    let store = StateStore::open(directory.path().join("state.sqlite3"), boot_id.clone()).unwrap();
    let (mut workspace, mut lane) = settled_closed_history(&store, &boot_id);
    let remembered = |store: &StateStore| {
        store
            .lock_inner()
            .unwrap()
            .offered_cards
            .settled
            .keys()
            .copied()
            .collect::<BTreeSet<_>>()
    };
    assert_eq!(
        remembered(&store),
        workspace.cards.iter().map(|card| card.id).collect(),
    );
    // Tombstoned by the snapshot that drops it.
    let dropped = workspace.cards.remove(workspace.cards.len() - 1).id;
    lane.save(&store, &workspace).unwrap();
    assert!(!remembered(&store).contains(&dropped));
    // Gone from this workspace's rows without a tombstone.
    let moved = workspace.cards.remove(workspace.cards.len() - 1).id;
    store
        .lock_inner()
        .unwrap()
        .connection
        .execute_batch(&format!(
            "DELETE FROM browser_restore WHERE card_id = '{moved}';
             DELETE FROM cards WHERE card_id = '{moved}';"
        ))
        .unwrap();
    lane.save(&store, &workspace).unwrap();
    assert_eq!(
        remembered(&store),
        workspace.cards.iter().map(|card| card.id).collect(),
    );
    store.shutdown().unwrap();
}

/// #2872: a refused closure the window stops offering is forgotten as
/// well, while what the connection remembers for another workspace
/// survives this one's saves.
#[test]
fn a_refused_closure_the_window_stops_offering_is_forgotten() {
    let directory = tempdir().unwrap();
    let (mut workspace, mut session) = agent_workspace(crate::agent::Provider::Claude);
    let card = workspace.cards[0].id;
    // Refused whatever storage holds, so never stored and never tombstoned.
    session.id = TerminalId::new();
    workspace.cards[0].kind = CardKind::Chat(session);
    workspace.cards[0].existence = closed_by_user();
    workspace.focused = None;
    let store = StateStore::open(directory.path().join("state.sqlite3"), boot("boot")).unwrap();
    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();
    let other = workspace_with_terminal(&boot("boot"));
    let other_card = other.cards[0].id;
    SaveLane::default().save(&store, &other).unwrap();
    let remembered = |store: &StateStore| {
        let inner = store.lock_inner().unwrap();
        (
            inner.offered_cards.refused.contains_key(&card),
            inner.offered_cards.settled.contains_key(&other_card),
        )
    };
    assert_eq!(
        remembered(&store),
        (true, true),
        "each workspace keeps its own"
    );

    workspace.cards.clear();
    lane.save(&store, &workspace).unwrap();
    assert_eq!(
        remembered(&store),
        (false, true),
        "only the saved workspace forgets what it no longer offers"
    );
    store.shutdown().unwrap();
}

/// A settled open card whose row another path changed is written again:
/// that path cleared the fingerprint the settlement relies on.
#[test]
fn a_settled_open_card_whose_fingerprint_was_cleared_is_written_again() {
    let directory = tempdir().unwrap();
    let boot_id = boot("boot-a");
    let store = StateStore::open(directory.path().join("state.sqlite3"), boot_id.clone()).unwrap();
    let (workspace, mut lane) = settled_closed_history(&store, &boot_id);
    let card = workspace.cards[0].id;
    let before = stored_card_row(&store, card);
    {
        let inner = store.lock_inner().unwrap();
        inner
            .connection
            .execute(
                "UPDATE cards SET title = 'written elsewhere' WHERE card_id = ?1",
                [card.to_string()],
            )
            .unwrap();
        inner
            .connection
            .execute(INVALIDATE_CARD_HASH, [card.to_string()])
            .unwrap();
    }
    assert_eq!(
        card_writes_built(|| {
            lane.save(&store, &workspace).unwrap();
        }),
        1
    );
    let after = stored_card_row(&store, card);
    assert_eq!(after.0, before.0 + 1);
    assert_eq!(after.2, before.2, "the snapshot's content is stored again");
    assert_eq!(
        store.load_card(card, None).unwrap().unwrap().title,
        "terminal"
    );
}

/// A stale base is still reported for a settled open card, which the
/// writer rebases, rather than passed over as unchanged.
#[test]
fn a_settled_open_card_offered_over_a_stale_base_is_refused() {
    let directory = tempdir().unwrap();
    let boot_id = boot("boot-a");
    let store = StateStore::open(directory.path().join("state.sqlite3"), boot_id.clone()).unwrap();
    let (workspace, lane) = settled_closed_history(&store, &boot_id);
    let card = workspace.cards[0].id;
    let mut stale = lane.cards.clone();
    *stale.get_mut(&card).unwrap() -= 1;
    assert!(matches!(
        store.save_workspace(
            &workspace,
            SnapshotBase {
                workspace: lane.workspace,
                cards: &stale,
            },
        ),
        Err(StoreError::StaleGeneration { .. })
    ));
}

#[test]
fn a_closed_card_changed_after_it_settled_is_written() {
    let directory = tempdir().unwrap();
    let boot_id = boot("boot-a");
    let store = StateStore::open(directory.path().join("state.sqlite3"), boot_id.clone()).unwrap();
    let (mut workspace, mut lane) = settled_closed_history(&store, &boot_id);
    let card = workspace.cards[2].id;
    let before = stored_card_row(&store, card);

    workspace.cards[2].title = "renamed after closing".into();
    assert_eq!(
        card_writes_built(|| {
            lane.save(&store, &workspace).unwrap();
        }),
        1
    );
    assert_eq!(stored_card_row(&store, card).0, before.0 + 1);
    assert_eq!(
        store.load_card(card, None).unwrap().unwrap().title,
        "renamed after closing"
    );
    // The new content is what is settled now.
    assert_eq!(
        card_writes_built(|| {
            lane.save(&store, &workspace).unwrap();
        }),
        0
    );
    assert_eq!(stored_card_row(&store, card).0, before.0 + 1);
}

/// A card's position is stored with it and fingerprinted, though it is not
/// part of the card, so a closed card that moves is written where it now is.
#[test]
fn a_closed_card_that_moves_is_written_at_its_new_position() {
    let directory = tempdir().unwrap();
    let boot_id = boot("boot-a");
    let store = StateStore::open(directory.path().join("state.sqlite3"), boot_id.clone()).unwrap();
    let (mut workspace, mut lane) = settled_closed_history(&store, &boot_id);
    workspace.cards.swap(1, 3);
    assert_eq!(
        card_writes_built(|| {
            lane.save(&store, &workspace).unwrap();
        }),
        2
    );
    let restored = store.load_workspace(workspace.id, None).unwrap().unwrap();
    assert_eq!(
        restored
            .cards
            .iter()
            .map(|card| card.id)
            .collect::<Vec<_>>(),
        workspace
            .cards
            .iter()
            .map(|card| card.id)
            .collect::<Vec<_>>()
    );
}

/// A path that changes a card row outside the snapshot lane clears its
/// fingerprint, and the next flush then writes the snapshot's content over
/// it, as it would have before closed cards were remembered.
#[test]
fn a_settled_closed_card_whose_fingerprint_was_cleared_is_written_again() {
    let directory = tempdir().unwrap();
    let boot_id = boot("boot-a");
    let store = StateStore::open(directory.path().join("state.sqlite3"), boot_id.clone()).unwrap();
    let (workspace, mut lane) = settled_closed_history(&store, &boot_id);
    let card = workspace.cards[2].id;
    let before = stored_card_row(&store, card);
    {
        let inner = store.lock_inner().unwrap();
        inner
            .connection
            .execute(
                "UPDATE cards SET title = 'written elsewhere' WHERE card_id = ?1",
                [card.to_string()],
            )
            .unwrap();
        inner
            .connection
            .execute(INVALIDATE_CARD_HASH, [card.to_string()])
            .unwrap();
    }

    assert_eq!(
        card_writes_built(|| {
            lane.save(&store, &workspace).unwrap();
        }),
        1
    );
    let after = stored_card_row(&store, card);
    assert_eq!(after.0, before.0 + 1);
    assert_eq!(after.2, before.2, "the snapshot's content is stored again");
    assert_eq!(store.load_card(card, None).unwrap().unwrap().title, "two");
}

/// A write the store makes outside the snapshot lane, here a closed
/// terminal's transcript metadata, leaves the next flush writing that card.
#[test]
fn transcript_metadata_for_a_settled_closed_terminal_is_followed_by_a_write() {
    let directory = tempdir().unwrap();
    let boot_id = boot("boot-a");
    let store = StateStore::open(directory.path().join("state.sqlite3"), boot_id.clone()).unwrap();
    let (mut workspace, mut lane) = settled_closed_history(&store, &boot_id);
    workspace.cards[0].existence = closed_by_user();
    workspace.focused = None;
    lane.save(&store, &workspace).unwrap();
    assert_eq!(
        card_writes_built(|| {
            lane.save(&store, &workspace).unwrap();
        }),
        0,
        "every card is closed and settled"
    );
    let card = workspace.cards[0].id;
    let CardKind::Terminal(terminal) = &workspace.cards[0].kind else {
        unreachable!("the fixture's first card is a terminal");
    };
    let before = stored_card_row(&store, card);
    store
        .save_transcript_metadata(
            terminal.id,
            &TranscriptMetadata {
                path: terminal.transcript_path.clone().unwrap(),
                byte_len: 123,
                durable_offset: 100,
                updated_at_unix_ms: 42,
                location: None,
            },
            0,
        )
        .unwrap();
    assert_eq!(stored_card_row(&store, card).2, None);

    assert_eq!(
        card_writes_built(|| {
            lane.save(&store, &workspace).unwrap();
        }),
        1
    );
    let after = stored_card_row(&store, card);
    assert_eq!(after.0, before.0 + 1);
    assert_eq!(after.2, before.2, "the snapshot's content is stored again");
}

/// A closed card remembered from a flush that rolled back is written by
/// the next flush that offers it, since storage never held it.
#[test]
fn a_closed_card_from_a_rolled_back_flush_is_written_again() {
    let directory = tempdir().unwrap();
    let boot_id = boot("boot-a");
    let store = StateStore::open(directory.path().join("state.sqlite3"), boot_id.clone()).unwrap();
    let (mut workspace, mut lane) = settled_closed_history(&store, &boot_id);
    let renamed = workspace.cards[1].id;
    let stale = workspace.cards[3].id;
    let before = stored_card_row(&store, renamed);
    let shift_generation = |delta: i64| {
        store
            .lock_inner()
            .unwrap()
            .connection
            .execute(
                "UPDATE cards SET generation = generation + ?1 WHERE card_id = ?2",
                params![delta, stale.to_string()],
            )
            .unwrap();
    };

    // The renamed card is written before the later card's stale base
    // rolls the whole flush back.
    workspace.cards[1].title = "renamed in a failed flush".into();
    shift_generation(1);
    assert!(matches!(
        lane.save(&store, &workspace),
        Err(StoreError::StaleGeneration { .. })
    ));
    assert_eq!(stored_card_row(&store, renamed), before);

    shift_generation(-1);
    lane.save(&store, &workspace).unwrap();
    assert_eq!(stored_card_row(&store, renamed).0, before.0 + 1);
    assert_eq!(
        store.load_card(renamed, None).unwrap().unwrap().title,
        "renamed in a failed flush"
    );
}

/// Remembering a settled card never hides that storage moved past the
/// writer's base.
#[test]
fn a_settled_closed_card_still_reports_a_stale_base() {
    let directory = tempdir().unwrap();
    let boot_id = boot("boot-a");
    let store = StateStore::open(directory.path().join("state.sqlite3"), boot_id.clone()).unwrap();
    let (workspace, mut lane) = settled_closed_history(&store, &boot_id);
    let card = workspace.cards[3].id;
    store
        .lock_inner()
        .unwrap()
        .connection
        .execute(
            "UPDATE cards SET generation = generation + 1 WHERE card_id = ?1",
            [card.to_string()],
        )
        .unwrap();
    let error = lane.save(&store, &workspace).unwrap_err();
    assert!(
        matches!(&error, StoreError::StaleGeneration { entity, expected: 1, actual: 2 }
            if *entity == format!("card {card}")),
        "{error:?}"
    );
}

#[test]
fn cards_added_after_the_first_commit_are_accepted() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("state.sqlite3");
    let boot_id = boot("boot-a");
    let store = StateStore::open(&path, boot_id.clone()).unwrap();
    let mut workspace = workspace_with_terminal(&boot_id);
    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();

    // A card born after the workspace has a non-zero generation is new, and
    // its base generation is therefore zero — not the workspace's.
    let latecomer = CardState {
        id: CardId::new(),
        generation: 0,
        title: "repository".into(),
        width_fraction: 0.3,
        existence: Existence::Open,
        kind: CardKind::Repository(crate::model::RepositoryView {
            selected_file: None,
            project: ProjectId::new(),
            repository: PathBuf::from("/repo"),
            worktree: PathBuf::from("/repo"),
            reveal: None,
        }),
    };
    let latecomer_id = latecomer.id;
    workspace.cards.push(latecomer);
    let commit = lane.save(&store, &workspace).unwrap();
    assert_eq!(commit.card_generations[&latecomer_id], 1);

    let restored = store.load_workspace(workspace.id, None).unwrap().unwrap();
    assert_eq!(restored.cards.len(), 2);
    assert_eq!(restored.cards[1].id, latecomer_id);
}

#[test]
fn an_undecodable_card_costs_only_that_card() {
    let directory = tempdir().unwrap();
    let boot_id = boot("boot-a");
    let store = StateStore::open(directory.path().join("state.sqlite3"), boot_id.clone())
        .expect("store must open");
    let mut workspace = workspace_with_terminal(&boot_id);
    let survivor = workspace.cards[0].id;
    let mut broken = workspace.cards[0].clone();
    broken.id = CardId::new();
    broken.title = "broken".into();
    let broken_terminal = TerminalId::new();
    let CardKind::Terminal(session) = &mut broken.kind else {
        unreachable!("the fixture card is a terminal")
    };
    session.id = broken_terminal;
    session.transcript_path = None;
    let broken_card = broken.id;
    workspace.cards.push(broken);
    workspace.focused = Some(broken_card);
    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();

    // Exactly the corruption that used to discard the whole session: the
    // card row survives, its launch recipe does not.
    {
        let mut inner = store.lock_inner().unwrap();
        let transaction = inner.connection.transaction().unwrap();
        transaction
            .execute(
                "DELETE FROM terminal_recipes WHERE terminal_id = ?1",
                [broken_terminal.to_string()],
            )
            .unwrap();
        transaction.commit().unwrap();
    }

    let restored = store
        .load_workspace_restored(workspace.id, None)
        .expect("a single bad card must not fail the restore")
        .expect("the workspace still exists");
    assert_eq!(restored.state.cards.len(), 1);
    assert_eq!(restored.state.cards[0].id, survivor);
    assert_eq!(restored.warnings.len(), 1);
    assert!(
        matches!(
            &restored.warnings[0].problem,
            RestoreProblem::Unreadable(reason) if reason.contains("launch recipe")
        ) && restored.warnings[0].card == broken_card,
        "the warning must name the card and the reason: {:?}",
        restored.warnings
    );
    assert_eq!(
        restored.state.focused,
        Some(survivor),
        "focus must move off the card that could not be restored"
    );

    // And the session must still be savable afterwards; a lost card that
    // also disabled saving is the failure this replaced.
    let mut recovered = SaveLane {
        workspace: restored.state.generation,
        cards: restored
            .state
            .cards
            .iter()
            .map(|card| (card.id, card.generation))
            .collect(),
    };
    recovered
        .save(&store, &restored.state)
        .expect("a partially restored workspace must still save");
}

/// A card the window could not restore is not one it closed. Its row
/// stays open and unchanged while snapshots leave it out, and a copy
/// offered later, as a shared view's pane is, replaces the unreadable row
/// once instead of being refused as a resurrected tombstone (#3062).
#[test]
fn an_unrestored_card_stays_open_until_a_later_copy_replaces_it() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("state.sqlite3");
    let boot_id = boot("boot-a");
    let mut workspace = workspace_with_terminal(&boot_id);
    let mut broken = workspace.cards[0].clone();
    broken.id = CardId::new();
    broken.title = "broken".into();
    let CardKind::Terminal(session) = &mut broken.kind else {
        unreachable!()
    };
    session.id = TerminalId::new();
    session.continuity = TerminalContinuity::RelaunchAvailable {
        recipe: session.launch.clone(),
        last_exit: None,
    };
    let broken_terminal = session.id;
    workspace.cards.push(broken.clone());
    {
        let store = StateStore::open(&path, boot_id.clone()).unwrap();
        SaveLane::default().save(&store, &workspace).unwrap();
        store.shutdown().unwrap();
    }
    // The fingerprint is left alone, as a newer build's write would leave
    // one describing content this build cannot read.
    Connection::open(&path)
        .unwrap()
        .execute(
            "UPDATE terminal_recipes SET continuity_json = '{\"state\":\"newer\"}'
             WHERE terminal_id = ?1",
            [broken_terminal.to_string()],
        )
        .unwrap();

    let store = StateStore::open(&path, boot_id.clone()).unwrap();
    let restored = store
        .load_workspace_restored(workspace.id, None)
        .unwrap()
        .unwrap();
    assert_eq!(restored.warnings.len(), 1, "{:?}", restored.warnings);
    assert!(!restored.state.cards.iter().any(|card| card.id == broken.id));
    let stored_generation = restored.unrestored[&broken.id];
    assert_eq!(
        i64::try_from(stored_generation).unwrap(),
        stored_card_row(&store, broken.id).0,
        "the restore reports the generation the unreadable row carries"
    );
    let mut lane = SaveLane {
        workspace: restored.state.generation,
        cards: restored
            .state
            .cards
            .iter()
            .map(|card| (card.id, card.generation))
            .chain(restored.unrestored.clone())
            .collect(),
    };
    lane.save(&store, &restored.state).unwrap();
    let existence: String = store
        .lock_inner()
        .unwrap()
        .connection
        .query_row(
            "SELECT existence_json FROM cards WHERE card_id = ?1",
            [broken.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        existence, OPEN_EXISTENCE_JSON,
        "a snapshot that never held the card must not close it"
    );

    // The shared view still holds the pane and projects it back.
    let mut projected = restored.state.clone();
    projected.cards.push(broken.clone());
    let replaced = lane
        .save(&store, &projected)
        .expect("the projected copy replaces the unreadable row");
    assert!(replaced.refused.is_empty(), "{:?}", replaced.refused);
    assert!(
        replaced.card_generations[&broken.id] > stored_generation,
        "the copy is written even though its fingerprint matches the row"
    );
    // Nothing is refused or rewritten after that.
    let settled = lane.save(&store, &projected).unwrap();
    assert!(settled.refused.is_empty(), "{:?}", settled.refused);
    assert_eq!(
        settled.card_generations[&broken.id],
        replaced.card_generations[&broken.id]
    );
    drop(store);

    let store = StateStore::open(&path, boot_id).unwrap();
    let restored = store
        .load_workspace_restored(workspace.id, None)
        .unwrap()
        .unwrap();
    assert!(restored.warnings.is_empty(), "{:?}", restored.warnings);
    let card = restored
        .state
        .cards
        .iter()
        .find(|card| card.id == broken.id)
        .expect("the replaced card restores");
    assert_eq!(card.kind, broken.kind);
}

#[test]
fn a_chat_left_out_of_a_snapshot_returns_under_its_own_identity() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("state.sqlite3");
    let boot_id = boot("chat-boot");
    let store = StateStore::open(&path, boot_id.clone()).unwrap();
    let (mut workspace, chat) = agent_workspace(crate::agent::Provider::Claude);
    let card = workspace.cards[0].id;
    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();
    workspace.cards[0].kind = CardKind::Chat(chat.clone());
    lane.save(&store, &workspace).unwrap();
    let mut omitted = workspace.clone();
    omitted.cards.clear();
    omitted.focused = None;
    lane.save(&store, &omitted).unwrap();
    let absent = store.load_workspace(workspace.id, None).unwrap().unwrap();
    assert!(chat_may_return(&absent.cards[0]));

    // It may not return as another conversation, and that fails like any other
    // offer of a closed card.
    let mut other = chat;
    other.id = TerminalId::new();
    other.terminal = None;
    let mut replaced = workspace.clone();
    replaced.cards[0].kind = CardKind::Chat(other);
    assert!(card_refusal(lane.save(&store, &replaced), card).resurrects_closed_card());

    workspace.chat_drafts.insert(card, "send this back".into());
    let commit = lane.save(&store, &workspace).unwrap();
    assert!(commit.refused.is_empty(), "{:?}", commit.refused);
    drop(store);
    let store = StateStore::open(&path, boot_id).unwrap();
    let returned = store.load_workspace(workspace.id, None).unwrap().unwrap();
    assert!(returned.cards[0].existence.is_open());
    assert_eq!(returned.cards[0].kind, workspace.cards[0].kind);
    assert_eq!(returned.chat_drafts[&card], "send this back");

    // A close the person made is final.
    workspace.cards[0].existence = Existence::Closed {
        tombstone: Tombstone {
            operation_id: None,
            closed_at_unix_ms: 1,
            reason: Some("closed by user".into()),
        },
    };
    workspace.focused = None;
    workspace.chat_drafts.clear();
    lane.save(&store, &workspace).unwrap();
    assert!(!chat_may_return(&workspace.cards[0]));
    workspace.cards[0].existence = Existence::Open;
    assert!(card_refusal(lane.save(&store, &workspace), card).resurrects_closed_card());
}

#[test]
fn closing_a_returned_chat_storage_refused_is_still_a_close() {
    let directory = tempdir().unwrap();
    let store =
        StateStore::open(directory.path().join("state.sqlite3"), boot("chat-boot")).unwrap();
    let (mut workspace, chat) = agent_workspace(crate::agent::Provider::Claude);
    let card = workspace.cards[0].id;
    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();
    workspace.cards[0].kind = CardKind::Chat(chat.clone());
    lane.save(&store, &workspace).unwrap();
    let mut omitted = workspace.clone();
    omitted.cards.clear();
    omitted.focused = None;
    lane.save(&store, &omitted).unwrap();

    let mut other = chat;
    other.id = TerminalId::new();
    other.terminal = None;
    workspace.cards[0].kind = CardKind::Chat(other);
    assert!(card_refusal(lane.save(&store, &workspace), card).resurrects_closed_card());
    workspace.focused = None;
    workspace.cards[0].existence = Existence::Closed {
        tombstone: Tombstone {
            operation_id: None,
            closed_at_unix_ms: 1,
            reason: Some("closed by user".into()),
        },
    };
    lane.save(&store, &workspace).unwrap();
    let closed = store.load_workspace(workspace.id, None).unwrap().unwrap();
    assert!(!closed.cards[0].existence.is_open());
    assert!(!chat_may_return(&closed.cards[0]));
}

#[test]
fn a_closed_agent_console_returns_as_a_chat_after_retraction_and_survives_restart() {
    use AgentPane::{Chat, Console};

    let directory = tempdir().unwrap();
    let path = directory.path().join("state.sqlite3");
    let boot_id = boot("console-return-boot");
    let store = StateStore::open(&path, boot_id.clone()).unwrap();
    let (mut workspace, _proof, shown) = agent_pane();
    let card = workspace.cards[0].id;
    let first = TerminalId::new();
    let next = TerminalId::new();
    let mut lane = SaveLane::default();

    workspace.cards[0].kind = shown(Console(first));
    assert!(lane.save(&store, &workspace).unwrap().refused.is_empty());

    // Explicitly closing the console terminal is final until retracted.
    workspace.cards[0].existence = Existence::Closed {
        tombstone: Tombstone {
            operation_id: None,
            closed_at_unix_ms: 1,
            reason: Some("closed by user".into()),
        },
    };
    workspace.focused = None;
    assert!(lane.save(&store, &workspace).unwrap().refused.is_empty());
    let closed = store.load_workspace(workspace.id, None).unwrap().unwrap();
    assert!(!closed.cards[0].existence.is_open());
    assert!(!card_may_return_as_chat(&closed.cards[0]));

    // Without retraction, offering the agent's chat back is still refused.
    let mut as_chat = workspace.clone();
    as_chat.cards[0].existence = Existence::Open;
    as_chat.cards[0].kind = shown(Chat(next));
    as_chat.focused = Some(card);
    as_chat
        .chat_drafts
        .insert(card, "answer waiting automation".into());
    assert!(card_refusal(lane.save(&store, &as_chat), card).resurrects_closed_card());

    // Retracting the close turns it into a snapshot absence that accepts a
    // valid chat conversion, never a terminal resurrection.
    store.retract_chat_close(card).unwrap();
    let retracted = store.load_workspace(workspace.id, None).unwrap().unwrap();
    assert!(!retracted.cards[0].existence.is_open());
    assert!(card_may_return_as_chat(&retracted.cards[0]));
    assert!(!chat_may_return(&retracted.cards[0]));

    let mut as_terminal = workspace.clone();
    as_terminal.cards[0].existence = Existence::Open;
    as_terminal.cards[0].kind = shown(Console(first));
    as_terminal.focused = Some(card);
    assert!(card_refusal(lane.save(&store, &as_terminal), card).resurrects_closed_card());

    let commit = lane.save(&store, &as_chat).unwrap();
    assert!(commit.refused.is_empty(), "{:?}", commit.refused);
    drop(store);

    let store = StateStore::open(&path, boot_id).unwrap();
    let returned = store.load_workspace(workspace.id, None).unwrap().unwrap();
    assert!(returned.cards[0].existence.is_open());
    assert_eq!(returned.cards[0].kind, shown(Chat(next)));
    assert_eq!(returned.chat_drafts[&card], "answer waiting automation");

    // Closing the returned chat again is final until retracted anew.
    let mut reclosed = as_chat.clone();
    reclosed.cards[0].existence = Existence::Closed {
        tombstone: Tombstone {
            operation_id: None,
            closed_at_unix_ms: 2,
            reason: Some("closed again".into()),
        },
    };
    reclosed.focused = None;
    reclosed.chat_drafts.clear();
    assert!(lane.save(&store, &reclosed).unwrap().refused.is_empty());
    assert!(card_refusal(lane.save(&store, &as_chat), card).resurrects_closed_card());
}

#[test]
fn a_retracted_non_console_terminal_and_browser_respect_conversion_rules() {
    let directory = tempdir().unwrap();
    let store = StateStore::open(
        directory.path().join("conversion.sqlite3"),
        boot("conversion-boot"),
    )
    .unwrap();
    let (mut workspace, chat) = agent_workspace(crate::agent::Provider::Claude);
    let terminal_card = workspace.cards[0].id;
    let browser_card = CardId::new();
    workspace.cards.push(CardState {
        id: browser_card,
        generation: 0,
        title: "browser".into(),
        width_fraction: 0.4,
        existence: Existence::Open,
        kind: CardKind::Browser(BrowserSession {
            id: BrowserId::new(),
            current_url: Url::parse("https://example.com").unwrap(),
            history: vec![Url::parse("https://example.com").unwrap()],
            history_index: 0,
            scroll_x: 0.0,
            scroll_y: 0.0,
            fidelity: BrowserRestoreFidelity::UrlOnly,
        }),
    });
    let mut lane = SaveLane::default();
    assert!(lane.save(&store, &workspace).unwrap().refused.is_empty());

    let explicit_close = Existence::Closed {
        tombstone: Tombstone {
            operation_id: None,
            closed_at_unix_ms: 1,
            reason: Some("closed by user".into()),
        },
    };
    workspace.cards[0].existence = explicit_close.clone();
    workspace.cards[1].existence = explicit_close;
    workspace.focused = None;
    assert!(lane.save(&store, &workspace).unwrap().refused.is_empty());

    // Retracting a browser close is a no-op; offering it as a chat fails.
    store.retract_chat_close(browser_card).unwrap();
    let after_browser = store.load_workspace(workspace.id, None).unwrap().unwrap();
    assert!(!card_may_return_as_chat(&after_browser.cards[1]));
    let mut browser_as_chat = workspace.clone();
    browser_as_chat.cards[1].existence = Existence::Open;
    browser_as_chat.cards[1].kind = CardKind::Chat(chat.clone());
    assert!(
        card_refusal(lane.save(&store, &browser_as_chat), browser_card).resurrects_closed_card()
    );

    // Retracting a non-console terminal still enforces validate_card_conversion:
    // an unrelated chat is refused, while the exact handoff chat succeeds.
    store.retract_chat_close(terminal_card).unwrap();
    let mut unrelated = chat.clone();
    unrelated.id = TerminalId::new();
    unrelated.terminal = None;
    let mut invalid_return = workspace.clone();
    invalid_return.cards[0].existence = Existence::Open;
    invalid_return.cards[0].kind = CardKind::Chat(unrelated);
    assert!(
        card_refusal(lane.save(&store, &invalid_return), terminal_card).resurrects_closed_card()
    );

    let mut valid_return = workspace.clone();
    valid_return.cards[0].existence = Existence::Open;
    valid_return.cards[0].kind = CardKind::Chat(chat.clone());
    valid_return.focused = Some(terminal_card);
    valid_return
        .chat_drafts
        .insert(terminal_card, "kept draft".into());
    let commit = lane.save(&store, &valid_return).unwrap();
    assert!(commit.refused.is_empty(), "{:?}", commit.refused);
    let restored = store.load_workspace(workspace.id, None).unwrap().unwrap();
    assert!(restored.cards[0].existence.is_open());
    assert_eq!(restored.cards[0].kind, CardKind::Chat(chat));
    assert_eq!(restored.chat_drafts[&terminal_card], "kept draft");
}

#[test]
fn a_projected_copy_repairs_only_an_unreadable_snapshot_tombstone() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("state.sqlite3");
    let boot_id = boot("boot-a");
    let store = StateStore::open(&path, boot_id.clone()).unwrap();
    let mut workspace = workspace_with_terminal(&boot_id);
    let card = workspace.cards[0].id;
    let CardKind::Terminal(terminal) = &mut workspace.cards[0].kind else {
        unreachable!()
    };
    terminal.continuity = TerminalContinuity::RelaunchAvailable {
        recipe: terminal.launch.clone(),
        last_exit: None,
    };
    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();

    // Recreate the older save: an omitted card gets a tombstone, with
    // its unreadable payload left in place.
    let mut omitted = workspace.clone();
    omitted.cards.clear();
    omitted.focused = None;
    let connection = Connection::open(&path).unwrap();
    let set_continuity = |json: &str| {
        connection
            .execute("UPDATE terminal_recipes SET continuity_json = ?1", [json])
            .unwrap();
    };
    let continuity: String = connection
        .query_row("SELECT continuity_json FROM terminal_recipes", [], |row| {
            row.get(0)
        })
        .unwrap();
    set_continuity(r#"{"state":"newer"}"#);
    lane.save(&store, &omitted).unwrap();
    let tombstoned = stored_card_row(&store, card);
    let snapshot_closed: String = connection
        .query_row("SELECT existence_json FROM cards", [], |row| row.get(0))
        .unwrap();

    // A readable payload, an explicit close, and a close with operation
    // evidence must all remain closed even if the view still offers them.
    let set_tombstone = |operation_id, reason: &str| {
        let existence = Existence::Closed {
            tombstone: Tombstone {
                operation_id,
                closed_at_unix_ms: 1,
                reason: Some(reason.into()),
            },
        };
        connection
            .execute(
                "UPDATE cards SET existence_json = ?1",
                [to_json(&existence).unwrap()],
            )
            .unwrap();
    };
    set_continuity(&continuity);
    let refusal = card_refusal(lane.save(&store, &workspace), card);
    assert!(refusal.resurrects_closed_card());
    set_continuity(r#"{"state":"newer"}"#);
    for (operation, reason) in [
        (None, "closed by user"),
        (Some(OperationId::new()), SNAPSHOT_ABSENCE_REASON),
    ] {
        set_tombstone(operation, reason);
        let refusal = card_refusal(lane.save(&store, &workspace), card);
        assert!(refusal.resurrects_closed_card());
    }
    assert_eq!(stored_card_row(&store, card), tombstoned);
    connection
        .execute("UPDATE cards SET existence_json = ?1", [snapshot_closed])
        .unwrap();

    // Simulate the first projected copy after a restart. Even eligible
    // repairs must respect a stale base, which the writer can rebase.
    drop(store);
    let store = StateStore::open(&path, boot_id).unwrap();
    let restored = store
        .load_workspace_restored(workspace.id, None)
        .unwrap()
        .unwrap();
    assert!(restored.state.cards.is_empty());
    assert!(restored.warnings.is_empty());
    let mut stale = SaveLane {
        workspace: restored.state.generation,
        cards: BTreeMap::new(),
    };
    assert!(matches!(
        stale.save(&store, &workspace),
        Err(StoreError::StaleGeneration { expected: 0, actual, .. })
            if actual == lane.cards[&card]
    ));
    assert_eq!(stored_card_row(&store, card), tombstoned);

    let repaired = lane.save(&store, &workspace).unwrap();
    assert!(repaired.refused.is_empty(), "{:?}", repaired.refused);
    assert_eq!(
        repaired.card_generations[&card],
        u64::try_from(tombstoned.0).unwrap() + 1
    );
    let settled = lane.save(&store, &workspace).unwrap();
    assert!(settled.refused.is_empty(), "{:?}", settled.refused);
    assert_eq!(settled.card_generations, repaired.card_generations);
    let restored = store
        .load_workspace_restored(workspace.id, None)
        .unwrap()
        .unwrap();
    assert!(restored.state.cards[0].existence.is_open());
    assert_eq!(restored.state.cards[0].kind, workspace.cards[0].kind);
}

#[test]
fn a_close_before_repair_settles_an_unreadable_snapshot_tombstone() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("state.sqlite3");
    let store = StateStore::open(&path, boot("chat-boot")).unwrap();
    let (mut workspace, chat) = agent_workspace(crate::agent::Provider::Claude);
    let card = workspace.cards[0].id;
    let source = *chat.terminal.clone().unwrap();
    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();
    workspace.cards[0].kind = CardKind::Chat(chat);
    lane.save(&store, &workspace).unwrap();
    Connection::open(&path)
        .unwrap()
        .execute("UPDATE cards SET content_json = 'unreadable'", [])
        .unwrap();
    let mut omitted = workspace.clone();
    omitted.cards.clear();
    omitted.focused = None;
    lane.save(&store, &omitted).unwrap();

    // This terminal cannot prove the original chat's handoff, but closing
    // the projected card still has to settle the user's close.
    let projected = CardKind::Terminal(TerminalSession {
        id: TerminalId::new(),
        ..source
    });
    workspace.cards[0].kind = projected;
    let mut closed = workspace.clone();
    let existence = Existence::Closed {
        tombstone: Tombstone {
            operation_id: Some(OperationId::new()),
            closed_at_unix_ms: 42,
            reason: Some("closed by user".into()),
        },
    };
    closed.cards[0].existence = existence.clone();
    closed.focused = None;
    let before = lane.cards[&card];
    let commit = lane.save(&store, &closed).unwrap();
    assert_eq!(commit.card_generations[&card], before + 1);
    let manifest = store
        .load_workspace_manifest(workspace.id)
        .unwrap()
        .unwrap();
    assert_eq!(manifest.cards[0].existence, existence);
    assert!(card_refusal(lane.save(&store, &workspace), card).resurrects_closed_card());
}

/// A chat card whose stored conversation does not decode holds no identity
/// to compare a copy of the card with. The copy a shared view projects
/// replaces it, rather than failing the whole window's save.
#[test]
fn a_projected_copy_replaces_an_undecodable_chat_card() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("state.sqlite3");
    let boot_id = boot("chat-boot");
    let (mut workspace, mut chat) = agent_workspace(crate::agent::Provider::Codex);
    chat.terminal = None;
    let survivor = workspace.cards[0].clone();
    let mut lost = survivor.clone();
    lost.id = CardId::new();
    lost.title = "conversation".into();
    lost.kind = CardKind::Chat(chat);
    workspace.cards.push(lost.clone());
    {
        let store = StateStore::open(&path, boot_id.clone()).unwrap();
        SaveLane::default().save(&store, &workspace).unwrap();
        store.shutdown().unwrap();
    }
    Connection::open(&path)
        .unwrap()
        .execute(
            "UPDATE cards SET content_json = '{\"from\":\"a newer build\"}'
             WHERE card_id = ?1",
            [lost.id.to_string()],
        )
        .unwrap();

    let store = StateStore::open(&path, boot_id.clone()).unwrap();
    let restored = store
        .load_workspace_restored(workspace.id, None)
        .unwrap()
        .unwrap();
    assert_eq!(restored.warnings.len(), 1, "{:?}", restored.warnings);
    assert!(
        matches!(&restored.warnings[0].problem, RestoreProblem::Unreadable(reason) if reason.contains("chat card")),
        "{:?}",
        restored.warnings
    );
    let mut lane = SaveLane {
        workspace: restored.state.generation,
        cards: restored
            .state
            .cards
            .iter()
            .map(|card| (card.id, card.generation))
            .chain(restored.unrestored.clone())
            .collect(),
    };
    let mut projected = restored.state.clone();
    projected.cards.push(lost.clone());
    let commit = lane
        .save(&store, &projected)
        .expect("an undecodable conversation must not fail the window's save");
    assert!(commit.refused.is_empty(), "{:?}", commit.refused);
    drop(store);

    let store = StateStore::open(&path, boot_id).unwrap();
    let restored = store
        .load_workspace_restored(workspace.id, None)
        .unwrap()
        .unwrap();
    assert!(restored.warnings.is_empty(), "{:?}", restored.warnings);
    let card = restored
        .state
        .cards
        .iter()
        .find(|card| card.id == lost.id)
        .expect("the replaced conversation restores");
    assert_eq!(card.kind, lost.kind);
}

/// Stores a window with a chat of each kind of unsent work beside a terminal,
/// then makes the chat's card one this build cannot decode. Returns the
/// window, that card and its readable content.
fn window_with_undecodable_chat(
    path: &std::path::Path,
) -> (WorkspaceState, CardState, rusqlite::types::Value) {
    use crate::model::{HeldFor, HeldPromptAnchor, UpdateHeldPrompt};

    let (mut workspace, mut chat) = agent_workspace(crate::agent::Provider::Codex);
    chat.terminal = None;
    let anchor = HeldPromptAnchor::new(&chat, Some("u-1".into()));
    assert!(anchor.is_some());
    let mut lost = workspace.cards[0].clone();
    lost.id = CardId::new();
    lost.title = "conversation".into();
    lost.kind = CardKind::Chat(chat);
    workspace.cards.push(lost.clone());
    let prompt = |text: &str, held_for| UpdateHeldPrompt {
        text: text.into(),
        anchor: anchor.clone(),
        held_for,
        unsent: true,
        ..Default::default()
    };
    workspace.chat_drafts.insert(lost.id, "typed since".into());
    workspace.chat_draft_attachments.insert(
        lost.id,
        vec![crate::chat::Attachment::file("/project/notes.txt")],
    );
    workspace.chat_update_held.insert(
        lost.id,
        vec![
            prompt("goes next", HeldFor::Turn),
            prompt("for the reader", HeldFor::Reader),
        ],
    );
    workspace.chat_unconfirmed.insert(
        lost.id,
        vec![crate::model::UnconfirmedMessage {
            text: "run the migration".into(),
            attachments: Vec::new(),
            mode: crate::chat::PromptMode::Send,
            sending: crate::model::MessageSending {
                key: crate::chat::DeliveryKey::new_v4(),
                service: None,
                lost: false,
            },
            distinct: false,
            earlier: Vec::new(),
        }],
    );
    workspace.chat_waiting_messages.insert(
        lost.id,
        crate::model::SavedQueue {
            messages: vec![crate::chat::QueuedMessage::new(
                "waiting".into(),
                "Run the tests next".into(),
            )],
            ..Default::default()
        },
    );
    let store = StateStore::open(path, boot("chat-boot")).unwrap();
    SaveLane::default().save(&store, &workspace).unwrap();
    store.shutdown().unwrap();
    let connection = Connection::open(path).unwrap();
    let readable = connection
        .query_row(
            "SELECT content_json FROM cards WHERE card_id = ?1",
            [lost.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    connection
        .execute(
            "UPDATE cards SET content_json = '{\"from\":\"a newer build\"}'
             WHERE card_id = ?1",
            [lost.id.to_string()],
        )
        .unwrap();
    (workspace, lost, readable)
}

/// A chat this build cannot decode is not one its reader emptied. What was
/// written in it and not sent is there for a pane that shows it again, and
/// for the build that can decode it, whatever this window saves meanwhile.
#[test]
fn an_undecodable_chat_keeps_what_was_written_and_not_sent() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("state.sqlite3");
    let (workspace, lost, readable) = window_with_undecodable_chat(&path);
    let unsent = |state: &WorkspaceState| {
        (
            state.chat_drafts.get(&lost.id).cloned(),
            state.chat_draft_attachments.get(&lost.id).cloned(),
            state.chat_update_held.get(&lost.id).cloned(),
            state.chat_unconfirmed.get(&lost.id).cloned(),
            state.chat_waiting_messages.get(&lost.id).cloned(),
        )
    };

    let store = StateStore::open(&path, boot("chat-boot")).unwrap();
    let restored = store
        .load_workspace_restored(workspace.id, None)
        .unwrap()
        .unwrap();
    assert!(restored.unrestored.contains_key(&lost.id));
    assert_eq!(unsent(&restored.state), unsent(&workspace));

    // The window saves what its own panes hold, twice.
    let mut lane = SaveLane {
        workspace: restored.state.generation,
        cards: restored
            .state
            .cards
            .iter()
            .map(|card| (card.id, card.generation))
            .chain(restored.unrestored.clone())
            .collect(),
    };
    let survivor = workspace.cards[0].id;
    let mut shown = restored.state;
    shown.chat_drafts.clear();
    shown.chat_draft_attachments.clear();
    shown.chat_update_held.clear();
    shown.chat_unconfirmed.clear();
    shown.chat_waiting_messages.clear();
    for draft in ["another pane", "another pane, later"] {
        shown.chat_drafts.insert(survivor, draft.into());
        lane.save(&store, &shown).unwrap();
    }
    store.shutdown().unwrap();
    drop(store);

    Connection::open(&path)
        .unwrap()
        .execute(
            "UPDATE cards SET content_json = ?2 WHERE card_id = ?1",
            params![lost.id.to_string(), readable],
        )
        .unwrap();
    let store = StateStore::open(&path, boot("chat-boot")).unwrap();
    let restored = store
        .load_workspace_restored(workspace.id, None)
        .unwrap()
        .unwrap();
    assert!(restored.warnings.is_empty(), "{:?}", restored.warnings);
    assert_eq!(unsent(&restored.state), unsent(&workspace));
    assert_eq!(
        restored.state.chat_drafts[&survivor], "another pane, later",
        "the window's own panes are saved as they are"
    );
}

/// Once a pane shows the chat again, what the window holds for it is all
/// there is: a message sent from there must not come back from storage.
#[test]
fn a_chat_shown_again_keeps_only_what_its_pane_holds() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("state.sqlite3");
    let (workspace, lost, _) = window_with_undecodable_chat(&path);
    let store = StateStore::open(&path, boot("chat-boot")).unwrap();
    let restored = store
        .load_workspace_restored(workspace.id, None)
        .unwrap()
        .unwrap();
    let mut lane = SaveLane {
        workspace: restored.state.generation,
        cards: restored
            .state
            .cards
            .iter()
            .map(|card| (card.id, card.generation))
            .chain(restored.unrestored.clone())
            .collect(),
    };
    let mut projected = restored.state;
    projected.cards.push(lost.clone());
    projected.chat_update_held.remove(&lost.id);
    projected.chat_unconfirmed.remove(&lost.id);
    projected.chat_waiting_messages.remove(&lost.id);
    projected.chat_drafts.insert(lost.id, "typed again".into());
    let commit = lane.save(&store, &projected).unwrap();
    assert!(commit.refused.is_empty(), "{:?}", commit.refused);

    let saved = store.load_workspace(workspace.id, None).unwrap().unwrap();
    assert_eq!(saved.chat_drafts[&lost.id], "typed again");
    assert!(!saved.chat_update_held.contains_key(&lost.id));
    assert!(!saved.chat_unconfirmed.contains_key(&lost.id));
    assert!(!saved.chat_waiting_messages.contains_key(&lost.id));
}

#[test]
fn an_unreadable_chat_handoff_requires_the_exact_source_and_preserves_transcript_offsets() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("state.sqlite3");
    let (mut workspace, chat) = agent_workspace(crate::agent::Provider::Claude);
    let store = StateStore::open(&path, boot("chat-boot")).unwrap();
    let card = workspace.cards[0].id;
    let source = *chat.terminal.clone().unwrap();
    let mut alias = workspace_with_terminal(&boot("chat-boot")).cards[0].clone();
    let CardKind::Terminal(alias_terminal) = &alias.kind else {
        unreachable!()
    };
    let terminal_to_adopt = alias_terminal.id;
    workspace.cards.push(alias.clone());
    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();
    workspace.cards[0].kind = CardKind::Chat(chat.clone());
    lane.save(&store, &workspace).unwrap();
    store
        .save_transcript_metadata(
            source.id,
            &TranscriptMetadata {
                path: source.transcript_path.clone().unwrap(),
                byte_len: 400,
                durable_offset: 300,
                updated_at_unix_ms: 1,
                location: None,
            },
            0,
        )
        .unwrap();

    let mut unreadable = serde_json::to_value(&chat).unwrap();
    unreadable["native_continuity"] = serde_json::json!("NewerContinuity");
    let connection = Connection::open(&path).unwrap();
    let set_chat = |content: &Value| {
        connection
            .execute(
                "UPDATE cards SET content_json = ?1 WHERE card_id = ?2",
                params![content.to_string(), card.to_string()],
            )
            .unwrap();
    };
    set_chat(&unreadable);
    let restored = store
        .load_workspace_restored(workspace.id, None)
        .unwrap()
        .unwrap();
    assert_eq!(restored.unrestored[&card], lane.cards[&card]);

    let launch = chat.launch.terminal_recipe().unwrap();
    let terminal = TerminalSession {
        id: TerminalId::new(),
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe: launch.clone(),
            last_exit: None,
        },
        launch,
        ..source.clone()
    };
    workspace.cards[0].kind = CardKind::Terminal(terminal.clone());
    let original = stored_card_row(&store, card);
    let mut wrong_source = unreadable.clone();
    wrong_source["terminal"]["id"] = serde_json::json!(TerminalId::new());
    set_chat(&wrong_source);
    assert!(
        card_refusal(lane.save(&store, &workspace), card)
            .to_string()
            .contains("cannot replace stable terminal_id")
    );
    set_chat(&unreadable);
    let mut unrelated = terminal.clone();
    unrelated.launch.arguments.push("unrelated".into());
    workspace.cards[0].kind = CardKind::Terminal(unrelated);
    assert!(
        card_refusal(lane.save(&store, &workspace), card)
            .to_string()
            .contains("cannot replace stable terminal_id")
    );
    assert_eq!(stored_card_row(&store, card), original);
    assert!(
        store
            .load_transcript_metadata(terminal.id)
            .unwrap()
            .is_none()
    );

    let mut canonical = alias.clone();
    canonical.id = CardId::new();
    alias.existence = Existence::Closed {
        tombstone: Tombstone {
            operation_id: None,
            closed_at_unix_ms: 42,
            reason: Some("adopted by canonical pane".into()),
        },
    };
    let adoption = TerminalPaneAdoption {
        alias: alias.id,
        canonical: canonical.id,
        terminal: terminal_to_adopt,
    };
    workspace.cards[1] = alias;
    workspace.cards.push(canonical);
    let base = SnapshotBase {
        workspace: lane.workspace,
        cards: &lane.cards,
    };
    // The unrelated adoption lands around the refused pane, which keeps
    // the conversation storage holds for it.
    let commit = store.save_workspace_with_terminal_adoptions(&workspace, base, &[adoption]);
    assert!(
        card_refusal(commit, card)
            .to_string()
            .contains("cannot replace stable terminal_id")
    );
    assert_eq!(stored_card_row(&store, card), original);
    assert!(
        !store
            .load_card(adoption.alias, None)
            .unwrap()
            .unwrap()
            .existence
            .is_open()
    );
    assert!(
        store
            .load_card(adoption.canonical, None)
            .unwrap()
            .unwrap()
            .existence
            .is_open()
    );

    workspace.cards[0].kind = CardKind::Terminal(terminal.clone());
    let stored = store.stored_generations(workspace.id).unwrap();
    let base = SnapshotBase {
        workspace: stored.workspace,
        cards: &stored.cards,
    };
    let commit = store
        .save_workspace_with_terminal_adoptions(&workspace, base, &[adoption])
        .unwrap();
    assert!(commit.refused.is_empty(), "{:?}", commit.refused);
    assert!(store.load_transcript_metadata(source.id).unwrap().is_none());
    let (generation, metadata) = store
        .load_transcript_metadata(terminal.id)
        .unwrap()
        .unwrap();
    assert_eq!(generation, 1);
    assert_eq!(metadata.byte_len, 400);
    assert_eq!(metadata.durable_offset, 300);
    assert_eq!(Some(metadata.path), terminal.transcript_path);
    assert_eq!(
        store.load_card(card, None).unwrap().unwrap().kind,
        CardKind::Terminal(terminal)
    );
}

#[test]
fn a_retained_handoff_recovers_unreadable_chat_evidence_after_restart() {
    for (legacy_absence, destroyed) in [(false, true), (true, true), (false, false)] {
        let directory = tempdir().unwrap();
        let path = directory.path().join("state.sqlite3");
        let boot_id = boot("chat-boot");
        let (mut workspace, chat) = agent_workspace(crate::agent::Provider::Claude);
        let card = workspace.cards[0].id;
        let source = *chat.terminal.clone().unwrap();
        let unrelated = workspace_with_terminal(&boot_id).cards[0].clone();
        let CardKind::Terminal(other) = &unrelated.kind else {
            unreachable!()
        };
        workspace.cards.push(unrelated.clone());

        let metadata = TranscriptMetadata {
            path: source.transcript_path.clone().unwrap(),
            byte_len: 400,
            durable_offset: 300,
            updated_at_unix_ms: 1,
            location: None,
        };
        {
            let store = StateStore::open(&path, boot_id.clone()).unwrap();
            let mut lane = SaveLane::default();
            lane.save(&store, &workspace).unwrap();
            workspace.cards[0].kind = CardKind::Chat(chat.clone());
            lane.save(&store, &workspace).unwrap();
            store
                .save_transcript_metadata(source.id, &metadata, 0)
                .unwrap();
            store.shutdown().unwrap();
        }
        let content = if destroyed {
            "destroyed".into()
        } else {
            // Restore also omits decodable rows whose native custody is invalid.
            let mut damaged = chat.clone();
            damaged.native_continuity =
                crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
            damaged.launch.session_id = None;
            assert!(!damaged.has_valid_native_continuity());
            to_json(&damaged).unwrap()
        };
        let connection = Connection::open(&path).unwrap();
        connection
            .execute(
                "UPDATE cards SET content_json = ?1 WHERE card_id = ?2",
                params![content, card.to_string()],
            )
            .unwrap();
        if legacy_absence {
            let absence = Existence::Closed {
                tombstone: Tombstone {
                    operation_id: None,
                    closed_at_unix_ms: 2,
                    reason: Some(SNAPSHOT_ABSENCE_REASON.into()),
                },
            };
            connection
                .execute(
                    "UPDATE cards SET existence_json = ?1 WHERE card_id = ?2",
                    params![to_json(&absence).unwrap(), card.to_string()],
                )
                .unwrap();
        }

        let store = StateStore::open(&path, boot_id.clone()).unwrap();
        let restored = store
            .load_workspace_restored(workspace.id, None)
            .unwrap()
            .unwrap();
        assert!(restored.unrestored.contains_key(&card));
        let base = store.stored_generations(workspace.id).unwrap();
        let snapshot_base = SnapshotBase {
            workspace: base.workspace,
            cards: &base.cards,
        };
        let recipe = chat.launch.terminal_recipe().unwrap();
        let terminal = TerminalSession {
            id: TerminalId::new(),
            launch: recipe.clone(),
            continuity: TerminalContinuity::RelaunchAvailable {
                recipe,
                last_exit: None,
            },
            ..source.clone()
        };
        workspace.cards[0].kind = CardKind::Terminal(terminal.clone());
        let original = stored_card_row(&store, card);
        let verify = |pane: CardId, from: TerminalId, replacement: &TerminalSession| {
            pane == card && from == source.id && replacement == &terminal
        };

        // A failed or unrelated receipt must not move the recipe or transcript.
        assert!(matches!(
            card_refusal(
                store.save_workspace_resolving_handoffs(
                    &workspace,
                    snapshot_base,
                    &[],
                    &[],
                    |_, _, _| false,
                ),
                card
            ),
            StoreError::InvalidState(_)
        ));
        let base = store.stored_generations(workspace.id).unwrap();
        let snapshot_base = SnapshotBase {
            workspace: base.workspace,
            cards: &base.cards,
        };
        workspace.cards[0].kind = CardKind::Terminal(TerminalSession {
            id: other.id,
            ..terminal.clone()
        });
        assert!(matches!(
            card_refusal(
                store.save_workspace_resolving_handoffs(
                    &workspace,
                    snapshot_base,
                    &[],
                    &[],
                    |_, _, _| true,
                ),
                card
            ),
            StoreError::InvalidState(_)
        ));
        assert_eq!(stored_card_row(&store, card), original);
        assert_eq!(
            store.load_transcript_metadata(source.id).unwrap(),
            Some((1, metadata.clone()))
        );
        workspace.cards[0].kind = CardKind::Terminal(terminal.clone());

        let mut canonical = unrelated.clone();
        canonical.id = CardId::new();
        workspace.cards[1].existence = Existence::Closed {
            tombstone: Tombstone {
                operation_id: None,
                closed_at_unix_ms: 42,
                reason: Some("adopted by canonical pane".into()),
            },
        };
        workspace.cards.push(canonical.clone());
        let base = store.stored_generations(workspace.id).unwrap();
        let snapshot_base = SnapshotBase {
            workspace: base.workspace,
            cards: &base.cards,
        };
        let adoption = TerminalPaneAdoption {
            alias: unrelated.id,
            canonical: canonical.id,
            terminal: other.id,
        };
        // An unverified handoff keeps its pane as storage holds it while
        // the unrelated adoption lands around it.
        assert!(matches!(
            card_refusal(
                store.save_workspace_resolving_handoffs(
                    &workspace,
                    snapshot_base,
                    &[adoption],
                    &[],
                    |_, _, _| false,
                ),
                card
            ),
            StoreError::InvalidState(_)
        ));
        assert_eq!(stored_card_row(&store, card), original);
        assert_eq!(
            store.load_transcript_metadata(source.id).unwrap(),
            Some((1, metadata.clone()))
        );
        assert!(
            store
                .load_card(canonical.id, None)
                .unwrap()
                .unwrap()
                .existence
                .is_open()
        );
        let base = store.stored_generations(workspace.id).unwrap();
        let snapshot_base = SnapshotBase {
            workspace: base.workspace,
            cards: &base.cards,
        };

        // A fresh, exact daemon receipt still cannot move a different transcript.
        let set_path = |path: &Path| {
            connection
                .execute(
                    "UPDATE transcript_metadata SET path_json = ?1 WHERE terminal_id = ?2",
                    params![to_json(&path).unwrap(), source.id.to_string()],
                )
                .unwrap();
        };
        set_path(Path::new("/unrelated/transcript"));
        assert!(matches!(
            card_refusal(
                store.save_workspace_resolving_handoffs(
                    &workspace,
                    snapshot_base,
                    &[adoption],
                    &[],
                    verify,
                ),
                card
            ),
            StoreError::InvalidState(_)
        ));
        assert_eq!(stored_card_row(&store, card), original);
        assert!(
            store
                .load_transcript_metadata(terminal.id)
                .unwrap()
                .is_none()
        );
        set_path(&metadata.path);
        let base = store.stored_generations(workspace.id).unwrap();
        let snapshot_base = SnapshotBase {
            workspace: base.workspace,
            cards: &base.cards,
        };

        let commit = store
            .save_workspace_resolving_handoffs(&workspace, snapshot_base, &[adoption], &[], verify)
            .unwrap();
        assert!(commit.refused.is_empty());
        store.shutdown().unwrap();

        let store = StateStore::open(&path, boot_id).unwrap();
        assert!(store.load_transcript_metadata(source.id).unwrap().is_none());
        let (generation, moved) = store
            .load_transcript_metadata(terminal.id)
            .unwrap()
            .unwrap();
        assert_eq!(generation, 1);
        assert_eq!(moved.path, metadata.path);
        assert_eq!(moved.byte_len, metadata.byte_len);
        assert_eq!(moved.durable_offset, metadata.durable_offset);
        assert_eq!(
            store.load_card(card, None).unwrap().unwrap().kind,
            CardKind::Terminal(terminal)
        );
        assert!(
            store
                .load_card(canonical.id, None)
                .unwrap()
                .unwrap()
                .existence
                .is_open()
        );
    }
}

/// What a conversation offered over an unreadable terminal row is checked
/// against stays checked: only the comparison with the stored recipe,
/// which cannot be read, is skipped.
#[test]
fn a_chat_over_an_unreadable_terminal_row_must_still_resume_its_source() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("state.sqlite3");
    let boot_id = boot("chat-boot");
    let (mut workspace, mut chat) = agent_workspace(crate::agent::Provider::Codex);
    let lost = workspace.cards[0].id;
    let CardKind::Terminal(source) = &workspace.cards[0].kind else {
        unreachable!()
    };
    let terminal = source.id;
    {
        let store = StateStore::open(&path, boot_id.clone()).unwrap();
        SaveLane::default().save(&store, &workspace).unwrap();
        store.shutdown().unwrap();
    }
    Connection::open(&path)
        .unwrap()
        .execute(
            "UPDATE terminal_recipes SET recipe_json = '{\"program\":7}'
             WHERE terminal_id = ?1",
            [terminal.to_string()],
        )
        .unwrap();

    let store = StateStore::open(&path, boot_id).unwrap();
    let restored = store
        .load_workspace_restored(workspace.id, None)
        .unwrap()
        .unwrap();
    assert_eq!(restored.warnings.len(), 1, "{:?}", restored.warnings);
    let mut lane = SaveLane {
        workspace: restored.state.generation,
        cards: restored.unrestored.clone(),
    };
    // A conversation that names no conversation to resume cannot be the
    // terminal's.
    chat.launch.session_id = None;
    workspace.generation = restored.state.generation;
    workspace.cards[0].kind = CardKind::Chat(chat);
    let refusal = card_refusal(lane.save(&store, &workspace), lost);
    assert!(
        refusal
            .to_string()
            .contains("invalid chat/terminal conversion"),
        "{refusal}"
    );
}

/// `agy --resume <id>` and `agy -r <id>` are `agy --conversation <id>`
/// under the names Antigravity documents for it. A terminal running one
/// hands its conversation to a native chat exactly as one running
/// `--conversation` does. Read as an unknown option, the alias named no
/// conversation, and the chat the pane switched to was one storage refuses
/// for every snapshot that holds it.
#[test]
fn an_antigravity_terminal_resumed_by_an_alias_hands_its_conversation_to_chat() {
    for selector in ["--conversation", "--resume", "-r"] {
        let directory = tempdir().unwrap();
        let path = directory.path().join("state.sqlite3");
        let boot_id = boot("chat-boot");
        let mut workspace = workspace_with_terminal(&boot_id);
        let card = workspace.cards[0].id;
        let id = "8366ac47-03b0-4534-a0c6-bf94ed680926";
        let CardKind::Terminal(source) = &mut workspace.cards[0].kind else {
            unreachable!()
        };
        source.launch.program = "agy".into();
        source.launch.arguments = vec![selector.into(), id.into()];
        source.resume_hint = crate::model::agent_recovery::hint_from_launch(&source.launch);
        let source = source.clone();
        let store = StateStore::open(&path, boot_id).unwrap();
        let mut lane = SaveLane::default();
        lane.save(&store, &workspace).unwrap();

        let recipe = source
            .agent_resume_recipe()
            .unwrap_or_else(|| panic!("`agy {selector} <id>` resumes its conversation"));
        assert_eq!(recipe.arguments, ["--conversation", id], "{selector}");
        let chat = crate::chat::Session {
            native_continuity: Default::default(),
            owned_codex_listener: None,
            id: source.id,
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Antigravity,
                recipe,
                session_id: Some(id.into()),
                draft_model: None,
            },
            proof: None,
            terminal: Some(Box::new(source)),
        };
        let mut converted = workspace.clone();
        converted.cards[0].kind = CardKind::Chat(chat.clone());
        let commit = lane.save(&store, &converted).unwrap();
        assert!(commit.refused.is_empty(), "{selector}: {commit:?}");
        assert_eq!(
            store.load_card(card, None).unwrap().unwrap().kind,
            CardKind::Chat(chat),
            "{selector}"
        );
    }
}

/// The user closed the card already, so nothing they can see or act on is
/// missing: a closed card that does not decode is logged, not reported,
/// and its tombstone is left alone.
#[test]
fn an_undecodable_closed_card_is_not_reported() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("state.sqlite3");
    let boot_id = boot("boot-a");
    let mut workspace = workspace_with_terminal(&boot_id);
    let mut closed = workspace.cards[0].clone();
    closed.id = CardId::new();
    closed.existence = Existence::Closed {
        tombstone: Tombstone {
            operation_id: None,
            closed_at_unix_ms: 1,
            reason: None,
        },
    };
    let CardKind::Terminal(session) = &mut closed.kind else {
        unreachable!()
    };
    session.id = TerminalId::new();
    let closed_terminal = session.id;
    workspace.cards.push(closed.clone());
    {
        let store = StateStore::open(&path, boot_id.clone()).unwrap();
        SaveLane::default().save(&store, &workspace).unwrap();
        store.shutdown().unwrap();
    }
    Connection::open(&path)
        .unwrap()
        .execute(
            "UPDATE terminal_recipes SET continuity_json = '{\"state\":\"newer\"}'
             WHERE terminal_id = ?1",
            [closed_terminal.to_string()],
        )
        .unwrap();

    let store = StateStore::open(&path, boot_id).unwrap();
    let restored = store
        .load_workspace_restored(workspace.id, None)
        .unwrap()
        .unwrap();
    assert!(restored.warnings.is_empty(), "{:?}", restored.warnings);
    assert!(restored.unrestored.is_empty(), "{:?}", restored.unrestored);
    assert!(!restored.state.cards.iter().any(|card| card.id == closed.id));
    let before = stored_card_row(&store, closed.id);
    let mut lane = SaveLane {
        workspace: restored.state.generation,
        cards: restored
            .state
            .cards
            .iter()
            .map(|card| (card.id, card.generation))
            .collect(),
    };
    lane.save(&store, &restored.state).unwrap();
    assert_eq!(stored_card_row(&store, closed.id), before);
}

#[test]
fn a_clean_shutdown_leaves_no_write_ahead_log() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("state.sqlite3");
    let boot_id = boot("boot-a");
    let store = StateStore::open(&path, boot_id.clone()).unwrap();
    SaveLane::default()
        .save(&store, &workspace_with_terminal(&boot_id))
        .unwrap();
    let wal = sqlite_sidecar_path(&path, "-wal");
    assert!(
        fs::metadata(&wal).unwrap().len() > 0,
        "the commit must be in the WAL before it is checkpointed"
    );

    store.shutdown().unwrap();

    assert_eq!(
        fs::metadata(&wal)
            .map(|metadata| metadata.len())
            .unwrap_or(0),
        0,
        "a clean shutdown must fold the WAL back into the database"
    );
}

fn transcript_directory() -> (tempfile::TempDir, PathBuf) {
    let root = tempdir().unwrap();
    let directory = root.path().join("transcripts");
    fs::create_dir(&directory).unwrap();
    (root, directory)
}

fn prune_directory(
    directory: &Path,
    owners: TranscriptOwners,
    retention: TranscriptRetention,
) -> TranscriptPruneReport {
    TranscriptListing::scan(directory)
        .unwrap()
        .prune(&owners, retention)
}

fn saved_by_every_window(ids: impl IntoIterator<Item = String>) -> TranscriptOwners {
    TranscriptOwners {
        saved: ids.into_iter().collect(),
        every_window_read: true,
        ..TranscriptOwners::default()
    }
}

#[test]
fn pruning_reclaims_orphans_and_oversized_files_and_never_follows_a_symlink() {
    let (root, directory) = transcript_directory();
    let live = TerminalId::new().to_string();
    let oversized = TerminalId::new().to_string();
    let orphan = TerminalId::new().to_string();
    let disguised = TerminalId::new().to_string();
    fs::write(directory.join(format!("{live}.log")), b"kept").unwrap();
    fs::write(directory.join(format!("{oversized}.log")), vec![b'x'; 4096]).unwrap();
    fs::write(directory.join(format!("{orphan}.log")), b"gone").unwrap();
    let victim = root.path().join("victim");
    fs::write(&victim, b"unchanged").unwrap();
    symlink(&victim, directory.join(format!("{disguised}.log"))).unwrap();

    let report = prune_directory(
        &directory,
        saved_by_every_window([live.clone(), oversized.clone()]),
        TranscriptRetention {
            max_file_bytes: 1024,
            max_total_bytes: 1 << 20,
        },
    );

    assert_eq!(report.removed_orphaned, 1);
    assert_eq!(report.removed_oversized, 1);
    assert_eq!(report.refused, 1);
    assert_eq!(report.retained, 1);
    assert!(directory.join(format!("{live}.log")).is_file());
    assert!(!directory.join(format!("{orphan}.log")).exists());
    assert!(!directory.join(format!("{oversized}.log")).exists());
    assert_eq!(
        fs::read(&victim).unwrap(),
        b"unchanged",
        "a symlinked entry must never be followed"
    );
    assert!(
        fs::symlink_metadata(directory.join(format!("{disguised}.log"))).is_ok(),
        "a refused entry is left exactly as it was"
    );
}

#[test]
fn pruning_keeps_unclaimed_transcripts_when_ownership_is_unproven() {
    let (_root, directory) = transcript_directory();
    let unclaimed = TerminalId::new().to_string();
    fs::write(
        directory.join(format!("{unclaimed}.log")),
        b"another window's",
    )
    .unwrap();

    let report = prune_directory(
        &directory,
        TranscriptOwners::default(),
        TranscriptRetention::default(),
    );

    assert_eq!(report.removed_orphaned, 0);
    assert_eq!(report.retained, 1);
    assert!(directory.join(format!("{unclaimed}.log")).is_file());
}

#[test]
fn pruning_enforces_the_directory_budget_oldest_first() {
    let (_root, directory) = transcript_directory();
    let older = TerminalId::new().to_string();
    let newer = TerminalId::new().to_string();
    for (id, age) in [(&older, 1_000_u64), (&newer, 2_000)] {
        let path = directory.join(format!("{id}.log"));
        fs::write(&path, vec![b'y'; 512]).unwrap();
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(age))
            .unwrap();
    }

    let report = prune_directory(
        &directory,
        saved_by_every_window([older.clone(), newer.clone()]),
        TranscriptRetention {
            max_file_bytes: 1024,
            max_total_bytes: 512,
        },
    );

    assert_eq!(report.removed_for_budget, 1);
    assert_eq!(report.retained, 1);
    assert_eq!(report.retained_bytes, 512);
    assert!(!directory.join(format!("{older}.log")).exists());
    assert!(directory.join(format!("{newer}.log")).is_file());
}

/// v0.2.4 parses a full TerminalSession for each archived claim.
/// Exercise that contract against the database the replacement wrote.
fn older_transcript_claims(database: &Path) -> TranscriptClaims {
    let connection =
        Connection::open_with_flags(database, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let mut statement = connection
        .prepare(
            "SELECT 'recipe', terminal_id, NULL FROM terminal_recipes
             UNION ALL
             SELECT 'metadata', terminal_id, path_json FROM transcript_metadata
             UNION ALL
             SELECT kind_tag, card_id, content_json FROM cards
             WHERE kind_tag = 'chat' OR (kind_tag = 'terminal' AND content_json IS NOT NULL)",
        )
        .unwrap();
    let mut rows = statement.query([]).unwrap();
    let mut names = HashSet::new();
    while let Some(row) = rows.next().unwrap() {
        let kind: String = row.get(0).unwrap();
        let path = if kind == "terminal" {
            let content: String = row.get(2).unwrap();
            let archived: TerminalSession = serde_json::from_str(&content).unwrap();
            names.insert(archived.id.to_string());
            archived.transcript_path
        } else {
            claim_transcript_row(&mut names, &kind, row).unwrap()
        };
        if let Some(name) = path.as_deref().and_then(transcript_name) {
            names.insert(name.to_owned());
        }
    }
    TranscriptClaims {
        names,
        complete: true,
        has_legacy_prior_output: false,
    }
}

#[test]
fn repeated_terminal_relaunch_keeps_saved_output_in_older_builds() {
    let (root, directory) = transcript_directory();
    let database = root.path().join("state.sqlite3");
    let boot_id = boot("boot-a");
    let store = StateStore::open(&database, boot_id.clone()).unwrap();
    let mut workspace = workspace_with_terminal(&boot_id);
    let card = &mut workspace.cards[0];
    let card_id = card.id;
    let CardKind::Terminal(original) = &mut card.kind else {
        panic!("expected terminal card");
    };
    let original_output = directory.join(format!("{}.log", original.id));
    let resumed_output = directory.join(format!("{}.log", TerminalId::new()));
    let current_output = directory.join(format!("{}.log", TerminalId::new()));
    let intermediate_id = TerminalId::new();
    let intermediate_output = directory.join(format!("{intermediate_id}.log"));
    let intermediate_alias = directory.join("inherited.log");
    let orphan = directory.join(format!("{}.log", TerminalId::new()));
    for (path, bytes) in [
        (&original_output, "before the first retry"),
        (&resumed_output, "before the second retry"),
        (&current_output, "after the second retry"),
        (&intermediate_output, "output before the first snapshot"),
        (&intermediate_alias, "inherited output"),
        (&orphan, "unclaimed output"),
    ] {
        fs::write(path, bytes).unwrap();
    }
    original.transcript_path = None;
    let mut terminal = original.clone();
    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();

    for path in [&resumed_output, &current_output] {
        let mut replacement = terminal.clone();
        replacement.id = TerminalId::new();
        replacement.predecessor = Some(terminal.id);
        replacement.recovery_origin = Some(terminal.recovery_origin.unwrap_or(terminal.id));
        replacement.transcript_path = Some(path.clone());
        replacement.continuity = TerminalContinuity::RelaunchAvailable {
            recipe: replacement.launch.clone(),
            last_exit: None,
        };
        store
            .replace_terminal_identity_with_prior_output(
                card_id,
                terminal.id,
                &replacement,
                &[PriorTerminalTranscript {
                    terminal_id: intermediate_id,
                    path: Some(intermediate_alias.clone()),
                }],
            )
            .unwrap();
        terminal = replacement;
    }
    let saved = store.load_workspace(workspace.id, None).unwrap().unwrap();
    assert_eq!(saved.cards.len(), 1);
    assert_eq!(store.list_workspaces().unwrap().len(), 1);
    let archived_count: u32 = store
        .lock_inner()
        .unwrap()
        .connection
        .query_row(
            "SELECT count(*) FROM cards WHERE workspace_id = ?1
               AND json_extract(content_json, '$.origin_card_id') = ?2",
            params![TRANSCRIPT_ARCHIVE_WORKSPACE, card_id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(archived_count, 3);
    lane.save(&store, &saved).unwrap();
    store.shutdown().unwrap();
    drop(store);

    assert_eq!(
        read_navigable_session_ids(&database).unwrap(),
        [terminal.id]
    );
    assert_eq!(read_open_migration_sessions(&database).unwrap().len(), 1);
    let claims = older_transcript_claims(&database);
    assert_eq!(read_claimed_transcript_names(&database).unwrap(), claims);
    let mut owners = saved_by_every_window([]);
    owners.add_window(claims);
    let report = prune_directory(&directory, owners, TranscriptRetention::default());
    assert_eq!(report.removed_orphaned, 1);
    assert!(!orphan.exists());
    assert_eq!(
        fs::read_to_string(original_output).unwrap(),
        "before the first retry"
    );
    assert_eq!(
        fs::read_to_string(resumed_output).unwrap(),
        "before the second retry"
    );
    assert_eq!(
        fs::read_to_string(current_output).unwrap(),
        "after the second retry"
    );
    assert_eq!(
        fs::read_to_string(intermediate_output).unwrap(),
        "output before the first snapshot"
    );
    assert_eq!(
        fs::read_to_string(intermediate_alias).unwrap(),
        "inherited output"
    );
}

#[test]
fn prior_terminal_output_backfill_covers_unopened_windows_and_respects_retention() {
    for peer_window in [false, true] {
        let (root, directory) = transcript_directory();
        let database = root.path().join("state.sqlite3");
        let boot_id = boot("boot-a");
        let terminal_id = TerminalId::new();
        let default = directory.join(format!("{terminal_id}.log"));
        let budget = directory.join("budget.log");
        let oversized = directory.join("oversized.log");
        fs::write(&default, b"saved").unwrap();
        fs::write(&budget, b"older").unwrap();
        fs::write(&oversized, b"over the cap").unwrap();
        File::options()
            .write(true)
            .open(&budget)
            .unwrap()
            .set_modified(UNIX_EPOCH)
            .unwrap();
        let key = format!(
            "{PRIOR_TERMINAL_OUTPUT_PREFIX}{}:{terminal_id}",
            CardId::new()
        );
        {
            let store = StateStore::open(&database, boot_id.clone()).unwrap();
            let mut inner = store.lock_inner().unwrap();
            let transaction = inner.connection.transaction().unwrap();
            let prior = serde_json::json!({
                "terminal_id": terminal_id,
                "paths": [&budget, &oversized],
            });
            set_metadata(&transaction, &key, &prior.to_string()).unwrap();
            transaction.commit().unwrap();
        }
        assert!(older_transcript_claims(&database).names.is_empty());
        let before = read_claimed_transcript_names(&database).unwrap();
        assert!(before.complete && before.has_legacy_prior_output);
        if peer_window {
            assert_eq!(
                read_claimed_transcript_names_for_pruning(&database).unwrap(),
                before,
            );
        } else {
            let reopened = StateStore::open(&database, boot_id).unwrap();
            assert!(reopened.list_workspaces().unwrap().is_empty());
        }

        let claims = older_transcript_claims(&database);
        assert_eq!(claims.names, before.names);
        assert_eq!(claims, read_claimed_transcript_names(&database).unwrap());
        let mut owners = saved_by_every_window([]);
        owners.add_window(claims);
        let report = prune_directory(
            &directory,
            owners,
            TranscriptRetention {
                max_total_bytes: 5,
                max_file_bytes: 5,
            },
        );
        assert_eq!(report.removed_orphaned, 0);
        assert_eq!(report.removed_oversized, 1);
        assert_eq!(report.removed_for_budget, 1);
        assert!(!budget.exists());
        assert!(!oversized.exists());
        assert_eq!(fs::read(&default).unwrap(), b"saved");
    }
}

#[test]
fn compact_terminal_claims_are_repaired_in_owned_and_peer_stores() {
    for peer_window in [false, true] {
        let (root, directory) = transcript_directory();
        let database = root.path().join("state.sqlite3");
        let boot_id = boot("boot-a");
        let terminal_id = TerminalId::new();
        let path = directory.join("prior-output.log");
        let corrupt_card = CardId::new().to_string();
        let corrupt_payload = r#"{"id":"not-a-terminal-id","transcript_path":null}"#;
        {
            let store = StateStore::open(&database, boot_id.clone()).unwrap();
            let mut inner = store.lock_inner().unwrap();
            let transaction = inner.connection.transaction().unwrap();
            save_prior_terminal_output(&transaction, None, terminal_id, Some(&path)).unwrap();
            transaction
                .execute(
                    "UPDATE cards SET card_id = CAST(x'ff' AS TEXT),
                        content_json = json_remove(content_json, '$.launch', '$.continuity')
                     WHERE workspace_id = ?1",
                    [TRANSCRIPT_ARCHIVE_WORKSPACE],
                )
                .unwrap();
            transaction
                .execute(
                    "INSERT INTO cards
                        (card_id, workspace_id, ordinal, generation, title, width_fraction,
                         existence_json, kind_tag, content_json, updated_at_unix_ms)
                     SELECT ?2, workspace_id, 1, generation, title, width_fraction,
                            existence_json, kind_tag, ?3, updated_at_unix_ms
                     FROM cards WHERE workspace_id = ?1",
                    params![TRANSCRIPT_ARCHIVE_WORKSPACE, corrupt_card, corrupt_payload],
                )
                .unwrap();
            transaction.commit().unwrap();
        }

        let compact = read_claimed_transcript_names(&database).unwrap();
        assert!(!compact.complete && compact.has_legacy_prior_output);
        if peer_window {
            assert_eq!(
                read_claimed_transcript_names_for_pruning(&database).unwrap(),
                compact,
            );
        } else {
            StateStore::open(&database, boot_id).unwrap();
        }
        let repaired = read_claimed_transcript_names(&database).unwrap();
        assert_eq!(repaired.names, compact.names);
        assert!(!repaired.complete && !repaired.has_legacy_prior_output);
        let connection = Connection::open(&database).unwrap();
        let saved_corrupt: String = connection
            .query_row(
                "SELECT content_json FROM cards WHERE card_id = ?1",
                [&corrupt_card],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(saved_corrupt, corrupt_payload);
        connection
            .execute("DELETE FROM cards WHERE card_id = ?1", [&corrupt_card])
            .unwrap();
        assert_eq!(older_transcript_claims(&database).names, repaired.names);
    }
}

#[test]
fn a_stored_terminal_keeps_its_transcript() {
    let (_root, directory) = transcript_directory();
    let store_directory = tempdir().unwrap();
    let boot_id = boot("boot-a");
    let store = StateStore::open(
        store_directory.path().join("state.sqlite3"),
        boot_id.clone(),
    )
    .unwrap();
    let workspace = workspace_with_terminal(&boot_id);
    let CardKind::Terminal(session) = &workspace.cards[0].kind else {
        unreachable!("the fixture card is a terminal")
    };
    let live = session.id.to_string();
    SaveLane::default().save(&store, &workspace).unwrap();
    let orphan = TerminalId::new().to_string();
    fs::write(directory.join(format!("{live}.log")), b"live").unwrap();
    fs::write(directory.join(format!("{orphan}.log")), b"orphan").unwrap();

    let report = store
        .prune_transcripts(
            TranscriptListing::scan(&directory).unwrap(),
            saved_by_every_window([]),
            TranscriptRetention::default(),
        )
        .unwrap();

    assert_eq!(report.removed_orphaned, 1);
    assert_eq!(report.retained, 1);
    assert!(directory.join(format!("{live}.log")).is_file());
    assert!(!directory.join(format!("{orphan}.log")).exists());
}

/// A terminal returned from a conversation keeps appending to the
/// transcript of the terminal the conversation started from, and the
/// conversation carries that path meanwhile. Both claim the file by name.
#[test]
fn stored_terminals_and_conversations_claim_the_transcripts_they_inherited() {
    let store_directory = tempdir().unwrap();
    let store = StateStore::open(
        store_directory.path().join("state.sqlite3"),
        boot("chat-boot"),
    )
    .unwrap();
    let (mut workspace, mut conversation) = agent_workspace(crate::agent::Provider::Claude);
    let returned_from = TerminalId::new();
    let CardKind::Terminal(terminal) = &mut workspace.cards[0].kind else {
        unreachable!("the fixture card is a terminal")
    };
    terminal.transcript_path = Some(PathBuf::from(format!("/transcripts/{returned_from}.log")));
    let carried = TerminalId::new();
    conversation.id = TerminalId::new();
    let source = conversation.terminal.as_mut().unwrap();
    source.id = conversation.id;
    source.transcript_path = Some(PathBuf::from(format!("/transcripts/{carried}.log")));
    conversation.launch.recipe = source.launch.clone();
    let mut chat_card = workspace.cards[0].clone();
    chat_card.id = CardId::new();
    chat_card.kind = CardKind::Chat(conversation);
    workspace.cards.push(chat_card);
    SaveLane::default().save(&store, &workspace).unwrap();

    let claimed = store.claimed_transcript_names().unwrap();

    assert!(claimed.complete);
    assert!(claimed.names.contains(&returned_from.to_string()));
    assert!(claimed.names.contains(&carried.to_string()));
    assert_eq!(
        read_claimed_transcript_names(&store_directory.path().join("state.sqlite3")).unwrap(),
        claimed,
        "another window reads the same claims"
    );

    // A chat row missing its payload cannot establish orphanhood, even
    // when the remaining rows can account for all of their own files.
    store
        .lock_inner()
        .unwrap()
        .connection
        .execute(
            "UPDATE cards SET kind_tag = 'chat', content_json = NULL WHERE card_id = ?1",
            [workspace.cards[0].id.to_string()],
        )
        .unwrap();

    let incomplete = store.claimed_transcript_names().unwrap();
    assert!(!incomplete.complete);
    assert_eq!(incomplete.names, claimed.names);
    assert_eq!(
        read_claimed_transcript_names(&store.path).unwrap(),
        incomplete,
    );
}

/// #3388: a window starts a terminal, whose writer creates its transcript,
/// and another window prunes before the first has saved the terminal. The
/// daemon holds it, so its writer keeps appending to the same file.
#[test]
fn a_transcript_the_daemon_holds_survives_every_rule_before_any_window_saves_it() {
    use std::io::Write as _;
    let (_root, directory) = transcript_directory();
    let store_directory = tempdir().unwrap();
    let store =
        StateStore::open(store_directory.path().join("state.sqlite3"), boot("boot-a")).unwrap();
    let running = TerminalId::new().to_string();
    let path = directory.join(format!("{running}.log"));
    let mut writer = File::create(&path).unwrap();
    writer.write_all(&[b'x'; 2048]).unwrap();

    let report = store
        .prune_transcripts(
            TranscriptListing::scan(&directory).unwrap(),
            TranscriptOwners {
                resident: HashSet::from([running]),
                every_window_read: true,
                ..TranscriptOwners::default()
            },
            TranscriptRetention {
                max_file_bytes: 1024,
                max_total_bytes: 1024,
            },
        )
        .unwrap();
    writer.write_all(b" and after").unwrap();

    assert_eq!(report.removed(), 0);
    assert_eq!(report.retained, 1);
    assert!(fs::read(&path).unwrap().ends_with(b"x and after"));
}

#[test]
fn a_transcript_created_after_the_listing_is_not_judged() {
    let (_root, directory) = transcript_directory();
    let listing = TranscriptListing::scan(&directory).unwrap();
    let started = directory.join(format!("{}.log", TerminalId::new()));
    fs::write(&started, b"first output").unwrap();

    let report = listing.prune(&saved_by_every_window([]), TranscriptRetention::default());

    assert_eq!(report, TranscriptPruneReport::default());
    assert!(started.is_file());
}

#[test]
fn pruning_budgets_only_nonresident_transcripts_but_reports_all_retained_bytes() {
    let (_root, directory) = transcript_directory();
    let resident = directory.join("resident.log");
    let older = directory.join("older.log");
    let newer = directory.join("newer.log");
    fs::write(&resident, vec![b'r'; 2048]).unwrap();
    for (path, age) in [(&older, 1_000), (&newer, 2_000)] {
        fs::write(path, vec![b's'; 512]).unwrap();
        File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(age))
            .unwrap();
    }

    let report = prune_directory(
        &directory,
        TranscriptOwners {
            resident: HashSet::from(["resident".into()]),
            ..saved_by_every_window(["older".into(), "newer".into()])
        },
        TranscriptRetention {
            max_file_bytes: 1024,
            max_total_bytes: 512,
        },
    );

    assert_eq!(report.removed_oversized, 0);
    assert_eq!(report.removed_for_budget, 1);
    assert_eq!(report.retained, 2);
    assert_eq!(report.retained_bytes, 2560);
    assert!(resident.is_file());
    assert!(!older.exists());
    assert!(newer.is_file());
}

#[test]
fn retained_live_reset_keeps_same_host_snapshot_contract_and_allows_continuity_downgrade() {
    let directory = tempdir().unwrap();
    let store =
        StateStore::open(directory.path().join("reset.sqlite3"), boot("chat-boot")).unwrap();
    let (mut workspace, mut source) = agent_workspace(crate::agent::Provider::Claude);
    source.proof = source.terminal.as_ref().unwrap().continuity.live_proof();
    source.terminal = None;
    source.native_continuity = crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
    let card = workspace.cards[0].id;
    workspace.cards[0].kind = CardKind::Chat(source.clone());
    let mut lane = SaveLane::default();
    lane.save(&store, &workspace).unwrap();
    let mut reset = source.clone();
    reset.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
    workspace.cards[0].kind = CardKind::Chat(reset.clone());
    lane.save(&store, &workspace).unwrap();

    // Legitimate continuity downgrades (e.g., RetainedClaudeActor -> ReconnectOnly
    // across a daemon upgrade) must persist instead of looping storage_refused.
    let mut downgraded = reset.clone();
    downgraded.native_continuity = crate::chat::NativeContinuity::ReconnectOnly;
    workspace.cards[0].kind = CardKind::Chat(downgraded.clone());
    lane.save(&store, &workspace).unwrap();
    assert_eq!(
        store.load_card(card, None).unwrap().unwrap().kind,
        CardKind::Chat(downgraded.clone())
    );

    // Core conversation identity fields remain strictly protected.
    let mut wrong_id = downgraded.clone();
    wrong_id.id = TerminalId::new();
    workspace.cards[0].kind = CardKind::Chat(wrong_id);
    assert!(matches!(
        card_refusal(lane.save(&store, &workspace), card),
        StoreError::InvalidState(_)
    ));

    let mut wrong_provider = downgraded.clone();
    wrong_provider.launch.provider = crate::agent::Provider::Codex;
    workspace.cards[0].kind = CardKind::Chat(wrong_provider);
    assert!(matches!(
        card_refusal(lane.save(&store, &workspace), card),
        StoreError::InvalidState(_)
    ));

    let mut wrong_session = downgraded.clone();
    wrong_session.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
    wrong_session.proof.as_mut().unwrap().host_incarnation = "another-daemon".into();
    workspace.cards[0].kind = CardKind::Chat(wrong_session);
    assert!(matches!(
        card_refusal(lane.save(&store, &workspace), card),
        StoreError::InvalidState(_)
    ));

    let mut unproved = source.clone();
    unproved.proof.as_mut().unwrap().host_incarnation = "another-daemon".into();
    assert!(
        store
            .rebind_chat_upgrade(card, &downgraded, &unproved)
            .is_err()
    );
    assert_eq!(
        store.load_card(card, None).unwrap().unwrap().kind,
        CardKind::Chat(downgraded)
    );
}

#[test]
fn metadata_dirty_cache_skips_unchanged_fields_and_survives_rollbacks_and_external_edits() {
    let directory = tempdir().unwrap();
    let db_path = directory.path().join("dirty-cache.sqlite3");
    let store = StateStore::open(&db_path, boot("dirty-boot")).unwrap();

    let project_id = ProjectId::new();
    let mut workspace = WorkspaceState {
        id: WorkspaceId::new(),
        active_worktree: Some(PathBuf::from("/work/a")),
        project_order: vec![project_id],
        ..WorkspaceState::default()
    };
    let empty_cards = BTreeMap::new();

    // 1. Initial save populates the settled metadata cache after commit.
    let commit1 = store
        .save_workspace(
            &workspace,
            SnapshotBase {
                workspace: 0,
                cards: &empty_cards,
            },
        )
        .unwrap();
    assert!(commit1.wrote);
    assert_eq!(commit1.generation, 1);
    assert!(
        store
            .lock_inner()
            .unwrap()
            .settled_metadata
            .contains_key(&workspace.id)
    );

    // 2. Identical save hits the per-field dirty cache with zero SQLite writes.
    let changes_before = store.lock_inner().unwrap().connection.total_changes();
    let commit2 = store
        .save_workspace(
            &workspace,
            SnapshotBase {
                workspace: commit1.generation,
                cards: &empty_cards,
            },
        )
        .unwrap();
    assert!(!commit2.wrote);
    assert_eq!(commit2.generation, commit1.generation);
    assert_eq!(
        store.lock_inner().unwrap().connection.total_changes(),
        changes_before
    );

    // 3. Mutating one field writes only that field and advances generation.
    workspace.active_worktree = Some(PathBuf::from("/work/b"));
    let commit3 = store
        .save_workspace(
            &workspace,
            SnapshotBase {
                workspace: commit2.generation,
                cards: &empty_cards,
            },
        )
        .unwrap();
    assert!(commit3.wrote);
    assert_eq!(commit3.generation, 2);

    // 4. A failed / rolled-back save must NEVER poison the metadata cache.
    workspace.active_worktree = Some(PathBuf::from("/work/rolled-back"));
    let err = store
        .save_workspace(
            &workspace,
            SnapshotBase {
                workspace: 0, // stale generation triggers error/rollback
                cards: &empty_cards,
            },
        )
        .unwrap_err();
    assert!(matches!(err, StoreError::StaleGeneration { .. }), "{err:?}");
    let commit4 = store
        .save_workspace(
            &workspace,
            SnapshotBase {
                workspace: commit3.generation,
                cards: &empty_cards,
            },
        )
        .unwrap();
    assert!(
        commit4.wrote,
        "rolled-back value must still be written on retry"
    );
    assert_eq!(
        store
            .load_workspace(workspace.id, None)
            .unwrap()
            .unwrap()
            .active_worktree,
        Some(PathBuf::from("/work/rolled-back"))
    );

    // Repopulate cache (load_workspace resets settled_metadata).
    let commit4b = store
        .save_workspace(
            &workspace,
            SnapshotBase {
                workspace: commit4.generation,
                cards: &empty_cards,
            },
        )
        .unwrap();
    assert!(!commit4b.wrote);

    // 5. External connection edit increments PRAGMA data_version and invalidates
    // the cache so the next save overwrites the diverged row.
    let active_key = format!("workspace:{}:navigation:active_worktree", workspace.id);
    {
        let external = Connection::open(&db_path).unwrap();
        external
            .execute(
                "UPDATE metadata SET value = ?1 WHERE key = ?2",
                params!["\"/work/external\"", &active_key],
            )
            .unwrap();
    }
    let commit5 = store
        .save_workspace(
            &workspace,
            SnapshotBase {
                workspace: commit4b.generation,
                cards: &empty_cards,
            },
        )
        .unwrap();
    assert!(
        commit5.wrote,
        "external metadata mutation must invalidate the dirty cache"
    );
    assert_eq!(
        metadata(&store.lock_inner().unwrap().connection, &active_key).unwrap(),
        Some("\"/work/rolled-back\"".to_owned())
    );

    // 6. Direct SQL mutation on the same connection increments total_changes()
    // and invalidates the cache as well.
    {
        let inner = store.lock_inner().unwrap();
        inner
            .connection
            .execute("DELETE FROM metadata WHERE key = ?1", [&active_key])
            .unwrap();
    }
    let commit6 = store
        .save_workspace(
            &workspace,
            SnapshotBase {
                workspace: commit5.generation,
                cards: &empty_cards,
            },
        )
        .unwrap();
    assert!(
        commit6.wrote,
        "same-connection direct SQL mutation must invalidate the dirty cache"
    );
    assert_eq!(
        metadata(&store.lock_inner().unwrap().connection, &active_key).unwrap(),
        Some("\"/work/rolled-back\"".to_owned())
    );
}

fn read_open_migration_sessions(path: &Path) -> Result<Vec<(CardId, CardKind)>> {
    read_open_migration_sessions_with_budget(
        path,
        &mut MigrationInspectionBudget::new(Instant::now() + Duration::from_secs(30)),
    )
}

/// Read exact open descriptors without migrating or writing a source database.
/// Refuse unreadable or over-budget rows instead of omitting recovery work.
fn read_open_migration_sessions_with_budget(
    path: &Path,
    budget: &mut MigrationInspectionBudget,
) -> Result<Vec<(CardId, CardKind)>> {
    Ok(read_labeled_migration_sessions_with_budget(path, budget)?
        .into_iter()
        .filter(|pane| !pane.inert)
        .map(|pane| (pane.card, pane.kind))
        .collect())
}
