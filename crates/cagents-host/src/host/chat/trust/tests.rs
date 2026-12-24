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
    fn trust_project(&mut self, projects: Value) {
        self.0 = Some(projects);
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

    fn start(
        &self,
        provider: Provider,
        arguments: &[&str],
        managed: bool,
        settings: Option<AppSettings>,
    ) -> Started {
        let recipe = LaunchRecipe {
            program: "provider".into(),
            arguments: arguments.iter().map(|&argument| argument.into()).collect(),
            working_directory: self.project.clone(),
            environment: [("HOME".to_owned(), self.home.to_string_lossy().into_owned())].into(),
            unset_environment: Default::default(),
        };
        let mut spec = ProcessSpec::from(&recipe);
        let session = Session {
            id: TerminalId::new(),
            launch: Launch {
                provider,
                session_id: None,
                recipe,
                draft_model: None,
            },
            proof: None,
            terminal: None,
            owned_codex_listener: None,
            native_continuity: Default::default(),
        };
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
    let config =
        |level: &str| Some(json!({(fixture.project.to_str().unwrap()): {"trust_level": level}}));
    let (claude, _, notice) = fixture.start(Provider::Claude, &[], false, on());
    assert_eq!(
        claude,
        ["--settings", r#"{"permissions":{"allow":["Bash(make)"]}}"#]
    );
    assert_eq!(notice, None);
    assert_eq!(
        fixture.start(Provider::Muse, &[], false, on()),
        (vec!["--trust-workspace".into()], None, None)
    );
    assert_eq!(
        fixture.start(Provider::Codex, &[], false, on()),
        (Vec::new(), config("trusted"), None)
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
            config.unwrap()[fixture.project.to_str().unwrap()]["trust_level"],
            "untrusted"
        );
        let ItemContent::Delivery { body, .. } = notice.unwrap().content else {
            panic!("the row is not a notice");
        };
        assert!(body.contains(brought), "{provider:?}: {body}");
    }
    fs::remove_file(fixture.project.join(".claude/settings.json")).unwrap();
    assert_eq!(
        fixture.start(Provider::Claude, &[], false, off()).2,
        None,
        "nothing is off where the project brings nothing"
    );
}

#[test]
fn an_agent_gets_no_trust_beyond_what_it_may_do_for_one_it_starts() {
    let fixture = Fixture::new();
    assert_eq!(fixture.start(Provider::Claude, &[], true, on()), NOTHING);
    assert_eq!(fixture.start(Provider::Codex, &[], true, on()), NOTHING);
    let (arguments, ..) = fixture.start(
        Provider::Claude,
        &["--permission-mode", "bypassPermissions"],
        true,
        on(),
    );
    assert!(
        arguments.contains(&"--settings".to_owned()),
        "{arguments:?}"
    );
}

#[test]
fn settings_that_cannot_be_read_trust_nothing() {
    let fixture = Fixture::new();
    for provider in [Provider::Claude, Provider::Codex, Provider::Muse] {
        assert_eq!(fixture.start(provider, &[], false, None), NOTHING);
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
