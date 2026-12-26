//! Preserve only the reviewed managed presentations that old ChatClose retires.
use super::*;
use crate::{
    agent_execution::{Agent, HostedSession},
    model::{HostSessionProof, TerminalId},
    upgrade::floor::{Presentation, Record},
};
use std::collections::BTreeSet;

impl Registry {
    #[cfg(test)]
    pub(crate) fn capture_update_floor(&self, record: &mut Record) -> Result<(), String> {
        let transaction = self.db.unchecked_transaction().map_err(|e| e.to_string())?;
        self.capture_update_floor_snapshot(record)?;
        transaction.commit().map_err(|e| e.to_string())
    }

    fn capture_update_floor_snapshot(&self, record: &mut Record) -> Result<(), String> {
        let views = super::views::store::published_snapshot(&self.db)?;
        // An update captures the running predecessor's store as it is, so
        // read agents as that store's schema holds them.
        let version = self
            .db
            .pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
            .map_err(|e| e.to_string())?;
        for session in &record.chats {
            let Some(agent) =
                super::execution::agent_for_session_at(&self.db, session.id, version)?
            else {
                continue;
            };
            if agent.closed
                || !agent
                    .session
                    .as_ref()
                    .is_some_and(|owned| owned.same_process(&HostedSession::Chat(session.clone())))
            {
                continue;
            }
            let id = crate::model::CardId::from_uuid(agent.id.as_uuid());
            let mut found = views.iter().filter_map(|view| {
                view.panes
                    .iter()
                    .enumerate()
                    .find(|(_, pane)| pane.id == id)
                    .map(|(ordinal, pane)| (view, ordinal, pane))
            });
            let Some((view, ordinal, pane)) = found.next() else {
                continue;
            };
            if found.next().is_some() {
                return Err("A reviewed agent has ambiguous pane ownership".into());
            }
            if let crate::model::CardKind::Chat(saved) = &pane.kind {
                if !crate::upgrade::floor::same_allocation(session, saved) {
                    return Err("A reviewed agent's pane names a different chat allocation".into());
                }
                if !record.aliases.contains(saved) {
                    record.aliases.push(saved.clone());
                }
            }
            record.presentations.push(Presentation {
                agent: agent.id,
                session: session.clone(),
                scope: view.scope.clone(),
                pane: pane.clone(),
                ordinal,
                restored: false,
            });
        }
        Ok(())
    }

    pub(crate) fn restore_update_floor(&mut self, record: &mut Record) -> Result<(), String> {
        self.restore_update_floor_inner(record)?;
        record.save()
    }

    fn restore_update_floor_inner(&mut self, record: &mut Record) -> Result<(), String> {
        let transaction = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        let mut changed = false;
        for saved in &record.presentations {
            if saved.restored {
                continue;
            }
            let raw: Option<String> = transaction
                .query_row(
                    "SELECT record FROM agents WHERE id=?1",
                    [saved.agent.to_string()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|e| e.to_string())?;
            let Some(raw) = raw else {
                continue;
            };
            let agent: Agent = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
            if !agent.closed
                || !agent.session.as_ref().is_some_and(|owned| {
                    owned.same_process(&HostedSession::Chat(saved.session.clone()))
                })
            {
                continue;
            }
            let id = saved.pane.id;
            if super::views::store::retired_by_scope_removal(&transaction, id)? {
                continue;
            }
            let mut view = super::views::read(&transaction, &saved.scope)?;
            if !view.retired.contains(&id) || view.panes.iter().any(|pane| pane.id == id) {
                continue;
            }
            // The person reopened the conversation meanwhile. Its old pane
            // would stand beside the new one, and take its messages.
            if shown_as_successor(&transaction, saved.session.id)? {
                continue;
            }
            if super::views::store::owner(&transaction, id)?.is_some()
                || super::views::store::resource_holder(&transaction, &saved.pane)?.is_some()
            {
                return Err("The stopped agent's pane acquired another owner; retained presentation was not overwritten".into());
            }
            let before = view.clone();
            view.retired.retain(|retired| *retired != id);
            view.panes
                .insert(saved.ordinal.min(view.panes.len()), saved.pane.clone());
            view.revision = super::views::store::next_revision(&transaction)?;
            super::views::store::store(&transaction, &view)?;
            super::views::bindings::sync(&transaction, &before, &view)?;
            super::terminal_retention::sync_view_pins(&transaction, &view.panes)?;
            // Update only the exact stopped presentation. Runs, launch authority,
            // actor journals and retirement receipts remain as the old close left them.
            transaction.execute("UPDATE agents SET closed=0,record=json_set(record,'$.closed',json('false'),'$.process_end',?2) WHERE id=?1", params![saved.agent.to_string(), saved.session.id.to_string()]).map_err(|e| e.to_string())?;
            changed = true;
        }
        if changed {
            transaction
                .execute("UPDATE metadata SET sequence=sequence+1 WHERE key=0", [])
                .map_err(|e| e.to_string())?;
        }
        transaction.commit().map_err(|e| e.to_string())?;
        // Do not acknowledge any entry before the whole model transaction has
        // committed. A later conflicting pane must leave earlier entries retryable.
        for saved in &mut record.presentations {
            saved.restored = true;
        }
        // Durable one-shot acknowledgement prevents a later genuine pane close
        // from being undone on the next daemon start. Startup fails if it cannot
        // retain that acknowledgement, before any user can edit the restored pane.
        Ok(())
    }
}

/// Whether an open pane shows a session that went on from `session`.
fn shown_as_successor(db: &Connection, session: TerminalId) -> Result<bool, String> {
    db.query_row(
        "WITH RECURSIVE later(id) AS (
             SELECT successor FROM session_lineage_predecessors WHERE predecessor = ?1
             UNION
             SELECT p.successor FROM session_lineage_predecessors p
             JOIN later ON p.predecessor = later.id
         )
         SELECT EXISTS(SELECT 1 FROM panes JOIN later ON panes.resource = later.id
                       WHERE panes.kind IN ('chat', 'terminal'))",
        [session.to_string()],
        |row| row.get(0),
    )
    .map_err(|error| error.to_string())
}

pub(in crate::host) fn capture_presentations(record: &mut Record) -> Result<(), String> {
    let dirs = crate::instance::project_dirs()
        .ok_or_else(|| "the data directory is unavailable".to_owned())?;
    capture_presentations_at(&dirs.data_dir().join("workspace-model.sqlite3"), record)
}

fn capture_presentations_at(path: &Path, record: &mut Record) -> Result<(), String> {
    let registry = Registry {
        db: super::schema::open_readonly(path)?,
        path: path.to_owned(),
        validated_schema_cookie: Default::default(),
        validated_file_id: None,
        reserved_terminal_ids: Default::default(),
        stopping: false,
        ended_providers: Default::default(),
        provisional_channels: Default::default(),
        concurrency: std::sync::Arc::new(crate::agent_execution::concurrency::Setting::fixed(
            crate::agent_execution::concurrency::DEFAULT_TOTAL,
        )),
        mail_posted: Default::default(),
        write_turn: super::super::lock::WriteTurn::for_database(path),
        unsynced: std::sync::Arc::new(super::late_sync::Unsynced::new(path)),
        prompt_settled_generation: 0,
    };
    let snapshot = registry
        .db
        .unchecked_transaction()
        .map_err(|e| e.to_string())?;
    registry.capture_update_floor_snapshot(record)?;
    snapshot.commit().map_err(|e| e.to_string())
}

pub(in crate::host) fn restore_presentations(
    recovering: Option<&HostSessionProof>,
) -> Result<(), String> {
    prune_history(recovering);
    let mut ledger = crate::upgrade::floor::load()?;
    if ledger
        .records
        .iter()
        .all(|record| record.presentations.iter().all(|pane| pane.restored))
    {
        return Ok(());
    }
    // A daemon that cannot open the store still hosts terminals. The ledger
    // keeps each unrestored presentation for the daemon that can.
    let mut registry = match Registry::open() {
        Ok(registry) => registry,
        Err(error) => {
            tracing::warn!(%error, "update floor presentations wait for the shared model");
            return Ok(());
        }
    };
    for record in &mut ledger.records {
        registry.restore_update_floor(record)?;
    }
    Ok(())
}

pub(in crate::host) fn restore_rollback_history(
    host: &crate::host::SharedHost,
) -> Result<(), String> {
    crate::upgrade::floor::restore_after_downgrade(|| {
        let registry = crate::host::agent_execution::registry(host)?;
        registry
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .session_inventory(true)
    })
}

/// Pruning is maintenance, never a condition for opening the app. If a saved
/// store cannot be inspected, keep the evidence until its next successful read.
fn prune_history(recovering: Option<&HostSessionProof>) {
    let result = crate::upgrade::floor::prune_unreferenced(
        || Registry::open()?.session_inventory(true),
        recovering,
    );
    if let Err(error) = result {
        tracing::warn!(%error, "Stopped update history was kept until its panes can be inspected");
    }
}

fn remember_card_sessions(referenced: &mut BTreeSet<TerminalId>, kind: &crate::model::CardKind) {
    match kind {
        crate::model::CardKind::Chat(session) => {
            referenced.insert(session.id);
            if let Some(terminal) = &session.terminal {
                referenced.insert(terminal.id);
            }
        }
        crate::model::CardKind::Terminal(session) => {
            referenced.insert(session.id);
        }
        _ => (),
    }
}

pub(super) fn session_inventory_from_db(
    db: &Connection,
    include_saved_conversations: bool,
) -> Result<BTreeSet<TerminalId>, String> {
    let mut referenced = agent_sessions(db, include_saved_conversations)?;
    for view in super::views::occupied(db)? {
        for pane in &view.panes {
            remember_card_sessions(&mut referenced, &pane.kind);
        }
    }
    Ok(referenced)
}

/// Terminal transcript names (`<name>` of `<name>.log`) claimed by saved
/// panes, retention pins, terminal sources, and open agents in the shared
/// workspace model. Returns `(names, complete)`; any unreadable row marks
/// `complete` false so pruning keeps unclaimed transcripts on that pass.
pub(super) fn claimed_transcript_names_from_db(
    db: &Connection,
) -> Result<(std::collections::HashSet<String>, bool), String> {
    #[derive(serde::Deserialize)]
    struct TerminalClaim {
        id: TerminalId,
        #[serde(default)]
        transcript_path: Option<PathBuf>,
    }

    #[derive(serde::Deserialize)]
    struct ChatClaim {
        id: TerminalId,
        #[serde(default)]
        terminal: Option<TerminalClaim>,
    }

    #[derive(serde::Deserialize)]
    #[serde(tag = "kind", rename_all = "snake_case")]
    enum PaneDescriptorClaim {
        Terminal(TerminalClaim),
        Chat(ChatClaim),
    }

    #[derive(serde::Deserialize)]
    enum HostedSessionClaim {
        Chat(ChatClaim),
        Terminal(TerminalClaim),
    }

    #[derive(serde::Deserialize)]
    struct AgentClaim {
        #[serde(default)]
        session: Option<HostedSessionClaim>,
        #[serde(default)]
        console: Option<TerminalClaim>,
    }

    fn record_terminal(names: &mut std::collections::HashSet<String>, terminal: &TerminalClaim) {
        names.insert(terminal.id.to_string());
        if let Some(name) = terminal
            .transcript_path
            .as_deref()
            .and_then(crate::persistence::transcript_name)
        {
            names.insert(name.to_owned());
        }
    }

    fn record_chat(names: &mut std::collections::HashSet<String>, chat: &ChatClaim) {
        names.insert(chat.id.to_string());
        if let Some(terminal) = &chat.terminal {
            record_terminal(names, terminal);
        }
    }

    let mut names = std::collections::HashSet::new();
    let mut complete = true;

    let mut panes = db
        .prepare(
            "SELECT id, kind, resource, descriptor_format, descriptor
             FROM panes WHERE kind IN ('terminal', 'chat')",
        )
        .map_err(|error| error.to_string())?;
    let mut pane_rows = panes.query([]).map_err(|error| error.to_string())?;
    while let Some(row) = pane_rows.next().map_err(|error| error.to_string())? {
        let id: String = row.get(0).map_err(|error| error.to_string())?;
        let kind: String = row.get(1).map_err(|error| error.to_string())?;
        let resource: Option<String> = row.get(2).map_err(|error| error.to_string())?;
        let descriptor_format: i64 = row.get(3).map_err(|error| error.to_string())?;
        let descriptor: String = row.get(4).map_err(|error| error.to_string())?;
        if let Some(resource) = resource
            && !resource.is_empty()
        {
            names.insert(resource);
        }
        if descriptor_format != super::views::store::DESCRIPTOR_FORMAT {
            complete = false;
            tracing::warn!(
                pane = %id,
                kind = %kind,
                descriptor_format,
                "unsupported workspace pane transcript claim format; \
                 skipping orphan removal for this pass"
            );
            continue;
        }
        match serde_json::from_str::<PaneDescriptorClaim>(&descriptor) {
            Ok(PaneDescriptorClaim::Terminal(terminal)) => record_terminal(&mut names, &terminal),
            Ok(PaneDescriptorClaim::Chat(chat)) => record_chat(&mut names, &chat),
            Err(error) => {
                complete = false;
                tracing::warn!(
                    pane = %id,
                    kind = %kind,
                    %error,
                    "unreadable workspace pane transcript claim; \
                     skipping orphan removal for this pass"
                );
            }
        }
    }

    let mut pins = db
        .prepare(
            "SELECT terminal FROM shared_terminal_retention_pins
             UNION
             SELECT terminal FROM terminal_retention_pins",
        )
        .map_err(|error| error.to_string())?;
    let mut pin_rows = pins.query([]).map_err(|error| error.to_string())?;
    while let Some(row) = pin_rows.next().map_err(|error| error.to_string())? {
        let terminal: String = row.get(0).map_err(|error| error.to_string())?;
        if !terminal.is_empty() {
            names.insert(terminal);
        }
    }

    let mut sources = db
        .prepare("SELECT pane, source, ended FROM shared_view_terminal_sources")
        .map_err(|error| error.to_string())?;
    let mut source_rows = sources.query([]).map_err(|error| error.to_string())?;
    while let Some(row) = source_rows.next().map_err(|error| error.to_string())? {
        let pane: String = row.get(0).map_err(|error| error.to_string())?;
        let source: String = row.get(1).map_err(|error| error.to_string())?;
        let ended: String = row.get(2).map_err(|error| error.to_string())?;
        for (column, json) in [("source", source), ("ended", ended)] {
            match serde_json::from_str::<TerminalClaim>(&json) {
                Ok(terminal) => record_terminal(&mut names, &terminal),
                Err(error) => {
                    complete = false;
                    tracing::warn!(
                        pane = %pane,
                        column,
                        %error,
                        "unreadable workspace terminal source transcript claim; \
                         skipping orphan removal for this pass"
                    );
                }
            }
        }
    }

    let mut agents = db
        .prepare("SELECT id, session_id, record FROM agents WHERE closed = 0")
        .map_err(|error| error.to_string())?;
    let mut agent_rows = agents.query([]).map_err(|error| error.to_string())?;
    while let Some(row) = agent_rows.next().map_err(|error| error.to_string())? {
        let id: String = row.get(0).map_err(|error| error.to_string())?;
        let session_id: Option<String> = row.get(1).map_err(|error| error.to_string())?;
        let record: String = row.get(2).map_err(|error| error.to_string())?;
        if let Some(session_id) = session_id
            && !session_id.is_empty()
        {
            names.insert(session_id);
        }
        match serde_json::from_str::<AgentClaim>(&record) {
            Ok(agent) => {
                match &agent.session {
                    Some(HostedSessionClaim::Chat(chat)) => record_chat(&mut names, chat),
                    Some(HostedSessionClaim::Terminal(terminal)) => {
                        record_terminal(&mut names, terminal)
                    }
                    None => {}
                }
                if let Some(console) = &agent.console {
                    record_terminal(&mut names, console);
                }
            }
            Err(error) => {
                complete = false;
                tracing::warn!(
                    agent = %id,
                    %error,
                    "unreadable workspace agent transcript claim; \
                     skipping orphan removal for this pass"
                );
            }
        }
    }

    Ok((names, complete))
}

pub(super) fn append_window_database_sessions(
    referenced: &mut BTreeSet<TerminalId>,
    include_saved_conversations: bool,
) -> Result<(), String> {
    let mut budget = crate::persistence::MigrationInspectionBudget::new(
        std::time::Instant::now() + std::time::Duration::from_secs(30),
    );
    for path in crate::instance::window_database_paths().map_err(|error| error.to_string())? {
        match std::fs::symlink_metadata(&path) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.to_string()),
        }
        for pane in
            crate::persistence::read_labeled_migration_sessions_with_budget(&path, &mut budget)
                .map_err(|error| error.to_string())?
        {
            remember_card_sessions(referenced, &pane.kind);
        }
        if include_saved_conversations {
            // Closed conversations still claim durable history. The
            // resident reader and attention collectors use open claims.
            referenced.extend(
                crate::persistence::read_saved_chat_ids_with_budget(&path, &mut budget)
                    .map_err(|error| error.to_string())?,
            );
        }
    }
    Ok(())
}

pub(super) fn saved_session_inventory_sequence(db: &Connection) -> Result<u64, String> {
    db.query_row("SELECT sequence FROM metadata WHERE key=0", [], |row| {
        row.get(0)
    })
    .map_err(|error| error.to_string())
}

impl Registry {
    pub(in crate::host) fn saved_session_inventory(&self) -> Result<BTreeSet<TerminalId>, String> {
        self.session_inventory(false)
    }

    /// The saved session inventory with every window's closed conversations,
    /// which can still be reopened under their original allocation.
    pub(in crate::host) fn retained_session_inventory(
        &self,
    ) -> Result<BTreeSet<TerminalId>, String> {
        self.session_inventory(true)
    }

    fn session_inventory(
        &self,
        include_saved_conversations: bool,
    ) -> Result<BTreeSet<TerminalId>, String> {
        let mut referenced = session_inventory_from_db(&self.db, include_saved_conversations)?;
        append_window_database_sessions(&mut referenced, include_saved_conversations)?;
        Ok(referenced)
    }

    pub(in crate::host) fn saved_session_inventory_sequence(&self) -> Result<u64, String> {
        saved_session_inventory_sequence(&self.db)
    }

    pub(in crate::host) fn has_closed_session_for_attention(
        &self,
        id: TerminalId,
    ) -> Result<bool, String> {
        self.db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM agents WHERE closed=1 AND session_id=?1)",
                [id.to_string()],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())
    }
}

fn agent_sessions(
    db: &Connection,
    include_archived_history: bool,
) -> Result<BTreeSet<TerminalId>, String> {
    let source = if include_archived_history {
        // Run history can reopen a chat whose automatic pane was removed.
        "(SELECT session_id, record FROM live_agents
          UNION ALL SELECT session_id, record FROM agents
                    WHERE closed=0 AND workspace_visible=0)"
    } else {
        "live_agents"
    };
    let mut statement = db
        .prepare_cached(&format!(
            "SELECT session_id, json_extract(record, '$.session.Chat.terminal.id')
             FROM {source} WHERE session_id IS NOT NULL"
        ))
        .map_err(|error| error.to_string())?;
    let rows = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        })
        .map_err(|error| error.to_string())?;
    let mut referenced = BTreeSet::new();
    for row in rows {
        let (session, paired_terminal) = row.map_err(|error| error.to_string())?;
        for id in std::iter::once(session).chain(paired_terminal) {
            referenced.insert(
                id.parse::<TerminalId>()
                    .map_err(|error| error.to_string())?,
            );
        }
    }
    Ok(referenced)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        agent::Provider,
        agent_execution::{Origin, Spec, Surface, Target},
        chat::{Launch, NativeContinuity, Session},
        model::{
            AgentId, BootId, CardId, CardKind, ChannelId, HostIncarnation, HostSessionId,
            HostSessionProof, LaunchRecipe, TerminalId,
        },
        workspace_model::views::{Pane, Scope, View},
    };

    fn store_view(db: &Connection, view: &View) {
        let tx = db.unchecked_transaction().unwrap();
        super::super::views::store::store(&tx, view).unwrap();
        super::super::terminal_retention::sync_view_pins(&tx, &view.panes).unwrap();
        tx.commit().unwrap();
    }

    fn fixture() -> (Registry, Record, Agent) {
        let mut db = Connection::open_in_memory().unwrap();
        let tx = db.transaction().unwrap();
        super::super::schema::create(&tx).unwrap();
        tx.commit().unwrap();
        db.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
        super::super::execution_deltas::install(&db).unwrap();
        let proof = HostSessionProof {
            host_session_id: HostSessionId::new("host"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("old"),
        };
        let session = Session {
            id: TerminalId::new(),
            launch: Launch {
                provider: Provider::Claude,
                recipe: LaunchRecipe {
                    program: "claude".into(),
                    arguments: vec![],
                    working_directory: "/work".into(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                session_id: Some("recorded".into()),
                draft_model: None,
            },
            proof: Some(proof.clone()),
            terminal: None,
            owned_codex_listener: None,
            native_continuity: NativeContinuity::ReconnectOnly,
        };
        let agent = Agent {
            id: AgentId::new(),
            name: None,
            origin: Origin::User,
            spec: Spec {
                provider: Provider::Claude,
                account: None,
                target: Target {
                    repository: "/work".into(),
                    directory: "/work".into(),
                    placement: None,
                },
                surface: Surface::Chat,
                model: None,
                permission_mode: None,
                reasoning_effort: None,
            },
            placement: Scope::Channel(ChannelId::new()),
            session: Some(HostedSession::Chat(session.clone())),
            console: None,
            created_ms: 1,
            closed: false,
        };
        let id = CardId::from_uuid(agent.id.as_uuid());
        let pane = Pane {
            id,
            title: "kept".into(),
            user_title: None,
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: 1.0,
            kind: CardKind::Chat(session.clone()),
            scope: None,
        };
        let view = View {
            scope: agent.placement.clone(),
            revision: 1,
            panes: vec![pane],
            retired: vec![],
            chat_pane_successions: Vec::new(),
        };
        let Scope::Channel(channel) = view.scope else {
            panic!("fixture uses a channel")
        };
        db.execute("INSERT INTO projects VALUES('/work','Work',1,'git')", [])
            .unwrap();
        db.execute(
            "INSERT INTO channels VALUES(?1,'/work','Channel',1,2,NULL,0,NULL,NULL)",
            [channel.to_string()],
        )
        .unwrap();
        db.execute("UPDATE metadata SET next_channel_ordinal=2", [])
            .unwrap();
        super::super::views::store::register(&db, &view.scope).unwrap();
        db.execute("UPDATE view_revision_clock SET last=1", [])
            .unwrap();
        db.execute(
            "INSERT INTO agents(id,origin,record,session_id,closed) VALUES(?1,?4,?2,?3,0)",
            params![
                agent.id.to_string(),
                serde_json::to_string(&agent).unwrap(),
                session.id.to_string(),
                serde_json::to_string(&agent.origin).unwrap()
            ],
        )
        .unwrap();
        store_view(&db, &view);
        db.execute(
            "INSERT INTO agent_runs(id,agent,origin,idempotency_key,request,state,revision,record)
             VALUES('unfinished',?1,'user','test','{}','cancelled',1,'{}')",
            [agent.id.to_string()],
        )
        .unwrap();
        (
            Registry {
                db,
                path: PathBuf::new(),
                validated_schema_cookie: Default::default(),
                validated_file_id: None,
                reserved_terminal_ids: Default::default(),
                stopping: false,
                ended_providers: Default::default(),
                provisional_channels: Default::default(),
                concurrency: std::sync::Arc::new(
                    crate::agent_execution::concurrency::Setting::fixed(
                        crate::agent_execution::concurrency::DEFAULT_TOTAL,
                    ),
                ),
                mail_posted: Default::default(),
                write_turn: Default::default(),
                unsynced: std::sync::Arc::new(super::super::late_sync::Unsynced::new(
                    &PathBuf::new(),
                )),
                prompt_settled_generation: 0,
            },
            Record::new(proof, vec![session], vec![]),
            agent,
        )
    }
    fn paired_fixture() -> (Registry, Record, Agent) {
        let (registry, mut record, mut agent) = fixture();
        let mut session = record.chats[0].clone();
        let proof = session.proof.as_ref().unwrap();
        session.terminal = Some(Box::new(crate::model::TerminalSession {
            id: session.id,
            launch: LaunchRecipe::shell("/work".into()).unwrap(),
            transcript_path: None,
            resume_hint: None,
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            continuity: crate::model::TerminalContinuity::DetachedSameBoot {
                host_session_id: proof.host_session_id.clone(),
                boot_id: proof.boot_id.clone(),
                host_incarnation: proof.host_incarnation.clone(),
            },
        }));
        agent.session = Some(HostedSession::Chat(session.clone()));
        registry
            .db
            .execute(
                "UPDATE agents SET record=?2 WHERE id=?1",
                params![agent.id.to_string(), serde_json::to_string(&agent).unwrap()],
            )
            .unwrap();
        let mut view = super::super::views::read(&registry.db, &agent.placement).unwrap();
        view.panes[0].kind = CardKind::Chat(session.clone());
        store_view(&registry.db, &view);
        record.chats[0] = session;
        (registry, record, agent)
    }

    fn close_presentation(registry: &Registry, agent: &Agent) {
        registry.db.execute(
            "UPDATE agents SET closed=1,record=json_set(record,'$.closed',json('true')) WHERE id=?1",
            [agent.id.to_string()],
        ).unwrap();
        let mut view = super::super::views::read(&registry.db, &agent.placement).unwrap();
        let id = CardId::from_uuid(agent.id.as_uuid());
        view.panes.retain(|pane| pane.id != id);
        view.retired.push(id);
        view.revision = super::super::views::store::next_revision(&registry.db).unwrap();
        store_view(&registry.db, &view);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn startup_collection_preserves_saved_conversations_and_recovery() {
        use crate::{
            model::{CardState, Existence, Tombstone, WorkspaceState},
            persistence::{SnapshotBase, StateStore},
            upgrade::floor::{self, StoppedSnapshot},
        };
        use std::{io::Write, os::unix::fs::MetadataExt, time::UNIX_EPOCH};

        const ROOT: &str = "CAGENTS_TEST_HISTORY_RETENTION_ROOT";
        let Some(root) = std::env::var_os(ROOT).map(PathBuf::from) else {
            let root = crate::fixture_tempdir().unwrap();
            for directory in ["home", "run", "config", "project"] {
                crate::secure_file::prepare_private_directory(&root.path().join(directory))
                    .unwrap();
            }
            let test = std::thread::current().name().unwrap().to_owned();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &test, "--nocapture"])
                .env(ROOT, root.path())
                .env("HOME", root.path().join("home"))
                .env("XDG_RUNTIME_DIR", root.path().join("run"))
                .env("XDG_DATA_HOME", root.path().join("data"))
                .env("XDG_CONFIG_HOME", root.path().join("config"))
                .env("CLAUDE_CONFIG_DIR", root.path().join("claude"))
                .env("CODEX_HOME", root.path().join("codex"))
                .output()
                .unwrap();
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        };

        let (_, fixture, _) = fixture();
        let source = fixture.source.clone();
        let mut recovering = source.clone();
        recovering.host_incarnation = HostIncarnation::new("unresolved");
        let mut record = Record::new(source.clone(), vec![], vec![]);
        let mut unresolved = Record::new(recovering.clone(), vec![], vec![]);
        let mut workspace = WorkspaceState::default();
        let mut provider_files = Vec::new();
        let mut unclaimed = Vec::new();
        let cwd = root.join("project");
        for provider in [Provider::Claude, Provider::Codex] {
            for state in [
                "open",
                "closed",
                "closed-alias",
                "recovering",
                "unclaimed",
                "standalone",
            ] {
                let mut chat = fixture.chats[0].clone();
                chat.id = TerminalId::new();
                chat.launch.provider = provider;
                chat.launch.recipe.program = provider.executable().into();
                chat.launch.recipe.working_directory = cwd.clone();
                let provider_id = uuid::Uuid::new_v4().to_string();
                chat.launch.session_id = Some(provider_id.clone());
                let provider_file = match provider {
                    Provider::Claude => {
                        let project = cwd
                            .to_str()
                            .unwrap()
                            .replace(|c: char| !c.is_ascii_alphanumeric(), "-");
                        root.join("claude/projects")
                            .join(project)
                            .join(format!("{provider_id}.jsonl"))
                    }
                    Provider::Codex => root
                        .join(if state == "standalone" {
                            "codex/archived_sessions"
                        } else {
                            "codex/sessions/2020/01/01"
                        })
                        .join(format!("rollout-2020-01-01T00-00-00-{provider_id}.jsonl")),
                    _ => unreachable!(),
                };
                fs::create_dir_all(provider_file.parent().unwrap()).unwrap();
                let contents = format!("{{\"fixture\":\"{state}\"}}\n");
                let mut file = fs::File::create(&provider_file).unwrap();
                file.write_all(contents.as_bytes()).unwrap();
                file.set_modified(UNIX_EPOCH).unwrap();
                provider_files.push((provider_file, contents));
                if state == "standalone" {
                    continue;
                }
                let record = if state == "recovering" {
                    &mut unresolved
                } else {
                    &mut record
                };
                chat.proof = Some(record.source.clone());
                record.chats.push(chat.clone());
                record.snapshots.push(StoppedSnapshot {
                    source: chat.clone(),
                    snapshot: Default::default(),
                    limitation: Some(state.into()),
                });
                if state == "closed-alias" {
                    chat.launch.session_id = None;
                }
                match state {
                    "open" | "closed" | "closed-alias" => workspace.cards.push(CardState {
                        id: CardId::new(),
                        generation: 0,
                        title: state.into(),
                        width_fraction: 1.0,
                        existence: if state == "open" {
                            Existence::Open
                        } else {
                            Existence::Closed {
                                tombstone: Tombstone {
                                    operation_id: None,
                                    closed_at_unix_ms: 1,
                                    reason: None,
                                },
                            }
                        },
                        kind: CardKind::Chat(chat),
                    }),
                    "unclaimed" => unclaimed.push(chat),
                    _ => (),
                }
            }
        }
        let path = crate::instance::window_database_path("history-retention-test").unwrap();
        let store = StateStore::open(&path, source.boot_id.clone()).unwrap();
        store
            .save_workspace(
                &workspace,
                SnapshotBase {
                    workspace: 0,
                    cards: &Default::default(),
                },
            )
            .unwrap();
        drop(store);
        record.save().unwrap();
        unresolved.save().unwrap();

        let closed = &workspace.cards[1];
        let CardKind::Chat(saved) = &closed.kind else {
            unreachable!()
        };
        assert!(
            !Registry::open()
                .unwrap()
                .saved_session_inventory()
                .unwrap()
                .contains(&saved.id)
        );
        let db = Connection::open(&path).unwrap();
        let set_descriptor = |content: Option<&str>| {
            db.execute(
                "UPDATE cards SET content_json = ?1 WHERE card_id = ?2",
                params![content, closed.id.to_string()],
            )
            .unwrap();
        };
        for unreadable in [None, Some("{invalid")] {
            set_descriptor(unreadable);
            prune_history(Some(&recovering));
            assert!(unclaimed.iter().all(|chat| floor::snapshot(chat).is_ok()));
        }
        set_descriptor(Some(&serde_json::to_string(saved).unwrap()));
        drop(db);

        prune_history(Some(&recovering));
        let ledger = floor::load().unwrap();
        for card in &workspace.cards {
            let CardKind::Chat(chat) = &card.kind else {
                unreachable!()
            };
            let source = ledger.resume_source(chat).unwrap();
            assert!(source.launch.session_id.is_some());
            assert_eq!(
                floor::snapshot(source).unwrap().limitation.as_deref(),
                Some(card.title.as_str())
            );
        }
        assert!(
            unresolved
                .chats
                .iter()
                .all(|chat| floor::snapshot(chat).is_ok())
        );
        assert!(unclaimed.iter().all(|chat| floor::snapshot(chat).is_err()));
        let floor_directory = crate::instance::project_dirs()
            .unwrap()
            .data_local_dir()
            .join("daemon-upgrade/update-floor");
        let file_identities = || {
            fs::read_dir(&floor_directory)
                .unwrap()
                .map(|entry| {
                    let entry = entry.unwrap();
                    (entry.file_name(), entry.metadata().unwrap().ino())
                })
                .collect::<BTreeSet<_>>()
        };
        let before = file_identities();
        prune_history(Some(&recovering));
        assert_eq!(file_identities(), before);
        for (path, contents) in provider_files {
            assert_eq!(fs::read_to_string(path).unwrap(), contents);
        }
        let store = StateStore::open(&path, source.boot_id).unwrap();
        assert_eq!(store.saved_conversations().unwrap().len(), 4);
    }

    #[test]
    fn a_headless_open_agent_and_its_paired_terminal_reference_saved_history() {
        let (mut registry, _, mut agent) = paired_fixture();
        let Some(HostedSession::Chat(chat)) = &mut agent.session else {
            panic!("fixture starts with a paired chat");
        };
        let paired = TerminalId::new();
        chat.terminal.as_mut().unwrap().id = paired;
        let chat_id = chat.id;
        registry
            .db
            .execute(
                "UPDATE agents SET record=?2 WHERE id=?1",
                params![agent.id.to_string(), serde_json::to_string(&agent).unwrap()],
            )
            .unwrap();
        let mut view = super::super::views::read(&registry.db, &agent.placement).unwrap();
        view.panes.clear();
        store_view(&registry.db, &view);

        assert_eq!(
            agent_sessions(&registry.db, false).unwrap(),
            BTreeSet::from([chat_id, paired]),
        );
        super::super::execution::set_workspace_agent_visible(&registry.db, agent.id, false)
            .unwrap();
        assert!(agent_sessions(&registry.db, false).unwrap().is_empty());
        assert_eq!(
            agent_sessions(&registry.db, true).unwrap(),
            BTreeSet::from([chat_id, paired]),
        );
        registry.close_agent(&agent.origin, agent.id).unwrap();
        assert!(agent_sessions(&registry.db, true).unwrap().is_empty());
    }

    #[test]
    fn capturing_live_schema_twenty_two_never_admits_a_new_writer_or_migrates_it() {
        let (fixture, mut record, agent) = fixture();
        let view = super::super::views::all(&fixture.db).unwrap().remove(0);
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("workspace-model.sqlite3");
        let mut previous_writer = Connection::open(&path).unwrap();
        let tx = previous_writer.transaction().unwrap();
        super::super::migrate_through(&tx, 0, 22).unwrap();
        tx.pragma_update(None, "user_version", 22).unwrap();
        tx.commit().unwrap();
        previous_writer
            .execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;")
            .unwrap();
        let scope = serde_json::to_string(&view.scope).unwrap();
        let Scope::Channel(channel) = view.scope else {
            panic!("the captured fixture must have a channel pane");
        };
        previous_writer
            .execute("INSERT INTO projects VALUES('/work','Work',1,'git')", [])
            .unwrap();
        previous_writer
            .execute(
                "INSERT INTO channels VALUES(?1,'/work','Channel',1,2)",
                [channel.to_string()],
            )
            .unwrap();
        previous_writer
            .execute(
                "INSERT INTO shared_view_scopes(scope,channel) VALUES(?1,?2)",
                params![scope, channel.to_string()],
            )
            .unwrap();
        previous_writer
            .execute(
                "INSERT INTO shared_views VALUES(?1,1,?2,'[]')",
                params![scope, serde_json::to_string(&view.panes).unwrap()],
            )
            .unwrap();
        previous_writer
            .execute(
                "INSERT INTO shared_view_panes VALUES(?1,?2)",
                params![view.panes[0].id.to_string(), scope],
            )
            .unwrap();
        previous_writer
            .execute(
                "INSERT INTO agents(id,origin,record,session_id,closed) VALUES(?1,?2,?3,?4,0)",
                params![
                    agent.id.to_string(),
                    serde_json::to_string(&agent.origin).unwrap(),
                    serde_json::to_string(&agent).unwrap(),
                    record.chats[0].id.to_string(),
                ],
            )
            .unwrap();
        // A raw descriptor must not close while any SQLite connection to the
        // same inode retains POSIX locks. Pin both files until after the writer
        // drops, including during assertion unwinding.
        struct PinnedWriter {
            db: Connection,
            main: fs::File,
            wal: fs::File,
        }
        fn bytes(file: &fs::File) -> Vec<u8> {
            use std::os::unix::fs::FileExt;
            let mut bytes = vec![0; file.metadata().unwrap().len() as usize];
            file.read_exact_at(&mut bytes, 0).unwrap();
            bytes
        }
        let mut previous = PinnedWriter {
            db: previous_writer,
            main: fs::File::open(&path).unwrap(),
            wal: fs::File::open(path.with_extension("sqlite3-wal")).unwrap(),
        };
        let before = (bytes(&previous.main), bytes(&previous.wal));
        // Retain a real old writer transaction while the new build captures
        // presentations. A migration would need this writer and change schema22.
        let writer = previous
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        capture_presentations_at(&path, &mut record).unwrap();
        assert_eq!(record.presentations.len(), 1);
        assert_eq!(record.presentations[0].pane, view.panes[0]);
        assert_eq!(
            writer
                .pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
                .unwrap(),
            22
        );
        assert_eq!(
            writer
                .query_row(
                    "SELECT count(*) FROM sqlite_schema WHERE name='console_relaunches'",
                    [],
                    |row| row.get::<_, u32>(0)
                )
                .unwrap(),
            0
        );
        assert_eq!((bytes(&previous.main), bytes(&previous.wal)), before);
        writer
            .execute("UPDATE metadata SET sequence=sequence+1 WHERE key=0", [])
            .unwrap();
        writer.commit().unwrap();
    }

    #[test]
    fn capture_retains_only_the_exact_saved_chat_alias_and_model_identity() {
        let (registry, mut record, agent) = fixture();
        let identity: String = registry
            .db
            .query_row("SELECT identity FROM metadata", [], |row| row.get(0))
            .unwrap();
        let mut view = super::super::views::read(&registry.db, &agent.placement).unwrap();
        let CardKind::Chat(alias) = &mut view.panes[0].kind else {
            unreachable!()
        };
        alias.proof = None;
        alias.launch.session_id = None;
        let alias = alias.clone();
        store_view(&registry.db, &view);
        registry.capture_update_floor(&mut record).unwrap();
        assert_eq!(record.aliases, vec![alias]);
        assert_eq!(record.presentations[0].pane, view.panes[0]);
        assert_eq!(record.presentations[0].session, record.chats[0]);
        assert_eq!(
            registry
                .db
                .query_row("SELECT identity FROM metadata", [], |row| row
                    .get::<_, String>(0))
                .unwrap(),
            identity
        );
        let mut foreign = record.clone();
        foreign.presentations.clear();
        foreign.aliases.clear();
        let CardKind::Chat(alias) = &mut view.panes[0].kind else {
            unreachable!()
        };
        alias.id = TerminalId::new();
        store_view(&registry.db, &view);
        assert!(
            registry
                .capture_update_floor(&mut foreign)
                .unwrap_err()
                .contains("different chat allocation")
        );
        assert!(foreign.presentations.is_empty());
        assert!(foreign.aliases.is_empty());
    }

    #[test]
    fn paused_restore_preserves_siblings_retirements_identity_and_global_revision() {
        let (mut registry, mut record, agent) = fixture();
        let identity: String = registry
            .db
            .query_row("SELECT identity FROM metadata", [], |row| row.get(0))
            .unwrap();
        let mut view = super::super::views::read(&registry.db, &agent.placement).unwrap();
        let kept = view.panes[0].clone();
        let sibling = |title: &str| {
            let mut pane = kept.clone();
            pane.id = CardId::new();
            pane.title = title.into();
            let CardKind::Chat(session) = &mut pane.kind else {
                unreachable!()
            };
            session.id = TerminalId::new();
            pane
        };
        let left = sibling("left");
        let right = sibling("right");
        let retired = CardId::new();
        view.panes = vec![left.clone(), kept.clone(), right.clone()];
        view.retired = vec![retired];
        store_view(&registry.db, &view);
        registry.capture_update_floor(&mut record).unwrap();
        assert_eq!(record.presentations[0].ordinal, 1);
        close_presentation(&registry, &agent);
        registry
            .db
            .execute("UPDATE view_revision_clock SET last=100", [])
            .unwrap();
        registry.restore_update_floor_inner(&mut record).unwrap();
        let restored = super::super::views::read(&registry.db, &agent.placement).unwrap();
        assert_eq!(restored.panes, vec![left, kept, right]);
        assert_eq!(restored.retired, vec![retired]);
        assert_eq!(restored.revision, 101);
        assert!(
            registry.agent_process_ended(agent.id).unwrap(),
            "restored chat remains paused"
        );
        assert_eq!(
            registry
                .db
                .query_row("SELECT identity FROM metadata", [], |row| row
                    .get::<_, String>(0))
                .unwrap(),
            identity
        );
        assert!(record.presentations.iter().all(|saved| saved.restored));
    }

    #[test]
    fn conflicting_resource_rolls_back_all_restores_and_keeps_them_unacknowledged() {
        let (mut registry, mut record, agent) = paired_fixture();
        let mut second = agent.clone();
        second.id = AgentId::new();
        let Some(HostedSession::Chat(session)) = &mut second.session else {
            unreachable!()
        };
        session.id = TerminalId::new();
        session.terminal.as_mut().unwrap().id = session.id;
        let session = session.clone();
        registry
            .db
            .execute(
                "INSERT INTO agents(id,origin,record,session_id,closed) VALUES(?1,?2,?3,?4,0)",
                params![
                    second.id.to_string(),
                    serde_json::to_string(&second.origin).unwrap(),
                    serde_json::to_string(&second).unwrap(),
                    session.id.to_string()
                ],
            )
            .unwrap();
        let mut view = super::super::views::read(&registry.db, &agent.placement).unwrap();
        let mut pane = view.panes[0].clone();
        pane.id = CardId::from_uuid(second.id.as_uuid());
        pane.kind = CardKind::Chat(session.clone());
        view.panes.push(pane);
        store_view(&registry.db, &view);
        record.chats.push(session);
        registry.capture_update_floor(&mut record).unwrap();
        assert_eq!(record.presentations.len(), 2);
        close_presentation(&registry, &agent);
        close_presentation(&registry, &second);
        let mut view = super::super::views::read(&registry.db, &agent.placement).unwrap();
        let mut foreign = record.presentations[1].pane.clone();
        foreign.id = CardId::new();
        view.panes.push(foreign);
        store_view(&registry.db, &view);
        let candidates = record
            .chats
            .iter()
            .map(|chat| chat.terminal.as_ref().unwrap().id)
            .collect();
        let pins_before = registry.pinned_terminals(&candidates).unwrap();
        assert_eq!(
            pins_before.len(),
            1,
            "only the competing pane is pinned before recovery"
        );
        assert!(
            registry
                .restore_update_floor_inner(&mut record)
                .unwrap_err()
                .contains("another owner")
        );
        assert!(record.presentations.iter().all(|saved| !saved.restored));
        assert_eq!(
            super::super::views::read(&registry.db, &agent.placement).unwrap(),
            view
        );
        let closed: u32 = registry
            .db
            .query_row("SELECT count(*) FROM agents WHERE closed=1", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(closed, 2, "the earlier restore must roll back too");
        assert_eq!(
            registry.pinned_terminals(&candidates).unwrap(),
            pins_before,
            "the earlier restored terminal pin must roll back too"
        );
    }

    #[test]
    fn restored_paired_chat_repins_its_terminal_until_a_genuine_close() {
        let (mut registry, mut record, agent) = paired_fixture();
        let terminal = record.chats[0].terminal.as_ref().unwrap().id;
        let candidates = std::collections::BTreeSet::from([terminal]);
        assert_eq!(registry.pinned_terminals(&candidates).unwrap(), candidates);
        registry.capture_update_floor(&mut record).unwrap();
        registry.close_agent(&agent.origin, agent.id).unwrap();
        assert!(registry.pinned_terminals(&candidates).unwrap().is_empty());
        registry.restore_update_floor_inner(&mut record).unwrap();
        assert_eq!(registry.pinned_terminals(&candidates).unwrap(), candidates);
        assert!(registry.agent_process_ended(agent.id).unwrap());
        registry.close_agent(&agent.origin, agent.id).unwrap();
        assert!(registry.pinned_terminals(&candidates).unwrap().is_empty());
        registry.restore_update_floor_inner(&mut record).unwrap();
        assert!(registry.pinned_terminals(&candidates).unwrap().is_empty());
        assert!(registry.agent(agent.id).unwrap().closed);
    }

    #[test]
    fn restoring_an_old_close_keeps_only_the_reviewed_pane_and_never_replays_work() {
        let (mut registry, mut record, agent) = fixture();
        registry.capture_update_floor(&mut record).unwrap();
        assert_eq!(record.presentations.len(), 1);
        let id = record.presentations[0].pane.id;
        close_presentation(&registry, &agent);
        registry.restore_update_floor_inner(&mut record).unwrap();
        let view = super::super::views::read(&registry.db, &agent.placement).unwrap();
        assert_eq!(view.panes.len(), 1);
        assert!(!view.retired.contains(&id));
        assert!(
            !registry
                .agent_for_session(record.chats[0].id)
                .unwrap()
                .unwrap()
                .closed
        );
        let state: String = registry
            .db
            .query_row("SELECT state FROM agent_runs", [], |row| row.get(0))
            .unwrap();
        assert_eq!(state, "cancelled");
        let authorities: u64 = registry
            .db
            .query_row("SELECT count(*) FROM agent_authorities", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(authorities, 0);
        let closed = registry.close_agent(&agent.origin, agent.id).unwrap();
        assert!(
            closed.closed,
            "a restored paused pane must retain normal close behavior"
        );
        let retired = super::super::views::read(&registry.db, &agent.placement).unwrap();
        assert!(retired.panes.iter().all(|pane| pane.id != id));
        assert!(retired.retired.contains(&id));
        registry.restore_update_floor_inner(&mut record).unwrap();
        let closed: bool = registry
            .db
            .query_row("SELECT closed FROM agents", [], |row| row.get(0))
            .unwrap();
        assert!(closed, "later actual closes must not be undone");
    }

    #[test]
    fn a_chat_reopened_since_its_close_does_not_get_its_old_pane_back() {
        let (mut registry, mut record, agent) = fixture();
        registry.capture_update_floor(&mut record).unwrap();
        close_presentation(&registry, &agent);
        // Reopened twice, so that its pane shows no direct successor.
        let mut reopened = record.chats[0].clone();
        for _ in 0..2 {
            let before = reopened.id;
            reopened.id = TerminalId::new();
            drop(
                registry
                    .succeed(reopened.id, before, None, |_| false)
                    .unwrap(),
            );
        }
        let mut view = super::super::views::read(&registry.db, &agent.placement).unwrap();
        let mut pane = record.presentations[0].pane.clone();
        pane.id = CardId::new();
        pane.kind = CardKind::Chat(reopened);
        view.panes.push(pane);
        view.revision = super::super::views::store::next_revision(&registry.db).unwrap();
        store_view(&registry.db, &view);

        registry.restore_update_floor_inner(&mut record).unwrap();
        assert_eq!(
            super::super::views::read(&registry.db, &agent.placement).unwrap(),
            view
        );
        assert!(registry.agent(agent.id).unwrap().closed);
        assert!(record.presentations[0].restored, "it is not tried again");
    }

    #[test]
    fn an_old_update_floor_cannot_restore_into_a_recreated_scope() {
        use crate::workspace_model::{ChannelIncarnation, ModelEdit};

        let (mut registry, mut record, agent) = fixture();
        registry.capture_update_floor(&mut record).unwrap();
        let id = record.presentations[0].pane.id;
        close_presentation(&registry, &agent);
        let Scope::Channel(channel) = agent.placement else {
            panic!("fixture owns a channel");
        };
        let scope = Scope::Channel(channel);
        let model = registry.model().unwrap();
        let seen = registry.view_revision(&scope).unwrap();
        let retired = registry
            .apply_delta(&ModelEdit::RetireEmptyChannel {
                home: ChannelIncarnation {
                    registry: model.identity,
                    channel,
                    creation_ordinal: model.channel(channel).unwrap().ordinal,
                },
                expected_view_revision: seen,
            })
            .unwrap();
        assert!(retired.changed);
        registry
            .apply_delta(&ModelEdit::CreateChannel {
                id: channel,
                repository: "/work".into(),
                title: "Recreated channel".into(),
                title_source: Default::default(),
                checkout: None,
            })
            .unwrap();
        assert!(
            registry.model().unwrap().channel(channel).unwrap().ordinal
                > model.channel(channel).unwrap().ordinal
        );
        // The legacy seed can recreate a scoped tombstone, but it cannot
        // restore the original scope's authority to reopen this pane.
        registry
            .apply_delta(&ModelEdit::SeedView {
                scope: scope.clone(),
                panes: vec![],
                closed: vec![id],
            })
            .unwrap();
        let before = super::super::views::read(&registry.db, &scope).unwrap();
        assert_eq!(before.retired, vec![id]);
        registry.restore_update_floor_inner(&mut record).unwrap();
        assert_eq!(
            super::super::views::read(&registry.db, &scope).unwrap(),
            before
        );
        assert!(registry.agent(agent.id).unwrap().closed);
    }
}
