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
    let dormant = titles::refresh(&workspace.host, titles::Target::Channel(id))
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
        titles::refresh(&workspace.host, titles::Target::Channel(id))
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
/// agent has a name for its work, and follows that agent. A plain shell
/// names nothing, and an agent further along renames nothing.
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
    assert_eq!(settled_name(&workspace, id), "Fix the lexer");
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

    // The next agent in the same terminal withdraws the last one's name, and
    // finds the title it left.
    calls_its_work(&workspace, terminal, "Lexer");
    assert_eq!(settled_name(&workspace, id), "Lexer");
    reports(&workspace, terminal, titled("✳ Fix the lexer"));
    agent_runs(&workspace, terminal, false);
    agent_runs(&workspace, terminal, true);
    calls_its_work(&workspace, terminal, "");
    assert_eq!(settled_name(&workspace, id), "Lexer");
}
