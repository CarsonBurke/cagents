use std::path::PathBuf;

use rusqlite::Connection;
use serde_json::{Value, json};
use tempfile::tempdir;

use crate::model::{
    CardId, CardKind, CardState, ChannelId, ChannelTitleSource, ChatDraftModel, DeviceLayout,
    Existence, HostIncarnation, HostSessionId, HostSessionProof, LineReveal, ProjectChannel,
    ProjectId, PullRequestView, RepositoryNavigation, RepositoryView, TerminalContinuity,
    TerminalExit, TerminalId, TerminalSession,
};

use super::{
    OPEN_EXISTENCE_JSON, SaveLane, StateStore, agent_workspace, boot, recipe,
    workspace_with_terminal,
};

fn read_card_json(store: &StateStore, card: CardId) -> Value {
    let raw: String = store
        .lock_inner()
        .unwrap()
        .connection
        .query_row(
            "SELECT content_json FROM cards WHERE card_id = ?1",
            [card.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    serde_json::from_str(&raw).unwrap()
}

fn read_metadata_json(store: &StateStore, key: &str) -> Value {
    let raw: String = store
        .lock_inner()
        .unwrap()
        .connection
        .query_row("SELECT value FROM metadata WHERE key = ?1", [key], |row| {
            row.get(0)
        })
        .unwrap();
    serde_json::from_str(&raw).unwrap()
}

fn patch_card_json(path: &std::path::Path, card: CardId, mutate: impl FnOnce(&mut Value)) {
    let connection = Connection::open(path).unwrap();
    let raw: String = connection
        .query_row(
            "SELECT content_json FROM cards WHERE card_id = ?1",
            [card.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    let mut value: Value = serde_json::from_str(&raw).unwrap();
    mutate(&mut value);
    connection
        .execute(
            "UPDATE cards SET content_json = ?1, content_hash = NULL WHERE card_id = ?2",
            rusqlite::params![value.to_string(), card.to_string()],
        )
        .unwrap();
}

fn patch_metadata_json(path: &std::path::Path, key: &str, mutate: impl FnOnce(&mut Value)) {
    let connection = Connection::open(path).unwrap();
    let raw: String = connection
        .query_row("SELECT value FROM metadata WHERE key = ?1", [key], |row| {
            row.get(0)
        })
        .unwrap();
    let mut value: Value = serde_json::from_str(&raw).unwrap();
    mutate(&mut value);
    connection
        .execute(
            "UPDATE metadata SET value = ?1 WHERE key = ?2",
            rusqlite::params![value.to_string(), key],
        )
        .unwrap();
}

#[test]
fn saving_cards_keeps_unknown_fields_and_drops_cleared_known_fields() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("state.sqlite3");
    let boot_id = boot("boot-keep-unknown-cards");
    let (mut workspace, mut chat_session) = agent_workspace(crate::agent::Provider::Claude);
    chat_session.proof = Some(HostSessionProof {
        host_session_id: HostSessionId::new("host-a"),
        boot_id: boot_id.clone(),
        host_incarnation: HostIncarnation::new("inc-a"),
    });
    chat_session.terminal = None;
    chat_session.native_continuity =
        crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
    let chat_card = workspace.cards[0].id;
    workspace.cards[0].kind = CardKind::Chat(chat_session.clone());

    let pr_card = CardId::new();
    workspace.cards.push(CardState {
        id: pr_card,
        generation: 0,
        title: "PRs".into(),
        width_fraction: 0.5,
        existence: Existence::Open,
        kind: CardKind::PullRequests(PullRequestView {
            repository: PathBuf::from("/tmp/repo"),
            selected_number: Some(12),
            file_panel_width: Some(240),
            file_panel_collapsed: Some(true),
        }),
    });

    let repo_card = CardId::new();
    workspace.cards.push(CardState {
        id: repo_card,
        generation: 0,
        title: "Repo".into(),
        width_fraction: 0.5,
        existence: Existence::Open,
        kind: CardKind::Repository(RepositoryView {
            project: ProjectId::new(),
            repository: PathBuf::from("/tmp/repo"),
            worktree: PathBuf::from("/tmp/repo"),
            selected_file: Some(PathBuf::from("src/lib.rs")),
            reveal: Some(LineReveal {
                line: 42,
                request: uuid::Uuid::new_v4(),
            }),
        }),
    });

    {
        let store = StateStore::open(&path, boot_id.clone()).unwrap();
        SaveLane::default().save(&store, &workspace).unwrap();
        store.shutdown().unwrap();
    }

    // Simulate a newer release writing additional top-level and nested fields.
    patch_card_json(&path, chat_card, |value| {
        value["future_chat_flag"] = json!(true);
        value["launch"]["future_launch_opt"] = json!("v2");
        value["native_continuity"]["RetainedClaudeActor"]["future_actor"] = json!(7);
    });
    patch_card_json(&path, pr_card, |value| {
        value["future_pr_tab"] = json!("checks");
        value["future_nested"] = json!({"depth": 2});
    });
    patch_card_json(&path, repo_card, |value| {
        value["future_repo_mode"] = json!("blame");
    });

    let store = StateStore::open(&path, boot_id).unwrap();
    let mut restored = store
        .load_workspace_restored(workspace.id, None)
        .unwrap()
        .unwrap()
        .state;
    let mut lane = SaveLane {
        workspace: restored.generation,
        cards: restored
            .cards
            .iter()
            .map(|card| (card.id, card.generation))
            .collect(),
    };

    // Edit known fields, clear skip_serializing_if Option fields, and update card title.
    for card in &mut restored.cards {
        if card.id == chat_card {
            card.title = "Updated chat".into();
        } else if card.id == pr_card {
            if let CardKind::PullRequests(view) = &mut card.kind {
                view.selected_number = Some(99);
                view.file_panel_width = None;
                view.file_panel_collapsed = None;
            }
        } else if card.id == repo_card
            && let CardKind::Repository(view) = &mut card.kind
        {
            view.selected_file = None;
            view.reveal = None;
        }
    }
    lane.save(&store, &restored).unwrap();

    let saved_chat = read_card_json(&store, chat_card);
    assert_eq!(saved_chat["future_chat_flag"], json!(true));
    assert_eq!(saved_chat["launch"]["future_launch_opt"], json!("v2"));
    assert_eq!(
        saved_chat["native_continuity"]["RetainedClaudeActor"]["protocol"],
        json!(2)
    );
    assert_eq!(
        saved_chat["native_continuity"]["RetainedClaudeActor"]["future_actor"],
        json!(7)
    );

    let saved_pr = read_card_json(&store, pr_card);
    assert_eq!(saved_pr["selected_number"], json!(99));
    assert_eq!(saved_pr["future_pr_tab"], json!("checks"));
    assert_eq!(saved_pr["future_nested"], json!({"depth": 2}));
    assert!(
        saved_pr.get("file_panel_width").is_none(),
        "cleared skip_serializing_if Option field must not be resurrected: {saved_pr}"
    );
    assert!(
        saved_pr.get("file_panel_collapsed").is_none(),
        "cleared skip_serializing_if Option field must not be resurrected: {saved_pr}"
    );

    let saved_repo = read_card_json(&store, repo_card);
    assert_eq!(saved_repo["future_repo_mode"], json!("blame"));
    assert!(
        saved_repo.get("selected_file").is_none(),
        "cleared selected_file must not be resurrected: {saved_repo}"
    );
    assert!(
        saved_repo.get("reveal").is_none(),
        "cleared reveal must not be resurrected: {saved_repo}"
    );

    // Switching native_continuity variant must drop the old variant's unknown fields
    // while keeping top-level and unrelated nested unknown fields.
    for card in &mut restored.cards {
        if card.id == chat_card
            && let CardKind::Chat(session) = &mut card.kind
        {
            session.native_continuity = crate::chat::NativeContinuity::ReconnectOnly;
        }
    }
    lane.save(&store, &restored).unwrap();
    let switched_chat = read_card_json(&store, chat_card);
    assert_eq!(switched_chat["native_continuity"], json!("ReconnectOnly"));
    assert_eq!(switched_chat["future_chat_flag"], json!(true));
    assert_eq!(switched_chat["launch"]["future_launch_opt"], json!("v2"));

    // Reopening a fresh store (no SettledCard cache) and flushing unchanged state
    // over rows with populated content_hash + unknown fields must keep the unknown
    // fields without bumping generations.
    store.shutdown().unwrap();
    let reopened = StateStore::open(&path, boot("boot-keep-unknown-cards")).unwrap();
    let fresh_restored = reopened
        .load_workspace_restored(workspace.id, None)
        .unwrap()
        .unwrap()
        .state;
    let mut fresh_lane = SaveLane {
        workspace: fresh_restored.generation,
        cards: fresh_restored
            .cards
            .iter()
            .map(|card| (card.id, card.generation))
            .collect(),
    };
    let before_gens = fresh_lane.cards.clone();
    let unchanged_commit = fresh_lane.save(&reopened, &fresh_restored).unwrap();
    assert_eq!(unchanged_commit.card_generations, before_gens);
    assert_eq!(
        read_card_json(&reopened, pr_card)["future_pr_tab"],
        json!("checks")
    );
    assert_eq!(
        read_card_json(&reopened, chat_card)["future_chat_flag"],
        json!(true)
    );
}

#[test]
fn saving_terminal_keeps_unknown_recipe_and_drops_switched_continuity_fields() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("state.sqlite3");
    let boot_id = boot("boot-keep-unknown-terminal");
    let workspace = workspace_with_terminal(&boot_id);
    let card_id = workspace.cards[0].id;
    let CardKind::Terminal(terminal) = &workspace.cards[0].kind else {
        unreachable!()
    };
    let terminal_id = terminal.id;
    let proof = terminal.continuity.live_proof();
    {
        let store = StateStore::open(&path, boot_id.clone()).unwrap();
        SaveLane::default().save(&store, &workspace).unwrap();
        store.shutdown().unwrap();
    }

    {
        let connection = Connection::open(&path).unwrap();
        let (recipe_raw, continuity_raw): (String, String) = connection
            .query_row(
                "SELECT recipe_json, continuity_json FROM terminal_recipes WHERE terminal_id = ?1",
                [terminal_id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        let mut recipe_val: Value = serde_json::from_str(&recipe_raw).unwrap();
        recipe_val["future_recipe_flag"] = json!("preserve-me");
        let mut continuity_val: Value = serde_json::from_str(&continuity_raw).unwrap();
        continuity_val["live"]["future_live_metric"] = json!(123);
        connection
            .execute(
                "UPDATE terminal_recipes SET recipe_json = ?1, continuity_json = ?2 WHERE terminal_id = ?3",
                rusqlite::params![
                    recipe_val.to_string(),
                    continuity_val.to_string(),
                    terminal_id.to_string(),
                ],
            )
            .unwrap();
        connection
            .execute(
                "UPDATE cards SET content_hash = NULL WHERE card_id = ?1",
                [card_id.to_string()],
            )
            .unwrap();
    }

    let store = StateStore::open(&path, boot_id).unwrap();
    let mut restored = store
        .load_workspace_restored(workspace.id, proof.as_ref())
        .unwrap()
        .unwrap()
        .state;
    let mut lane = SaveLane {
        workspace: restored.generation,
        cards: restored
            .cards
            .iter()
            .map(|card| (card.id, card.generation))
            .collect(),
    };

    // Title edit while still Live keeps both unknown fields.
    restored.cards[0].title = "Renamed shell".into();
    lane.save(&store, &restored).unwrap();
    let (recipe_after, continuity_after): (String, String) = store
        .lock_inner()
        .unwrap()
        .connection
        .query_row(
            "SELECT recipe_json, continuity_json FROM terminal_recipes WHERE terminal_id = ?1",
            [terminal_id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let recipe_val: Value = serde_json::from_str(&recipe_after).unwrap();
    let continuity_val: Value = serde_json::from_str(&continuity_after).unwrap();
    assert_eq!(recipe_val["future_recipe_flag"], json!("preserve-me"));
    assert_eq!(continuity_val["live"]["future_live_metric"], json!(123));

    // Switching continuity to Exited drops Live's unknown field while keeping recipe's.
    let CardKind::Terminal(terminal) = &mut restored.cards[0].kind else {
        unreachable!()
    };
    terminal.continuity = TerminalContinuity::Exited {
        last_exit: TerminalExit {
            code: Some(0),
            signal: None,
            occurred_at_unix_ms: 1_780_000_000_000,
        },
    };
    lane.save(&store, &restored).unwrap();
    let (recipe_final, continuity_final): (String, String) = store
        .lock_inner()
        .unwrap()
        .connection
        .query_row(
            "SELECT recipe_json, continuity_json FROM terminal_recipes WHERE terminal_id = ?1",
            [terminal_id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let recipe_val: Value = serde_json::from_str(&recipe_final).unwrap();
    let continuity_val: Value = serde_json::from_str(&continuity_final).unwrap();
    assert_eq!(recipe_val["future_recipe_flag"], json!("preserve-me"));
    assert!(continuity_val.get("live").is_none());
    assert!(continuity_val.get("exited").is_some());
}

#[test]
fn chat_identity_updates_keep_unknown_only_for_same_conversation() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("state.sqlite3");
    let boot_id = boot("boot-keep-unknown-chat-id");
    let (mut workspace, mut session) = agent_workspace(crate::agent::Provider::Claude);
    session.launch.session_id = None;
    session.proof = None;
    session.terminal = None;
    let card_id = workspace.cards[0].id;
    let original_id = session.id;
    workspace.cards[0].kind = CardKind::Chat(session.clone());
    {
        let store = StateStore::open(&path, boot_id.clone()).unwrap();
        SaveLane::default().save(&store, &workspace).unwrap();
        store.shutdown().unwrap();
    }

    patch_card_json(&path, card_id, |value| {
        value["future_chat_meta"] = json!("from-newer");
    });

    let store = StateStore::open(&path, boot_id).unwrap();
    // Updating the same conversation ID preserves unknown fields.
    let mut same_id_canonical = session.clone();
    same_id_canonical
        .launch
        .recipe
        .arguments
        .push("--verbose".into());
    same_id_canonical.proof = Some(HostSessionProof {
        host_session_id: HostSessionId::new("host-b"),
        boot_id: boot("boot-keep-unknown-chat-id"),
        host_incarnation: HostIncarnation::new("inc-b"),
    });
    store
        .adopt_chat_identity(card_id, original_id, &same_id_canonical)
        .unwrap();
    let after_same_id = read_card_json(&store, card_id);
    assert_eq!(after_same_id["future_chat_meta"], json!("from-newer"));

    // Replacing with a brand-new conversation ID must not carry over old unknown fields.
    let mut fresh = session;
    fresh.id = TerminalId::new();
    store
        .replace_chat_identity(card_id, original_id, &fresh)
        .unwrap();
    let after_new_id = read_card_json(&store, card_id);
    assert!(
        after_new_id.get("future_chat_meta").is_none(),
        "new conversation identity must not inherit old conversation's unknown fields: {after_new_id}"
    );
}

#[test]
fn unreadable_future_card_variant_stays_untouched_when_saving_other_cards() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("state.sqlite3");
    let boot_id = boot("boot-keep-unknown-unrestored");
    let (mut workspace, mut unreadable_session) = agent_workspace(crate::agent::Provider::Claude);
    unreadable_session.launch.session_id = None;
    unreadable_session.proof = None;
    unreadable_session.terminal = None;
    let unreadable_card = workspace.cards[0].id;
    let unreadable_session_id = unreadable_session.id;
    workspace.cards[0].kind = CardKind::Chat(unreadable_session);

    let readable_card = CardId::new();
    workspace.cards.push(CardState {
        id: readable_card,
        generation: 0,
        title: "PRs".into(),
        width_fraction: 0.5,
        existence: Existence::Open,
        kind: CardKind::PullRequests(PullRequestView {
            repository: PathBuf::from("/tmp/repo"),
            selected_number: Some(1),
            file_panel_width: None,
            file_panel_collapsed: None,
        }),
    });
    workspace.chat_draft_models.insert(
        unreadable_card,
        ChatDraftModel {
            session: unreadable_session_id,
            provider: crate::agent::Provider::Claude,
            model: Some("claude-sonnet".into()),
            reasoning: None,
        },
    );
    {
        let store = StateStore::open(&path, boot_id.clone()).unwrap();
        SaveLane::default().save(&store, &workspace).unwrap();
        store.shutdown().unwrap();
    }

    // Write a future native_continuity variant that this build cannot deserialize,
    // plus an unknown field on the readable PR card.
    let future_chat_json = json!({
        "id": TerminalId::new(),
        "launch": {
            "provider": "claude",
            "recipe": recipe(),
            "session_id": null,
            "draft_model": null
        },
        "proof": null,
        "native_continuity": {"FutureContinuity": {"version": 99}},
        "future_extra": "untouched"
    })
    .to_string();
    {
        let connection = Connection::open(&path).unwrap();
        connection
            .execute(
                "UPDATE cards SET content_json = ?1, content_hash = NULL WHERE card_id = ?2",
                rusqlite::params![future_chat_json, unreadable_card.to_string()],
            )
            .unwrap();
    }
    patch_card_json(&path, readable_card, |value| {
        value["future_pr_field"] = json!("keep-me");
    });

    let store = StateStore::open(&path, boot_id).unwrap();
    let restored = store
        .load_workspace_restored(workspace.id, None)
        .unwrap()
        .unwrap();
    assert_eq!(restored.warnings.len(), 1);
    assert!(restored.unrestored.contains_key(&unreadable_card));
    let unrestored_generation = restored.unrestored[&unreadable_card];

    let mut state = restored.state;
    state.cards[0].title = "Updated PRs".into();
    let mut lane = SaveLane {
        workspace: state.generation,
        cards: state
            .cards
            .iter()
            .map(|card| (card.id, card.generation))
            .chain(restored.unrestored)
            .collect(),
    };
    lane.save(&store, &state).unwrap();

    // Unreadable future card row stays completely untouched.
    let (gen_after, existence_after, content_after): (i64, String, String) = store
        .lock_inner()
        .unwrap()
        .connection
        .query_row(
            "SELECT generation, existence_json, content_json FROM cards WHERE card_id = ?1",
            [unreadable_card.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(u64::try_from(gen_after).unwrap(), unrestored_generation);
    assert_eq!(existence_after, OPEN_EXISTENCE_JSON);
    assert_eq!(content_after, future_chat_json);
    let models_key = format!("workspace:{}:navigation:chat_draft_models", workspace.id);
    assert_eq!(
        read_metadata_json(&store, &models_key)[unreadable_card.to_string()]["model"],
        json!("claude-sonnet")
    );

    // Readable card kept its unknown field too.
    assert_eq!(
        read_card_json(&store, readable_card)["future_pr_field"],
        json!("keep-me")
    );
}

#[test]
fn saving_navigation_and_device_layouts_keeps_unknown_and_drops_cleared_fields() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("state.sqlite3");
    let boot_id = boot("boot-keep-unknown-nav");
    let (mut workspace, mut chat_session) = agent_workspace(crate::agent::Provider::Claude);
    chat_session.launch.session_id = None;
    chat_session.proof = None;
    chat_session.terminal = None;
    let chat_card = workspace.cards[0].id;
    workspace.cards[0].kind = CardKind::Chat(chat_session.clone());

    let repo_card = CardId::new();
    workspace.cards.push(CardState {
        id: repo_card,
        generation: 0,
        title: "Repo".into(),
        width_fraction: 0.5,
        existence: Existence::Open,
        kind: CardKind::Repository(RepositoryView {
            project: ProjectId::new(),
            repository: PathBuf::from("/tmp/repo"),
            worktree: PathBuf::from("/tmp/repo"),
            selected_file: None,
            reveal: None,
        }),
    });

    let project_id = ProjectId::new();
    let channel_one = ChannelId::new();
    workspace.channels.push(ProjectChannel {
        id: channel_one,
        project_id,
        title: "Channel One".into(),
        title_source: ChannelTitleSource::Agent,
        ordinal: 1,
        checkout: Some(PathBuf::from("/tmp/wt-one")),
        shared: true,
        cards: vec![chat_card, repo_card],
        focused: Some(chat_card),
    });
    workspace.active_channel = Some(channel_one);
    workspace.chat_draft_models.insert(
        chat_card,
        ChatDraftModel {
            session: chat_session.id,
            provider: crate::agent::Provider::Claude,
            model: Some("claude-sonnet".into()),
            reasoning: Some("high".into()),
        },
    );
    workspace.repository_navigation.insert(
        repo_card,
        RepositoryNavigation {
            project: project_id,
            worktree: PathBuf::from("/tmp/repo"),
            selected_file: Some(PathBuf::from("src/main.rs")),
            editor: None,
        },
    );

    // Readable device layout with non-binary-exact f32 width_fraction, plus a Terminal card
    // that will later switch to Chat with the same TerminalId.
    let device_one: crate::device::DeviceId = uuid::Uuid::new_v4().to_string().parse().unwrap();
    let device_two: crate::device::DeviceId = uuid::Uuid::new_v4().to_string().parse().unwrap();
    let remote_channel = ChannelId::new();
    let remote_card = CardId::new();
    let remote_terminal = TerminalId::new();
    workspace.device_layouts.insert(
        device_one,
        DeviceLayout {
            channels: vec![ProjectChannel {
                id: remote_channel,
                project_id,
                title: "Remote Channel".into(),
                title_source: ChannelTitleSource::Manual,
                ordinal: 0,
                checkout: None,
                shared: true,
                cards: vec![remote_card],
                focused: Some(remote_card),
            }],
            cards: vec![CardState {
                id: remote_card,
                generation: 1,
                title: "Remote Shell".into(),
                width_fraction: 0.3,
                existence: Existence::Open,
                kind: CardKind::Terminal(TerminalSession {
                    id: remote_terminal,
                    owned_codex_listener: None,
                    recovery_origin: None,
                    predecessor: None,
                    launch: recipe(),
                    transcript_path: None,
                    resume_hint: None,
                    continuity: TerminalContinuity::RelaunchAvailable {
                        recipe: recipe(),
                        last_exit: None,
                    },
                }),
            }],
        },
    );

    {
        let store = StateStore::open(&path, boot_id.clone()).unwrap();
        SaveLane::default().save(&store, &workspace).unwrap();
        store.shutdown().unwrap();
    }

    let threads_key = format!("workspace:{}:navigation:threads", workspace.id);
    let models_key = format!("workspace:{}:navigation:chat_draft_models", workspace.id);
    let repo_nav_key = format!(
        "workspace:{}:navigation:repository_navigation",
        workspace.id
    );
    let layouts_key = format!("workspace:{}:device_layouts", workspace.id);

    patch_metadata_json(&path, &threads_key, |value| {
        value[0]["future_channel_color"] = json!("blue");
    });
    patch_metadata_json(&path, &models_key, |value| {
        value[chat_card.to_string()]["future_thinking_budget"] = json!(4096);
    });
    patch_metadata_json(&path, &repo_nav_key, |value| {
        value[repo_card.to_string()]["future_column"] = json!(15);
    });
    let unreadable_device_layout = json!({
        "channels": [],
        "cards": [{
            "id": CardId::new(),
            "generation": 1,
            "title": "Future",
            "width_fraction": 0.5,
            "existence": "open",
            "kind": {"kind": "future_pane_kind", "v": 1}
        }]
    });
    patch_metadata_json(&path, &layouts_key, |value| {
        let d1 = &mut value[device_one.to_string()];
        d1["future_layout_flag"] = json!("keep-layout");
        d1["channels"][0]["future_remote_ch"] = json!(true);
        d1["cards"][0]["future_card_meta"] = json!("keep-card");
        d1["cards"][0]["kind"]["future_terminal_only"] = json!("drop-on-switch");
        value[device_two.to_string()] = unreadable_device_layout.clone();
    });

    let store = StateStore::open(&path, boot_id).unwrap();
    let restored = store
        .load_workspace_restored(workspace.id, None)
        .unwrap()
        .unwrap();
    assert_eq!(restored.unread_device_layouts, 1);
    let mut state = restored.state;
    let mut lane = SaveLane {
        workspace: state.generation,
        cards: state
            .cards
            .iter()
            .map(|card| (card.id, card.generation))
            .collect(),
    };

    // Mutate Channel One (clear checkout, change Agent -> Manual) AND append Channel Two.
    state.channels[0].title = "Renamed Channel One".into();
    state.channels[0].title_source = ChannelTitleSource::Manual;
    state.channels[0].checkout = None;
    let channel_two = ChannelId::new();
    state.channels.push(ProjectChannel {
        id: channel_two,
        project_id,
        title: "Channel Two".into(),
        title_source: ChannelTitleSource::Manual,
        ordinal: 2,
        checkout: None,
        shared: false,
        cards: Vec::new(),
        focused: None,
    });

    // Clear reasoning on chat_draft_models and selected_file on repository_navigation.
    state
        .chat_draft_models
        .get_mut(&chat_card)
        .unwrap()
        .reasoning = None;
    state
        .repository_navigation
        .get_mut(&repo_card)
        .unwrap()
        .selected_file = None;

    // On Device One, switch remote_card from CardKind::Terminal to CardKind::Chat
    // keeping the SAME TerminalId so we verify internally-tagged `kind` switching!
    let d1_layout = state.device_layouts.get_mut(&device_one).unwrap();
    d1_layout.channels[0].title = "Updated Remote Channel".into();
    let mut remote_chat = chat_session;
    remote_chat.id = remote_terminal;
    d1_layout.cards[0].kind = CardKind::Chat(remote_chat);

    lane.save(&store, &state).unwrap();

    // Verify navigation:threads preserved Channel One's unknown field even as length grew,
    // and did not resurrect cleared `checkout` or `agent_named`.
    let threads = read_metadata_json(&store, &threads_key);
    assert_eq!(threads.as_array().unwrap().len(), 2);
    assert_eq!(threads[0]["title"], json!("Renamed Channel One"));
    assert_eq!(threads[0]["future_channel_color"], json!("blue"));
    assert!(
        threads[0].get("checkout").is_none(),
        "cleared checkout must not be resurrected: {}",
        threads[0]
    );
    assert!(
        threads[0].get("agent_named").is_none(),
        "cleared agent_named must not be resurrected: {}",
        threads[0]
    );

    // Verify chat_draft_models and repository_navigation preserved unknown fields
    // and did not resurrect cleared optional fields.
    let models = read_metadata_json(&store, &models_key);
    let model_entry = &models[chat_card.to_string()];
    assert_eq!(model_entry["future_thinking_budget"], json!(4096));
    assert!(
        model_entry["reasoning"].is_null(),
        "cleared reasoning must not be resurrected: {model_entry}"
    );

    let repo_nav = read_metadata_json(&store, &repo_nav_key);
    let nav_entry = &repo_nav[repo_card.to_string()];
    assert_eq!(nav_entry["future_column"], json!(15));
    assert!(nav_entry["selected_file"].is_null());

    // Verify device_layouts preserved unknown fields on Device One's layout/channel/card,
    // dropped old variant's unknown field when CardKind switched terminal -> chat,
    // and preserved Device Two's unreadable future layout untouched.
    let layouts = read_metadata_json(&store, &layouts_key);
    let d1 = &layouts[device_one.to_string()];
    assert_eq!(d1["future_layout_flag"], json!("keep-layout"));
    assert_eq!(d1["channels"][0]["title"], json!("Updated Remote Channel"));
    assert_eq!(d1["channels"][0]["future_remote_ch"], json!(true));
    assert_eq!(d1["cards"][0]["future_card_meta"], json!("keep-card"));
    assert_eq!(d1["cards"][0]["kind"]["kind"], json!("chat"));
    assert!(
        d1["cards"][0]["kind"].get("future_terminal_only").is_none(),
        "switched CardKind variant must not carry over old variant's unknown field: {}",
        d1["cards"][0]["kind"]
    );
    assert_eq!(layouts[device_two.to_string()], unreadable_device_layout);
}
