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
/// without it, and whether it asks before most commands.
#[derive(Default)]
struct Recorder(Option<Value>, bool, bool);

impl Adapter for Recorder {
    fn trust_project(&mut self, trust: project_trust::CodexTrust) {
        self.0 = Some(trust.projects);
    }
    fn fall_back_without_project(&mut self, _: CodexFallback) {
        self.1 = true;
    }
    fn always_ask(&mut self) {
        self.2 = true;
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
        use crate::agent_execution::{Destination, HostedSession, Spec, Submit, Surface};
        let provider = Provider::Claude;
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
                permission_mode: None,
                reasoning_effort: None,
            }),
            prompt: "Read the notes".into(),
            idempotency_key: key.into(),
        };
        let accepted = registry.submit_agent(origin, &request, 1).unwrap();
        let mut session = self.session(provider, Some(conversation), &[]);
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
        mode_within(&fixture.host, &session.launch, settings.as_ref(), mode)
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
fn a_claude_chat_does_not_start_where_what_the_project_forbids_cannot_be_read() {
    let fixture = Fixture::new();
    let file = fixture.project.join(".claude/settings.local.json");
    fs::write(&file, "{").unwrap();
    let start = |settings| {
        let session = fixture.session(Provider::Claude, None, &[]);
        let spec = ProcessSpec::from(&session.launch.recipe);
        fixture.apply(&session, spec, false, settings)
    };
    for settings in [turned_off(&fixture), None] {
        let refused = start(settings).unwrap_err();
        assert!(refused.contains(file.to_str().unwrap()), "{refused}");
    }
    assert!(start(on()).is_ok() && start(off()).is_ok());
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
