use super::*;
use crate::workspace_model::{ApartFixture, CheckoutFixture, ModelProject};
use std::fs;

struct Fixture {
    app: Cagents,
    checkout: CheckoutFixture,
    card: CardId,
    target: Target,
}

async fn messages(task: Task<Message>) -> Vec<Message> {
    use iced::futures::StreamExt;
    let Some(mut stream) = iced::runtime::task::into_stream(task) else {
        return Vec::new();
    };
    let mut messages = Vec::new();
    while let Some(action) = stream.next().await {
        if let iced::runtime::Action::Output(cosmic::Action::App(message)) = action {
            messages.push(message);
        }
    }
    messages
}

impl Fixture {
    /// A window with a Claude chat about to start in a project, where the
    /// person asked not to trust projects on their own.
    async fn new(brings: bool) -> Self {
        use crate::account::{AccountHome, registry::Registry};
        let checkout = CheckoutFixture::new();
        let root = checkout.directory.path().canonicalize().unwrap();
        let home = root.join("claude-home");
        fs::create_dir(&home).unwrap();
        if brings {
            fs::create_dir(checkout.main.join(".claude")).unwrap();
            fs::write(
                checkout.main.join(".claude/settings.json"),
                r#"{"permissions":{"allow":["Bash(make test)"]}}"#,
            )
            .unwrap();
        }
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let (writer, _) = crate::session::SessionRuntime::open(
            root.join("state.sqlite3"),
            crate::model::BootId::new("trust-test"),
        )
        .unwrap();
        app.session = Some(writer);
        app.settings_path = Some(root.join("settings.toml"));
        app.settings_write_blocked = false;
        app.settings.trust_projects_in_chats = false;
        Arc::make_mut(&mut app.settings_persistence.base).trust_projects_in_chats = false;
        app.workspace_model.projects.push(ModelProject {
            repository: checkout.repository.clone(),
            name: "example".into(),
            kind: crate::model::ProjectKind::Git,
            ordinal: 0,
        });
        let provider = Provider::Claude;
        let mut registry = Registry::default();
        let key = registry
            .link(provider, uuid::Uuid::new_v4(), home.clone(), None, None, 1)
            .unwrap();
        registry.set_default(&Account {
            provider,
            home: AccountHome::Linked { key, path: home },
        });
        app.account_ui.set_registry(registry);
        drop(app.new_native_chat(provider, Some(checkout.main.clone())));
        let card = app.workspace.focused().unwrap();
        let target = match &app.cards[&card] {
            CardRuntime::Chat(runtime) => runtime.target,
            _ => panic!("a chat opened"),
        };
        app.chat_runtime_mut(target)
            .unwrap()
            .replace_draft(text_editor::Content::with_text("hello"));
        Self {
            app,
            checkout,
            card,
            target,
        }
    }

    fn runtime(&self) -> &Runtime {
        match &self.app.cards[&self.card] {
            CardRuntime::Chat(runtime) => runtime,
            _ => panic!("the chat is still open"),
        }
    }

    /// Presses Send and lets the checks before the start finish.
    async fn send(&mut self) {
        let mut task = self
            .app
            .handle_chat_ui(Action::Submit(self.target, PromptMode::Send));
        loop {
            let checked = messages(task).await.into_iter().find(|message| {
                matches!(
                    message,
                    Message::ChatUi(
                        Action::ProjectTrustChecked(..)
                            | Action::LocalDraftStartPermissionChecked(..)
                    )
                )
            });
            let Some(checked) = checked else { return };
            task = self.app.update(checked);
            if self.starting() {
                return;
            }
        }
    }

    /// Answers, and delivers what saving the answer came to.
    async fn answer(&mut self, trusted: bool) {
        let saving = self
            .app
            .handle_chat_ui(Action::AnswerProjectTrust(self.target, trusted));
        assert!(!self.starting(), "nothing starts before the answer is kept");
        for message in messages(saving).await {
            if matches!(message, Message::SettingsSaved { .. }) {
                let mut task = self.app.update(message);
                while !self.starting() {
                    let Some(checked) = messages(task).await.into_iter().find(|message| {
                        matches!(
                            message,
                            Message::ChatUi(
                                Action::ProjectTrustChecked(..)
                                    | Action::LocalDraftStartPermissionChecked(..)
                            )
                        )
                    }) else {
                        return;
                    };
                    task = self.app.update(checked);
                }
            }
        }
    }

    fn asks(&self) -> bool {
        self.app.project_trust_card(self.runtime()).is_some()
    }

    fn starting(&self) -> bool {
        self.app.chat_ui.draft_checkpoints.contains_key(&self.card)
    }

    fn saved_answer(&self) -> Option<bool> {
        settings::load(self.app.settings_path.as_ref().unwrap())
            .unwrap()
            .trusts_project(&self.checkout.repository)
    }
}

#[tokio::test]
async fn a_message_waits_for_the_answer_and_is_sent_once_it_is_saved() {
    for trusted in [true, false] {
        let mut fixture = Fixture::new(true).await;
        fixture.send().await;
        assert!(fixture.asks());
        assert!(!fixture.starting());
        assert_eq!(fixture.runtime().composer.text(), "hello");

        fixture.answer(trusted).await;
        assert_eq!(fixture.saved_answer(), Some(trusted));
        assert!(fixture.starting(), "either answer starts the chat");
        assert!(!fixture.asks());
    }
}

#[tokio::test]
async fn nothing_is_asked_where_trust_is_automatic_or_would_change_nothing() {
    let mut plain = Fixture::new(false).await;
    plain.send().await;
    assert!(plain.starting());

    let mut automatic = Fixture::new(true).await;
    automatic.app.settings.trust_projects_in_chats = true;
    automatic.send().await;
    assert!(automatic.starting());
    assert_eq!(automatic.app.settings.project_trust.len(), 0);

    let mut elsewhere = Fixture::new(true).await;
    elsewhere.app.workspace_model.projects.clear();
    elsewhere.send().await;
    assert!(elsewhere.starting(), "no project of the person's to trust");

    // A no for the folder it is in is one for the project.
    let mut around = Fixture::new(true).await;
    let folder = around.checkout.main.parent().unwrap().to_path_buf();
    let folder = folder.to_string_lossy().into_owned();
    around.app.settings.project_trust.insert(folder, false);
    around.send().await;
    assert!(around.starting());
}

#[tokio::test]
async fn an_answer_that_cannot_be_saved_sends_nothing_and_asks_again() {
    let mut fixture = Fixture::new(true).await;
    fixture.send().await;
    fixture.app.settings_write_blocked = true;
    fixture.answer(true).await;
    assert!(!fixture.starting());
    assert!(fixture.asks());
    assert_eq!(fixture.runtime().composer.text(), "hello");
    assert!(fixture.app.settings.project_trust.is_empty());

    fixture.app.settings_write_blocked = false;
    fixture.answer(true).await;
    assert!(fixture.starting());
}

/// Another window's answer, or this window's setting, settles the question.
#[tokio::test]
async fn an_answer_given_elsewhere_sends_the_message_unless_it_changed_since() {
    for changed in [false, true] {
        let mut fixture = Fixture::new(true).await;
        fixture.send().await;
        assert!(fixture.asks());
        drop(fixture.app.settle_project_trust(None));
        assert!(fixture.asks(), "nothing was answered yet");
        if changed {
            let runtime = fixture.app.chat_runtime_mut(fixture.target).unwrap();
            runtime.replace_draft(text_editor::Content::with_text("half a th"));
            runtime.revision += 1;
        }
        let key = fixture.checkout.repository.to_string_lossy().into_owned();
        fixture
            .app
            .settings
            .project_trust
            .insert(key.clone(), false);
        Arc::make_mut(&mut fixture.app.settings_persistence.base)
            .project_trust
            .insert(key, false);
        let sending = fixture.app.settle_project_trust(None);
        assert!(!fixture.asks());
        assert_eq!(!messages(sending).await.is_empty(), !changed);
    }
}

/// A second press before the first answer is kept changes nothing.
#[tokio::test]
async fn the_first_answer_pressed_is_the_one_kept() {
    let mut fixture = Fixture::new(true).await;
    fixture.send().await;
    let first = fixture
        .app
        .handle_chat_ui(Action::AnswerProjectTrust(fixture.target, false));
    drop(
        fixture
            .app
            .handle_chat_ui(Action::AnswerProjectTrust(fixture.target, true)),
    );
    for message in messages(first).await {
        drop(fixture.app.update(message));
    }
    assert_eq!(fixture.saved_answer(), Some(false));
}

#[tokio::test]
async fn a_draft_moved_to_another_folder_no_longer_asks() {
    let mut fixture = Fixture::new(true).await;
    fixture.send().await;
    assert!(fixture.asks());
    let linked = fixture.checkout.linked.clone();
    let runtime = fixture.app.chat_runtime_mut(fixture.target).unwrap();
    runtime.session.launch.recipe.working_directory = linked;
    assert!(!fixture.asks());
}

#[test]
fn what_a_project_brings_reads_as_a_list() {
    let items = |items: &[&str]| listed(&items.iter().map(|&i| i.to_owned()).collect::<Vec<_>>());
    assert_eq!(items(&["hooks"]), "hooks");
    assert_eq!(items(&["hooks", "rules"]), "hooks and rules");
    assert_eq!(
        items(&["hooks", "rules", "skills"]),
        "hooks, rules and skills"
    );
}

/// What a chat of `provider` in `directory` would ask, where trust isn't
/// automatic and `repository` is a project.
fn question(repository: &Path, directory: &Path, provider: Provider) -> Option<Question> {
    let home = tempfile::tempdir().unwrap();
    let launch = chat::Launch {
        provider,
        session_id: None,
        recipe: crate::model::LaunchRecipe {
            program: "provider".into(),
            arguments: Vec::new(),
            working_directory: directory.into(),
            environment: [(
                "HOME".to_owned(),
                home.path().to_string_lossy().into_owned(),
            )]
            .into(),
            unset_environment: Default::default(),
        },
        draft_model: None,
    };
    let projects = [ModelProject {
        repository: repository.into(),
        name: "example".into(),
        kind: crate::model::ProjectKind::Git,
        ordinal: 0,
    }];
    let settings = AppSettings {
        trust_projects_in_chats: false,
        ..AppSettings::default()
    };
    Question::of(&launch, &projects, &settings, 0)
}

const ASKED: [Provider; 3] = [Provider::Claude, Provider::Codex, Provider::Muse];

fn configure(checkout: &Path) {
    for (folder, file, text) in [
        (
            ".claude",
            "settings.json",
            r#"{"permissions":{"allow":["Bash(make test)"]}}"#,
        ),
        (".codex", "hooks.json", "{}"),
        (".muse", "hooks.json", "{}"),
    ] {
        fs::create_dir_all(checkout.join(folder)).unwrap();
        fs::write(checkout.join(folder).join(file), text).unwrap();
    }
}

#[test]
fn a_worktree_without_a_primary_checkout_asks_about_its_project() {
    for apart in ApartFixture::all() {
        for provider in ASKED {
            assert!(question(&apart.repository, &apart.linked, provider).is_none());
        }
        configure(&apart.linked);
        for (provider, brought) in ASKED
            .into_iter()
            .zip(["1 permission rule", "hooks", "hooks"])
        {
            let question = question(&apart.repository, &apart.linked, provider).unwrap();
            assert_eq!(question.project, apart.repository);
            let asks = question.asks();
            assert!(
                asks.starts_with(&format!("It brings {brought}, ")),
                "{asks}"
            );
            assert!(!question.explains().contains("can’t confirm"));
        }
    }
}

/// The answer is then for the folder alone, not for the project.
#[test]
fn a_checkout_that_cannot_be_confirmed_asks_for_itself_and_says_so() {
    for apart in ApartFixture::all() {
        let Some(main) = &apart.main else { continue };
        configure(main);
        for provider in ASKED {
            let question = question(&apart.repository, main, provider).unwrap();
            assert_eq!(&question.project, main);
            assert!(question.explains().contains("can’t confirm"));
        }
    }
}

#[test]
fn what_could_not_be_read_is_asked_about() {
    for apart in ApartFixture::all() {
        let Some(_locked) = apart.lock_worktrees() else {
            return;
        };
        for provider in ASKED {
            let question = question(&apart.repository, &apart.linked, provider).unwrap();
            assert_eq!(question.project, apart.linked);
            let asks = question.asks();
            let marker = apart.linked.join(".git");
            assert!(asks.contains(marker.to_str().unwrap()), "{asks}");
        }
    }
}

/// An answer can be changed where the others are, whatever it is for.
#[tokio::test]
async fn the_settings_list_the_projects_and_every_other_folder_answered_for() {
    let mut fixture = Fixture::new(false).await;
    let answers = &mut fixture.app.settings.project_trust;
    answers.insert("/work/part".into(), true);
    // Its main folder is somewhere Git's own files don't say, if anywhere.
    fixture.app.workspace_model.projects.push(ModelProject {
        repository: "/work/bare.git".into(),
        name: "bare".into(),
        kind: crate::model::ProjectKind::Git,
        ordinal: 1,
    });
    let listed = |app: &Cagents| -> Vec<_> {
        listed_projects(&app.workspace_model.projects, &app.settings)
            .into_iter()
            .map(|answer| (answer.name, answer.trusted, answer.off_with))
            .collect()
    };
    assert_eq!(
        listed(&fixture.app),
        [
            ("/work/part".to_owned(), true, None),
            ("bare (worktrees only)".to_owned(), false, None),
            ("example".to_owned(), false, None)
        ]
    );
    // One in a folder that is off is off with it, unless it has its own yes.
    let repository = fixture.app.workspace_model.projects[0].repository.clone();
    let folder = crate::workspace_model::primary_checkout(&repository)
        .parent()
        .unwrap();
    let answers = &mut fixture.app.settings.project_trust;
    answers.insert(folder.to_string_lossy().into_owned(), false);
    let example = |app: &Cagents| {
        let mut listed = listed(app).into_iter();
        listed.find(|(name, _, _)| name == "example").unwrap()
    };
    assert_eq!(
        example(&fixture.app),
        (
            "example".to_owned(),
            false,
            Some(project_trust::shown(folder))
        )
    );
    let answers = &mut fixture.app.settings.project_trust;
    answers.insert(repository.to_string_lossy().into_owned(), true);
    assert_eq!(example(&fixture.app), ("example".to_owned(), true, None));
}
