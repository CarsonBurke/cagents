use super::*;
use crate::workspace_model::{CheckoutFixture, ModelProject};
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

/// From the message box the keyboard goes to the answer that allows nothing,
/// and is back there once that is pressed.
#[test]
fn the_keyboard_goes_to_the_refusal_and_back_to_the_message() {
    use crate::app::tests::{current_thread_runtime, task_focuses};
    let mut fixture = current_thread_runtime().block_on(async {
        let mut fixture = Fixture::new(true).await;
        assert_eq!(fixture.runtime().control_for_keys(), None);
        fixture.send().await;
        fixture
    });
    let (card, target) = (fixture.card, fixture.target);
    drop(fixture.app.workspace.resize_viewport(1600.0));
    let asked = fixture.app.handle_chat_ui(Action::FocusRequest(target));
    assert!(task_focuses(asked, &refusal_id(card)).0);

    let answered = fixture
        .app
        .handle_chat_ui(Action::AnswerProjectTrust(target, false));
    assert_eq!(
        fixture.runtime().control_for_keys(),
        None,
        "nothing to press while it is kept"
    );
    assert!(fixture.runtime().composer_keys_rest());
    assert!(task_focuses(answered, &card_control_id(card, "chat-composer")).0);
}

#[test]
fn what_trust_would_allow_is_heard_with_the_question() {
    let live = heard(&asking());
    assert!(live.starts_with("Trust example? It brings "), "{live}");
    assert!(live.contains("run commands without asking you"), "{live}");
    assert!(live.contains("Without trust, "), "{live}");
}

/// A whole path takes long to hear, and its folder comes last in it.
#[test]
fn a_project_the_sidebar_does_not_list_is_heard_by_its_folder() {
    let mut fixture = asking();
    fixture.app.workspace_model.projects.clear();
    let live = heard(&fixture);
    let folder = fixture.checkout.main.file_name().unwrap().to_string_lossy();
    assert!(live.starts_with(&format!("Trust {folder}? ")), "{live}");
    let path = fixture.checkout.main.to_string_lossy();
    assert!(!live.contains(path.as_ref()), "{live}");
}

/// A chat whose start waits for the answer.
fn asking() -> Fixture {
    crate::app::tests::current_thread_runtime().block_on(async {
        let mut fixture = Fixture::new(true).await;
        fixture.send().await;
        fixture
    })
}

/// What the question has for a screen reader to say.
fn heard(fixture: &Fixture) -> String {
    use iced_accessibility::accesskit::Live;
    let mut question = fixture.app.project_trust_card(fixture.runtime()).unwrap();
    let renderer = crate::app::tests::headless_renderer();
    let (tree, node) =
        test_support::laid_out(&mut question, &renderer, iced::Size::new(640.0, 400.0));
    let nodes = question.as_widget().a11y_nodes(
        iced::advanced::Layout::new(&node),
        &tree,
        iced::mouse::Cursor::Unavailable,
    );
    let live = test_support::a11y_nodes(&nodes)
        .map(iced_accessibility::A11yNode::node)
        .filter(|node| node.live() == Some(Live::Polite))
        .filter_map(|node| node.label().or(node.value()).map(str::to_owned))
        .collect::<Vec<_>>();
    // Two of them could be heard in either order.
    let [live] = live.as_slice() else {
        panic!("one region says it all: {live:?}")
    };
    live.clone()
}

/// Shift+Tab leaves the message for the answer that allows nothing. Enter gives
/// it, and pressed twice doesn't send the message the keyboard is back on.
#[test]
fn a_project_is_refused_by_key_and_the_key_pressed_twice_sends_nothing() {
    use crate::app::tests::{KeyPress, Keyboard, current_thread_runtime, task_focuses};
    use keyboard::key::Named;
    let mut fixture = current_thread_runtime().block_on(async {
        let mut fixture = Fixture::new(true).await;
        fixture.send().await;
        fixture
    });
    let (card, target) = (fixture.card, fixture.target);
    drop(fixture.app.workspace.resize_viewport(1600.0));
    let composer = card_control_id(card, "chat-composer");
    let mut window = Keyboard::new(&mut fixture.app);
    window.focus(&composer);
    let (messages, heard) = window.deliver_event(KeyPress::named(Named::Tab).shift(true).event());
    for message in messages {
        window.update(message);
    }
    window.update(heard);
    assert_eq!(window.focused(), Some(refusal_id(card)));

    let (mut messages, heard) = window.deliver(Named::Enter);
    // The message drops its selection, having lost the keyboard to Shift+Tab.
    messages.retain(|message| {
        !matches!(
            message,
            Message::ChatUi(Action::Composer(_, text_editor::Action::ClearSelection))
        )
    });
    let [Message::ChatUi(Action::AnswerProjectTrust(answered, false))] = messages.as_slice() else {
        panic!("Enter refuses: {messages:?}")
    };
    assert_eq!(*answered, target);
    for message in messages {
        // What saving the answer comes to is left out: it starts the chat.
        let answer = window.app.update(message);
        assert!(task_focuses(answer, &composer).0);
    }
    window.focus(&composer);
    window.update(heard);

    window.press(Named::Enter);
    assert_eq!(window.focused(), Some(composer));
    assert!(!fixture.starting());
    let runtime = fixture.runtime();
    assert!(runtime.queued.is_none());
    assert_eq!(runtime.composer.text().trim_end(), "hello");
    let key = fixture.checkout.repository.to_string_lossy().into_owned();
    assert_eq!(fixture.app.settings.project_trust.get(&key), Some(&false));
}
