use super::*;
use crate::{
    chat::{Launch, protocol::Step},
    host::{
        model::Registry,
        state::{HostLock, HostState},
    },
    model::{
        HostIncarnation, HostSessionId, HostSessionProof, LaunchRecipe, ProjectKind, TerminalId,
    },
    workspace_model::ModelEdit,
};
use serde_json::{Value, json};
use std::{fs, path::PathBuf};

/// Records what a conversation is told about its project.
#[derive(Default)]
struct Recorder(Option<Value>);

impl Adapter for Recorder {
    fn trust_project(&mut self, trust: project_trust::CodexTrust) {
        self.0 = Some(trust.projects);
    }
    fn initialize(&mut self) -> Result<Step, String> {
        Ok(Step::default())
    }
    fn command(&mut self, _: chat::Command) -> Result<Step, String> {
        Ok(Step::default())
    }
    fn receive(&mut self, _: Value) -> Result<Step, String> {
        Ok(Step::default())
    }
}

struct Fixture {
    _root: tempfile::TempDir,
    host: SharedHost,
    project: PathBuf,
    home: PathBuf,
}

/// What a start passed on, and the row it added.
type Started = (Vec<String>, Option<Value>, Option<Item>);

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let path = fs::canonicalize(root.path()).unwrap();
        let (project, home) = (path.join("project"), path.join("home"));
        fs::create_dir_all(project.join(".claude")).unwrap();
        fs::create_dir_all(project.join(".codex")).unwrap();
        fs::create_dir_all(project.join(".muse")).unwrap();
        fs::create_dir_all(&home).unwrap();
        fs::write(
            project.join(".claude/settings.json"),
            r#"{"permissions": {"allow": ["Bash(make)"]}}"#,
        )
        .unwrap();
        fs::write(project.join(".codex/hooks.json"), "{}").unwrap();
        fs::write(project.join(".muse/config.toml"), "").unwrap();
        let mut registry = Registry::at(&path.join("registry.sqlite3")).unwrap();
        registry
            .apply(&ModelEdit::OpenProject {
                repository: project.clone(),
                name: "project".into(),
                kind: ProjectKind::Folder,
            })
            .unwrap();
        let mut state = HostState::new(HostSessionProof {
            host_session_id: HostSessionId::new("project-trust"),
            boot_id: "boot".into(),
            host_incarnation: HostIncarnation::new("incarnation"),
        });
        state.install_model(registry);
        Self {
            _root: root,
            host: Arc::new(HostLock::new(state)),
            project,
            home,
        }
    }

    /// What Codex is told about the project.
    fn config(&self, level: &str) -> Value {
        json!({(self.project.to_str().unwrap()): {"trust_level": level}})
    }

    fn session(
        &self,
        provider: Provider,
        conversation: Option<&str>,
        arguments: &[&str],
    ) -> Session {
        let recipe = LaunchRecipe {
            program: "provider".into(),
            arguments: arguments.iter().map(|&argument| argument.into()).collect(),
            working_directory: self.project.clone(),
            environment: [("HOME".to_owned(), self.home.to_string_lossy().into_owned())].into(),
            unset_environment: Default::default(),
        };
        Session {
            id: TerminalId::new(),
            launch: Launch {
                provider,
                session_id: conversation.map(str::to_owned),
                recipe,
                draft_model: None,
            },
            proof: None,
            terminal: None,
            owned_codex_listener: None,
            native_continuity: Default::default(),
        }
    }

    fn start(
        &self,
        provider: Provider,
        arguments: &[&str],
        managed: bool,
        settings: Option<AppSettings>,
    ) -> Started {
        self.resume(provider, None, arguments, managed, settings)
    }

    fn resume(
        &self,
        provider: Provider,
        conversation: Option<&str>,
        arguments: &[&str],
        managed: bool,
        settings: Option<AppSettings>,
    ) -> Started {
        let session = self.session(provider, conversation, arguments);
        let mut spec = ProcessSpec::from(&session.launch.recipe);
        let mut adapter = Recorder::default();
        let notice = apply_with(
            &self.host,
            &session,
            managed,
            || settings,
            &mut spec,
            &mut adapter,
        );
        // What the chat is saved with never says the project is trusted.
        assert_eq!(session.launch.recipe.arguments, arguments);
        (spec.arguments, adapter.0, notice)
    }
}

const NOTHING: Started = (Vec::new(), None, None);

fn off() -> Option<AppSettings> {
    Some(AppSettings {
        trust_projects_in_chats: false,
        ..AppSettings::default()
    })
}

fn on() -> Option<AppSettings> {
    Some(AppSettings::default())
}

#[test]
fn a_chat_trusts_its_project_for_its_own_process_only() {
    let fixture = Fixture::new();
    let (claude, _, notice) = fixture.start(Provider::Claude, &[], false, on());
    assert_eq!(claude, ["--allowedTools", "Bash(make)"]);
    assert_eq!(notice, None);
    assert_eq!(
        fixture.start(Provider::Muse, &[], false, on()),
        (vec!["--trust-workspace".into()], None, None)
    );
    assert_eq!(
        fixture.start(Provider::Codex, &[], false, on()),
        (Vec::new(), Some(fixture.config("trusted")), None)
    );
    for provider in [Provider::Antigravity, Provider::Omp] {
        assert_eq!(fixture.start(provider, &[], false, on()), NOTHING);
        assert_eq!(fixture.start(provider, &[], false, off()), NOTHING);
    }
    assert_eq!(fs::read_dir(&fixture.home).unwrap().count(), 0);
}

#[test]
fn an_untrusted_chat_says_what_is_off() {
    let fixture = Fixture::new();
    for (provider, brought) in [
        (Provider::Claude, "1 permission rule"),
        (Provider::Codex, "hooks"),
        (Provider::Muse, "Muse settings"),
    ] {
        let (arguments, config, notice) = fixture.start(provider, &[], false, off());
        assert!(arguments.is_empty(), "{provider:?}: {arguments:?}");
        // Codex would otherwise record the project as trusted by itself.
        assert_eq!(
            config,
            (provider == Provider::Codex).then(|| fixture.config("untrusted"))
        );
        let ItemContent::Delivery { body, .. } = notice.unwrap().content else {
            panic!("the row is not a notice");
        };
        assert!(body.contains(brought), "{provider:?}: {body}");
        // Another computer's window shows this chat too.
        let computer = crate::mobile::host_name()
            .map(|name| format!(" on {name}"))
            .unwrap_or_default();
        assert!(
            body.contains(&format!("in Settings{computer}, under Projects")),
            "{provider:?}: {body}"
        );
    }
    fs::remove_file(fixture.project.join(".claude/settings.json")).unwrap();
    assert_eq!(
        fixture.start(Provider::Claude, &[], false, off()).2,
        None,
        "nothing is off where the project brings nothing"
    );
}

/// Neither an agent's own start nor settings that can't be read trust a
/// project, and both say what is off.
#[test]
fn trust_is_withheld_from_an_agents_start_and_without_settings() {
    let fixture = Fixture::new();
    let bypass = ["--permission-mode", "bypassPermissions"];
    for (arguments, managed, settings) in [
        (&[][..], true, on()),
        (&bypass[..], true, on()),
        (&[][..], false, None),
    ] {
        let (claude, config, notice) =
            fixture.start(Provider::Claude, arguments, managed, settings.clone());
        assert_eq!(claude, arguments);
        assert_eq!(config, None);
        assert!(notice.is_some());
        let (_, config, notice) = fixture.start(Provider::Codex, &[], managed, settings);
        assert_eq!(config, Some(fixture.config("untrusted")));
        assert!(notice.is_some());
    }
}

/// Whoever reopens it, a conversation an agent started stays without trust.
#[test]
fn trust_is_withheld_where_an_agent_started_the_conversation() {
    use crate::agent_execution::{Destination, HostedSession, Lineage, Spec, Submit, Surface};
    let fixture = Fixture::new();
    let provider = Provider::Claude;
    {
        let registry = crate::host::agent_execution::registry(&fixture.host).unwrap();
        let mut registry = registry.lock().unwrap();
        for (origin, conversation) in [
            (
                Origin::Child {
                    parent: Lineage(TerminalId::new()),
                },
                "started-by-an-agent",
            ),
            (Origin::User, "started-by-the-person"),
        ] {
            let request = Submit {
                name: None,
                destination: Destination::New(Spec {
                    provider,
                    account: None,
                    target: crate::agent_execution::Target {
                        repository: fixture.project.clone(),
                        directory: fixture.project.clone(),
                        placement: None,
                    },
                    surface: Surface::Chat,
                    model: None,
                    permission_mode: None,
                    reasoning_effort: None,
                }),
                prompt: "Read the notes".into(),
                idempotency_key: conversation.into(),
            };
            let agent = registry.submit_agent(&origin, &request, 1).unwrap().agent;
            let mut session = fixture.session(provider, Some(conversation), &[]);
            session.proof = Some(HostSessionProof {
                host_session_id: HostSessionId::new("project-trust"),
                boot_id: "boot".into(),
                host_incarnation: HostIncarnation::new("incarnation"),
            });
            registry
                .bind_agent(agent.id, None, HostedSession::Chat(session))
                .unwrap();
        }
    }
    let resume = |conversation| fixture.resume(provider, Some(conversation), &[], false, on());
    let (arguments, _, notice) = resume("started-by-an-agent");
    assert!(arguments.is_empty(), "{arguments:?}");
    assert!(notice.is_some());
    for conversation in ["started-by-the-person", "started-elsewhere"] {
        assert_eq!(
            resume(conversation),
            (
                vec!["--allowedTools".into(), "Bash(make)".into()],
                None,
                None
            )
        );
    }
}

/// Codex wouldn't start in a project it trusts with a file it can't read.
#[test]
fn a_chat_starts_untrusted_where_codex_cannot_read_the_project() {
    let fixture = Fixture::new();
    let file = fixture.project.join(".codex/config.toml");
    fs::write(&file, "model = ").unwrap();
    let (_, config, notice) = fixture.start(Provider::Codex, &[], false, on());
    assert_eq!(config, Some(fixture.config("untrusted")));
    let ItemContent::Delivery { body, .. } = notice.unwrap().content else {
        panic!("the row is not a notice");
    };
    assert!(body.contains(file.to_str().unwrap()), "{body}");
    // It is no matter to the others.
    assert_eq!(fixture.start(Provider::Muse, &[], false, on()).2, None);
}

/// A choice typed wrong in the file is not the default, which trusts.
#[test]
fn a_choice_that_cannot_be_used_is_not_taken_for_trust() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("settings.toml");
    let read = |text: &str| {
        let version = crate::settings::SETTINGS_SCHEMA_VERSION;
        fs::write(&path, format!("schema_version = {version}\n{text}")).unwrap();
        readable(crate::settings::read_file(&path))
    };
    assert!(readable(crate::settings::read_file(&path)).is_some_and(|s| s.trust_projects_in_chats));
    assert!(read("trust_projects_in_chats = false").is_some_and(|s| !s.trust_projects_in_chats));
    assert!(read("sidebar_worktrees = 7").is_some());
    for text in [
        "trust_projects_in_chats = \"no\"",
        "project_trust = false",
        "[project_trust]\n\"/a\" = \"no\"",
        "trust_projects_in_chats = ",
    ] {
        assert_eq!(read(text), None, "{text}");
    }
}

#[test]
fn a_folder_that_is_no_project_is_left_to_the_provider() {
    let mut fixture = Fixture::new();
    let other = fixture.home.join("elsewhere");
    fs::create_dir_all(other.join(".claude")).unwrap();
    fs::write(
        other.join(".claude/settings.json"),
        r#"{"permissions": {"allow": ["Bash(make)"]}}"#,
    )
    .unwrap();
    fixture.project = other;
    for settings in [on(), off()] {
        assert_eq!(
            fixture.start(Provider::Claude, &[], false, settings),
            NOTHING
        );
    }
}
