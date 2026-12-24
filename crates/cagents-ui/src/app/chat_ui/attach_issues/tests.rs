use super::super::tests::{chat_runtime, draft_chat_for_provider, live_chat_for_provider, write};
use super::*;
use crate::{
    app::tests::{Keyboard, context_inspector_test_app},
    github::{GitHubAvailability, LinkedPullRequest, OpenIssue},
};
use cosmic::iced::keyboard::key::Named;

/// Files `card` in a project whose repository is `acme/widgets`.
fn on_github(app: &mut Cagents, card: CardId) {
    let project = ProjectId::new();
    let durable = Arc::make_mut(&mut app.durable);
    for channel in &mut durable.channels {
        channel.cards.retain(|filed| *filed != card);
    }
    durable.channels.push(crate::model::ProjectChannel {
        title_source: Default::default(),
        id: crate::model::ChannelId::new(),
        project_id: project,
        title: "Widgets".into(),
        ordinal: 0,
        shared: false,
        cards: vec![card],
        focused: Some(card),
        checkout: None,
    });
    app.repository_load.github_availability.insert(
        project,
        GitHubAvailability::Ready {
            repository_key: GitHubRepoKey::new("github.com", None, "acme", "widgets").unwrap(),
            pull_requests: Vec::new(),
            read: None,
        },
    );
}

fn draft() -> (Cagents, CardId, Target) {
    let mut app = context_inspector_test_app(false);
    let card = draft_chat_for_provider(&mut app, Provider::Claude);
    on_github(&mut app, card);
    drop(app.workspace.resize_viewport(1600.0));
    let target = chat_runtime(&app, card).target;
    (app, card, target)
}

fn issue(number: u64, taken_by: Option<u64>) -> OpenIssue {
    OpenIssue {
        number,
        title: format!("Fault {number}"),
        url: format!("https://github.com/acme/widgets/issues/{number}"),
        labels: Vec::new(),
        taken_by: taken_by.map(|number| LinkedPullRequest {
            number,
            url: format!("https://github.com/acme/widgets/pull/{number}"),
            author: Some("ada-example".into()),
        }),
    }
}

/// GitHub's answer to the picker `card` shows: these issues, and no more.
fn answered(app: &Cagents, card: CardId, issues: Vec<OpenIssue>) -> Message {
    let runtime = chat_runtime(app, card);
    action(Action::IssuesRead {
        target: runtime.target,
        opening: runtime.issue_picker.as_ref().unwrap().opening,
        cursor: None,
        page: Ok(OpenIssuePage {
            issues,
            next_cursor: None,
        }),
    })
}

fn offered(app: &mut Cagents, target: Target) -> bool {
    drop(app.handle_chat_ui(Action::ComposerActions(target, true)));
    let rows = chat_runtime(app, target.card).composer_action_rows(false);
    drop(app.handle_chat_ui(Action::ComposerActions(target, false)));
    rows.contains(&(ComposerRow::Issues, true))
}

/// From the menu to the message with the keyboard alone, and back to the
/// words being written.
#[test]
fn issues_chosen_in_the_menu_become_one_chip_above_the_words() {
    let (mut app, card, target) = draft();
    write(&mut app, card, "One pull request each.");
    let mut keyboard = Keyboard::new(&mut app);
    keyboard.focus(&card_control_id(card, "chat-actions"));
    keyboard.press(Named::Enter);
    keyboard.focus(&card_control_id(card, ComposerRow::Issues.id()));
    keyboard.press(Named::Enter);
    let open = chat_runtime(keyboard.app, card).issue_picker.as_ref();
    let search = open.unwrap().picker.search_id();
    assert_eq!(keyboard.focused(), Some(search));

    let page = answered(
        keyboard.app,
        card,
        vec![issue(3, None), issue(2, None), issue(1, None)],
    );
    keyboard.update(page);
    for number in [3, 1] {
        keyboard.update(action(Action::IssuePick(
            target,
            issue_picker::Action::Toggle(number),
        )));
    }
    keyboard.press(Named::Enter);
    assert_eq!(
        keyboard.focused(),
        Some(card_control_id(card, "chat-composer"))
    );
    let runtime = chat_runtime(keyboard.app, card);
    assert!(!runtime.composer_actions && runtime.issue_picker.is_none());
    assert!(runtime.composer_keys_rest(), "Enter twice sends nothing");
    assert_eq!(runtime.composer.quotes().len(), 1);
    assert_eq!(runtime.composer.quotes()[0].name(), "2 issues");
    assert_eq!(
        runtime.composer.words().trim_end(),
        "One pull request each."
    );
    let sent = chat::attached_issues::in_message(&runtime.composer.text());
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].repository, "acme/widgets");
    let numbers: Vec<_> = sent[0].issues.iter().map(|issue| issue.number).collect();
    assert_eq!(numbers, [3, 1]);

    // Undo takes the chip off, as it does an edit.
    drop(app.handle_chat_ui(Action::ComposerUndo(target, false)));
    let runtime = chat_runtime(&app, card);
    assert_eq!(runtime.composer.text().trim_end(), "One pull request each.");
}

/// Opened again, the attached ones are ticked, and choosing changes the same
/// chip.
#[test]
fn choosing_again_changes_what_is_attached() {
    let (mut app, card, target) = draft();
    let pick = |app: &mut Cagents, number| {
        drop(app.handle_chat_ui(Action::ComposerActions(target, true)));
        drop(app.handle_chat_ui(Action::IssuePicker(target)));
        let page = answered(app, card, vec![issue(2, None), issue(1, None)]);
        drop(app.update(page));
        for picked in [
            issue_picker::Action::Toggle(number),
            issue_picker::Action::Attach,
        ] {
            drop(app.handle_chat_ui(Action::IssuePick(target, picked)));
        }
        let quotes = chat_runtime(app, card).composer.quotes();
        quotes.iter().map(quotes::Quote::name).collect::<Vec<_>>()
    };
    assert_eq!(pick(&mut app, 1), ["#1 Fault 1"]);
    assert_eq!(pick(&mut app, 2), ["2 issues"]);
    assert_eq!(pick(&mut app, 1), ["#2 Fault 2"]);
}

/// A closed picker reads no further, and an answer to it is not another's.
#[test]
fn an_answer_to_a_closed_picker_is_dropped() {
    let (mut app, card, target) = draft();
    drop(app.handle_chat_ui(Action::ComposerActions(target, true)));
    drop(app.handle_chat_ui(Action::IssuePicker(target)));
    let late = answered(&app, card, vec![issue(1, None)]);
    let open = chat_runtime(&app, card).issue_picker.as_ref().unwrap();
    let reading = open.reading.clone();
    assert!(app.dismiss_chat_picker());
    assert!(reading.is_cancelled());

    drop(app.update(late.clone()));
    assert!(chat_runtime(&app, card).issue_picker.is_none());
    drop(app.handle_chat_ui(Action::ComposerActions(target, true)));
    drop(app.handle_chat_ui(Action::IssuePicker(target)));
    drop(app.update(late));
    // Not listed, so it can't be ticked.
    for picked in [
        issue_picker::Action::Toggle(1),
        issue_picker::Action::Attach,
    ] {
        drop(app.handle_chat_ui(Action::IssuePick(target, picked)));
    }
    let runtime = chat_runtime(&app, card);
    assert!(runtime.issue_picker.is_some());
    assert!(runtime.composer.quotes().is_empty());
}

/// An issue a chat here has a pull request for goes by the chat's name.
#[test]
fn a_taken_issue_can_name_the_chat_that_has_it() {
    let (mut app, card, _) = draft();
    let other = live_chat_for_provider(&mut app, Provider::Claude, Some("session"));
    let conversation = chat_runtime(&app, other).session.id;
    app.chrome_ui
        .user_titles
        .insert(other, "Quieter retries".into());
    let mut list = pull_request_links::fixture::fixture_list();
    list.generated_at_unix_ms = unix_ms();
    let repository = list.repository.clone().unwrap();
    list.pull_requests.truncate(2);
    list.pull_requests[0].relation = crate::work::Relation::Pushed;
    let (written, named) = (list.pull_requests[0].number, list.pull_requests[1].number);
    drop(app.update(Message::PullRequestUi(
        crate::app::pull_request_ui::Action::MemoryLoaded(Ok(vec![(conversation, Arc::new(list))])),
    )));
    let holder = |number| app.pull_request_holder(&repository, number, unix_ms());
    assert_eq!(holder(written).as_deref(), Some("Quieter retries"));
    assert_eq!(holder(named), None, "naming one isn't having it");
    assert_eq!(app.issues_from(card), Some(repository));
}

#[test]
fn a_chat_whose_project_is_not_on_github_offers_no_issues() {
    let (mut app, _, target) = draft();
    assert!(offered(&mut app, target));
    let projects: Vec<_> = app
        .repository_load
        .github_availability
        .keys()
        .copied()
        .collect();
    for project in projects {
        app.repository_load.github_availability.remove(&project);
    }
    assert!(!offered(&mut app, target));
}
