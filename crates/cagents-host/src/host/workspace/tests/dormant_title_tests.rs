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
            let idle = {
                let state = self.host.lock().unwrap();
                state.channel_titles.as_ref().unwrap().idle()
            };
            if idle {
                break;
            }
            assert!(Instant::now() < deadline, "the titler never caught up");
            thread::sleep(Duration::from_millis(5));
        }
    }
}

/// A channel whose conversation is not resident takes the title its pane kept
/// from when it was last shown, and a later change to the view does not read
/// it again.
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
