use super::*;
use crate::app::dialog_ui::tests::{key_control, key_press};
use crate::app::tests::{
    authorize_pull_request_test, awaited_pull_request, context_inspector_test_app,
    pull_request_completion, pull_request_test_dialog, pull_request_test_failure,
};
use crate::process::ProcessFailure;
use crate::repository::{MutationFailure, Oid, PushTarget, ValidatedBranchName};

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
        uncounted: None,
        unanswered: false,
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
        existing: None,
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

/// The branches suggested under the field being typed in.
fn suggested(app: &Cagents) -> Vec<String> {
    let mut dialog = app.dialog().unwrap();
    crate::app::tests::accessible_nodes(
        &mut dialog,
        &crate::app::tests::headless_renderer(),
        iced::Size::new(600.0, 1200.0),
    )
    .iter()
    .map(|node| node.node())
    .filter(|node| node.role() == iced_accessibility::accesskit::Role::Button)
    .filter_map(|node| node.label())
    .filter(|label| label.contains("topic"))
    .map(str::to_owned)
    .collect()
}

/// A checkout of a fork is pushed there, so its branch is `me:topic` to the
/// repository the pull request is for. `topic` would be that repository's own.
#[test]
fn a_forks_branch_is_suggested_with_its_owner() {
    use crate::repository::test_fixture::git::git;
    let root = tempfile::tempdir().unwrap();
    git(root.path(), &["init", "-q", "-b", "main"]);
    git(
        root.path(),
        &["commit", "-q", "--allow-empty", "-m", "Start"],
    );
    git(root.path(), &["branch", "topic"]);
    git(root.path(), &["branch", "topic-two"]);
    let refs = RepositoryService::system("git")
        .worktree_refs(root.path(), &CancellationToken::new())
        .unwrap();

    let (mut app, _) = opened();
    drop(app.update(Message::PullRequestBranchRefsLoaded {
        generation: app.dialogs.pull_request_generation,
        refs: Some(Box::new(refs)),
    }));
    let fork = PullRequestBranch {
        head: "me:topic".into(),
        ..found(Sends::More(push()), None)
    };
    answer(&mut app, Ok(fork));
    assert_eq!(open(&app).head, "me:topic");

    for typed in ["top", "topic"] {
        drop(app.update(Message::PullRequestHeadChanged(typed.into())));
        assert_eq!(suggested(&app), ["me:topic", "topic-two"], "{typed}");
    }
    drop(app.update(Message::PickPullRequestBranch(
        PullRequestBranchField::Head,
        "me:topic".into(),
    )));
    assert_eq!(open(&app).create_label(), "Push and create");

    // A base is a branch of the repository the pull request is for.
    drop(app.update(Message::PullRequestBaseChanged("top".into())));
    assert_eq!(suggested(&app), ["topic", "topic-two"]);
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
fn a_dialog_put_back_keeps_what_was_written_and_fills_the_rest() {
    let (mut app, dialog) = opened();
    title(&mut app, "Mine");
    drop(app.update(Message::CancelDialog));
    drop(app.open_pull_request_dialog(dialog));
    answer(&mut app, Ok(found(Sends::Publish(push()), None)));
    assert_eq!(open(&app).title, "Mine");
    assert_eq!(open(&app).body, "- First\n- Second".into());
    assert_eq!(open(&app).base, "main", "it was never written");
}

/// What a press sends is saved until GitHub answers, but what cagents wrote
/// isn't the person's for that.
#[test]
fn what_was_filled_in_is_filled_anew_after_a_failed_press() {
    let newer = || PullRequestBranch {
        base: "develop".into(),
        title: "Second".into(),
        body: "- Third".into(),
        ..found(Sends::Publish(push()), None)
    };
    let fields = |app: &Cagents| {
        let dialog = open(app);
        (
            dialog.base.clone(),
            dialog.title.clone(),
            dialog.body.0.text().trim_end().to_owned(),
        )
    };
    let (mut app, blank) = opened();
    answer(&mut app, Ok(found(Sends::Publish(push()), None)));
    let sent = open(&app).clone();
    drop(app.update(Message::SubmitPullRequest));
    // Whatever becomes of cagents now, it asks before a second one.
    assert!(app.unsent_text().pull_requests[0].sent);
    let refused = pull_request_completion(&app, &sent, Err(moved()));
    drop(app.update(refused));
    assert!(app.unsent_text().is_empty());
    drop(app.update(Message::CancelDialog));
    drop(app.open_pull_request_dialog(blank.clone()));
    assert_eq!(open(&app).retry_confirmation, None);
    answer(&mut app, Ok(newer()));
    assert_eq!(
        fields(&app),
        ("develop".into(), "Second".into(), "- Third".into())
    );

    // A base alone is the person's too, also where it is what opens there.
    drop(app.update(Message::PullRequestBaseChanged("release".into())));
    let sent = open(&app).clone();
    drop(app.update(Message::SubmitPullRequest));
    let refused = pull_request_completion(&app, &sent, Err(moved()));
    drop(app.update(refused));
    drop(app.update(Message::CancelDialog));
    drop(app.open_pull_request_dialog(PullRequestDialog {
        base: "release".into(),
        ..blank
    }));
    answer(&mut app, Ok(found(Sends::Publish(push()), None)));
    assert_eq!(
        fields(&app),
        ("release".into(), "First".into(), "- First\n- Second".into())
    );
}

#[test]
fn a_count_is_shown_only_for_the_base_it_was_made_for() {
    let (mut app, _) = opened();
    let read = PullRequestBranch {
        uncounted: Some("This publishes it.".into()),
        ..found(
            Sends::Publish(push()),
            Some("This publishes its 3 commits."),
        )
    };
    answer(&mut app, Ok(read));
    let line = |app: &Cagents| open(app).branch_line();
    assert_eq!(line(&app).as_deref(), Some("This publishes its 3 commits."));
    drop(app.update(Message::PullRequestBaseChanged("release".into())));
    assert_eq!(line(&app).as_deref(), Some("This publishes it."));
    assert_eq!(open(&app).create_label(), "Publish and create");
    drop(app.update(Message::PullRequestBaseChanged("main".into())));
    assert_eq!(line(&app).as_deref(), Some("This publishes its 3 commits."));
}

/// A branch name or an address has no place to break between words.
#[test]
fn a_long_name_in_the_line_wraps() {
    use iced::advanced::{
        Layout, layout,
        widget::{Operation, Tree},
    };
    struct Height<'a> {
        of: &'a str,
        height: f32,
    }
    impl Operation for Height<'_> {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn text(&mut self, _: Option<&widget::Id>, bounds: iced::Rectangle, text: &str) {
            if text == self.of {
                self.height = bounds.height;
            }
        }
    }
    let (mut app, _) = opened();
    let name = "a".repeat(400);
    answer(&mut app, Ok(found(Sends::Nothing, Some(name.as_str()))));
    let renderer = crate::app::tests::headless_renderer();
    let mut dialog = app.dialog().unwrap();
    let mut tree = Tree::new(dialog.as_widget());
    let limits = layout::Limits::new(iced::Size::ZERO, iced::Size::new(600.0, 1200.0));
    let node = dialog.as_widget_mut().layout(&mut tree, &renderer, &limits);
    let mut line = Height {
        of: &name,
        height: 0.0,
    };
    dialog
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut line);
    assert!(line.height >= 2.0 * design::LINE_CAPTION, "{}", line.height);
}

#[test]
fn a_branch_with_nothing_to_send_is_read_again_before_it_is_used() {
    let (mut app, _) = opened();
    assert_eq!(open(&app).check(), None, "it is still being read");
    answer(&mut app, Ok(found(Sends::Publish(push()), None)));
    assert_eq!(open(&app).check(), None, "the push looks for itself");

    let kept = Some("This doesn't publish topic.");
    let changed = || {
        Err(PullRequestNotSent::BranchChanged {
            branch: "topic".into(),
        })
    };
    for (shown, now, result) in [
        (None, found(Sends::Nothing, None), Ok(())),
        (None, found(Sends::More(push()), kept), changed()),
        (None, found(Sends::Nothing, kept), changed()),
        (kept, found(Sends::Nothing, kept), Ok(())),
        (kept, found(Sends::Nothing, None), Ok(())),
        (kept, found(Sends::Publish(push()), None), changed()),
    ] {
        let (mut app, _) = opened();
        answer(&mut app, Ok(found(Sends::Nothing, shown)));
        let check = open(&app).check().expect("a check");
        assert_eq!(check.compare(Ok(now)), result);
    }

    let (mut app, _) = opened();
    answer(&mut app, Ok(found(Sends::Nothing, None)));
    let unread = open(&app).check().unwrap().compare(Err("gone".into()));
    assert_eq!(
        unread,
        Err(PullRequestNotSent::BranchUnread {
            branch: "topic".into(),
            cause: "gone".into(),
        })
    );
    let silent = PullRequestBranch {
        unanswered: true,
        ..found(Sends::Nothing, kept)
    };
    assert_eq!(
        open(&app).check().unwrap().compare(Ok(silent)),
        Err(PullRequestNotSent::BranchUnread {
            branch: "topic".into(),
            cause: "This doesn't publish topic.".into(),
        }),
        "no answer isn't a change"
    );
    drop(app.update(Message::PullRequestHeadChanged("other".into())));
    assert_eq!(open(&app).check(), None, "what is read isn't about it");
}

#[tokio::test]
async fn a_failed_push_or_check_never_asks_github() {
    // There is no such checkout, so neither gets anywhere.
    let pushed = publish(push(), "topic".into()).await;
    let (mut app, _) = opened();
    answer(&mut app, Ok(found(Sends::Nothing, None)));
    let checked = open(&app).check().unwrap().run().await;
    for ready in [pushed, checked] {
        let stopped = ready.clone().expect_err("no checkout");
        let result = pull_request_cards::create_once(ready, || panic!("GitHub was asked")).await;
        assert_eq!(result, Err(stopped));
    }
}

/// `dialog`'s current submission failing after its branch was pushed.
fn published(app: &mut Cagents, result: Result<PullRequestCreationOutcome, PullRequestNotSent>) {
    let mut sent = open(app).clone();
    sent.reading.as_mut().unwrap().gone = true;
    drop(app.update(Message::SubmitPullRequest));
    let failed = Message::PullRequestCreated {
        dialog: Box::new(sent),
        submission: awaited_pull_request(app).unwrap(),
        generation: app.dialogs.pull_request_generation,
        published: true,
        result,
    };
    drop(app.update(failed));
}

#[test]
fn a_branch_that_was_published_is_said_to_be_when_creating_fails() {
    let failure = || pull_request_test_failure(1);
    let created = "topic is on GitHub now, but the pull request wasn't created. ";
    for (result, message) in [
        (
            head_missing(),
            format!("{created}GitHub didn't find the branch yet. Wait a moment, then try again."),
        ),
        (
            Ok(PullRequestCreationOutcome::NotCreated {
                failure: failure(),
                existing: None,
            }),
            format!("{created}Your title and description are kept, so you can try again."),
        ),
        (
            Err(PullRequestNotSent::Refused("rate limited".into())),
            format!("{created}Your title and description are kept, so you can try again."),
        ),
        (
            Ok(PullRequestCreationOutcome::OutcomeUnknown { failure: failure() }),
            "topic is on GitHub now. GitHub may or may not have created the pull request. Check \
             GitHub before creating it again, so it isn't created twice."
                .to_owned(),
        ),
    ] {
        let (mut app, _) = opened();
        answer(&mut app, Ok(found(Sends::Publish(push()), None)));
        published(&mut app, result);
        assert_eq!(told(&app), (message, false));
        let state = open(&app).reading.as_ref().unwrap();
        assert!(!state.gone, "it isn't denied by the next read");
        assert_eq!(state.read, BranchRead::Reading);
    }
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
fn everything_that_stops_it_before_github_is_said() {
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
            PullRequestNotSent::BranchChanged {
                branch: "topic".into(),
            },
            "topic has changed since this was shown, so no pull request was created. Your title \
             and description are kept, so check what this sends and try again.",
        ),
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
            "Publishing topic took too long and was stopped. Push it in a terminal, then create \
             the pull request.",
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

#[test]
fn editing_base_on_an_unborn_branch_keeps_create_blocked() {
    let (mut app, _) = opened();
    let unborn = PullRequestBranch {
        head: "topic".into(),
        base: String::new(),
        title: String::new(),
        body: String::new(),
        sends: Sends::Blocked,
        line: Some("topic has no commits yet. Commit your changes first.".into()),
        uncounted: None,
        unanswered: false,
    };
    answer(&mut app, Ok(unborn));
    title(&mut app, "First");
    assert!(open(&app).held());
    assert_eq!(
        open(&app).branch_line().as_deref(),
        Some("topic has no commits yet. Commit your changes first.")
    );
    assert_eq!(entered(&app), 0);

    drop(app.update(Message::PullRequestBaseChanged("release".into())));
    assert!(
        open(&app).held(),
        "an unborn branch has no commits regardless of the chosen base"
    );
    assert_eq!(
        open(&app).branch_line().as_deref(),
        Some("topic has no commits yet. Commit your changes first.")
    );
    assert_eq!(entered(&app), 0);
}
