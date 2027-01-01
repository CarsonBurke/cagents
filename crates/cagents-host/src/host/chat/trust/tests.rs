use super::*;
use crate::{
    chat::{ItemContent, Launch, protocol::Step},
    host::{
        model::Registry,
        state::{HostLock, HostState},
    },
    model::{
        AgentId, HostIncarnation, HostSessionId, HostSessionProof, LaunchRecipe, ProjectKind,
        RunId, TerminalId,
    },
    workspace_model::{ApartFixture, ModelEdit, fixture_git},
};
use serde_json::{Value, json};
use std::{fs, path::PathBuf};

/// Records what a conversation is told about its project, whether it can start
/// without it, whether it asks before most commands, whether its project is on,
/// and what goes with its server.
#[derive(Default)]
struct Recorder(Option<Value>, bool, bool, bool, ProjectLimits);

impl Adapter for Recorder {
    fn trust_project(&mut self, trust: project_trust::CodexTrust) {
        self.4 = ProjectLimits::of(Some(&trust));
        self.0 = Some(trust.projects);
    }
    fn fall_back_without_project(&mut self, _: CodexFallback) {
        self.1 = true;
    }
    fn always_ask(&mut self) {
        self.2 = true;
    }
    fn project_is_on(&mut self) {
        self.3 = true;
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
    root: tempfile::TempDir,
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
            root,
            host: Arc::new(HostLock::new(state)),
            project,
            home,
        }
    }

    /// A chat in `directory`, a checkout of a repository the person added,
    /// with the same files in it as the project.
    fn in_repository(repository: &Path, directory: &Path) -> Self {
        let mut fixture = Self::new();
        for file in [
            ".claude/settings.json",
            ".codex/hooks.json",
            ".muse/config.toml",
        ] {
            let to = directory.join(file);
            fs::create_dir_all(to.parent().unwrap()).unwrap();
            fs::copy(fixture.project.join(file), to).unwrap();
        }
        fixture.open(repository, directory);
        fixture
    }

    /// Adds `repository` as a project, for chats in its checkout `directory`.
    fn open(&mut self, repository: &Path, directory: &Path) {
        let registry = crate::host::agent_execution::registry(&self.host).unwrap();
        registry
            .lock()
            .unwrap()
            .apply(&ModelEdit::OpenProject {
                repository: repository.into(),
                name: "repository".into(),
                kind: ProjectKind::Git,
            })
            .unwrap();
        self.project = directory.into();
    }

    /// What Codex is told about a project and the folder around it, which is
    /// off.
    fn config_in(&self, around: &Path, level: &str) -> Value {
        json!({
            (around.to_str().unwrap()): {"trust_level": "untrusted"},
            (self.project.to_str().unwrap()): {"trust_level": level},
        })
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

    /// An agent of `origin` whose chat is in Claude Code's `conversation`.
    fn agent(
        &self,
        registry: &mut Registry,
        origin: &Origin,
        conversation: &str,
        key: &str,
    ) -> (AgentId, RunId, Session) {
        let started = (Provider::Claude, None, &[] as &[&str]);
        self.agent_with(registry, origin, conversation, key, started)
    }

    /// The same for one of a provider, asked to start in a mode if in any, and
    /// launched with arguments.
    fn agent_with(
        &self,
        registry: &mut Registry,
        origin: &Origin,
        conversation: &str,
        key: &str,
        (provider, asked, arguments): (Provider, Option<&str>, &[&str]),
    ) -> (AgentId, RunId, Session) {
        use crate::agent_execution::{Destination, HostedSession, Spec, Submit, Surface};
        let request = Submit {
            name: None,
            destination: Destination::New(Spec {
                provider,
                account: None,
                target: crate::agent_execution::Target {
                    repository: self.project.clone(),
                    directory: self.project.clone(),
                    placement: None,
                },
                surface: Surface::Chat,
                model: None,
                permission_mode: asked.map(str::to_owned),
                reasoning_effort: None,
            }),
            prompt: "Read the notes".into(),
            idempotency_key: key.into(),
        };
        let accepted = registry.submit_agent(origin, &request, 1).unwrap();
        let mut session = self.session(provider, Some(conversation), arguments);
        session.proof = Some(HostSessionProof {
            host_session_id: HostSessionId::new("project-trust"),
            boot_id: "boot".into(),
            host_incarnation: HostIncarnation::new("incarnation"),
        });
        registry
            .bind_agent(
                accepted.agent.id,
                None,
                HostedSession::Chat(session.clone()),
            )
            .unwrap();
        (accepted.agent.id, accepted.run.id, session)
    }

    /// The chat of an agent that another agent started, asked and launched like
    /// [`Self::agent_with`].
    fn child(&self, key: &str, started: (Provider, Option<&str>, &[&str])) -> Session {
        let parent = crate::agent_execution::Lineage(TerminalId::new());
        let registry = crate::host::agent_execution::registry(&self.host).unwrap();
        let mut registry = registry.lock().unwrap();
        self.agent_with(&mut registry, &Origin::Child { parent }, key, key, started)
            .2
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
        self.launch(&session, managed, settings)
    }

    fn launch(&self, session: &Session, managed: bool, settings: Option<AppSettings>) -> Started {
        let spec = ProcessSpec::from(&session.launch.recipe);
        self.apply(session, spec, managed, settings).unwrap()
    }

    /// Prepares `spec` for the chat `session`, or says why it can't start.
    fn apply(
        &self,
        session: &Session,
        mut spec: ProcessSpec,
        managed: bool,
        settings: Option<AppSettings>,
    ) -> Result<Started, String> {
        let arguments = session.launch.recipe.arguments.clone();
        let mut adapter = Recorder::default();
        let notice = apply_with(
            &self.host,
            session,
            managed,
            || settings,
            &mut spec,
            &mut adapter,
        );
        // Codex may refuse what a project it trusts is configured with, also
        // where the person trusted it in Codex and it is told nothing.
        if let Some(told) = &adapter.0 {
            let trusted = told[self.project.to_str().unwrap()]["trust_level"] == "trusted";
            assert_eq!(adapter.1, trusted);
        }
        // Codex doesn't start with the policy in its configuration, and takes
        // it with the thread.
        let replaced = project_trust::CODEX_ALWAYS_ASKS.map(str::to_owned);
        assert_eq!(adapter.2, spec.arguments.starts_with(&replaced));
        // What the chat is saved with never says the project is trusted.
        assert_eq!(session.launch.recipe.arguments, arguments);
        Ok((spec.arguments, adapter.0, notice?))
    }
}

fn body(notice: Option<Item>) -> String {
    match notice
        .expect("the chat has a row about its project")
        .content
    {
        ItemContent::Delivery { body, .. } => body,
        _ => panic!("the row is not a notice"),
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

const STILL_RUNS: &str = "Its hooks, variables, helpers and other MCP servers still run.";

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
        // The others hold these back too.
        assert_eq!(
            body.contains(STILL_RUNS),
            provider == Provider::Claude,
            "{provider:?}: {body}"
        );
        // Another computer's window shows this chat too.
        let computer = crate::mobile::host_name()
            .map(|name| format!(" on {name}"))
            .unwrap_or_default();
        assert!(
            body.contains(&format!("in Settings{computer}, under Projects")),
            "{provider:?}: {body}"
        );
    }
    // Here its other servers don't run.
    let strict = fixture.start(Provider::Claude, &["--strict-mcp-config"], false, off());
    assert!(!body(strict.2).contains(STILL_RUNS));
    fs::remove_file(fixture.project.join(".claude/settings.json")).unwrap();
    assert_eq!(
        fixture.start(Provider::Claude, &[], false, off()).2,
        None,
        "nothing is off where the project brings nothing"
    );
}

/// An agent's own start doesn't trust a project, and says what is off.
#[test]
fn trust_is_withheld_from_an_agents_start() {
    let fixture = Fixture::new();
    let bypass = ["--permission-mode", "bypassPermissions"];
    for arguments in [&[][..], &bypass[..]] {
        let (claude, config, notice) = fixture.start(Provider::Claude, arguments, true, on());
        assert_eq!(claude, arguments);
        assert_eq!(config, None);
        assert!(notice.is_some());
        let (_, config, notice) = fixture.start(Provider::Codex, &[], true, on());
        assert_eq!(config, Some(fixture.config("untrusted")));
        assert!(notice.is_some());
    }
}

/// An open agent's conversation is the agent's that started it. Once closed it
/// is the person's, who alone can reopen it, however it began.
#[test]
fn trust_is_withheld_from_an_agents_conversation_until_the_agent_is_closed() {
    use crate::agent_execution::Lineage;
    let fixture = Fixture::new();
    let provider = Provider::Claude;
    let mut agents = Vec::new();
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
            let (agent, run, _) = fixture.agent(&mut registry, &origin, conversation, conversation);
            agents.push((origin, agent, run));
        }
    }
    let resume = |conversation| fixture.resume(provider, Some(conversation), &[], false, on());
    let (arguments, _, notice) = resume("started-by-an-agent");
    assert!(arguments.is_empty(), "{arguments:?}");
    assert!(notice.is_some());
    let trusted = || {
        (
            vec!["--allowedTools".into(), "Bash(make)".into()],
            None,
            None,
        )
    };
    for conversation in ["started-by-the-person", "started-elsewhere"] {
        assert_eq!(resume(conversation), trusted());
    }
    {
        let registry = crate::host::agent_execution::registry(&fixture.host).unwrap();
        let mut registry = registry.lock().unwrap();
        for (origin, agent, run) in agents {
            let run = registry.agent_run(run).unwrap();
            registry.cancel_agent_run_at_close(&run, 2).unwrap();
            registry.close_agent(&origin, agent).unwrap();
        }
    }
    assert_eq!(resume("started-by-an-agent"), trusted());
    // Turned off since it began, the setting counts as it is now.
    let asked = fixture.resume(provider, Some("started-by-an-agent"), &[], false, off());
    assert!(asked.0.is_empty() && asked.2.is_some());
}

/// An agent's agent was closed, and another one resumed its conversation.
#[test]
fn a_closed_agents_chat_is_the_open_agents_that_has_its_conversation() {
    use crate::agent_execution::Lineage;
    let fixture = Fixture::new();
    let origin = Origin::Child {
        parent: Lineage(TerminalId::new()),
    };
    let registry = crate::host::agent_execution::registry(&fixture.host).unwrap();
    let start = |key: &str| {
        let mut registry = registry.lock().unwrap();
        fixture.agent(&mut registry, &origin, "shared", key)
    };
    let close = |agent, run| {
        let mut registry = registry.lock().unwrap();
        let run = registry.agent_run(run).unwrap();
        registry.cancel_agent_run_at_close(&run, 2).unwrap();
        registry.close_agent(&origin, agent).unwrap();
    };
    let (first, first_run, session) = start("first");
    let (second, second_run, _) = start("second");
    let trusted = || !fixture.launch(&session, false, on()).0.is_empty();
    close(first, first_run);
    assert!(!trusted());
    close(second, second_run);
    assert!(trusted());
}

/// A conversation is told that an agent or an automation started it, and in
/// which mode, but not that the person did.
#[test]
fn a_conversation_has_the_mode_an_agent_started_it_in() {
    use crate::agent_execution::{Destination, HostedSession, Lineage, Spec, Submit, Surface};
    let fixture = Fixture::new();
    let mode = Some("on-request/workspace-write".to_owned());
    let agent = Origin::Child {
        parent: Lineage(TerminalId::new()),
    };
    let automation = Origin::Automation {
        id: uuid::Uuid::new_v4(),
    };
    for (origin, named, told) in [
        (&agent, &mode, Some(mode.clone())),
        (&automation, &mode, Some(mode.clone())),
        (&automation, &None, Some(None)),
        (&Origin::User, &mode, None),
    ] {
        let request = Submit {
            name: None,
            destination: Destination::New(Spec {
                provider: Provider::Codex,
                account: None,
                target: crate::agent_execution::Target {
                    repository: fixture.project.clone(),
                    directory: fixture.project.clone(),
                    placement: None,
                },
                surface: Surface::Chat,
                model: None,
                permission_mode: named.clone(),
                reasoning_effort: None,
            }),
            prompt: "Read the notes".into(),
            idempotency_key: TerminalId::new().to_string(),
        };
        let conversation = TerminalId::new().to_string();
        let mut session = fixture.session(Provider::Codex, Some(&conversation), &[]);
        session.proof = Some(HostSessionProof {
            host_session_id: HostSessionId::new("started-by-agent"),
            boot_id: "boot".into(),
            host_incarnation: HostIncarnation::new("incarnation"),
        });
        {
            let registry = crate::host::agent_execution::registry(&fixture.host).unwrap();
            let mut registry = registry.lock().unwrap();
            let agent = registry.submit_agent(origin, &request, 1).unwrap().agent;
            registry
                .bind_agent(agent.id, None, HostedSession::Chat(session.clone()))
                .unwrap();
        }
        let started = crate::host::chat::mode_started_by_agent(&fixture.host, &session);
        assert_eq!(started, told, "{origin:?} {named:?}");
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

/// Mistral Vibe takes no answer from cagents, so a chat says what it is
/// without and where to trust the project.
#[test]
fn a_mistral_vibe_chat_says_what_its_own_trust_leaves_out() {
    let fixture = Fixture::new();
    let started = || fixture.start(Provider::Vibe, &[], false, on());
    assert_eq!(started(), NOTHING);
    fs::write(fixture.project.join("AGENTS.md"), "Be brief.").unwrap();
    let (arguments, _, notice) = started();
    assert!(arguments.is_empty(), "{arguments:?}");
    let said = body(notice);
    assert!(said.contains("from the project: instructions."), "{said}");
    assert!(
        said.contains("run Mistral Vibe in a terminal in this folder and trust it"),
        "{said}"
    );
    let record = fixture.home.join(".vibe/trusted_folders.toml");
    fs::create_dir(record.parent().unwrap()).unwrap();
    fs::write(record, format!("trusted = [{:?}]", fixture.project)).unwrap();
    assert_eq!(started(), NOTHING);
}

/// Trust a terminal was started with doesn't outlast the person's no.
#[test]
fn a_launch_that_carried_trust_follows_the_project_now() {
    let fixture = Fixture::new();
    let carried = ["--trust-workspace", "--disable-write"];
    let trusted = fixture.start(Provider::Muse, &carried, false, on());
    assert_eq!(trusted.0, ["--disable-write", "--trust-workspace"]);
    for (managed, settings) in [(false, off()), (true, on())] {
        let (arguments, _, notice) = fixture.start(Provider::Muse, &carried, managed, settings);
        assert_eq!(arguments, ["--disable-write"]);
        assert!(body(notice).contains("Muse settings"));
    }
}

const ASKED: [Provider; 3] = [Provider::Claude, Provider::Codex, Provider::Muse];

/// Whether a start trusted `directory`.
fn trusts(started: &Started, directory: &Path) -> bool {
    let (arguments, told, _) = started;
    let told = told
        .as_ref()
        .is_some_and(|told| told[directory.to_str().unwrap()]["trust_level"] == "trusted");
    told || !arguments.is_empty()
}

#[test]
fn a_worktree_without_a_primary_checkout_is_trusted_like_its_project() {
    for apart in ApartFixture::all() {
        let fixture = Fixture::in_repository(&apart.repository, &apart.linked);
        for (provider, brought) in
            ASKED
                .into_iter()
                .zip(["1 permission rule", "hooks", "Muse settings"])
        {
            let started = fixture.start(provider, &[], false, on());
            assert!(trusts(&started, &apart.linked), "{}", apart.shape);
            assert_eq!(started.2, None);
            let started = fixture.start(provider, &[], false, off());
            assert!(!trusts(&started, &apart.linked), "{}", apart.shape);
            let body = body(started.2);
            assert!(body.contains(brought), "{body}");
        }
    }
}

/// With trust automatic or not, the chat starts and says that it can't be told
/// whose checkout it is in.
#[test]
fn a_checkout_that_cannot_be_confirmed_starts_untrusted_and_says_so() {
    for apart in ApartFixture::all() {
        let Some(main) = &apart.main else { continue };
        let fixture = Fixture::in_repository(&apart.repository, main);
        for provider in ASKED {
            for settings in [on(), off()] {
                let started = fixture.start(provider, &[], false, settings);
                assert!(!trusts(&started, main), "{provider:?} {}", apart.shape);
                let body = body(started.2);
                assert!(body.contains("can’t confirm"), "{body}");
                assert!(body.contains(main.to_str().unwrap()), "{body}");
            }
        }
    }
}

#[test]
fn a_worktree_that_cannot_be_looked_up_starts_untrusted_and_says_so() {
    for apart in ApartFixture::all() {
        let fixture = Fixture::in_repository(&apart.repository, &apart.linked);
        let Some(_locked) = apart.lock_worktrees() else {
            return;
        };
        for provider in ASKED {
            for settings in [on(), off()] {
                let started = fixture.start(provider, &[], false, settings);
                assert!(!trusts(&started, &apart.linked), "{}", apart.shape);
                let body = body(started.2);
                let marker = apart.linked.join(".git");
                assert!(body.contains(marker.to_str().unwrap()), "{body}");
            }
        }
    }
}

/// Trust stands where some of what a project brings can't be read, and the
/// chat says so.
#[test]
fn a_trusted_chat_says_what_could_not_be_read() {
    let fixture = Fixture::new();
    let file = fixture.project.join(".mcp.json");
    fs::write(&file, "{").unwrap();
    let (arguments, _, notice) = fixture.start(Provider::Claude, &[], false, on());
    assert_eq!(arguments, ["--allowedTools", "Bash(make)"]);
    let body = body(notice);
    assert!(body.contains(file.to_str().unwrap()), "{body}");
}

/// The person's answer to the provider may be in a record that can't be read,
/// so the provider decides, and the chat says so.
#[test]
fn a_chat_says_that_the_providers_record_could_not_be_read() {
    let fixture = Fixture::new();
    let record = fixture.home.join(".claude.json");
    fs::write(&record, "{").unwrap();
    for settings in [on(), off()] {
        let (arguments, _, notice) = fixture.start(Provider::Claude, &[], false, settings);
        assert!(arguments.is_empty());
        let body = body(notice);
        assert!(body.contains(record.to_str().unwrap()), "{body}");
    }
}

/// The person's choice with the project turned off.
fn turned_off(fixture: &Fixture) -> Option<AppSettings> {
    let mut settings = AppSettings::default();
    let project = fixture.project.to_string_lossy().into_owned();
    settings.project_trust.insert(project, false);
    Some(settings)
}

/// The project's files, with what they forbid, and a yes for the project in
/// each provider's own record.
fn forbid(fixture: &Fixture) {
    let project = fixture.project.to_str().unwrap();
    for (file, text) in [
        (
            fixture.project.join(".claude/settings.json"),
            r#"{"permissions": {"allow": ["Bash(make)"], "deny": ["Bash(curl:*)"]}}"#.to_owned(),
        ),
        (
            fixture.project.join(".claude/settings.local.json"),
            r#"{"permissions": {"deny": ["Bash(rm:*)"]}}"#.to_owned(),
        ),
        (
            fixture.home.join(".claude.json"),
            json!({"projects": {(project): {"hasTrustDialogAccepted": true}}}).to_string(),
        ),
        (
            fixture.home.join(".codex/config.toml"),
            format!("[projects.{project:?}]\ntrust_level = \"trusted\"\n"),
        ),
        (
            fixture.home.join(".config/muse/trust.json"),
            json!({"projects": {(project): {"decision": "trusted"}}}).to_string(),
        ),
    ] {
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, text).unwrap();
    }
}

/// Off holds whatever the person answered the provider, however the chat is
/// started: new or resumed, by them or by an agent.
#[test]
fn a_project_that_is_off_is_left_out_of_every_start() {
    let fixture = Fixture::new();
    forbid(&fixture);
    let restricted = [
        "--setting-sources",
        "user",
        "--settings",
        r#"{"permissions":{"deny":["Bash(curl:*)","Bash(rm:*)"]}}"#,
    ];
    let project = fixture.project.to_str().unwrap();
    let told = format!(r#"projects={{"{project}"={{trust_level="untrusted"}}}}"#);
    for conversation in [None, Some("saved")] {
        for managed in [false, true] {
            let start = |provider, arguments: &[&str]| {
                let settings = turned_off(&fixture);
                fixture.resume(provider, conversation, arguments, managed, settings)
            };
            let (arguments, _, notice) = start(Provider::Claude, &[]);
            assert_eq!(arguments, restricted);
            let says = body(notice);
            assert!(says.contains("deny and ask rules still apply"), "{says}");
            assert!(!says.contains(STILL_RUNS), "{says}");
            // One of each option, whatever the chat was saved with.
            let saved = [
                "--setting-sources",
                "user,project,local",
                "--settings",
                r#"{"permissions":{"deny":["Bash(rm:*)"]}}"#,
            ];
            let (arguments, _, _) = start(Provider::Claude, &saved);
            for flag in ["--setting-sources", "--settings"] {
                assert_eq!(arguments.iter().filter(|a| *a == flag).count(), 1);
            }
            assert!(arguments[3].contains("Bash(curl:*)"), "{arguments:?}");

            let (arguments, config, notice) = start(Provider::Codex, &[]);
            assert_eq!(arguments, ["-c", &told]);
            assert_eq!(config, Some(fixture.config("untrusted")));
            assert!(body(notice).contains("AGENTS.md"));

            let (arguments, _, notice) = start(Provider::Muse, &["--trust-workspace"]);
            assert!(arguments.is_empty(), "{arguments:?}");
            assert!(body(notice).contains("You trusted this project in Muse"));
            for provider in [Provider::Antigravity, Provider::Omp] {
                let (arguments, _, notice) = start(provider, &[]);
                assert!(arguments.is_empty(), "{arguments:?}");
                assert!(body(notice).contains("still run"));
            }
        }
    }
}

/// A mode a conversation had before is given back as far as the project
/// allows, where that is off.
#[test]
fn a_mode_is_given_back_within_what_a_project_that_is_off_allows() {
    let fixture = Fixture::new();
    fs::write(
        fixture.project.join(".claude/settings.json"),
        r#"{"permissions": {"defaultMode": "plan"}}"#,
    )
    .unwrap();
    fs::write(
        fixture.project.join(".codex/config.toml"),
        "sandbox_mode = \"read-only\"\napproval_policy = \"untrusted\"\n",
    )
    .unwrap();
    let given = |provider, arguments: &[&str], settings: Option<AppSettings>, mode: &str| {
        let session = fixture.session(provider, Some("saved"), arguments);
        let mode = mode.to_owned();
        let settings = settings.as_ref();
        mode_within(&fixture.host, &session, &session.launch, settings, mode)
    };
    for (provider, had, left) in [
        (Provider::Claude, "acceptEdits", "plan"),
        (Provider::Codex, "workspaceWrite", "untrusted/read-only"),
    ] {
        assert_eq!(given(provider, &[], turned_off(&fixture), had), left);
        assert_eq!(given(provider, &[], None, had), left);
        assert_eq!(given(provider, &[], turned_off(&fixture), left), left);
        assert_eq!(given(provider, &[], on(), had), had);
    }
    // One the launch names comes before the project's in any case.
    let launch = ["--permission-mode", "manual"];
    let mode = given(Provider::Claude, &launch, turned_off(&fixture), "auto");
    assert_eq!(mode, "auto");
}

/// What a run that never asks and only reads names, as one that answers prompts
/// did before 0.2.25 and an edited one may still.
const ANSWERING: [&str; 4] = ["--ask-for-approval", "never", "--sandbox", "read-only"];

/// A run that answers prompts never asks one itself: it starts in its mode in a
/// project that is off, also where what that forbids can't be told.
#[test]
fn a_run_that_answers_prompts_keeps_its_mode_in_a_project_that_is_off() {
    let fixture = Fixture::new();
    let mode = "never/read-only";
    let origin = Origin::Automation {
        id: crate::automations::builtin::PERMISSION_REVIEWER_ID,
    };
    let (.., session) = {
        let registry = crate::host::agent_execution::registry(&fixture.host).unwrap();
        let mut registry = registry.lock().unwrap();
        let started = (Provider::Codex, Some(mode), &ANSWERING[..]);
        fixture.agent_with(&mut registry, &origin, "answering", "a", started)
    };
    let says = |settings: Option<AppSettings>| {
        let kept = mode_within(
            &fixture.host,
            &session,
            &session.launch,
            settings.as_ref(),
            mode.into(),
        );
        assert_eq!(kept, mode);
        let says = body(fixture.launch(&session, true, settings).2);
        assert!(!says.contains("asks before most commands"), "{says}");
        says
    };
    for settings in [turned_off(&fixture), None] {
        says(settings);
    }

    let rules = fixture.project.join(".codex/rules");
    fs::create_dir(&rules).unwrap();
    fs::write(rules.join("default.rules"), "").unwrap();
    for settings in [turned_off(&fixture), None] {
        let says = says(settings);
        assert!(says.contains("what they forbid doesn’t hold"), "{says}");
    }

    fs::remove_dir_all(&rules).unwrap();
    fs::write(fixture.project.join(".codex/config.toml"), "model = ").unwrap();
    for settings in [turned_off(&fixture), None] {
        let says = says(settings);
        assert!(says.contains("can only read files. What else"), "{says}");
    }
}

/// The project's own configuration can have set the mode a provider reported
/// while it was on. Only one that somebody asked for comes back past what the
/// project forbids, or past the person's own mode where it forbids nothing.
#[test]
fn a_mode_the_project_set_is_held_to_its_limits_once_it_is_off() {
    let fixture = Fixture::new();
    let codex = fixture.project.join(".codex");
    fs::write(
        codex.join("config.toml"),
        "sandbox_mode = \"danger-full-access\"\napproval_policy = \"never\"\n",
    )
    .unwrap();
    let full = "never/danger-full-access";
    let launch = ["-a", "never", "-s", "danger-full-access"];
    let stricter = ["-a", "on-request", "-s", "danger-full-access"];
    let session = |key: &str, launch: &[&str]| fixture.session(Provider::Codex, Some(key), launch);
    let agent = |key: &str, asked| fixture.child(key, (Provider::Codex, asked, &launch[..]));
    let sessions = [
        // The person named no mode for this chat, or named this one.
        session("chat-without-a-mode", &[]),
        session("chat-with-a-mode", &launch),
        // Or a stricter one, which the project's took the place of.
        session("chat-with-a-stricter-mode", &stricter),
        // The agent that started this one named no mode, so it got that
        // agent's own, or named this one.
        agent("inherited", None),
        agent("asked", Some(full)),
    ];
    let settings = turned_off(&fixture);
    let given = || {
        sessions.each_ref().map(|session| {
            let within = |settings: Option<&AppSettings>| {
                let launch = &session.launch;
                mode_within(&fixture.host, session, launch, settings, "yolo".into())
            };
            assert_eq!(within(on().as_ref()), "yolo");
            // The row of the start says the same.
            let says = body(fixture.launch(session, false, settings.clone()).2);
            let given = within(settings.as_ref());
            let asks = says.contains("so Codex asks before most commands");
            assert_eq!(asks, given.starts_with("untrusted"), "{says}");
            let held = says.contains("doesn’t start in it");
            assert_eq!(
                held,
                given.ends_with("read-only") || given == "readOnly",
                "{says}"
            );
            given
        })
    };
    assert_eq!(given(), ["readOnly", "yolo", "yolo", "readOnly", "yolo"]);
    // What its rules forbid can't be told.
    fs::create_dir(codex.join("rules")).unwrap();
    fs::write(codex.join("rules/default.rules"), "").unwrap();
    let stricter = "on-request/danger-full-access";
    let strictest = "untrusted/read-only";
    assert_eq!(given(), [strictest, "yolo", stricter, strictest, "yolo"]);
}

/// A mode somebody picked for a chat stands there. One that the project's file
/// set is only ever seen, however often, and stays held to its limits.
#[test]
fn a_mode_somebody_picked_stands_in_a_project_that_is_off() {
    let fixture = Fixture::new();
    let record = fixture.root.path().join("chats.sqlite3");
    let (chats, _writer) = crate::host::unfinished::Handle::at(&record).unwrap();
    fixture.host.services().set_unfinished(Some(chats.clone()));
    fs::write(
        fixture.project.join(".codex/config.toml"),
        "sandbox_mode = \"danger-full-access\"\napproval_policy = \"never\"\n",
    )
    .unwrap();
    fs::write(
        fixture.project.join(".claude/settings.json"),
        r#"{"permissions": {"defaultMode": "plan"}}"#,
    )
    .unwrap();
    let settings = turned_off(&fixture);
    let process = uuid::Uuid::new_v4();
    for (provider, conversation, mode, held) in [
        (Provider::Codex, "codex", "yolo", "readOnly"),
        (Provider::Claude, "claude", "acceptEdits", "plan"),
    ] {
        let session = fixture.session(provider, Some(conversation), &[]);
        let given = || {
            let settings = settings.as_ref();
            mode_within(
                &fixture.host,
                &session,
                &session.launch,
                settings,
                mode.into(),
            )
        };
        let says = || body(fixture.launch(&session, false, settings.clone()).2);
        let row = "doesn’t start in it";
        for _ in 0..3 {
            chats.mode_seen(&session, process, mode);
        }
        assert!(!chats.has_pick(&session));
        assert_eq!(given(), held);
        assert_eq!(says().contains(row), provider == Provider::Codex);

        let before = chats.pick_mode(session.id, conversation, mode);
        assert_eq!(given(), mode);
        // The chat isn't known to be in it before it was seen in it.
        assert_eq!(says().contains(row), provider == Provider::Codex);
        chats.mode_seen(&session, process, mode);
        assert_eq!(given(), mode);
        assert!(!says().contains(row));

        chats.unpick_mode(conversation, before);
        assert_eq!(given(), held);
    }
}

/// What its project left a chat as its server started holds in the next daemon too,
/// whatever the project's files say by then.
#[test]
fn a_chat_taken_up_with_its_server_is_held_to_what_that_started_with() {
    let fixture = Fixture::new();
    let record = fixture.root.path().join("chats.sqlite3");
    let (chats, _writer) = crate::host::unfinished::Handle::at(&record).unwrap();
    fixture.host.services().set_unfinished(Some(chats.clone()));
    let file = fixture.project.join(".codex/config.toml");
    let forbids = "sandbox_mode = \"read-only\"\napproval_policy = \"untrusted\"\n";
    let strictest = vec![("approvalPolicy", "untrusted"), ("sandbox", "read-only")];
    let session = fixture.session(Provider::Codex, Some("conversation"), &[]);
    let started = |settings: Option<AppSettings>| {
        let mut spec = ProcessSpec::from(&session.launch.recipe);
        let mut adapter = Recorder::default();
        let settings = || settings;
        apply_with(
            &fixture.host,
            &session,
            false,
            settings,
            &mut spec,
            &mut adapter,
        )
        .unwrap();
        adapter.4
    };
    let limits =
        |trust: Option<CodexTrust>| trust.map(|trust| trust.limits.into_iter().collect::<Vec<_>>());
    // One that says so itself needs no look at the project.
    let taken_up = |kept: &ProjectLimits| {
        let trust = taken_up_with(
            &fixture.host,
            &session,
            kept,
            || panic!("the settings of now say nothing of then"),
            || panic!("nor do the projects of now"),
        );
        limits(trust.unwrap())
    };
    // A server of an earlier version says nothing.
    let taken_up_unsaid = |settings: Option<AppSettings>, projects_read: bool| {
        let registered = || {
            let registry = crate::host::agent_execution::registry(&fixture.host).unwrap();
            let (projects, asked) = registered(&registry.lock().unwrap(), &session);
            Ok((projects.filter(|_| projects_read), asked))
        };
        let unsaid = ProjectLimits::default();
        let trust = taken_up_with(&fixture.host, &session, &unsaid, || settings, registered);
        limits(trust.unwrap())
    };

    fs::write(&file, forbids).unwrap();
    // Turned off since, the project holds what already runs to nothing.
    assert_eq!(started(on()), ProjectLimits::Nothing);
    assert_eq!(taken_up(&ProjectLimits::Nothing), None);
    let off = started(turned_off(&fixture));
    assert_eq!(taken_up(&off), Some(strictest.clone()));
    assert_eq!(
        taken_up_unsaid(turned_off(&fixture), true),
        Some(strictest.clone())
    );
    assert_eq!(taken_up_unsaid(on(), true), None);
    // Where nobody can tell whether it is off, it may be.
    assert_eq!(taken_up_unsaid(None, false), Some(strictest.clone()));

    // An agent in the project can write there.
    fs::write(&file, "").unwrap();
    assert_eq!(taken_up(&off), Some(strictest.clone()));

    // A mode somebody picked counts once the chat was seen in it.
    chats.pick_mode(session.id, "conversation", "yolo");
    assert_eq!(taken_up(&off), Some(strictest));
    chats.mode_seen(&session, uuid::Uuid::new_v4(), "yolo");
    assert_eq!(taken_up(&off), Some(Vec::new()));
}

/// The same for Claude Code, whose files don't say more than the mode.
#[test]
fn a_claude_mode_the_project_set_goes_no_further_than_the_persons_own() {
    let fixture = Fixture::new();
    let file = fixture.project.join(".claude/settings.json");
    let sets = |mode: &str| {
        let settings = json!({"permissions": {"defaultMode": mode}});
        fs::write(&file, settings.to_string()).unwrap();
    };
    let launch = ["--permission-mode", "acceptEdits"];
    let agent = |key: &str, asked| fixture.child(key, (Provider::Claude, asked, &launch[..]));
    let sessions = [
        fixture.session(Provider::Claude, Some("chat-without-a-mode"), &[]),
        fixture.session(Provider::Claude, Some("chat-with-a-mode"), &launch),
        agent("inherited", None),
        agent("asked", Some("acceptEdits")),
    ];
    let settings = turned_off(&fixture);
    let given = |settings: Option<&AppSettings>| {
        sessions.each_ref().map(|session| {
            let mode = "acceptEdits".into();
            mode_within(&fixture.host, session, &session.launch, settings, mode)
        })
    };
    let had = ["acceptEdits"; 4];
    // The mode each is started in.
    let starts = || {
        sessions.each_ref().map(|session| {
            let (arguments, _, notice) = fixture.launch(session, false, settings.clone());
            let mode = chat::fresh::claude_option(&arguments, "--permission-mode");
            let held = body(notice).contains("doesn’t start in it");
            (mode.map(str::to_owned), held)
        })
    };
    let accepts = Some("acceptEdits".to_owned());
    sets("acceptEdits");
    let held = ["manual", "acceptEdits", "manual", "acceptEdits"];
    assert_eq!(given(settings.as_ref()), held);
    assert_eq!(given(on().as_ref()), had);
    assert_eq!(
        starts(),
        [
            (None, true),
            (accepts.clone(), false),
            (Some("default".into()), true),
            (accepts.clone(), false),
        ]
    );
    // The person's own allows as much.
    let own = fixture.home.join(".claude/settings.json");
    fs::create_dir_all(own.parent().unwrap()).unwrap();
    fs::copy(&file, &own).unwrap();
    assert_eq!(given(settings.as_ref()), had);
    assert!(
        starts()
            .iter()
            .all(|(mode, held)| *mode == accepts && !held)
    );
    // The project didn't set what it doesn't allow.
    fs::remove_file(&own).unwrap();
    sets("default");
    assert_eq!(given(settings.as_ref()), had);
}

/// A no for a project is one for what is nested in it, whatever that is to
/// Git, and what the project forbids holds there.
#[test]
fn a_chat_in_a_folder_of_a_project_that_is_off_is_off_too() {
    let mut fixture = Fixture::new();
    forbid(&fixture);
    let settings = turned_off(&fixture);
    let project = fixture.project.clone();
    fixture_git(&project, &["init", "--quiet", "nested"]);
    fs::create_dir(project.join("part")).unwrap();
    for folder in ["part", "nested"] {
        fixture.project = project.join(folder);
        let start = |provider| fixture.start(provider, &[], false, settings.clone());
        let around = format!("It is off with {},", project_trust::shown(&project));
        let (arguments, _, notice) = start(Provider::Claude);
        assert_eq!(arguments[..2], ["--setting-sources", "user"]);
        assert!(arguments[3].contains("Bash(curl:*)"), "{arguments:?}");
        let says = body(notice);
        assert!(says.starts_with(&around), "{says}");
        let (_, config, notice) = start(Provider::Codex);
        assert_eq!(config, Some(fixture.config_in(&project, "untrusted")));
        assert!(body(notice).starts_with(&around));
        assert!(body(start(Provider::Muse).2).starts_with(&around));
        // On, the project lends nothing to what isn't it.
        assert_eq!(fixture.start(Provider::Claude, &[], false, on()), NOTHING);
    }
}

/// A yes for exactly the project of a chat holds in one that is off, but for
/// the servers that one brings.
#[test]
fn a_chat_in_a_project_turned_on_in_one_that_is_off_is_on() {
    let mut fixture = Fixture::new();
    let mut settings = turned_off(&fixture).unwrap();
    fs::write(
        fixture.project.join(".mcp.json"),
        r#"{"mcpServers": {"around": {"command": "around"}}}"#,
    )
    .unwrap();
    fixture_git(&fixture.project, &["init", "--quiet", "nested"]);
    let around = fixture.project.clone();
    let nested = around.join("nested");
    let repository = nested.join(".git");
    fixture.open(&repository, &nested);
    let repository = repository.to_string_lossy().into_owned();
    settings.project_trust.insert(repository, true);
    let start = |provider| fixture.start(provider, &[], false, Some(settings.clone()));
    let without = r#"{"disabledMcpjsonServers":["around"]}"#;
    assert_eq!(
        start(Provider::Claude),
        (vec!["--settings".into(), without.into()], None, None)
    );
    // The yes is for the thread, so the process isn't told of it.
    let told = format!(
        r#"projects={{{}={{trust_level="untrusted"}}}}"#,
        json!(around)
    );
    assert_eq!(
        start(Provider::Codex),
        (
            vec!["-c".into(), told],
            Some(fixture.config_in(&around, "trusted")),
            None
        )
    );
}

#[test]
fn a_chat_in_a_submodule_of_a_project_that_is_off_is_off_too() {
    let [_, apart, _] = ApartFixture::all();
    assert_eq!(apart.shape, "submodule");
    let part = apart.main.clone().unwrap();
    let fixture = Fixture::in_repository(&apart.repository, &part);
    let around = part.parent().unwrap().join(".git");
    let mut settings = AppSettings::default();
    let name = |path: &Path| path.to_string_lossy().into_owned();
    settings.project_trust.insert(name(&around), false);
    // Git's files don't confirm whose checkout it is, so a yes for the
    // submodule doesn't hold against that.
    settings.project_trust.insert(name(&part), true);
    for provider in ASKED {
        let started = fixture.start(provider, &[], false, Some(settings.clone()));
        let says = body(started.2);
        assert!(says.starts_with("It is off with"), "{provider:?}: {says}");
    }
}

/// Codex refuses the policy that asks before most commands in a file, and
/// doesn't even start where the person's own has it.
#[test]
fn a_codex_chat_keeps_asking_as_its_configuration_says() {
    let mut fixture = Fixture::new();
    let asks = |fixture: &Fixture, settings| {
        let (arguments, _, _) = fixture.start(Provider::Codex, &[], false, settings);
        arguments.first().is_some_and(|argument| argument == "-c")
            && arguments[1] == project_trust::CODEX_ALWAYS_ASKS[1]
    };
    let policy = "approval_policy = \"untrusted\"\n";
    // The project's counts where the project does.
    let theirs = fixture.project.join(".codex/config.toml");
    fs::write(&theirs, policy).unwrap();
    assert!(asks(&fixture, on()));
    assert!(!asks(&fixture, off()));
    assert!(!asks(&fixture, turned_off(&fixture)));
    fs::remove_file(&theirs).unwrap();
    assert!(!asks(&fixture, on()));
    // The person's own always does.
    let own = fixture.home.join(".codex/config.toml");
    fs::create_dir_all(own.parent().unwrap()).unwrap();
    fs::write(&own, policy).unwrap();
    let turned_off = turned_off(&fixture);
    for settings in [on(), off(), turned_off] {
        assert!(asks(&fixture, settings));
    }
    fixture.project = fixture.home.join("elsewhere");
    fs::create_dir(&fixture.project).unwrap();
    assert!(asks(&fixture, on()));
}

/// Settings that can't be read may hold a no.
#[test]
fn a_project_counts_as_off_where_the_persons_settings_cannot_be_read() {
    let fixture = Fixture::new();
    forbid(&fixture);
    let why = "cagents couldn’t read your settings, so it treats this project as off.";
    for provider in [
        Provider::Claude,
        Provider::Codex,
        Provider::Muse,
        Provider::Antigravity,
        Provider::Omp,
    ] {
        let (arguments, config, notice) = fixture.start(provider, &[], false, None);
        let (off, told, _) = fixture.start(provider, &[], false, turned_off(&fixture));
        assert_eq!((arguments, config), (off, told), "{provider:?}");
        let says = body(notice);
        assert!(says.starts_with(why), "{says}");
    }
    let mut elsewhere = Fixture::new();
    elsewhere.project = elsewhere.home.join("elsewhere");
    fs::create_dir(&elsewhere.project).unwrap();
    assert_eq!(
        elsewhere.start(Provider::Claude, &[], false, None),
        NOTHING,
        "a folder that is no project has no answer to miss"
    );
}

#[test]
fn a_claude_chat_starts_where_what_the_project_forbids_cannot_be_read() {
    let fixture = Fixture::new();
    let file = fixture.project.join(".claude/settings.local.json");
    fs::write(&file, "{").unwrap();
    for settings in [turned_off(&fixture), None] {
        let (arguments, _, notice) = fixture.start(Provider::Claude, &[], false, settings);
        // Neither file's rules come back.
        assert_eq!(arguments[..2], ["--setting-sources", "user"]);
        assert!(!arguments.concat().contains("Bash"), "{arguments:?}");
        let says = body(notice);
        assert!(says.contains(&project_trust::shown(&file)), "{says}");
        assert!(says.contains("don’t hold in this chat"), "{says}");
    }
}

/// The server may be another program's, so the chat only says so.
#[test]
fn a_chat_on_a_server_that_was_running_says_that_off_does_not_reach_it() {
    let fixture = Fixture::new();
    let session = fixture.session(Provider::Codex, None, &[]);
    let start = |settings| {
        let mut spec = ProcessSpec::from(&session.launch.recipe);
        spec.transport = TransportSpec::UnixWebSocket {
            socket: fixture.home.join("codex.sock"),
            device: 0,
            inode: 0,
        };
        fixture.apply(&session, spec, false, settings).unwrap()
    };
    let (arguments, config, notice) = start(turned_off(&fixture));
    assert!(arguments.is_empty() && config.is_none());
    assert!(body(notice).contains("joined a Codex server"));
    assert_eq!(start(on()), NOTHING);
}

/// An Antigravity chat approves edits for the person only where it is known
/// that they turned nothing off.
#[test]
fn an_antigravity_chat_is_told_that_its_project_is_on() {
    let fixture = Fixture::new();
    let session = fixture.session(Provider::Antigravity, None, &[]);
    let answered = |folder: &Path| {
        let mut settings = AppSettings::default();
        let folder = folder.to_str().unwrap().to_owned();
        settings.project_trust.insert(folder, false);
        Some(settings)
    };
    let around = fixture.project.parent().unwrap();
    for (settings, told) in [
        (on(), true),
        (answered(&fixture.project), false),
        (answered(around), false),
        // Settings that can't be read may turn it off.
        (None, false),
    ] {
        let mut spec = ProcessSpec::from(&session.launch.recipe);
        let mut adapter = Recorder::default();
        apply_with(
            &fixture.host,
            &session,
            false,
            || settings,
            &mut spec,
            &mut adapter,
        )
        .unwrap();
        assert_eq!(adapter.3, told);
    }
}

/// Codex may refuse the project's configuration there as well.
#[test]
fn a_chat_can_start_without_a_project_that_is_trusted_in_codex_itself() {
    let fixture = Fixture::new();
    forbid(&fixture);
    let session = fixture.session(Provider::Codex, None, &[]);
    for settings in [on(), off()] {
        let mut spec = ProcessSpec::from(&session.launch.recipe);
        let mut adapter = Recorder::default();
        let notice = apply_with(
            &fixture.host,
            &session,
            false,
            || settings,
            &mut spec,
            &mut adapter,
        );
        assert_eq!(notice, Ok(None));
        assert_eq!(adapter.0, None, "Codex has the person's answer");
        assert!(adapter.1);
    }
}

#[test]
fn a_chat_says_that_the_persons_projects_could_not_be_read() {
    let fixture = Fixture::new();
    rusqlite::Connection::open(fixture.root.path().join("registry.sqlite3"))
        .unwrap()
        .execute_batch("ALTER TABLE projects RENAME TO unavailable_projects")
        .unwrap();
    for provider in ASKED {
        let (arguments, config, notice) = fixture.start(provider, &[], false, on());
        assert!(arguments.is_empty(), "{arguments:?}");
        assert_eq!(
            config,
            (provider == Provider::Codex).then(|| fixture.config("untrusted"))
        );
        assert_eq!(notice, Some(project_trust::projects_unread()));
    }
    // An answer the person gave holds without the project it was for.
    let (arguments, _, notice) = fixture.start(Provider::Claude, &[], false, turned_off(&fixture));
    assert_eq!(arguments, ["--setting-sources", "user"]);
    assert!(notice.is_some());
}

const KEY: &str = "ANTHROPIC_API_KEY";

/// What the process of `session` starts with, whose account has a sign-in of
/// its own, and the row about what its project would pay with.
fn paid(
    fixture: &Fixture,
    mut session: Session,
    settings: fn(&Fixture) -> Option<AppSettings>,
    store: &project_trust::payer::Store,
) -> (Value, Option<Item>) {
    let recipe = &mut session.launch.recipe;
    recipe
        .environment
        .insert("CLAUDE_CODE_OAUTH_TOKEN".into(), "fake".into());
    let mut spec = ProcessSpec::from(&session.launch.recipe);
    let mut adapter = Recorder::default();
    let settings = || settings(fixture);
    apply_with(
        &fixture.host,
        &session,
        false,
        settings,
        &mut spec,
        &mut adapter,
    )
    .unwrap();
    let row = payer::apply(&session, Some(store), &mut spec);
    let given = spec.arguments.iter().position(|a| a == "--settings");
    let given = given.map_or(Value::Null, |at| {
        serde_json::from_str(&spec.arguments[at + 1]).unwrap()
    });
    (given["env"][KEY].clone(), row)
}

/// A project with a key of its own, and where the answers are kept. Nothing
/// was in use when cagents was updated.
fn with_a_key() -> (Fixture, project_trust::payer::Store) {
    let fixture = Fixture::new();
    let settings = json!({"env": {(KEY): "fake"}}).to_string();
    fs::write(fixture.project.join(".claude/settings.json"), settings).unwrap();
    let store = fixture.home.parent().unwrap().join("config");
    let store = project_trust::payer::Store::at(store);
    store.settle(|_| Ok(Default::default())).unwrap();
    (fixture, store)
}

/// A project's key isn't used whether or not the person trusts the project, is
/// used by every later chat and agent once they press, and isn't even looked
/// at where the project is off.
#[test]
fn a_projects_key_is_used_once_the_person_says_so() {
    let (fixture, store) = with_a_key();
    let session = || fixture.session(Provider::Claude, None, &[]);
    let (key, row) = paid(&fixture, session(), turned_off, &store);
    assert_eq!((key, row), (Value::Null, None));
    for settings in [|_: &Fixture| on(), |_: &Fixture| off()] {
        let (key, row) = paid(&fixture, session(), settings, &store);
        assert_eq!(key, "");
        assert!(project_trust::payer::offered(&row.unwrap()).is_some());
    }
    let (_, row) = paid(&fixture, session(), |_| on(), &store);
    let row = row.unwrap();
    let (project, entry) = project_trust::payer::offered(&row).unwrap();
    store.agree(project, entry).unwrap();
    let agents = {
        let registry = crate::host::agent_execution::registry(&fixture.host).unwrap();
        let mut registry = registry.lock().unwrap();
        fixture
            .agent(&mut registry, &Origin::User, "an-agents", "an-agents")
            .2
    };
    for session in [session(), agents] {
        let (key, row) = paid(&fixture, session, |_| on(), &store);
        assert_eq!(key, Value::Null, "Claude Code goes by the project's");
        assert!(project_trust::payer::offered(&row.unwrap()).is_none());
    }
}

/// The key of a project the person had when cagents was updated goes on paying
/// unasked. A chat they started there themselves and closed left no record.
/// That of a project added later is asked about.
#[test]
fn a_projects_key_goes_on_where_chats_may_have_run_on_it_before() {
    let (mut fixture, _) = with_a_key();
    let folder = fixture.home.parent().unwrap().to_owned();
    let store = project_trust::payer::Store::at(folder.join("updated"));
    let goes_on = || {
        let session = fixture.session(Provider::Claude, None, &[]);
        let (key, row) = paid(&fixture, session, |_| on(), &store);
        assert_eq!(key, Value::Null);
        assert!(project_trust::payer::offered(&row.unwrap()).is_none());
    };
    goes_on();
    // Its disk isn't there while the settings of every project are read.
    let settle = || {
        let home = fixture.home.to_string_lossy().into_owned();
        let environment = [("HOME".to_owned(), home)].into();
        payer::settle_in(&fixture.host, &store, on(), environment).unwrap();
    };
    let away = folder.join("away");
    fs::rename(&fixture.project, &away).unwrap();
    settle();
    fs::rename(&away, &fixture.project).unwrap();
    goes_on();
    settle();
    goes_on();
    let later = folder.join("later");
    fs::create_dir_all(later.join(".claude")).unwrap();
    let settings = ".claude/settings.json";
    fs::copy(fixture.project.join(settings), later.join(settings)).unwrap();
    let registry = crate::host::agent_execution::registry(&fixture.host).unwrap();
    let added = ModelEdit::OpenProject {
        repository: later.clone(),
        name: "later".into(),
        kind: ProjectKind::Folder,
    };
    registry.lock().unwrap().apply(&added).unwrap();
    fixture.project = later;
    let session = fixture.session(Provider::Claude, None, &[]);
    let (key, row) = paid(&fixture, session, |_| on(), &store);
    assert_eq!(key, "");
    assert!(project_trust::payer::offered(&row.unwrap()).is_some());
}

/// A worktree that was deleted isn't one that can't be read: another may take
/// its place, which is asked about like any.
#[test]
fn only_a_folder_that_may_come_back_counts_as_unread() {
    let (fixture, _) = with_a_key();
    let registry = crate::host::agent_execution::registry(&fixture.host).unwrap();
    let projects = registry.lock().unwrap().projects().unwrap();
    let known = (projects, on(), Default::default());
    let look = |folder: &Path| payer::look(folder.to_owned(), &known).map(|found| found.len());
    let gone = fixture.project.join(".worktrees/gone");
    assert_eq!(look(&gone), Some(0));
    assert!(look(&fixture.project).is_some_and(|found| found > 0));
    fs::remove_dir_all(&fixture.project).unwrap();
    for folder in [&fixture.project, &gone] {
        assert_eq!(look(folder), None);
    }
}

/// An account without any sign-in of its own needs what the project brings.
#[test]
fn a_projects_key_is_left_to_an_account_without_a_sign_in() {
    let (fixture, store) = with_a_key();
    let session = fixture.session(Provider::Claude, None, &[]);
    let mut spec = ProcessSpec::from(&session.launch.recipe);
    let row = payer::apply(&session, Some(&store), &mut spec);
    assert_eq!(row, None);
    assert!(spec.arguments.is_empty(), "{:?}", spec.arguments);
}
