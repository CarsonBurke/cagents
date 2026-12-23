//! What the question about a merge shows, takes and confirms.
use super::*;
use crate::github::{
    Objection, RemoteValue,
    merging::{Against, MergeMethod, Standing},
};
use crate::pull_request_review::test_support;

fn key() -> PullRequestKey {
    PullRequestKey::from_url(test_support::pull_request(1).url.as_str()).unwrap()
}

fn objection(review: &str) -> Against {
    Against::Objection(Objection {
        review: review.into(),
        number: Some(1),
        by: "ann".into(),
        head: Some("b".repeat(40)),
        commits_since: Some(2),
    })
}

fn question(against: Vec<Against>, held: Option<Held>) -> Question {
    Question {
        pull_request: test_support::pull_request(1),
        read: None,
        standing: Standing {
            head: "a".repeat(40),
            base: "main".into(),
            methods: vec![MergeMethod::Squash],
            against,
            held,
        },
        message: Some(MergeMessage {
            title: "Keep the cache warm (#1)".into(),
            body: "Reads it once.".into(),
        }),
        left_out: vec!["Co-authored-by: Claude <noreply@example.com>".into()],
    }
}

fn dialog(app: &mut Cagents) -> &mut Dialog {
    app.merge_pull_request.dialog.as_mut().expect("a question")
}

fn answer(app: &mut Cagents, answer: Result<Reply, String>) -> Task<Message> {
    let ticket = dialog(app).ticket;
    app.update(Message::MergePullRequest(Action::Answered {
        ticket,
        answer,
    }))
}

fn answer_with(app: &mut Cagents, question: Question) {
    drop(answer(app, Ok(Reply::Question(Box::new(question)))));
}

fn send(app: &mut Cagents, action: Action) {
    drop(app.update_merge_pull_request(action));
}

fn asked(question: Question) -> Cagents {
    let mut app = crate::app::tests::context_inspector_test_app(true);
    drop(app.open_merge_question(key()));
    answer_with(&mut app, question);
    app
}

/// One ready to merge, asked about and answered, with the task that opened
/// it.
pub(in crate::app) fn ask_and_answer(app: &mut Cagents) -> Task<Message> {
    let opening = app.open_merge_question(key());
    answer_with(app, question(Vec::new(), None));
    opening
}

#[test]
fn it_confirms_the_commit_it_showed_with_the_message_as_edited() {
    let mut app = asked(question(Vec::new(), None));
    send(&mut app, Action::Title("  Warm cache (#1) ".into()));
    let confirmed = dialog(&mut app).confirmed().unwrap();
    assert_eq!(confirmed.pull_request, key());
    assert_eq!(confirmed.head, "a".repeat(40));
    assert_eq!(confirmed.base, "main");
    assert_eq!(confirmed.method, MergeMethod::Squash);
    let message = confirmed.message.unwrap();
    assert_eq!(message.title, "Warm cache (#1)");
    assert_eq!(message.body, "Reads it once.");
    assert!(confirmed.despite.is_empty());

    // Without a title there is no commit to make.
    send(&mut app, Action::Title("  ".into()));
    assert!(dialog(&mut app).confirmed().is_none());
}

#[test]
fn lines_left_out_come_back_only_when_asked_for() {
    let mut app = asked(question(Vec::new(), None));
    assert!(!dialog(&mut app).body.text().contains("Claude"));
    send(&mut app, Action::PutBack);
    let dialog = dialog(&mut app);
    assert!(dialog.left_out.is_empty());
    assert_eq!(
        dialog.confirmed().unwrap().message.unwrap().body,
        "Reads it once.\n\nCo-authored-by: Claude <noreply@example.com>"
    );
}

#[test]
fn what_stands_against_it_needs_a_choice_of_its_own() {
    let mut app = asked(question(vec![objection("PRR_1")], None));
    assert!(dialog(&mut app).confirmed().is_none());
    send(&mut app, Action::Confirm);
    assert_eq!(dialog(&mut app).doing, Doing::Waiting, "nothing is sent");

    send(&mut app, Action::Anyway(true));
    let confirmed = dialog(&mut app).confirmed().unwrap();
    assert_eq!(confirmed.despite, [objection("PRR_1")]);

    // Read again with nothing new against it, the choice stands; with a
    // second "no", it has to be made again.
    answer_with(&mut app, question(vec![objection("PRR_1")], None));
    assert!(dialog(&mut app).confirmed().is_some());
    answer_with(
        &mut app,
        question(vec![objection("PRR_1"), objection("PRR_2")], None),
    );
    assert!(dialog(&mut app).confirmed().is_none());
}

#[test]
fn one_held_back_has_nothing_to_confirm() {
    let mut app = asked(question(Vec::new(), Some(Held::Conflicts)));
    send(&mut app, Action::Anyway(true));
    assert!(dialog(&mut app).confirmed().is_none());
    assert!(!dialog(&mut app).may_ask_again());
    assert_eq!(dialog(&mut app).heading(), "#1 can't be merged now");

    let mut app = asked(question(Vec::new(), Some(Held::Settling)));
    assert!(dialog(&mut app).may_ask_again());
}

#[test]
fn a_merge_that_failed_says_why_and_asks_again_with_the_edited_message() {
    let mut app = asked(question(vec![objection("PRR_1")], None));
    send(&mut app, Action::Title("Mine".into()));
    send(&mut app, Action::Anyway(true));
    send(&mut app, Action::Confirm);
    assert_eq!(dialog(&mut app).doing, Doing::Merging);
    // What was confirmed stays as it was while it merges.
    send(&mut app, Action::Title("Late".into()));
    assert_eq!(dialog(&mut app).title, "Mine");

    let ticket = dialog(&mut app).ticket;
    send(
        &mut app,
        Action::Merged {
            key: key(),
            ticket,
            answer: Ok(Reply::Failed("It has new commits.".into())),
        },
    );
    assert_eq!(dialog(&mut app).doing, Doing::Asking);
    answer_with(&mut app, question(vec![objection("PRR_1")], None));
    let dialog = dialog(&mut app);
    assert_eq!(dialog.failure.as_deref(), Some("It has new commits."));
    assert_eq!(dialog.title, "Mine");
    assert!(
        dialog.confirmed().is_none(),
        "merging anyway is asked again"
    );
}

#[test]
fn a_late_answer_finds_no_question_that_is_not_its_own() {
    let mut app = asked(question(Vec::new(), None));
    let ticket = dialog(&mut app).ticket;
    send(&mut app, Action::Confirm);
    send(
        &mut app,
        Action::Answered {
            ticket,
            answer: Err("too late".into()),
        },
    );
    assert_eq!(dialog(&mut app).doing, Doing::Merging);
    assert_eq!(dialog(&mut app).failure, None);
}

#[test]
fn once_merged_it_closes_and_says_so_though_it_was_closed_before() {
    for closed in [false, true] {
        let mut app = asked(question(Vec::new(), None));
        send(&mut app, Action::Confirm);
        let ticket = dialog(&mut app).ticket;
        if closed {
            send(&mut app, Action::Dismiss);
        }
        let mut merged = test_support::pull_request(1);
        merged.state = RemoteValue("MERGED".into());
        send(
            &mut app,
            Action::Merged {
                key: key(),
                ticket,
                answer: Ok(Reply::Merged {
                    pull_request: Box::new(merged),
                    read: None,
                }),
            },
        );
        assert!(!app.merge_pull_request.is_open());
        assert_eq!(app.status.as_ref().unwrap().message, "Merged #1 into main");
    }
}

#[test]
fn a_merge_that_failed_after_the_question_closed_says_so() {
    let mut app = asked(question(Vec::new(), None));
    send(&mut app, Action::Confirm);
    let ticket = dialog(&mut app).ticket;
    send(&mut app, Action::Dismiss);
    send(
        &mut app,
        Action::Merged {
            key: key(),
            ticket,
            answer: Err("GitHub didn't answer.".into()),
        },
    );
    assert!(!app.merge_pull_request.is_open());
    assert_eq!(app.status.as_ref().unwrap().message, "Couldn't merge #1");
}

/// A merge whose answer was lost, or that someone else made, shows as merged
/// once it is asked about again.
#[test]
fn one_already_merged_says_so_rather_than_that_it_failed() {
    let mut app = asked(question(Vec::new(), None));
    dialog(&mut app).failure = Some("The connection was lost.".into());
    answer_with(&mut app, question(Vec::new(), Some(Held::Merged)));
    let dialog = dialog(&mut app);
    assert_eq!(dialog.failure, None);
    assert_eq!(dialog.heading(), "#1 is merged");
    assert!(dialog.confirmed().is_none());
}
