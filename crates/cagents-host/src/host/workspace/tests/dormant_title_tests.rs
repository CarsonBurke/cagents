//! A channel that shows no name takes its conversation's title at start
//! without its chat being revived, as schema 61 left the main checkout's.
use super::*;
use crate::model::ChannelTitleSource::{Manual, Prompt};
use serde_json::json;
use std::{
    io::Write as _,
    path::{Path, PathBuf},
};

const CONVERSATION: &str = "0199a2b4-5c6d-7e8f-9a0b-1c2d3e4f5a6b";

/// A Claude conversation saved under `home`, ran in `cwd`, and not resident
/// in the daemon.
fn dormant_chat(host: &SharedHost, home: &Path, cwd: &Path) -> crate::chat::Session {
    crate::chat::Session {
        id: TerminalId::new(),
        proof: Some(host.lock().unwrap().proof().clone()),
        terminal: None,
        native_continuity: Default::default(),
        owned_codex_listener: None,
        launch: crate::chat::Launch {
            provider: crate::agent::Provider::Claude,
            recipe: LaunchRecipe {
                program: "claude".into(),
                arguments: Vec::new(),
                working_directory: cwd.to_owned(),
                environment: [("HOME".into(), home.to_string_lossy().into_owned())].into(),
                unset_environment: Default::default(),
            },
            session_id: Some(CONVERSATION.into()),
            draft_model: None,
        },
    }
}

/// Writes the conversation's transcript, whose first task is `prompt`.
fn transcript(home: &Path, cwd: &Path, prompt: &str) {
    let folder: String = cwd
        .to_str()
        .unwrap()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let path = home
        .join(".claude/projects")
        .join(folder)
        .join(format!("{CONVERSATION}.jsonl"));
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut file = std::fs::File::create(path).unwrap();
    for text in ["hi", prompt, "Later task"] {
        let record = json!({"type":"user","sessionId":CONVERSATION,"cwd":cwd,"message":{"role":"user","content":text}});
        writeln!(file, "{record}").unwrap();
    }
}

fn pane(title: &str, kind: CardKind, scope: &Path) -> Pane {
    Pane {
        id: CardId::new(),
        title: title.into(),
        user_title: None,
        agent_title: None,
        pending_terminal_start: false,
        width_fraction: 1.,
        scope: Some(scope.into()),
        kind,
    }
}

struct Workspace {
    directory: tempfile::TempDir,
    host: SharedHost,
    root: PathBuf,
    home: PathBuf,
}

impl Workspace {
    fn new() -> Self {
        let (directory, host, _) = fixture();
        let root = directory.path().canonicalize().unwrap();
        let home = root.join("home");
        edit_delta(&host, 1, open_project(&root)).unwrap();
        Self {
            directory,
            host,
            root,
            home,
        }
    }

    /// A channel holding `panes`, then titled `title` from `source`: seeding
    /// a view with a new primary conversation clears an inferred title.
    fn channel(
        &self,
        title: &str,
        source: crate::model::ChannelTitleSource,
        panes: Vec<Pane>,
    ) -> crate::model::ChannelId {
        let id = crate::model::ChannelId::new();
        edit_delta(
            &self.host,
            1,
            ModelEdit::CreateChannel {
                id,
                repository: self.root.clone(),
                title: String::new(),
                title_source: Manual,
                checkout: None,
            },
        )
        .unwrap();
        edit_delta(
            &self.host,
            1,
            ModelEdit::SeedView {
                scope: Scope::Channel(id),
                panes,
                closed: Vec::new(),
            },
        )
        .unwrap();
        // A channel seeded with its first conversation takes an empty
        // inferred name; clearing it again leaves the empty given name a
        // person, or schema 61, leaves.
        if title.is_empty() && source == Manual {
            edit_delta(
                &self.host,
                1,
                ModelEdit::RetitleChannel {
                    id,
                    title: String::new(),
                },
            )
            .unwrap();
        }
        if !title.is_empty() {
            let edit = match source {
                Manual => ModelEdit::RetitleChannel {
                    id,
                    title: title.into(),
                },
                source => ModelEdit::SuggestChannelTitle {
                    id,
                    title: title.into(),
                    source,
                },
            };
            edit_delta(&self.host, 1, edit).unwrap();
        }
        id
    }

    /// A channel its provider named `title`, whose primary conversation was
    /// then replaced by `panes`, which clears an inferred name.
    fn replaced(&self, title: &str, panes: Vec<Pane>) -> crate::model::ChannelId {
        let id = crate::model::ChannelId::new();
        for edit in [
            ModelEdit::CreateChannel {
                id,
                repository: self.root.clone(),
                title: String::new(),
                title_source: Manual,
                checkout: None,
            },
            ModelEdit::SuggestChannelTitle {
                id,
                title: title.into(),
                source: crate::model::ChannelTitleSource::Provider,
            },
            ModelEdit::SeedView {
                scope: Scope::Channel(id),
                panes,
                closed: Vec::new(),
            },
        ] {
            edit_delta(&self.host, 1, edit).unwrap();
        }
        id
    }

    fn chat(&self, title: &str) -> Pane {
        let session = dormant_chat(&self.host, &self.home, &self.root);
        pane(title, CardKind::Chat(session), &self.root)
    }

    fn name(&self, id: crate::model::ChannelId) -> (String, crate::model::ChannelTitleSource) {
        let model = snapshot(&self.host, None).unwrap();
        let channel = model.channel(id).unwrap();
        (channel.title.clone(), channel.title_source)
    }

    /// Starts the titler, as the daemon does once its registry is open, and
    /// waits until it has looked at every channel it offered itself.
    fn start_titler(&self) {
        titles::install(&self.host);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let idle = self.host.services().channel_titles().unwrap().idle();
            if idle {
                break;
            }
            assert!(Instant::now() < deadline, "the titler never caught up");
            thread::sleep(Duration::from_millis(5));
        }
    }
}

/// A channel whose conversation is not resident takes the title its pane kept
/// from when it was last shown.
#[test]
fn a_dormant_conversation_names_its_unnamed_channel_at_start() {
    let workspace = Workspace::new();
    let id = workspace.channel(
        "",
        Manual,
        vec![workspace.chat("Fix the flaky parser test")],
    );
    assert_eq!(workspace.name(id), (String::new(), Manual));

    workspace.start_titler();
    assert_eq!(
        workspace.name(id),
        ("Fix the flaky parser test".into(), Prompt)
    );
}

/// A title the store was too busy to take is offered again, not forgotten.
#[test]
fn a_title_a_busy_store_refused_names_its_channel_once_it_is_free() {
    use std::sync::atomic::{AtomicBool, Ordering};
    static REFUSED: AtomicBool = AtomicBool::new(false);
    fn refuse(_: i32) -> bool {
        REFUSED.store(true, Ordering::Release);
        false
    }

    let workspace = Workspace::new();
    let id = workspace.channel(
        "",
        Manual,
        vec![workspace.chat("Fix the flaky parser test")],
    );
    writer(&workspace.host)
        .unwrap()
        .lock()
        .unwrap()
        .set_busy_handler_for_test(Some(refuse))
        .unwrap();
    let other =
        rusqlite::Connection::open(workspace.directory.path().join("model.sqlite3")).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();

    titles::install(&workspace.host);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !REFUSED.load(Ordering::Acquire) {
        assert!(Instant::now() < deadline, "the titler never tried");
        thread::sleep(Duration::from_millis(5));
    }
    other.execute_batch("ROLLBACK").unwrap();
    while workspace.name(id).0.is_empty() {
        assert!(Instant::now() < deadline, "the title was forgotten");
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        workspace.name(id),
        ("Fix the flaky parser test".into(), Prompt)
    );
}

/// A pane that kept only its provider's placeholder names the channel from its
/// transcript's opening task instead, read without reviving the chat.
#[test]
fn a_dormant_conversation_without_a_kept_title_is_named_by_its_opening() {
    let workspace = Workspace::new();
    transcript(
        &workspace.home,
        &workspace.root,
        "Fix the token refresh race in the auth client",
    );
    let placeholder = crate::agent::Provider::Claude.chat_title();
    let id = workspace.channel("", Manual, vec![workspace.chat(placeholder)]);

    workspace.start_titler();
    let deadline = Instant::now() + Duration::from_secs(5);
    while workspace.name(id).0.is_empty() {
        assert!(Instant::now() < deadline, "the opening never named it");
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        workspace.name(id),
        (
            "Fix the token refresh race in the auth client".into(),
            Prompt
        )
    );
    assert!(workspace.host.lock().unwrap().chats.is_empty());
}

/// A channel holding only terminals has no conversation to name it, and one a
/// person named, or one already named by its conversation, keeps its name.
#[test]
fn a_dormant_title_names_no_terminal_channel_and_replaces_no_name() {
    let workspace = Workspace::new();
    let (session, _terminal) = terminal(&workspace.host, &workspace.root, "sleep 30");
    let terminals = workspace.channel(
        "",
        Manual,
        vec![pane(
            "fish · src",
            CardKind::Terminal(session),
            &workspace.root,
        )],
    );
    let named = workspace.channel("Release", Manual, vec![workspace.chat("Fix the parser")]);
    let titled = workspace.channel(
        "Earlier provider title",
        crate::model::ChannelTitleSource::Provider,
        vec![workspace.chat("Fix the parser")],
    );

    workspace.start_titler();
    assert_eq!(workspace.name(terminals), (String::new(), Manual));
    assert_eq!(workspace.name(named), ("Release".into(), Manual));
    assert_eq!(
        workspace.name(titled),
        (
            "Earlier provider title".into(),
            crate::model::ChannelTitleSource::Provider
        )
    );
    drop(workspace.directory);
}

/// After its primary conversation is replaced, a pane still carries the
/// previous conversation's title until the new one is named, so only the new
/// conversation's own transcript names the channel.
#[test]
fn a_replaced_conversation_names_its_channel_only_by_its_own_opening() {
    let workspace = Workspace::new();
    let stale = workspace.replaced(
        "Fix the flaky parser test",
        vec![workspace.chat("Fix the flaky parser test")],
    );
    assert_eq!(workspace.name(stale), (String::new(), Prompt));
    workspace.start_titler();
    assert_eq!(workspace.name(stale), (String::new(), Prompt));

    let workspace = Workspace::new();
    transcript(
        &workspace.home,
        &workspace.root,
        "Add retries to the sync worker",
    );
    let replaced = workspace.replaced(
        "Fix the flaky parser test",
        vec![workspace.chat("Fix the flaky parser test")],
    );
    workspace.start_titler();
    assert_eq!(
        workspace.name(replaced),
        ("Add retries to the sync worker".into(), Prompt)
    );
}

/// An opening read while the view changed still names the channel at the
/// view's new revision, but not once the pane holds another conversation.
#[test]
fn an_opening_read_names_the_channel_across_an_unrelated_view_edit() {
    let workspace = Workspace::new();
    let placeholder = crate::agent::Provider::Claude.chat_title();
    let chat = workspace.chat(placeholder);
    let id = workspace.channel("", Manual, vec![chat.clone()]);
    let dormant = titles::refresh(
        &workspace.host,
        titles::Target::Channel(id),
        &mut Default::default(),
    )
    .unwrap()
    .expect("a dormant conversation with nothing kept");
    let (view, _) = snapshot_view(&workspace.host, id);
    let mut narrower = chat.clone();
    narrower.width_fraction = 0.5;
    edit_delta(
        &workspace.host,
        1,
        ModelEdit::ChangeView {
            scope: Scope::Channel(id),
            expected_revision: view.revision,
            operation: uuid::Uuid::new_v4(),
            change: crate::workspace_model::views::Change::Update {
                before: chat,
                pane: narrower,
            },
        },
    )
    .unwrap();
    assert!(snapshot_view(&workspace.host, id).0.revision > view.revision);

    let other = titles::Dormant::of_conversation(
        titles::refresh(
            &workspace.host,
            titles::Target::Channel(id),
            &mut Default::default(),
        )
        .unwrap()
        .unwrap(),
        "another-conversation",
    );
    titles::name_dormant(&workspace.host, &other, "Another task".into()).unwrap();
    assert_eq!(workspace.name(id), (String::new(), Manual));

    titles::name_dormant(
        &workspace.host,
        &dormant,
        "Add retries to the sync worker".into(),
    )
    .unwrap();
    assert_eq!(
        workspace.name(id),
        ("Add retries to the sync worker".into(), Prompt)
    );
}

/// The window's fallback titles for an agent's pane, and any provider's
/// placeholder, including the earlier "Native chat", are not a conversation's
/// name.
#[test]
fn an_agent_pane_title_or_placeholder_names_no_channel() {
    let workspace = Workspace::new();
    let provider = crate::agent::Provider::Claude;
    let named = [
        "Agent",
        "Automation",
        provider.chat_title(),
        provider.label(),
        "Native chat",
        "Codex chat",
    ]
    .map(|title| workspace.channel("", Manual, vec![workspace.chat(title)]));
    workspace.start_titler();
    for id in named {
        assert_eq!(workspace.name(id), (String::new(), Manual));
    }
}

fn snapshot_view(
    host: &SharedHost,
    id: crate::model::ChannelId,
) -> (crate::workspace_model::views::View, u64) {
    let (view, sequence) = writer(host)
        .unwrap()
        .lock()
        .unwrap()
        .view_snapshot(&Scope::Channel(id))
        .unwrap();
    (view.unwrap(), sequence)
}

/// A conversation replaced in a channel whose empty name is a given one turns
/// that name into an inferred one, so the title the pane kept from the
/// previous conversation does not name it.
#[test]
fn a_replaced_conversation_in_a_cleared_channel_keeps_no_previous_title() {
    let workspace = Workspace::new();
    let first = workspace.chat("Fix the flaky parser test");
    let id = workspace.channel("", Manual, vec![first.clone()]);
    assert_eq!(workspace.name(id), (String::new(), Manual));
    let (view, _) = snapshot_view(&workspace.host, id);
    edit_delta(
        &workspace.host,
        1,
        ModelEdit::ChangeView {
            scope: Scope::Channel(id),
            expected_revision: view.revision,
            operation: uuid::Uuid::new_v4(),
            change: crate::workspace_model::views::Change::Insert {
                pane: workspace.chat("Fix the flaky parser test"),
                before: Some(first.id),
            },
        },
    )
    .unwrap();
    assert_eq!(workspace.name(id), (String::new(), Prompt));
    workspace.start_titler();
    assert_eq!(workspace.name(id), (String::new(), Prompt));
}

/// A managed agent's pane is titled after its agent, not its conversation.
#[test]
fn an_agent_pane_names_no_channel() {
    let workspace = Workspace::new();
    let chat = workspace.chat("Review the release branch");
    // A closed agent the workspace no longer lists still owns its pane's
    // title, and its record is never read here.
    writer(&workspace.host)
        .unwrap()
        .lock()
        .unwrap()
        .fixture_connection()
        .execute(
            "INSERT INTO agents(id, origin, record, session_id, closed, workspace_visible)
             VALUES (?1, '{}', '{}', NULL, 1, 0)",
            [chat.id.to_string()],
        )
        .unwrap();
    let id = workspace.channel("", Manual, vec![chat]);
    workspace.start_titler();
    assert_eq!(workspace.name(id), (String::new(), Manual));
}

/// Writes the log of Muse conversation `id` under `home`: the name Muse
/// picked for it and the first thing asked in it.
fn muse_log(home: &Path, id: &str, picked: &str, asked: &str) {
    let folder = home.join(".local/share/muse/sessions/2026/11/19").join(id);
    std::fs::create_dir_all(&folder).unwrap();
    let mut log = std::fs::File::create(folder.join("session.jsonl")).unwrap();
    for (kind, payload) in [
        (
            "session.name.changed",
            json!({"source": "automatic", "new_name": picked}),
        ),
        (
            "runtime.session",
            json!({"kind": "run", "event": {"kind": "started", "prompt": asked}}),
        ),
    ] {
        let record = json!({
            "record_type": "event",
            "stream": {"kind": "session", "id": id},
            "payload_type": kind,
            "payload": payload,
        });
        writeln!(log, "{record}").unwrap();
    }
}

/// A channel an earlier build named with the two words Muse picks for every
/// conversation is named by what was asked in it instead. A name the person
/// gave the conversation in Muse stays.
#[test]
fn a_channel_named_with_words_muse_picked_takes_the_first_request() {
    let workspace = Workspace::new();
    let muse = |session_id: &str, title: &str| {
        let mut chat = workspace.chat(title);
        let CardKind::Chat(session) = &mut chat.kind else {
            unreachable!()
        };
        session.launch.provider = crate::agent::Provider::Muse;
        session.launch.recipe.program = "muse".into();
        session.launch.session_id = Some(session_id.into());
        chat
    };
    let picked = "0199a2b4-5c6d-7e8f-9a0b-1c2d3e4f5a6c";
    let named = "0199a2b4-5c6d-7e8f-9a0b-1c2d3e4f5a6d";
    muse_log(&workspace.home, picked, "quiet-heron", "Fix history paging");
    muse_log(&workspace.home, named, "cyan-wezen", "Add retries");
    let provider = crate::model::ChannelTitleSource::Provider;
    let picked = workspace.channel("quiet-heron", provider, vec![muse(picked, "quiet-heron")]);
    let named = workspace.channel("Sync worker", provider, vec![muse(named, "Sync worker")]);

    workspace.start_titler();
    let deadline = Instant::now() + Duration::from_secs(5);
    while workspace.name(picked).0 == "quiet-heron" {
        assert!(Instant::now() < deadline, "the picked name stayed");
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        workspace.name(picked),
        ("Fix history paging".into(), Prompt)
    );
    assert_eq!(workspace.name(named), ("Sync worker".into(), provider));
}

/// What the listings, messages and notifications call the chat in `pane`,
/// given what its conversation is titled.
fn listed_name(workspace: &Workspace, pane: &Pane, conversation: Option<&str>) -> Option<String> {
    let CardKind::Chat(session) = &pane.kind else {
        panic!("not a chat: {pane:?}")
    };
    writer(&workspace.host)
        .unwrap()
        .lock()
        .unwrap()
        .saved_names(session.id)
        .unwrap()
        .name(conversation)
}

/// The person's name for a channel names its first chat, and no other.
#[test]
fn a_channels_given_name_is_its_first_chats() {
    let workspace = Workspace::new();
    let [first, second] = ["", ""].map(|title| workspace.chat(title));
    let mut renamed = workspace.chat("");
    renamed.user_title = Some("Notes".into());
    workspace.channel(
        "Release prep",
        Manual,
        vec![first.clone(), second.clone(), renamed.clone()],
    );
    let written = Some("Fix history paging");
    assert_eq!(
        listed_name(&workspace, &first, written).as_deref(),
        Some("Release prep")
    );
    assert_eq!(
        listed_name(&workspace, &second, written).as_deref(),
        written
    );
    assert_eq!(listed_name(&workspace, &second, None), None);
    assert_eq!(
        listed_name(&workspace, &renamed, written).as_deref(),
        Some("Notes")
    );
}

/// The session of an open agent asked `prompt`, which the bot called `bot`
/// runs or else the person started as `name`.
fn agent_chat(
    workspace: &Workspace,
    bot: Option<&str>,
    name: Option<&str>,
    prompt: &str,
) -> TerminalId {
    use crate::{
        agent_execution::{Agent, HostedSession, Origin, Placement, Surface},
        automations::{Definition, DirectoryIdentity, Schedule, SchedulePattern, When},
    };
    let channel = workspace.channel("Landing", Manual, Vec::new());
    let spec = agent_spec(workspace, channel, Surface::Chat);
    let origin = bot.map_or(Origin::User, |bot| {
        let mut agent = spec.clone();
        agent.target.placement = None;
        let definition = Definition {
            name: bot.into(),
            prompt: prompt.into(),
            agent,
            when: When::Schedule(Schedule {
                pattern: SchedulePattern::Daily { hour: 9, minute: 0 },
                timezone: "America/Vancouver".into(),
            }),
            builtin: None,
            bot: Default::default(),
            visibility: None,
            session_mode: crate::automations::SessionMode::Reuse,
            reuse_minutes: None,
            account_chosen: false,
            command: None,
            precheck: None,
        };
        let identity = DirectoryIdentity {
            device: 1,
            inode: 1,
        };
        let registry = writer(&workspace.host).unwrap();
        let mut registry = registry.lock().unwrap();
        let automation = registry.create_automation(definition, 1, identity).unwrap();
        Origin::Automation { id: automation.id }
    });
    let chat = dormant_chat(&workspace.host, &workspace.home, &workspace.root);
    let session = chat.id;
    insert_live_agent(
        workspace,
        &Agent {
            name: name.map(str::to_owned),
            id: crate::model::AgentId::new(),
            origin,
            spec,
            placement: Placement::Channel(channel),
            session: Some(HostedSession::Chat(chat)),
            console: None,
            created_ms: 0,
            closed: false,
        },
        session,
        Some(prompt),
    );
    session
}

#[test]
fn saved_names_batch_matches_single_session_lookups() {
    let workspace = Workspace::new();
    let [first, second] = ["", ""].map(|title| workspace.chat(title));
    let mut renamed = workspace.chat("");
    renamed.user_title = Some("Notes".into());
    workspace.channel(
        "Release prep",
        Manual,
        vec![first.clone(), second.clone(), renamed.clone()],
    );
    let prompted = workspace.chat("");
    workspace.channel("Fix history paging", Prompt, vec![prompted.clone()]);

    let session_id = |pane: &Pane| match &pane.kind {
        CardKind::Chat(session) => session.id,
        other => panic!("expected chat pane: {other:?}"),
    };
    let briefed = "You are the release reviewer. Read docs/release.md first.";
    let agent = agent_chat(&workspace, None, Some("gate-47"), briefed);
    let bot = agent_chat(&workspace, Some("Release notes"), None, briefed);
    let asked_bot = agent_chat(
        &workspace,
        Some("Morning round"),
        None,
        "Review the open pull requests",
    );
    let unknown = crate::model::TerminalId::new();
    let ids = vec![
        agent,
        bot,
        asked_bot,
        session_id(&first),
        session_id(&second),
        session_id(&renamed),
        session_id(&prompted),
        session_id(&first), // duplicate should be deduplicated cleanly
        unknown,
    ];
    let registry = writer(&workspace.host).unwrap();
    let registry = registry.lock().unwrap();
    let batched = registry.saved_names_batch(&ids).unwrap();
    assert_eq!(batched.len(), 8);
    for id in &ids {
        assert_eq!(
            batched.get(id).cloned().unwrap(),
            registry.saved_names(*id).unwrap(),
            "batch mismatch for {id}"
        );
    }
    for (id, name) in [
        (agent, "gate-47"),
        // Its prompt says only who it is, so its bot names it.
        (bot, "Release notes"),
        (asked_bot, "Review the open pull requests"),
    ] {
        assert_eq!(batched[&id].name(None).as_deref(), Some(name));
    }
    assert!(registry.saved_names_batch(&[]).unwrap().is_empty());
}

/// A chat whose title only its channel remembers is called that. A new chat
/// in a channel an earlier one named is not: nothing was asked in it.
#[test]
fn a_new_chat_does_not_take_the_title_an_earlier_one_gave_its_channel() {
    let workspace = Workspace::new();
    let begun = workspace.chat("");
    let mut new = workspace.chat("");
    let CardKind::Chat(session) = &mut new.kind else {
        unreachable!()
    };
    session.launch.session_id = None;
    for chat in [&begun, &new] {
        workspace.channel("Fix history paging", Prompt, vec![chat.clone()]);
    }
    assert_eq!(
        listed_name(&workspace, &begun, None).as_deref(),
        Some("Fix history paging")
    );
    assert_eq!(listed_name(&workspace, &new, None), None);
    assert_eq!(
        listed_name(&workspace, &begun, Some("Paging in long histories")).as_deref(),
        Some("Paging in long histories")
    );
}

fn reports(workspace: &Workspace, terminal: TerminalId, event: crate::terminal::TerminalEvent) {
    crate::host::state::record_event(&Arc::downgrade(&workspace.host), terminal, event);
}

fn calls_its_work(workspace: &Workspace, terminal: TerminalId, title: &str) {
    let title = crate::terminal::TerminalEvent::ConversationTitleChanged(title.into());
    reports(workspace, terminal, title);
}

/// Claude starts working in `terminal`, or whatever agent was there leaves.
fn agent_runs(workspace: &Workspace, terminal: TerminalId, runs: bool) {
    let activity = runs.then(|| {
        crate::agent::Activity::new(
            crate::agent::Provider::Claude,
            crate::agent::ActivityState::Working,
        )
    });
    let event = crate::terminal::TerminalEvent::AgentActivityChanged(activity);
    reports(workspace, terminal, event);
}

/// Waits for the titler to name `id`, then for it to have nothing left.
fn settled_name(workspace: &Workspace, id: crate::model::ChannelId) -> String {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !workspace.host.services().channel_titles().unwrap().idle() {
        assert!(Instant::now() < deadline, "the titler never caught up");
        thread::sleep(Duration::from_millis(5));
    }
    workspace.name(id).0
}

/// A channel without a chat is named by the first of its terminals whose
/// agent has a name for its work, and follows that agent until it leaves. A
/// plain shell names nothing, and an agent further along renames nothing.
#[test]
fn an_agent_in_a_terminal_names_a_channel_without_a_chat() {
    let workspace = Workspace::new();
    let (shell, _shell) = terminal(&workspace.host, &workspace.root, "sleep 30");
    let (first, _first) = terminal(&workspace.host, &workspace.root, "sleep 30");
    let (second, _second) = terminal(&workspace.host, &workspace.root, "sleep 30");
    let panes = [&shell, &first, &second]
        .map(|session| {
            pane(
                "Terminal",
                CardKind::Terminal(session.clone()),
                &workspace.root,
            )
        })
        .to_vec();
    let id = workspace.channel("", Manual, panes);
    let given = workspace.channel("Release", Manual, Vec::new());
    workspace.start_titler();
    reports(
        &workspace,
        shell.id,
        crate::terminal::TerminalEvent::TitleChanged("vim notes.txt".into()),
    );
    assert_eq!(settled_name(&workspace, id), "");

    agent_runs(&workspace, first.id, true);
    agent_runs(&workspace, second.id, true);
    calls_its_work(&workspace, first.id, "Fix the parser");
    assert_eq!(settled_name(&workspace, id), "Fix the parser");
    calls_its_work(&workspace, second.id, "Write the notes");
    assert_eq!(settled_name(&workspace, id), "Fix the parser");
    calls_its_work(&workspace, first.id, "Fix the lexer");
    assert_eq!(settled_name(&workspace, id), "Fix the lexer");
    // The provider names no conversation for a moment, as after `/clear`.
    calls_its_work(&workspace, first.id, "");
    assert_eq!(settled_name(&workspace, id), "Fix the lexer");

    // Its agent leaves its shell open, and the next one along takes over.
    calls_its_work(&workspace, first.id, "Fix the lexer");
    agent_runs(&workspace, first.id, false);
    assert_eq!(settled_name(&workspace, id), "Write the notes");
    calls_its_work(&workspace, second.id, "Send the notes");
    assert_eq!(settled_name(&workspace, id), "Send the notes");

    // A person's name stays.
    edit_delta(
        &workspace.host,
        1,
        ModelEdit::RetitleChannel {
            id,
            title: "Parsing".into(),
        },
    )
    .unwrap();
    calls_its_work(&workspace, second.id, "Print the notes");
    assert_eq!(settled_name(&workspace, id), "Parsing");
    assert_eq!(settled_name(&workspace, given), "Release");
}

/// An agent the person started in a shell has only its terminal's title. The
/// channel follows it, but never takes what the shell had set before, and a
/// name from the provider outranks it.
#[test]
fn a_terminals_own_title_names_its_channel() {
    let workspace = Workspace::new();
    let (session, _terminal) = terminal(&workspace.host, &workspace.root, "sleep 30");
    let (other, _other) = terminal(&workspace.host, &workspace.root, "sleep 30");
    let (terminal, second) = (session.id, other.id);
    let panes = [session, other]
        .map(|session| pane("Terminal", CardKind::Terminal(session), &workspace.root))
        .to_vec();
    let id = workspace.channel("", Manual, panes);
    workspace.start_titler();
    let titled = |title: &str| crate::terminal::TerminalEvent::TitleChanged(title.to_owned());
    reports(&workspace, terminal, titled("bash · elsewhere"));
    agent_runs(&workspace, terminal, true);
    agent_runs(&workspace, second, true);
    let offers = || {
        let titles = workspace.host.services().channel_titles().unwrap();
        titles.offer(titles::Target::Channel(id));
    };
    offers();
    assert_eq!(settled_name(&workspace, id), "", "the shell's own title");
    reports(&workspace, terminal, titled("✳ Fix the parser"));
    assert_eq!(settled_name(&workspace, id), "Fix the parser");
    reports(&workspace, second, titled("✳ Write the notes"));
    assert_eq!(settled_name(&workspace, id), "Fix the parser");
    reports(&workspace, terminal, titled("✳ Fix the lexer"));
    assert_eq!(settled_name(&workspace, id), "Fix the lexer");

    // The name the person gave the conversation stands until it is left.
    calls_its_work(&workspace, terminal, "Lexer");
    assert_eq!(settled_name(&workspace, id), "Lexer");
    reports(&workspace, terminal, titled("✳ Fix the scanner"));
    assert_eq!(settled_name(&workspace, id), "Lexer");
    calls_its_work(&workspace, terminal, "");
    reports(&workspace, terminal, titled("✳ Plan the release"));
    assert_eq!(settled_name(&workspace, id), "Plan the release");

    // The agent leaves, and the next one along takes over. Another in the same
    // terminal withdraws the last one's name, and finds the title it left.
    calls_its_work(&workspace, terminal, "Lexer");
    assert_eq!(settled_name(&workspace, id), "Lexer");
    reports(&workspace, terminal, titled("✳ Fix the lexer"));
    agent_runs(&workspace, terminal, false);
    assert_eq!(settled_name(&workspace, id), "Write the notes");
    agent_runs(&workspace, terminal, true);
    calls_its_work(&workspace, terminal, "");
    offers();
    assert_eq!(settled_name(&workspace, id), "Write the notes");
}

/// A resident chat in which only `asked` was said, once the daemon knows it.
fn resident_chat(workspace: &Workspace, asked: &str) -> (Pane, crate::chat::runtime::Handle) {
    use crate::chat::{
        Command, Event, Item, ItemContent, Phase, Role,
        protocol::{Adapter, Step},
    };

    struct Asked(String);
    impl Adapter for Asked {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                events: vec![
                    Event::OpeningHistoryComplete,
                    Event::Item(Item {
                        id: "first".into(),
                        role: Role::User,
                        content: ItemContent::Text {
                            text: self.0.clone(),
                            thinking: false,
                            phase: Phase::Final,
                        },
                        started_at: None,
                        at: None,
                    }),
                    Event::Ready(true),
                ],
                ..Default::default()
            })
        }

        fn command(&mut self, _: Command) -> Result<Step, String> {
            Ok(Step::default())
        }

        fn receive(&mut self, _: serde_json::Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }

    let (session, handle) =
        install_title_chat(&workspace.host, &workspace.root, Asked(asked.into()));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !handle
        .conversation_naming()
        .is_ok_and(|naming| naming.title() == Some((asked.into(), Prompt)))
    {
        assert!(Instant::now() < deadline, "the chat never had its name");
        thread::sleep(Duration::from_millis(5));
    }
    let pane = pane("Chat", CardKind::Chat(session), &workspace.root);
    (pane, handle)
}

fn terminal_pane(workspace: &Workspace, title: &str, session: &TerminalSession) -> Pane {
    pane(title, CardKind::Terminal(session.clone()), &workspace.root)
}

fn moves(workspace: &Workspace, id: crate::model::ChannelId, card: CardId, before: Option<CardId>) {
    let (view, _) = snapshot_view(&workspace.host, id);
    edit_delta(
        &workspace.host,
        1,
        ModelEdit::ChangeView {
            scope: Scope::Channel(id),
            expected_revision: view.revision,
            operation: uuid::Uuid::new_v4(),
            change: crate::workspace_model::views::Change::Move { id: card, before },
        },
    )
    .unwrap();
}

/// Makes this test's own process the agent last seen in `terminal`, or one
/// that had its pid before and is gone.
fn last_agent(workspace: &Workspace, terminal: TerminalId, exited: bool) {
    let pid = i32::try_from(std::process::id()).unwrap();
    let start = crate::daemon::holder_registry::Process::read(pid)
        .unwrap()
        .start;
    let mut state = workspace.host.lock().unwrap();
    state.terminals.get_mut(&terminal).unwrap().last_agent =
        Some(crate::model::agent_recovery::AgentProcessIdentity {
            pid,
            start: start - u64::from(exited),
        });
}

const ASKED: &str = "Fix the sidebar channel names";

/// The leftmost agent names the channel, in a terminal or a chat, and the
/// name follows a drag that changes which one that is. Moving a plain shell
/// changes nothing.
#[test]
fn the_leftmost_agent_names_its_channel() {
    let workspace = Workspace::new();
    let (agent, _agent) = terminal(&workspace.host, &workspace.root, "sleep 30");
    let (shell, _shell) = terminal(&workspace.host, &workspace.root, "sleep 30");
    let (chat, handle) = resident_chat(&workspace, ASKED);
    let [left, right] =
        [&agent, &shell].map(|session| terminal_pane(&workspace, "Terminal", session));
    let id = workspace.channel("", Manual, vec![left.clone(), chat.clone(), right.clone()]);
    workspace.start_titler();
    assert_eq!(settled_name(&workspace, id), ASKED, "beside plain shells");

    agent_runs(&workspace, agent.id, true);
    assert_eq!(settled_name(&workspace, id), ASKED, "it has no name yet");
    calls_its_work(&workspace, agent.id, "Fix the parser");
    assert_eq!(settled_name(&workspace, id), "Fix the parser");
    moves(&workspace, id, right.id, Some(left.id));
    assert_eq!(settled_name(&workspace, id), "Fix the parser");

    // The chat's name is only its first request, a lesser source.
    moves(&workspace, id, chat.id, Some(right.id));
    assert_eq!(settled_name(&workspace, id), ASKED);
    moves(&workspace, id, chat.id, None);
    assert_eq!(settled_name(&workspace, id), "Fix the parser");
    handle.close().unwrap();
}

/// An agent stopped with Ctrl-Z, or missed by one look, still names the
/// channel. Once it has exited, the next agent does. A provider that names no
/// conversation for a moment, as after `/clear`, takes no name away.
#[test]
fn a_terminals_agent_names_its_channel_until_it_exits() {
    let workspace = Workspace::new();
    let (agent, _agent) = terminal(&workspace.host, &workspace.root, "sleep 30");
    let (chat, handle) = resident_chat(&workspace, ASKED);
    let CardKind::Chat(session) = &chat.kind else {
        unreachable!()
    };
    let terminal = terminal_pane(&workspace, "Terminal", &agent);
    let id = workspace.channel("", Manual, vec![terminal, chat.clone()]);
    workspace.start_titler();
    let offers = |target| {
        let titles = workspace.host.services().channel_titles().unwrap();
        titles.offer(target);
    };
    let suggested = || {
        edit_delta(
            &workspace.host,
            1,
            ModelEdit::SuggestConversationTitle {
                id,
                card: chat.id,
                expected_revision: snapshot_view(&workspace.host, id).0.revision,
                title: ASKED.into(),
                source: Prompt,
            },
        )
    };
    agent_runs(&workspace, agent.id, true);
    calls_its_work(&workspace, agent.id, "Fix the parser");
    assert_eq!(settled_name(&workspace, id), "Fix the parser");
    assert!(
        suggested().is_err(),
        "a window can't name it after the chat"
    );

    // What its terminal is titled may be from the conversation it left.
    let titled = crate::terminal::TerminalEvent::TitleChanged("✳ Read the code".into());
    reports(&workspace, agent.id, titled);
    calls_its_work(&workspace, agent.id, "");
    offers(titles::Target::Channel(id));
    assert_eq!(settled_name(&workspace, id), "Fix the parser");

    last_agent(&workspace, agent.id, false);
    agent_runs(&workspace, agent.id, false);
    offers(titles::Target::Chat(session.id));
    assert_eq!(settled_name(&workspace, id), "Fix the parser");
    assert!(suggested().is_err(), "nor while the agent is stopped");

    agent_runs(&workspace, agent.id, true);
    last_agent(&workspace, agent.id, true);
    agent_runs(&workspace, agent.id, false);
    assert_eq!(settled_name(&workspace, id), ASKED);
    assert!(suggested().is_ok());
    handle.close().unwrap();
}

/// With no other agent to take over, a channel keeps the name of the one that
/// left.
#[test]
fn a_channel_keeps_the_name_of_its_only_agent() {
    let workspace = Workspace::new();
    let (agent, _agent) = terminal(&workspace.host, &workspace.root, "sleep 30");
    let pane = terminal_pane(&workspace, "Terminal", &agent);
    let id = workspace.channel("", Manual, vec![pane]);
    workspace.start_titler();
    agent_runs(&workspace, agent.id, true);
    calls_its_work(&workspace, agent.id, "Fix the parser");
    assert_eq!(settled_name(&workspace, id), "Fix the parser");
    agent_runs(&workspace, agent.id, false);
    assert_eq!(settled_name(&workspace, id), "Fix the parser");
}

/// After the daemon starts again, a chat that is back before the agent left
/// of it does not take the channel's name, whether the agent's terminal has
/// not started yet or its provider has not said the name again.
#[test]
fn a_restart_leaves_a_channel_the_name_of_its_terminals_agent() {
    let workspace = Workspace::new();
    let (running, _running) = terminal(&workspace.host, &workspace.root, "sleep 30");
    let mut waiting = running.clone();
    waiting.id = TerminalId::new();
    waiting.resume_hint = Some("{}".into());
    let (first, first_handle) = resident_chat(&workspace, ASKED);
    let (second, second_handle) = resident_chat(&workspace, ASKED);
    let not_started = workspace.channel(
        "Fix the parser",
        Prompt,
        vec![terminal_pane(&workspace, "Terminal", &waiting), first],
    );
    let unnamed = workspace.channel(
        "Fix the lexer",
        Prompt,
        vec![terminal_pane(&workspace, "Fix the lexer", &running), second],
    );
    agent_runs(&workspace, running.id, true);
    workspace.start_titler();
    let titles = workspace.host.services().channel_titles().unwrap();
    for id in [not_started, unnamed] {
        titles.offer(titles::Target::Channel(id));
    }
    assert_eq!(settled_name(&workspace, not_started), "Fix the parser");
    assert_eq!(settled_name(&workspace, unnamed), "Fix the lexer");
    calls_its_work(&workspace, running.id, "Fix the scanner");
    assert_eq!(settled_name(&workspace, unnamed), "Fix the scanner");
    first_handle.close().unwrap();
    second_handle.close().unwrap();
}

/// No agent, wherever it stands and whenever it leaves, changes a name the
/// person or an agent gave the channel.
#[test]
fn a_terminals_agent_changes_no_given_name() {
    let given: [fn(crate::model::ChannelId, String) -> ModelEdit; 2] = [
        |id, title| ModelEdit::RetitleChannel { id, title },
        |id, title| ModelEdit::AgentRetitleChannel { id, title },
    ];
    for rename in given {
        let workspace = Workspace::new();
        let (agent, _agent) = terminal(&workspace.host, &workspace.root, "sleep 30");
        let (chat, handle) = resident_chat(&workspace, ASKED);
        let left = terminal_pane(&workspace, "Terminal", &agent);
        let id = workspace.channel("", Manual, vec![left.clone(), chat.clone()]);
        writer(&workspace.host)
            .unwrap()
            .lock()
            .unwrap()
            .apply(&rename(id, "Release".into()))
            .unwrap();
        workspace.start_titler();
        agent_runs(&workspace, agent.id, true);
        calls_its_work(&workspace, agent.id, "Fix the parser");
        assert_eq!(settled_name(&workspace, id), "Release");
        moves(&workspace, id, chat.id, Some(left.id));
        assert_eq!(settled_name(&workspace, id), "Release");
        agent_runs(&workspace, agent.id, false);
        assert_eq!(settled_name(&workspace, id), "Release");
        handle.close().unwrap();
    }
}

/// A chat is not called what the agent in a terminal left of it named their
/// channel. Beside a plain shell the channel's title is its own.
#[test]
fn a_chat_does_not_take_the_title_a_terminals_agent_gave_its_channel() {
    let workspace = Workspace::new();
    let (shell, _shell) = terminal(&workspace.host, &workspace.root, "sleep 30");
    let mut agent = shell.clone();
    agent.id = TerminalId::new();
    agent.resume_hint = Some("{}".into());
    for (session, listed) in [(agent, None), (shell, Some("Fix the parser"))] {
        let chat = workspace.chat("");
        let left = terminal_pane(&workspace, "Terminal", &session);
        workspace.channel("Fix the parser", Prompt, vec![left, chat.clone()]);
        assert_eq!(listed_name(&workspace, &chat, None).as_deref(), listed);
    }
}

/// A title that stood in a terminal before its agent arrived is the shell's,
/// or that of a program that left. It takes no name from a chat, nor from
/// another terminal's agent, whatever makes the daemon look again.
#[test]
fn an_agent_does_not_name_its_channel_after_an_earlier_title() {
    let workspace = Workspace::new();
    let provider = crate::model::ChannelTitleSource::Provider;
    let titled = |title: &str| crate::terminal::TerminalEvent::TitleChanged(title.to_owned());
    let (beside_chat, _first) = terminal(&workspace.host, &workspace.root, "sleep 30");
    let (beside_agent, _second) = terminal(&workspace.host, &workspace.root, "sleep 30");
    let (other, _other) = terminal(&workspace.host, &workspace.root, "sleep 30");
    let (chat, handle) = resident_chat(&workspace, ASKED);
    let with_chat = workspace.channel(
        "Plan the release",
        provider,
        vec![terminal_pane(&workspace, "Terminal", &beside_chat), chat],
    );
    let with_agent = workspace.channel(
        "",
        Manual,
        [&beside_agent, &other]
            .map(|session| terminal_pane(&workspace, "Terminal", session))
            .to_vec(),
    );
    workspace.start_titler();
    agent_runs(&workspace, other.id, true);
    calls_its_work(&workspace, other.id, "Write the notes");
    assert_eq!(settled_name(&workspace, with_agent), "Write the notes");

    for (channel, session, name) in [
        (with_chat, &beside_chat, "Plan the release"),
        (with_agent, &beside_agent, "Write the notes"),
    ] {
        reports(&workspace, session.id, titled("Release checklist"));
        agent_runs(&workspace, session.id, true);
        let titles = workspace.host.services().channel_titles().unwrap();
        titles.offer(titles::Target::Channel(channel));
        assert_eq!(settled_name(&workspace, channel), name);

        // What the agent itself sets does name it.
        reports(&workspace, session.id, titled("✳ Fix the parser"));
        assert_eq!(settled_name(&workspace, channel), "Fix the parser");
    }
    handle.close().unwrap();
}

/// Another agent started in the same terminal does not hold the name the last
/// one gave: the chat's shows until the new one has its own.
#[test]
fn a_new_agent_does_not_keep_the_last_ones_name() {
    let workspace = Workspace::new();
    let (agent, _agent) = terminal(&workspace.host, &workspace.root, "sleep 30");
    let (chat, handle) = resident_chat(&workspace, ASKED);
    let left = terminal_pane(&workspace, "Terminal", &agent);
    let id = workspace.channel("", Manual, vec![left, chat]);
    workspace.start_titler();
    last_agent(&workspace, agent.id, true);
    agent_runs(&workspace, agent.id, true);
    calls_its_work(&workspace, agent.id, "Fix the parser");
    assert_eq!(settled_name(&workspace, id), "Fix the parser");

    // The titler looks only once the next agent is there.
    last_agent(&workspace, agent.id, false);
    calls_its_work(&workspace, agent.id, "");
    let titles = workspace.host.services().channel_titles().unwrap();
    titles.offer(titles::Target::Channel(id));
    assert_eq!(settled_name(&workspace, id), ASKED);
    handle.close().unwrap();
}

/// Spawns a console terminal (`cagents agent console <agent>`) hosted under
/// `id`, as `cagents agent spawn --surface terminal` creates it.
fn console_terminal(
    workspace: &Workspace,
    id: TerminalId,
    agent: crate::model::AgentId,
) -> (TerminalSession, Terminal) {
    let spawn_launch = LaunchRecipe {
        program: "/bin/sh".into(),
        arguments: vec!["-c".into(), "sleep 30".into()],
        working_directory: workspace.root.clone(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    let spawn_session = TerminalSession {
        id,
        launch: spawn_launch.clone(),
        transcript_path: None,
        resume_hint: None,
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe: spawn_launch,
            last_exit: None,
        },
    };
    let console_launch = LaunchRecipe {
        program: "cagents".into(),
        arguments: vec!["agent".into(), "console".into(), agent.to_string()],
        working_directory: workspace.root.clone(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    let console_session = TerminalSession {
        id,
        launch: console_launch.clone(),
        transcript_path: None,
        resume_hint: None,
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe: console_launch,
            last_exit: None,
        },
    };
    let handle =
        Terminal(TerminalHandle::spawn(spawn_session, Default::default(), |_| {}).unwrap());
    workspace
        .host
        .lock()
        .unwrap()
        .finish_spawn(1, console_session.clone(), handle.0.clone(), false)
        .unwrap();
    (console_session, handle)
}

/// A console-agent pane paired with a resident native chat driven by `adapter`.
fn console_agent_pane(
    workspace: &Workspace,
    adapter: impl crate::chat::protocol::Adapter + 'static,
) -> (
    crate::model::AgentId,
    Pane,
    TerminalSession,
    Terminal,
    crate::chat::runtime::Handle,
) {
    let (chat_session, chat_handle) = install_title_chat(&workspace.host, &workspace.root, adapter);
    let agent = crate::model::AgentId::new();
    let (console_session, terminal_guard) = console_terminal(workspace, chat_session.id, agent);
    {
        let mut state = workspace.host.lock().unwrap();
        let record = state.chats.get_mut(&chat_session.id).unwrap();
        record.console_recipe = Some(console_session.launch.clone());
        record.set_terminal(Some(Box::new(console_session.clone())));
        record.paired_terminal = Some(terminal_guard.0.clone());
    }
    let pane = Pane {
        id: CardId::from_uuid(agent.as_uuid()),
        title: "Agent".into(),
        user_title: None,
        agent_title: None,
        pending_terminal_start: false,
        width_fraction: 1.,
        scope: Some(workspace.root.clone()),
        kind: CardKind::Terminal(console_session.clone()),
    };
    (agent, pane, console_session, terminal_guard, chat_handle)
}

/// Records an open `Surface::Terminal` agent and its optional first run in the
/// workspace registry so the fallback name lookup sees it.
fn insert_live_console_agent(
    workspace: &Workspace,
    channel: ChannelId,
    agent_id: crate::model::AgentId,
    console: &TerminalSession,
    name: Option<&str>,
    prompt: Option<&str>,
) {
    use crate::agent_execution::{Agent, Origin, Placement, Surface};

    insert_live_agent(
        workspace,
        &Agent {
            name: name.map(str::to_owned),
            id: agent_id,
            origin: Origin::User,
            spec: agent_spec(workspace, channel, Surface::Terminal),
            placement: Placement::Channel(channel),
            session: None,
            console: Some(console.clone()),
            created_ms: 0,
            closed: false,
        },
        console.id,
        prompt,
    );
}

fn agent_spec(
    workspace: &Workspace,
    channel: ChannelId,
    surface: crate::agent_execution::Surface,
) -> crate::agent_execution::Spec {
    crate::agent_execution::Spec {
        provider: crate::agent::Provider::Claude,
        account: None,
        target: crate::agent_execution::Target {
            repository: workspace.root.clone(),
            directory: workspace.root.clone(),
            placement: Some(crate::agent_execution::Placement::Channel(channel)),
        },
        surface,
        model: None,
        permission_mode: None,
        reasoning_effort: None,
    }
}

/// Records `agent`, which runs in `session`, and its optional first run.
fn insert_live_agent(
    workspace: &Workspace,
    agent: &crate::agent_execution::Agent,
    session: TerminalId,
    prompt: Option<&str>,
) {
    let origin = serde_json::to_string(&agent.origin).unwrap();
    let record = serde_json::to_string(agent).unwrap();
    let registry = writer(&workspace.host).unwrap();
    let registry = registry.lock().unwrap();
    registry
        .fixture_connection()
        .execute(
            "INSERT INTO agents(id, origin, record, session_id, closed, workspace_visible)
             VALUES (?1, ?2, ?3, ?4, 0, 1)",
            rusqlite::params![agent.id.to_string(), origin, record, session.to_string()],
        )
        .unwrap();
    if let Some(prompt) = prompt {
        let key = uuid::Uuid::new_v4().to_string();
        let submit = crate::agent_execution::Submit {
            name: agent.name.clone(),
            destination: crate::agent_execution::Destination::New(agent.spec.clone()),
            prompt: prompt.to_owned(),
            idempotency_key: key.clone(),
        };
        let request = serde_json::to_string(&submit).unwrap();
        registry
            .fixture_connection()
            .execute(
                "INSERT INTO agent_runs(id, agent, origin, idempotency_key, request, state, revision, record)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'Running', 1, '{}')",
                rusqlite::params![
                    crate::model::RunId::new().to_string(),
                    agent.id.to_string(),
                    origin,
                    key,
                    request
                ],
            )
            .unwrap();
    }
}

fn console_exits(workspace: &Workspace, terminal: TerminalId) {
    reports(
        workspace,
        terminal,
        crate::terminal::TerminalEvent::Exited {
            exit_code: 0,
            signal: None,
            intentional: false,
        },
    );
}

fn wait_for_channel_name(
    workspace: &Workspace,
    id: ChannelId,
    expected: &str,
    source: crate::model::ChannelTitleSource,
) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let current = workspace.name(id);
        if current == (expected.to_owned(), source)
            && workspace.host.services().channel_titles().unwrap().idle()
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "expected ({expected:?}, {source:?}), got {current:?}"
        );
        thread::sleep(Duration::from_millis(5));
    }
}

/// A channel opened with only a `cagents agent spawn --surface terminal`
/// console agent takes its paired conversation's title and follows provider
/// renames and clears.
#[test]
fn a_console_terminal_agent_names_its_channel_and_follows_provider_renames() {
    use crate::{
        chat::{
            Command, Event, Item, ItemContent, Phase, Role,
            protocol::{Adapter, Step},
        },
        model::ChannelTitleSource::Provider,
    };

    struct ConsoleConversation(u8);
    impl Adapter for ConsoleConversation {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                events: vec![
                    Event::OpeningHistoryComplete,
                    Event::Item(Item {
                        id: "first".into(),
                        role: Role::User,
                        content: ItemContent::Text {
                            text: "Fix the console parser".into(),
                            thinking: false,
                            phase: Phase::Final,
                        },
                        started_at: None,
                        at: None,
                    }),
                    Event::Ready(true),
                ],
                ..Default::default()
            })
        }

        fn command(&mut self, _: Command) -> Result<Step, String> {
            self.0 += 1;
            let events = match self.0 {
                1 => vec![Event::Session {
                    id: "console-thread".into(),
                    title: Some("Console parser audit".into()),
                }],
                _ => vec![Event::ProviderTitleCleared {
                    id: "console-thread".into(),
                }],
            };
            Ok(Step {
                events,
                ..Default::default()
            })
        }

        fn receive(&mut self, _: serde_json::Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }

    let workspace = Workspace::new();
    let (_agent, console_pane, _console_session, _guard, handle) =
        console_agent_pane(&workspace, ConsoleConversation(0));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !handle
        .conversation_naming()
        .is_ok_and(|naming| naming.title() == Some(("Fix the console parser".into(), Prompt)))
    {
        assert!(
            Instant::now() < deadline,
            "the paired chat never had its name"
        );
        thread::sleep(Duration::from_millis(5));
    }
    let id = workspace.channel("", Manual, vec![console_pane]);
    workspace.start_titler();
    assert_eq!(
        workspace.name(id),
        ("Fix the console parser".into(), Prompt)
    );

    handle.command(Command::Compact).unwrap();
    wait_for_channel_name(&workspace, id, "Console parser audit", Provider);

    handle.command(Command::Compact).unwrap();
    wait_for_channel_name(&workspace, id, "Fix the console parser", Prompt);
    handle.close().unwrap();
}

/// Before a console agent's paired conversation reports a title, its open
/// agent record's task or name names the channel without ever falling back to
/// raw agent IDs or generic placeholders.
#[test]
fn a_console_terminal_agent_falls_back_to_its_agent_record_without_leaking_ids() {
    use crate::chat::{
        Command,
        protocol::{Adapter, Step},
    };

    struct Quiet;
    impl Adapter for Quiet {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step::default())
        }

        fn command(&mut self, _: Command) -> Result<Step, String> {
            Ok(Step::default())
        }

        fn receive(&mut self, _: serde_json::Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }

    let workspace = Workspace::new();
    let (task_agent, task_pane, task_session, _task_guard, task_handle) =
        console_agent_pane(&workspace, Quiet);
    let (named_agent, named_pane, named_session, _named_guard, named_handle) =
        console_agent_pane(&workspace, Quiet);
    let (blank_agent, blank_pane, blank_session, _blank_guard, blank_handle) =
        console_agent_pane(&workspace, Quiet);

    let task_channel = workspace.channel("", Manual, vec![task_pane]);
    let named_channel = workspace.channel("", Manual, vec![named_pane]);
    let blank_channel = workspace.channel("", Manual, vec![blank_pane]);
    insert_live_console_agent(
        &workspace,
        task_channel,
        task_agent,
        &task_session,
        Some("auditor"),
        Some("Audit the token cache"),
    );
    insert_live_console_agent(
        &workspace,
        named_channel,
        named_agent,
        &named_session,
        Some("reviewer"),
        Some(""),
    );
    insert_live_console_agent(
        &workspace,
        blank_channel,
        blank_agent,
        &blank_session,
        None,
        Some(""),
    );

    workspace.start_titler();
    assert_eq!(
        workspace.name(task_channel),
        ("Audit the token cache".into(), Prompt)
    );
    assert_eq!(workspace.name(named_channel), ("reviewer".into(), Prompt));
    assert_eq!(workspace.name(blank_channel), (String::new(), Manual));
    task_handle.close().unwrap();
    named_handle.close().unwrap();
    blank_handle.close().unwrap();
}

/// A console-agent terminal left of a native chat leads the channel, blocks
/// window suggestions from the chat, keeps the chat from inheriting its name,
/// and yields when dragged right of the chat.
#[test]
fn a_console_terminal_agent_left_of_a_chat_leads_and_blocks_the_chat() {
    use crate::chat::{
        Command, Event, Item, ItemContent, Phase, Role,
        protocol::{Adapter, Step},
    };

    struct Asked(&'static str);
    impl Adapter for Asked {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                events: vec![
                    Event::OpeningHistoryComplete,
                    Event::Item(Item {
                        id: "first".into(),
                        role: Role::User,
                        content: ItemContent::Text {
                            text: self.0.into(),
                            thinking: false,
                            phase: Phase::Final,
                        },
                        started_at: None,
                        at: None,
                    }),
                    Event::Ready(true),
                ],
                ..Default::default()
            })
        }

        fn command(&mut self, _: Command) -> Result<Step, String> {
            Ok(Step::default())
        }

        fn receive(&mut self, _: serde_json::Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }

    let workspace = Workspace::new();
    let (_agent, console_pane, console_session, _guard, console_handle) =
        console_agent_pane(&workspace, Asked("Fix the console parser"));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !console_handle
        .conversation_naming()
        .is_ok_and(|naming| naming.title() == Some(("Fix the console parser".into(), Prompt)))
    {
        assert!(
            Instant::now() < deadline,
            "the console chat never had its name"
        );
        thread::sleep(Duration::from_millis(5));
    }
    let (chat, chat_handle) = resident_chat(&workspace, ASKED);
    let id = workspace.channel("", Manual, vec![console_pane.clone(), chat.clone()]);
    let mut saved_console = console_session.clone();
    saved_console.id = TerminalId::new();
    let saved_chat = workspace.chat("");
    workspace.channel(
        "Fix the console parser",
        Prompt,
        vec![
            terminal_pane(&workspace, "Agent", &saved_console),
            saved_chat.clone(),
        ],
    );
    workspace.start_titler();
    assert_eq!(settled_name(&workspace, id), "Fix the console parser");

    let suggest = || {
        edit_delta(
            &workspace.host,
            1,
            ModelEdit::SuggestConversationTitle {
                id,
                card: chat.id,
                expected_revision: snapshot_view(&workspace.host, id).0.revision,
                title: ASKED.into(),
                source: Prompt,
            },
        )
    };
    assert!(
        suggest().is_err(),
        "a window cannot overwrite a leading console agent's channel title"
    );
    assert_eq!(listed_name(&workspace, &saved_chat, None), None);

    moves(&workspace, id, chat.id, Some(console_pane.id));
    assert_eq!(settled_name(&workspace, id), ASKED);
    moves(&workspace, id, chat.id, None);
    assert_eq!(settled_name(&workspace, id), "Fix the console parser");
    console_handle.close().unwrap();
    chat_handle.close().unwrap();
}

/// When a console-agent terminal exits, the next agent or native chat takes
/// over naming the channel; with no other agent, the channel keeps its name.
#[test]
fn when_a_console_terminal_agent_exits_the_next_agent_or_chat_names_the_channel() {
    use crate::{
        chat::{
            Command, Event,
            protocol::{Adapter, Step},
        },
        model::ChannelTitleSource::Provider,
    };

    struct Named(&'static str);
    impl Adapter for Named {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                events: vec![
                    Event::OpeningHistoryComplete,
                    Event::Session {
                        id: "console-thread".into(),
                        title: Some(self.0.into()),
                    },
                    Event::Ready(true),
                ],
                ..Default::default()
            })
        }

        fn command(&mut self, _: Command) -> Result<Step, String> {
            Ok(Step::default())
        }

        fn receive(&mut self, _: serde_json::Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }

    let workspace = Workspace::new();
    let (_agent_a, console_a, session_a, _guard_a, handle_a) =
        console_agent_pane(&workspace, Named("Console parser audit"));
    let (_agent_b, console_b, session_b, _guard_b, handle_b) =
        console_agent_pane(&workspace, Named("Console parser audit"));
    let (_agent_c, console_c, session_c, _guard_c, handle_c) =
        console_agent_pane(&workspace, Named("Console parser audit"));
    let deadline = Instant::now() + Duration::from_secs(5);
    for handle in [&handle_a, &handle_b, &handle_c] {
        while !handle
            .conversation_naming()
            .is_ok_and(|naming| naming.title() == Some(("Console parser audit".into(), Provider)))
        {
            assert!(
                Instant::now() < deadline,
                "the console chat never had its title"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }
    let (chat, chat_handle) = resident_chat(&workspace, ASKED);
    let (other, _other_guard) = terminal(&workspace.host, &workspace.root, "sleep 30");
    let other_pane = terminal_pane(&workspace, "Terminal", &other);

    let beside_chat = workspace.channel("", Manual, vec![console_a, chat.clone()]);
    let beside_terminal = workspace.channel("", Manual, vec![console_b, other_pane]);
    let alone = workspace.channel("", Manual, vec![console_c]);

    workspace.start_titler();
    agent_runs(&workspace, other.id, true);
    calls_its_work(&workspace, other.id, "Write the notes");

    assert_eq!(
        settled_name(&workspace, beside_chat),
        "Console parser audit"
    );
    assert_eq!(
        settled_name(&workspace, beside_terminal),
        "Console parser audit"
    );
    assert_eq!(settled_name(&workspace, alone), "Console parser audit");

    console_exits(&workspace, session_a.id);
    assert_eq!(settled_name(&workspace, beside_chat), ASKED);
    assert!(
        edit_delta(
            &workspace.host,
            1,
            ModelEdit::SuggestConversationTitle {
                id: beside_chat,
                card: chat.id,
                expected_revision: snapshot_view(&workspace.host, beside_chat).0.revision,
                title: ASKED.into(),
                source: Prompt,
            },
        )
        .is_ok()
    );

    console_exits(&workspace, session_b.id);
    assert_eq!(settled_name(&workspace, beside_terminal), "Write the notes");

    console_exits(&workspace, session_c.id);
    assert_eq!(settled_name(&workspace, alone), "Console parser audit");

    handle_a.close().unwrap();
    handle_b.close().unwrap();
    handle_c.close().unwrap();
    chat_handle.close().unwrap();
}

/// Neither a console-agent terminal nor its provider renames or exit changes a
/// name given to the channel by a person or an agent.
#[test]
fn a_console_terminal_agent_changes_no_given_name() {
    use crate::chat::{
        Command, Event,
        protocol::{Adapter, Step},
    };

    struct Renaming;
    impl Adapter for Renaming {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                events: vec![
                    Event::OpeningHistoryComplete,
                    Event::Session {
                        id: "console-thread".into(),
                        title: Some("Console parser audit".into()),
                    },
                    Event::Ready(true),
                ],
                ..Default::default()
            })
        }

        fn command(&mut self, _: Command) -> Result<Step, String> {
            Ok(Step {
                events: vec![Event::Session {
                    id: "console-thread".into(),
                    title: Some("Console parser rewrite".into()),
                }],
                ..Default::default()
            })
        }

        fn receive(&mut self, _: serde_json::Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }

    let given: [fn(ChannelId, String) -> ModelEdit; 2] = [
        |id, title| ModelEdit::RetitleChannel { id, title },
        |id, title| ModelEdit::AgentRetitleChannel { id, title },
    ];
    for rename in given {
        let workspace = Workspace::new();
        let (_agent, console_pane, console_session, _guard, console_handle) =
            console_agent_pane(&workspace, Renaming);
        let (chat, chat_handle) = resident_chat(&workspace, ASKED);
        let id = workspace.channel("", Manual, vec![console_pane.clone(), chat.clone()]);
        writer(&workspace.host)
            .unwrap()
            .lock()
            .unwrap()
            .apply(&rename(id, "Release".into()))
            .unwrap();
        workspace.start_titler();
        assert_eq!(settled_name(&workspace, id), "Release");

        console_handle.command(Command::Compact).unwrap();
        let titles = workspace.host.services().channel_titles().unwrap();
        titles.offer(titles::Target::Chat(console_session.id));
        assert_eq!(settled_name(&workspace, id), "Release");

        moves(&workspace, id, chat.id, Some(console_pane.id));
        assert_eq!(settled_name(&workspace, id), "Release");

        console_exits(&workspace, console_session.id);
        assert_eq!(settled_name(&workspace, id), "Release");
        console_handle.close().unwrap();
        chat_handle.close().unwrap();
    }
}

/// Retiring a console terminal on this daemon (before a window updates the
/// saved pane to `Exited`), removing its paired chat while the console PTY is
/// still running, or a failed console continuity never blocks a trailing chat.
#[test]
fn retiring_unpairing_or_failing_a_console_terminal_promotes_the_next_chat() {
    use crate::{
        chat::{
            Command, Event,
            protocol::{Adapter, Step},
        },
        model::ChannelTitleSource::Provider,
    };

    struct Named(&'static str);
    impl Adapter for Named {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                events: vec![
                    Event::OpeningHistoryComplete,
                    Event::Session {
                        id: "console-thread".into(),
                        title: Some(self.0.into()),
                    },
                    Event::Ready(true),
                ],
                ..Default::default()
            })
        }

        fn command(&mut self, _: Command) -> Result<Step, String> {
            Ok(Step::default())
        }

        fn receive(&mut self, _: serde_json::Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }

    let workspace = Workspace::new();
    let (_agent_a, console_a, session_a, _guard_a, handle_a) =
        console_agent_pane(&workspace, Named("Console parser audit"));
    let (agent_b, console_b, session_b, _guard_b, handle_b) =
        console_agent_pane(&workspace, Named("Console parser audit"));
    let deadline = Instant::now() + Duration::from_secs(5);
    for handle in [&handle_a, &handle_b] {
        while !handle
            .conversation_naming()
            .is_ok_and(|naming| naming.title() == Some(("Console parser audit".into(), Provider)))
        {
            assert!(
                Instant::now() < deadline,
                "the console chat never had its title"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }
    let (chat_a, chat_handle_a) = resident_chat(&workspace, ASKED);
    let (chat_b, chat_handle_b) = resident_chat(&workspace, ASKED);
    let (chat_c, chat_handle_c) = resident_chat(&workspace, ASKED);

    let mut failed_console = session_a.clone();
    failed_console.id = TerminalId::new();
    failed_console.continuity = TerminalContinuity::Failed {
        typed_error: crate::model::RuntimeError {
            code: "spawn".into(),
            message: "fixture".into(),
        },
        retryable: true,
    };

    let retired_channel = workspace.channel("", Manual, vec![console_a, chat_a.clone()]);
    let unpaired_channel = workspace.channel("", Manual, vec![console_b, chat_b.clone()]);
    insert_live_console_agent(
        &workspace,
        unpaired_channel,
        agent_b,
        &session_b,
        Some("reviewer"),
        Some("Audit the token cache"),
    );
    let failed_channel = workspace.channel(
        "",
        Manual,
        vec![
            terminal_pane(&workspace, "Agent", &failed_console),
            chat_c.clone(),
        ],
    );

    workspace.start_titler();
    assert_eq!(
        settled_name(&workspace, retired_channel),
        "Console parser audit"
    );
    assert_eq!(
        settled_name(&workspace, unpaired_channel),
        "Console parser audit"
    );
    assert_eq!(settled_name(&workspace, failed_channel), ASKED);

    // Retiring the console terminal while the pane still carries
    // `RelaunchAvailable { last_exit: None }` promotes the trailing chat.
    workspace.host.lock().unwrap().retire_terminal(session_a.id);
    assert_eq!(settled_name(&workspace, retired_channel), ASKED);
    assert!(
        edit_delta(
            &workspace.host,
            1,
            ModelEdit::SuggestConversationTitle {
                id: retired_channel,
                card: chat_a.id,
                expected_revision: snapshot_view(&workspace.host, retired_channel).0.revision,
                title: ASKED.into(),
                source: Prompt,
            },
        )
        .is_ok()
    );

    // Removing the paired chat while the console PTY is still running
    // immediately treats the console as absent and promotes the trailing chat.
    let removed = workspace.host.lock().unwrap().remove_chat(session_b.id);
    assert!(removed.is_some());
    assert_eq!(settled_name(&workspace, unpaired_channel), ASKED);
    assert!(
        edit_delta(
            &workspace.host,
            1,
            ModelEdit::SuggestConversationTitle {
                id: unpaired_channel,
                card: chat_b.id,
                expected_revision: snapshot_view(&workspace.host, unpaired_channel).0.revision,
                title: ASKED.into(),
                source: Prompt,
            },
        )
        .is_ok()
    );

    handle_a.close().unwrap();
    handle_b.close().unwrap();
    chat_handle_a.close().unwrap();
    chat_handle_b.close().unwrap();
    chat_handle_c.close().unwrap();
}
