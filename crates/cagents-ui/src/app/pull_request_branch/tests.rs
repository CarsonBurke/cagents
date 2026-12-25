use super::*;
use crate::app::dialog_ui::tests::{key_control, key_press};
use crate::app::tests::{
    authorize_pull_request_test, context_inspector_test_app, pull_request_completion,
    pull_request_test_dialog, pull_request_test_failure,
};
use crate::process::ProcessFailure;
use crate::repository::{MutationFailure, Oid, PushTarget, ValidatedBranchName};
use cagents_source_control::NotPublished;

/// A dialog as it opens on a worktree whose branch is `topic`.
fn blank() -> PullRequestDialog {
    PullRequestDialog {
        worktree: Some("/repo/.worktrees/topic".into()),
        branch: "topic".into(),
        head: "topic".into(),
        base: String::new(),
        title: String::new(),
        body: String::new().into(),
        draft: false,
        ..pull_request_test_dialog()
    }
}

/// The dialog open, its branch being read.
fn opened() -> (Cagents, PullRequestDialog) {
    let mut app = context_inspector_test_app(false);
    let dialog = blank();
    authorize_pull_request_test(&mut app, &dialog);
    drop(app.open_pull_request_dialog(dialog.clone()));
    (app, dialog)
}

fn push() -> BranchPush {
    let topic = ValidatedBranchName::parse("topic").unwrap();
    BranchPush {
        request: PushRequest {
            worktree: "/repo/.worktrees/topic".into(),
            branch: topic.clone(),
            target: PushTarget::SetUpstream {
                remote: "origin".into(),
                remote_branch: topic,
            },
        },
        commit: Oid::parse("1".repeat(40)).unwrap(),
        address: "https://github.com/owner/repo".into(),
    }
}

fn found(sends: Sends, line: Option<&str>) -> PullRequestBranch {
    PullRequestBranch {
        head: "topic".into(),
        base: "main".into(),
        title: "First".into(),
        body: "- First\n- Second".into(),
        sends,
        line: line.map(str::to_owned),
    }
}

fn answer(app: &mut Cagents, result: Result<PullRequestBranch, &str>) {
    let read = Message::PullRequestBranchRead {
        read_id: app.dialogs.pull_request_reads,
        result: result.map(Box::new).map_err(str::to_owned),
    };
    drop(app.update(read));
}

fn open(app: &Cagents) -> &PullRequestDialog {
    app.dialogs.pull_request.as_ref().expect("the dialog")
}

/// How often Enter in the title asks to create it.
fn entered(app: &Cagents) -> usize {
    let (messages, _) = key_control(
        app.dialog().unwrap(),
        pull_request_dialog_focus_id(),
        key_press(keyboard::key::Named::Enter),
    );
    messages
        .iter()
        .filter(|message| matches!(message, Message::SubmitPullRequest))
        .count()
}

/// The last thing the person was told, and whether it is work under way.
fn told(app: &Cagents) -> (String, bool) {
    let notice = app
        .status
        .as_ref()
        .or_else(|| app.notices.recent().next().map(|entry| &entry.notice))
        .expect("a notice");
    (
        notice.message.clone(),
        notice.severity == NoticeSeverity::Progress,
    )
}

/// Nothing says any more that a pull request is being created.
fn assert_settled(app: &Cagents) {
    assert!(
        app.notices
            .recent()
            .all(|entry| entry.notice.severity != NoticeSeverity::Progress)
    );
}

fn title(app: &mut Cagents, title: &str) {
    drop(app.update(Message::PullRequestTitleChanged(title.into())));
}

fn body(app: &mut Cagents, action: iced::widget::text_editor::Action) {
    drop(app.update(Message::PullRequestBodyChanged(action)));
}

fn head_missing() -> Result<PullRequestCreationOutcome, PullRequestNotSent> {
    let said = "pull request create failed: GraphQL: Head sha can't be blank, Head ref must be a \
                branch (createPullRequest)";
    Ok(PullRequestCreationOutcome::NotCreated {
        failure: ProcessFailure {
            stderr: said.into(),
            ..pull_request_test_failure(1)
        },
    })
}

#[test]
fn the_button_and_its_line_say_what_is_sent_first() {
    for (sends, label) in [
        (Sends::Publish(push()), "Publish and create"),
        (Sends::More(push()), "Push and create"),
        (Sends::Nothing, "Create"),
    ] {
        let (mut app, _) = opened();
        answer(&mut app, Ok(found(sends, Some("What is sent."))));
        assert_eq!(open(&app).create_label(), label);
        assert_eq!(open(&app).branch_line().as_deref(), Some("What is sent."));
        assert_eq!(entered(&app), 1, "{label}");
        drop(app.update(Message::SubmitPullRequest));
        assert!(app.dialogs.pull_request.is_none(), "{label}");
        let (message, under_way) = told(&app);
        assert!(under_way);
        let first = if label == "Create" {
            "Creating the pull request…"
        } else {
            "Publishing topic, then creating the pull request…"
        };
        assert_eq!(message, first);
    }

    let (mut app, _) = opened();
    answer(&mut app, Err("the checkout is gone"));
    assert_eq!(
        open(&app).branch_line().as_deref(),
        Some("This doesn't publish topic: cagents couldn't read the checkout.")
    );
    title(&mut app, "First");
    drop(app.update(Message::PullRequestBaseChanged("main".into())));
    assert_eq!(entered(&app), 1, "it can still be created from GitHub's");
}

#[test]
fn nothing_is_created_while_the_branch_is_read_or_has_nothing_to_propose() {
    let (mut app, _) = opened();
    title(&mut app, "Mine");
    drop(app.update(Message::PullRequestBaseChanged("main".into())));
    assert_eq!(
        open(&app).branch_line().as_deref(),
        Some("Reading topic…"),
        "it says what it waits for"
    );
    assert_eq!(entered(&app), 0);
    drop(app.update(Message::SubmitPullRequest));
    assert!(app.dialogs.pull_request.is_some());

    let line = "topic has no commits that main doesn't have. Commit your changes first.";
    answer(&mut app, Ok(found(Sends::Blocked, Some(line))));
    assert_eq!(open(&app).branch_line().as_deref(), Some(line));
    assert_eq!(entered(&app), 0);
    drop(app.update(Message::SubmitPullRequest));
    assert!(app.dialogs.pull_request.is_some());

    // It may well have commits that another base lacks.
    drop(app.update(Message::PullRequestBaseChanged("release".into())));
    assert_eq!(open(&app).branch_line(), None);
    assert_eq!(entered(&app), 1);
}

#[test]
fn a_head_the_person_typed_is_used_as_written() {
    let (mut app, _) = opened();
    drop(app.update(Message::PullRequestHeadChanged("other".into())));
    assert!(!open(&app).held(), "what is read isn't about that one");
    answer(&mut app, Ok(found(Sends::Publish(push()), Some("Sent."))));
    let dialog = open(&app);
    assert_eq!(dialog.head, "other");
    assert_eq!(dialog.push(), None);
    assert_eq!(dialog.create_label(), "Create");
    assert_eq!(dialog.branch_line(), None);
}

#[test]
fn a_read_fills_only_what_the_person_has_not_written() {
    use iced::widget::text_editor::{Action, Edit};
    let (mut app, _) = opened();
    answer(&mut app, Ok(found(Sends::Publish(push()), None)));
    let dialog = open(&app);
    assert_eq!(
        (
            dialog.head.as_str(),
            dialog.base.as_str(),
            dialog.title.as_str()
        ),
        ("topic", "main", "First")
    );
    assert_eq!(dialog.body, "- First\n- Second".into());
    assert!(!dialog.edited);
    assert!(
        app.unsent_text().is_empty(),
        "what was filled in isn't kept"
    );

    // The next read follows a new commit, except in a description that was
    // cleared.
    body(&mut app, Action::SelectAll);
    body(&mut app, Action::Edit(Edit::Delete));
    let newer = PullRequestBranch {
        title: "Second".into(),
        body: "- Third".into(),
        ..found(Sends::Publish(push()), None)
    };
    drop(app.read_pull_request_branch());
    answer(&mut app, Ok(newer.clone()));
    assert_eq!(open(&app).title, "Second");
    assert_eq!(open(&app).body, "".into());

    let (mut app, _) = opened();
    title(&mut app, "Mine");
    answer(&mut app, Ok(newer));
    assert_eq!(open(&app).title, "Mine");
    assert_eq!(open(&app).body, "- Third".into());
}

#[test]
fn a_dialog_put_back_keeps_what_was_left_empty() {
    let (mut app, dialog) = opened();
    title(&mut app, "Mine");
    drop(app.update(Message::CancelDialog));
    drop(app.open_pull_request_dialog(dialog));
    answer(&mut app, Ok(found(Sends::Publish(push()), None)));
    assert_eq!(open(&app).title, "Mine");
    assert_eq!(open(&app).body, "".into());
    assert_eq!(open(&app).base, "main", "it was never written");
}

#[test]
fn an_answer_to_an_earlier_read_is_left_out() {
    let (mut app, _) = opened();
    let earlier = app.dialogs.pull_request_reads;
    drop(app.read_pull_request_branch());
    drop(app.update(Message::PullRequestBranchRead {
        read_id: earlier,
        result: Ok(Box::new(found(Sends::Publish(push()), None))),
    }));
    assert!(open(&app).held());
    assert_eq!(open(&app).title, "");
}

#[test]
fn a_refused_push_leaves_a_dialog_opened_meanwhile_alone() {
    let (mut app, first) = opened();
    title(&mut app, "Mine");
    answer(&mut app, Ok(found(Sends::Publish(push()), None)));
    let sent = open(&app).clone();
    drop(app.update(Message::SubmitPullRequest));
    let refused = pull_request_completion(&app, &sent, Err(moved()));

    let second = PullRequestDialog {
        worktree: Some("/repo/.worktrees/other".into()),
        branch: "other".into(),
        head: "other".into(),
        ..first.clone()
    };
    drop(app.open_pull_request_dialog(second));
    drop(app.update(refused));
    assert_eq!(open(&app).branch, "other");
    assert_settled(&app);
    drop(app.open_pull_request_dialog(first));
    assert_eq!(open(&app).title, "Mine");
    assert_eq!(open(&app).retry_confirmation, None);
}

#[test]
fn a_branch_github_turns_out_to_lack_is_read_again_before_anything_is_sent() {
    let (mut app, _) = opened();
    answer(&mut app, Ok(found(Sends::Nothing, None)));
    let sent = open(&app).clone();
    drop(app.update(Message::SubmitPullRequest));
    let missing = pull_request_completion(&app, &sent, head_missing());
    drop(app.update(missing));
    assert_eq!(
        told(&app).0,
        "GitHub doesn't have topic. Check what this sends, then press again."
    );
    assert_settled(&app);
    let state = open(&app).reading.as_ref().unwrap();
    assert!(state.gone);
    assert_eq!(state.read, BranchRead::Reading);
    assert_eq!(state.read_id, app.dialogs.pull_request_reads);
    assert_eq!(open(&app).push(), None);

    // Where it wasn't to be published, reading it again would change nothing.
    let (mut app, _) = opened();
    answer(
        &mut app,
        Ok(found(Sends::Nothing, Some("This doesn't publish topic."))),
    );
    let sent = open(&app).clone();
    drop(app.update(Message::SubmitPullRequest));
    let missing = pull_request_completion(&app, &sent, head_missing());
    drop(app.update(missing));
    assert!(told(&app).0.starts_with("GitHub doesn't have this head"));
    assert!(!open(&app).reading.as_ref().unwrap().gone);
}

/// The branch got another commit after the dialog showed it.
fn moved() -> PullRequestNotSent {
    PullRequestNotSent::NotPublished {
        branch: "topic".into(),
        why: NotPublished::Refused(Box::new(MutationFailure::Rejected {
            reason: "topic has other commits than the ones shown".into(),
        })),
        device: None,
    }
}

#[test]
fn every_way_a_push_fails_says_what_became_of_it() {
    let unknown = |timed_out: bool, device: Option<&str>| PullRequestNotSent::NotPublished {
        branch: "topic".into(),
        why: NotPublished::Unknown {
            cause: "the connection was lost".into(),
            timed_out,
        },
        device: device.map(str::to_owned),
    };
    let refused = PullRequestNotSent::NotPublished {
        branch: "topic".into(),
        why: NotPublished::Refused(Box::new(MutationFailure::Process(
            pull_request_test_failure(1),
        ))),
        device: None,
    };
    for (not_sent, message) in [
        (
            moved(),
            "topic has other commits than the ones shown. Nothing was published. Your title and \
             description are kept, so check what this sends and try again.",
        ),
        (
            refused,
            "Couldn't publish topic, so no pull request was created. Your title and description \
             are kept.",
        ),
        (
            unknown(true, None),
            "Publishing topic took too long and was stopped. Push it in Changes, which can wait, \
             then create the pull request.",
        ),
        (
            unknown(true, Some("lab")),
            "Publishing topic took too long and was stopped. Push it in a terminal on lab, then \
             create the pull request.",
        ),
        (
            unknown(false, None),
            "Couldn't tell whether topic was published. No pull request was created, so you can \
             safely try again.",
        ),
    ] {
        let (mut app, _) = opened();
        answer(&mut app, Ok(found(Sends::Publish(push()), None)));
        let sent = open(&app).clone();
        drop(app.update(Message::SubmitPullRequest));
        let failed = pull_request_completion(&app, &sent, Err(not_sent));
        drop(app.update(failed));
        assert_eq!(told(&app), (message.to_owned(), false));
        assert_settled(&app);
        assert_eq!(open(&app).title, "First");
        assert!(open(&app).held(), "the branch is read again first");
    }
}
