//! What the question about a merge shows, takes and confirms.
use super::*;
use crate::github::{
    Objection, RemoteValue,
    merging::{Against, MergeMethod, Standing},
};
use crate::pull_request_review::test_support;

/// What the person reads once #1 has merged.
const MERGED: &str = "Merged #1 into main on GitHub. Fetch and pull to update your copy.";

fn key() -> PullRequestKey {
    PullRequestKey::from_url(test_support::pull_request(1).url.as_str()).unwrap()
}

/// Merge pressed where the commit [`question`] is about shows.
fn asking() -> Asked {
    Asked {
        pull_request: key(),
        shown: Some("a".repeat(40)),
    }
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
            without_checks: false,
            failed: Vec::new(),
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

/// Does `action`, once the person has had the time to see what it does.
fn send(app: &mut Cagents, action: Action) {
    if let Some(dialog) = &mut app.merge_pull_request.dialog {
        dialog.offered = None;
        dialog.put = None;
    }
    drop(app.update_merge_pull_request(action));
}

fn asked(question: Question) -> Cagents {
    let mut app = crate::app::tests::context_inspector_test_app(true);
    drop(app.open_merge_question(asking()));
    answer_with(&mut app, question);
    app
}

/// One ready to merge, asked about and answered, with the tasks that opened
/// it.
pub(in crate::app) fn ask_and_answer(app: &mut Cagents) -> Task<Message> {
    let opening = app.open_merge_question(asking());
    opening.chain(answer_now(app, question(Vec::new(), None)))
}

/// Gives GitHub's answer, with the task that follows from it alone.
fn answer_now(app: &mut Cagents, question: Question) -> Task<Message> {
    let ticket = dialog(app).ticket;
    app.update_merge_pull_request(Action::Answered {
        ticket,
        answer: Ok(Reply::Question(Box::new(question))),
    })
}

fn merge_answer(app: &mut Cagents, ticket: u64, answer: Result<Reply, String>) {
    send(
        app,
        Action::Merged {
            key: key(),
            ticket,
            answer,
        },
    );
}

/// What `event` does with the keyboard on `focused`.
fn typed(app: &Cagents, focused: widget::Id, event: keyboard::Event) -> Vec<Message> {
    dialog_ui::tests::key_control(app.merge_pull_request_dialog().unwrap(), focused, event).0
}

fn enter(repeat: bool) -> keyboard::Event {
    crate::app::tests::KeyPress::named(keyboard::key::Named::Enter)
        .code(keyboard::key::Code::Enter)
        .repeat(repeat)
        .event()
}

fn confirms(messages: &[Message]) -> bool {
    messages
        .iter()
        .any(|message| matches!(message, Message::MergePullRequest(Action::Confirm)))
}

#[test]
fn a_ready_one_opens_on_merging_and_a_held_enter_answers_nothing() {
    let mut app = crate::app::tests::context_inspector_test_app(true);
    drop(app.open_merge_question(asking()));
    assert_eq!(app.merge_pull_request_focus(), Some(close_focus_id()));
    let arrives = answer_now(&mut app, question(Vec::new(), None));
    assert_eq!(
        crate::app::tests::focused_element(app.merge_pull_request_dialog().unwrap(), arrives),
        Some(confirm_focus_id())
    );
    assert_eq!(app.merge_pull_request_focus(), Some(confirm_focus_id()));
    // The key that pressed Merge on the page may still be down.
    assert!(!confirms(&typed(&app, confirm_focus_id(), enter(true))));
    assert!(confirms(&typed(&app, confirm_focus_id(), enter(false))));
}

/// The answer arrives when it likes. It takes the keyboard to the merge only
/// from a person who pressed nothing since the question opened, and a key
/// already on its way to Cancel by then merges nothing.
#[test]
fn an_enter_meant_for_the_way_out_never_merges() {
    let open = || {
        let mut app = crate::app::tests::context_inspector_test_app(true);
        drop(app.open_merge_question(asking()));
        app
    };
    let press = |app: &mut Cagents, repeat| {
        app.merge_pull_request.note_key(&enter(repeat));
    };
    let long_ago = Instant::now().checked_sub(OPENING_KEY * 2).unwrap();

    // The Enter that opened it arrives after it, and may still be held.
    let mut app = open();
    press(&mut app, false);
    dialog(&mut app).opened = long_ago;
    press(&mut app, true);
    drop(answer_now(&mut app, question(Vec::new(), None)));
    assert_eq!(app.merge_pull_request_focus(), Some(confirm_focus_id()));
    // Too soon to be an answer to what the question now offers.
    drop(app.update_merge_pull_request(Action::Confirm));
    assert_eq!(dialog(&mut app).doing, Doing::Waiting);
    send(&mut app, Action::Confirm);
    assert_eq!(dialog(&mut app).doing, Doing::Merging);

    // One pressed since keeps the keyboard where the person has it.
    let mut app = open();
    dialog(&mut app).opened = long_ago;
    press(&mut app, false);
    let arrives = answer_now(&mut app, question(Vec::new(), None));
    assert_eq!(
        crate::app::tests::focused_element(app.merge_pull_request_dialog().unwrap(), arrives),
        None
    );
    assert_eq!(app.merge_pull_request_focus(), Some(close_focus_id()));
    // They may still go to the merge themselves.
    assert!(confirms(&typed(&app, confirm_focus_id(), enter(false))));
}

/// One Escape closes the question from the message being written, whose
/// fields would take the key to blur themselves.
#[test]
fn one_escape_closes_the_question_from_its_message() {
    for focused in [title_focus_id(), body_focus_id()] {
        let mut app = asked(question(Vec::new(), None));
        drop(dialog_ui::tests::press(
            &mut app,
            focused.clone(),
            dialog_ui::tests::key_press(keyboard::key::Named::Escape),
        ));
        assert!(!app.merge_pull_request.is_open(), "{focused:?}");
    }
}

#[test]
fn enter_merges_nothing_while_something_stands_against_it() {
    let mut app = crate::app::tests::context_inspector_test_app(true);
    drop(app.open_merge_question(asking()));
    let arrives = answer_now(&mut app, question(vec![objection("PRR_1")], None));
    assert_eq!(
        crate::app::tests::focused_element(app.merge_pull_request_dialog().unwrap(), arrives),
        None,
        "the keyboard stays where it is, on the way out"
    );
    assert_eq!(app.merge_pull_request_focus(), Some(close_focus_id()));
    let everywhere = [
        close_focus_id(),
        confirm_focus_id(),
        title_focus_id(),
        body_focus_id(),
        anyway_focus_id(),
    ];
    for focused in everywhere {
        let messages = typed(&app, focused.clone(), enter(false));
        assert!(!confirms(&messages), "{focused:?}: {messages:?}");
    }
    send(&mut app, Action::Anyway(true));
    assert_eq!(
        app.merge_pull_request_focus(),
        Some(close_focus_id()),
        "merging despite it is no answer to open on"
    );
    assert!(confirms(&typed(&app, confirm_focus_id(), enter(false))));
}

/// A push so recent that its checks may not have started is no ready one,
/// while a repository without checks says so and is.
#[test]
fn checks_that_may_still_start_need_a_choice_and_no_checks_are_said() {
    let mut app = crate::app::tests::context_inspector_test_app(true);
    drop(app.open_merge_question(asking()));
    drop(answer_now(
        &mut app,
        question(vec![Against::ChecksMayStart], None),
    ));
    assert_eq!(app.merge_pull_request_focus(), Some(close_focus_id()));
    assert!(!confirms(&typed(&app, confirm_focus_id(), enter(false))));
    assert_eq!(dialog(&mut app).checks_note(), None);

    let mut unchecked = question(Vec::new(), None);
    unchecked.standing.without_checks = true;
    drop(app.open_merge_question(asking()));
    drop(answer_now(&mut app, unchecked));
    assert_eq!(app.merge_pull_request_focus(), Some(confirm_focus_id()));
    assert_eq!(dialog(&mut app).checks_note(), Some("No checks"));
}

/// Commits that came since the page was read stand against it, as does any
/// that comes while the question is open.
#[test]
fn new_commits_need_a_choice_of_their_own() {
    let new = |commit: &str| {
        let mut question = question(vec![Against::NewCommits(commit.repeat(40))], None);
        question.standing.head = commit.repeat(40);
        question
    };
    let mut app = asked(new("c"));
    assert!(dialog(&mut app).confirmed().is_none());
    assert_eq!(app.merge_pull_request_focus(), Some(close_focus_id()));

    let mut app = asked(question(Vec::new(), None));
    send(&mut app, Action::Title("Mine".into()));
    send(&mut app, Action::Confirm);
    let ticket = dialog(&mut app).ticket;
    let refused = "It wasn't merged, since it has other commits than you were shown.";
    merge_answer(&mut app, ticket, Ok(Reply::Failed(refused.into())));
    assert_eq!(app.merge_pull_request_focus(), Some(close_focus_id()));
    assert_eq!(
        dialog(&mut app).shown,
        Some("a".repeat(40)),
        "asked about again, it is told which commit the person saw"
    );
    answer_with(&mut app, new("d"));
    assert_eq!(dialog(&mut app).title, "Mine");
    assert_eq!(dialog(&mut app).failure.as_deref(), Some(refused));
    assert!(dialog(&mut app).confirmed().is_none());
    // Ticked for one commit, it isn't for the next.
    send(&mut app, Action::Anyway(true));
    assert!(dialog(&mut app).confirmed().is_some());
    answer_with(&mut app, new("e"));
    assert!(dialog(&mut app).confirmed().is_none());
}

#[test]
fn one_asked_from_where_no_commit_shows_takes_the_first_it_names() {
    let mut app = crate::app::tests::context_inspector_test_app(true);
    drop(app.open_merge_question(Asked {
        shown: None,
        ..asking()
    }));
    answer_with(&mut app, question(Vec::new(), None));
    assert_eq!(dialog(&mut app).shown, Some("a".repeat(40)));
}

/// After a refusal the question says why and keeps what was typed, though
/// GitHub can't be asked again; nothing can be confirmed until it can.
#[test]
fn a_question_that_could_not_be_asked_again_keeps_the_message_and_merges_nothing() {
    let mut app = asked(question(Vec::new(), None));
    send(&mut app, Action::Title("Mine".into()));
    send(&mut app, Action::Confirm);
    let ticket = dialog(&mut app).ticket;
    merge_answer(
        &mut app,
        ticket,
        Ok(Reply::Unknown("The answer was lost.".into())),
    );
    assert_eq!(dialog(&mut app).doing, Doing::Asking, "it looks first");
    send(&mut app, Action::Confirm);
    assert_eq!(
        dialog(&mut app).doing,
        Doing::Asking,
        "and sends nothing before"
    );
    drop(answer(&mut app, Err("Offline.".into())));
    let shown = dialog(&mut app);
    assert_eq!(shown.failure.as_deref(), Some("The answer was lost."));
    assert_eq!(shown.title, "Mine");
    assert!(shown.confirmed().is_none() && shown.may_ask_again());
    assert_eq!(shown.heading(), "#1 can't be merged now");
    send(&mut app, Action::Confirm);
    assert_eq!(dialog(&mut app).doing, Doing::Unanswered);
    assert!(!confirms(&typed(&app, confirm_focus_id(), enter(false))));

    send(&mut app, Action::AskAgain);
    answer_with(&mut app, question(Vec::new(), None));
    assert_eq!(dialog(&mut app).confirmed().unwrap().head, "a".repeat(40));
    assert_eq!(
        app.merge_pull_request_focus(),
        Some(close_focus_id()),
        "the Enter that asked again may still be held"
    );
}

#[test]
fn checks_or_reviews_that_were_not_read_do_not_look_ready() {
    for held in [Held::ReviewsUnread, Held::ChecksUnread] {
        let mut app = asked(question(Vec::new(), Some(held)));
        assert_eq!(app.merge_pull_request_focus(), Some(close_focus_id()));
        let dialog = dialog(&mut app);
        assert_eq!(dialog.heading(), "#1 can't be merged now");
        assert!(dialog.confirmed().is_none() && dialog.may_ask_again());
    }
}

/// Closed while it merges and asked about again, the question comes back as
/// it was, rather than as one that could send a second merge.
#[test]
fn a_merge_under_way_is_not_asked_about_as_if_it_were_not() {
    let mut app = asked(question(Vec::new(), None));
    send(&mut app, Action::Confirm);
    let ticket = dialog(&mut app).ticket;
    send(&mut app, Action::Dismiss);
    drop(app.ask_merge(asking()));
    assert_eq!(dialog(&mut app).doing, Doing::Merging);
    assert_eq!(dialog(&mut app).ticket, ticket);
    send(&mut app, Action::Confirm);
    assert_eq!(dialog(&mut app).ticket, ticket, "nothing is sent");
    merge_answer(&mut app, ticket, Ok(Reply::Failed("No.".into())));
    assert_eq!(dialog(&mut app).failure.as_deref(), Some("No."));
    assert!(app.merge_pull_request.under_way.is_empty());
}

#[test]
fn an_unclear_merge_whose_question_closed_is_looked_at_again() {
    let looked = |held: Option<Held>| {
        let mut app = asked(question(Vec::new(), None));
        send(&mut app, Action::Confirm);
        let ticket = dialog(&mut app).ticket;
        send(&mut app, Action::Dismiss);
        merge_answer(&mut app, ticket, Ok(Reply::Unknown("Lost.".into())));
        let said = app.status.as_ref().unwrap().message.clone();
        assert_eq!(said, "#1 may have merged");
        assert_eq!(app.merge_pull_request.under_way.len(), 1);
        assert_eq!(app.merge_pull_request.under_way[0].doing, Doing::Asking);
        assert!(app.merge_pull_request.under_way[0].unclear);
        send(
            &mut app,
            Action::Looked {
                key: key(),
                answer: Ok(Reply::Question(Box::new(question(Vec::new(), held)))),
            },
        );
        assert!(app.merge_pull_request.under_way.is_empty());
        app.status.as_ref().unwrap().message.clone()
    };
    assert_eq!(looked(Some(Held::Merged)), MERGED);
    assert_eq!(looked(None), "#1 isn't merged, as far as GitHub says now");
}

/// While a follow-up look after a closed unclear merge is still in flight,
/// asking again re-attaches the waiting question instead of opening a fresh
/// mergeable one, and the arriving look settles it cleanly.
#[test]
fn a_closed_unclear_merge_reattaches_while_looking_and_settles_on_look() {
    let closed_and_unknown = || {
        let mut app = asked(question(Vec::new(), None));
        send(&mut app, Action::Confirm);
        let ticket = dialog(&mut app).ticket;
        send(&mut app, Action::Dismiss);
        merge_answer(&mut app, ticket, Ok(Reply::Unknown("Lost.".into())));
        assert!(!app.merge_pull_request.is_open());
        assert_eq!(app.merge_pull_request.under_way.len(), 1);
        assert_eq!(app.merge_pull_request.under_way[0].doing, Doing::Asking);
        assert!(app.merge_pull_request.under_way[0].unclear);
        app
    };

    // Re-attached while `Looked` is pending, then settled as still open.
    let mut app = closed_and_unknown();
    drop(app.ask_merge(asking()));
    assert!(app.merge_pull_request.is_open());
    assert!(app.merge_pull_request.under_way.is_empty());
    assert_eq!(dialog(&mut app).doing, Doing::Asking);
    assert!(dialog(&mut app).unclear);
    assert_eq!(dialog(&mut app).failure.as_deref(), Some("Lost."));
    assert!(dialog(&mut app).confirmed().is_none());
    send(&mut app, Action::Confirm);
    assert_eq!(dialog(&mut app).doing, Doing::Asking, "nothing is sent");

    // Dismissing again before the look returns keeps it under way.
    send(&mut app, Action::Dismiss);
    assert_eq!(app.merge_pull_request.under_way.len(), 1);
    drop(app.ask_merge(asking()));
    assert!(app.merge_pull_request.under_way.is_empty());

    send(
        &mut app,
        Action::Looked {
            key: key(),
            answer: Ok(Reply::Question(Box::new(question(Vec::new(), None)))),
        },
    );
    assert_eq!(dialog(&mut app).doing, Doing::Waiting);
    assert!(!dialog(&mut app).unclear);
    assert_eq!(dialog(&mut app).failure.as_deref(), Some("Lost."));
    assert!(dialog(&mut app).confirmed().is_some());
    assert_eq!(app.merge_pull_request_focus(), Some(close_focus_id()));
    assert!(app.status.is_none());
    send(&mut app, Action::Dismiss);
    assert!(app.merge_pull_request.under_way.is_empty());

    // Re-attached while `Looked` is pending, then settled as already merged.
    let mut app = closed_and_unknown();
    drop(app.ask_merge(asking()));
    send(
        &mut app,
        Action::Looked {
            key: key(),
            answer: Ok(Reply::Question(Box::new(question(
                Vec::new(),
                Some(Held::Merged),
            )))),
        },
    );
    assert_eq!(dialog(&mut app).doing, Doing::Waiting);
    assert!(!dialog(&mut app).unclear);
    assert_eq!(dialog(&mut app).failure, None);
    assert_eq!(dialog(&mut app).heading(), "#1 is merged");
    assert!(dialog(&mut app).confirmed().is_none());
    assert_eq!(app.status.as_ref().unwrap().message, MERGED);
    assert!(app.merge_pull_request.under_way.is_empty());

    // Re-attached while `Looked` is pending, then the look fails.
    let mut app = closed_and_unknown();
    drop(app.ask_merge(asking()));
    send(
        &mut app,
        Action::Looked {
            key: key(),
            answer: Err("Offline.".into()),
        },
    );
    assert_eq!(dialog(&mut app).doing, Doing::Unanswered);
    assert_eq!(dialog(&mut app).failure.as_deref(), Some("Lost."));
    assert!(dialog(&mut app).may_ask_again());
    assert!(dialog(&mut app).confirmed().is_none());
    send(&mut app, Action::Dismiss);
    assert!(app.merge_pull_request.under_way.is_empty());

    // Stays closed and the look fails: under_way clears rather than leaking.
    let mut app = closed_and_unknown();
    send(
        &mut app,
        Action::Looked {
            key: key(),
            answer: Err("Offline.".into()),
        },
    );
    assert!(app.merge_pull_request.under_way.is_empty());
    assert_eq!(app.status.as_ref().unwrap().message, "#1 may have merged");
}

/// Repository spelling differences between a lowercased remote/monitor key
/// and canonical GitHub casing still match under-way merges and completion.
#[test]
fn merge_guards_match_pull_request_keys_case_insensitively() {
    let lower_key = PullRequestKey::from_url("https://github.com/owner/repo/pull/1").unwrap();
    let upper_key = PullRequestKey::from_url("https://github.com/Owner/Repo/pull/1").unwrap();
    assert_ne!(lower_key, upper_key);
    assert!(unsent::is_same(&lower_key, &upper_key));

    let mut pr = test_support::pull_request(1);
    pr.url = "https://github.com/Owner/Repo/pull/1".parse().unwrap();
    let pr_question = |held| Question {
        pull_request: pr.clone(),
        ..question(Vec::new(), held)
    };
    let merged_reply = || {
        let mut merged = pr.clone();
        merged.state = RemoteValue("MERGED".into());
        Ok(Reply::Merged {
            pull_request: Box::new(merged),
            read: None,
        })
    };

    // Confirm with lowercased key, dismiss, re-attach with canonical case,
    // and complete with canonical case.
    let mut app = crate::app::tests::context_inspector_test_app(true);
    drop(app.open_merge_question(Asked {
        pull_request: lower_key.clone(),
        shown: Some("a".repeat(40)),
    }));
    answer_with(&mut app, pr_question(None));
    send(&mut app, Action::Title("Mine (#1)".into()));
    send(&mut app, Action::Confirm);
    let ticket = dialog(&mut app).ticket;
    send(&mut app, Action::Dismiss);
    assert_eq!(app.merge_pull_request.under_way.len(), 1);

    drop(app.ask_merge(Asked {
        pull_request: upper_key.clone(),
        shown: Some("a".repeat(40)),
    }));
    assert!(app.merge_pull_request.is_open());
    assert!(app.merge_pull_request.under_way.is_empty());
    assert_eq!(dialog(&mut app).doing, Doing::Merging);
    assert_eq!(dialog(&mut app).ticket, ticket);

    send(
        &mut app,
        Action::Merged {
            key: upper_key.clone(),
            ticket,
            answer: merged_reply(),
        },
    );
    assert!(!app.merge_pull_request.is_open());
    assert!(app.merge_pull_request.under_way.is_empty());
    assert_eq!(app.status.as_ref().unwrap().message, MERGED);
    assert!(app.unsent_text().merges.is_empty());

    // Confirm with lowercased key, dismiss, Reply::Unknown, re-attach and
    // settle `Looked` with canonical case.
    let mut app = crate::app::tests::context_inspector_test_app(true);
    drop(app.open_merge_question(Asked {
        pull_request: lower_key.clone(),
        shown: Some("a".repeat(40)),
    }));
    answer_with(&mut app, pr_question(None));
    send(&mut app, Action::Confirm);
    let ticket = dialog(&mut app).ticket;
    send(&mut app, Action::Dismiss);
    send(
        &mut app,
        Action::Merged {
            key: upper_key.clone(),
            ticket,
            answer: Ok(Reply::Unknown("Lost.".into())),
        },
    );
    assert_eq!(app.merge_pull_request.under_way.len(), 1);

    drop(app.ask_merge(Asked {
        pull_request: upper_key.clone(),
        shown: None,
    }));
    assert!(app.merge_pull_request.under_way.is_empty());
    assert_eq!(dialog(&mut app).doing, Doing::Asking);
    assert!(dialog(&mut app).unclear);

    send(
        &mut app,
        Action::Looked {
            key: upper_key.clone(),
            answer: Ok(Reply::Question(Box::new(pr_question(None)))),
        },
    );
    assert_eq!(dialog(&mut app).doing, Doing::Waiting);
    assert!(!dialog(&mut app).unclear);
    assert!(app.status.is_none());

    // Merged completion with differing case closes an open question for the
    // same pull request even with a different ticket.
    send(
        &mut app,
        Action::Merged {
            key: upper_key,
            ticket: ticket + 99,
            answer: merged_reply(),
        },
    );
    assert!(!app.merge_pull_request.is_open());
}

/// Closed only once it looks again, the question still says what became of
/// the merge.
#[test]
fn a_look_after_a_lost_answer_outlives_its_question() {
    let looking = || {
        let mut app = asked(question(Vec::new(), None));
        send(&mut app, Action::Confirm);
        let ticket = dialog(&mut app).ticket;
        merge_answer(&mut app, ticket, Ok(Reply::Unknown("Lost.".into())));
        let ticket = dialog(&mut app).ticket;
        send(&mut app, Action::Dismiss);
        assert!(!app.merge_pull_request.is_open());
        (app, ticket)
    };
    let looked = |answer| {
        let (mut app, ticket) = looking();
        send(&mut app, Action::Answered { ticket, answer });
        assert!(app.merge_pull_request.under_way.is_empty());
        app.status.as_ref().unwrap().message.clone()
    };
    let found = |held| Ok(Reply::Question(Box::new(question(Vec::new(), held))));
    assert_eq!(looked(found(Some(Held::Merged))), MERGED);
    assert_eq!(
        looked(found(None)),
        "#1 isn't merged, as far as GitHub says now"
    );
    assert_eq!(looked(Err("Offline.".into())), "#1 may have merged");

    // Asked about again meanwhile, it is the same question.
    let (mut app, ticket) = looking();
    drop(app.ask_merge(asking()));
    assert_eq!(dialog(&mut app).ticket, ticket);
    answer_with(&mut app, question(Vec::new(), None));
    assert_eq!(dialog(&mut app).doing, Doing::Waiting);
    // It has said how it stands, so closing it leaves nothing to tell.
    send(&mut app, Action::Dismiss);
    assert!(app.merge_pull_request.under_way.is_empty());
}

#[test]
fn only_a_merge_that_may_have_reached_the_daemon_may_have_merged() {
    use crate::control::ControlError;
    assert!(may_have_arrived(&ControlError::ConnectionClosed));
    assert!(!may_have_arrived(&ControlError::NotSent(Box::new(
        ControlError::ConnectionClosed
    ))));
    let remote = |code, retryable| ControlError::Remote {
        code,
        message: String::new(),
        retryable,
    };
    use crate::terminal_ipc::ProtocolErrorCode;
    assert!(may_have_arrived(&remote(
        ProtocolErrorCode::Internal,
        false
    )));
    for refused in [
        remote(ProtocolErrorCode::Internal, true),
        remote(ProtocolErrorCode::PermissionDenied, false),
        remote(ProtocolErrorCode::TerminalUnavailable, true),
    ] {
        assert!(!may_have_arrived(&refused), "{refused:?}");
    }
    let Reply::Unknown(said) = unknown("closed") else {
        panic!("it isn't known");
    };
    assert!(said.contains("may have merged"));
}

/// An update holds back what the person does, and not the answer to what they
/// did before it.
#[test]
fn an_answer_arrives_while_an_update_is_prepared() {
    let blocked = |action| {
        crate::app::routing::user_message_blocked_during_update(&Message::MergePullRequest(action))
    };
    let answer = || Err("No.".to_owned());
    assert!(!blocked(Action::Answered {
        ticket: 1,
        answer: answer()
    }));
    assert!(!blocked(Action::Merged {
        key: key(),
        ticket: 1,
        answer: answer()
    }));
    assert!(!blocked(Action::Looked {
        key: key(),
        answer: answer()
    }));
    assert!(blocked(Action::Confirm));
    assert!(blocked(Action::AskAgain));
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
        assert_eq!(app.status.as_ref().unwrap().message, MERGED);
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

/// The ways out of a dialog that throw nothing away: Escape, its Cancel and a
/// click outside it.
const WAYS_OUT: [fn(&mut Cagents); 3] = [
    |app| {
        crate::app::tests::Keyboard::new(app).press(keyboard::key::Named::Escape);
    },
    |app| crate::app::tests::Keyboard::new(app).click(&close_focus_id()),
    |app| {
        crate::app::tests::click_at(app, iced::Point::new(60.0, 600.0));
    },
];

fn paste(text: &str) -> Action {
    Action::Body(text_editor::Action::Edit(text_editor::Edit::Paste(
        Arc::new(text.to_owned()),
    )))
}

fn replace_body(app: &mut Cagents, text: &str) {
    send(app, Action::Body(text_editor::Action::SelectAll));
    send(app, paste(text));
}

/// Asks again about #1, answered with `question`.
fn ask_again(app: &mut Cagents, question: Question) {
    drop(app.open_merge_question(asking()));
    answer_with(app, question);
}

fn saying(title: &str, body: &str) -> Question {
    Question {
        message: Some(MergeMessage {
            title: title.into(),
            body: body.into(),
        }),
        ..question(Vec::new(), None)
    }
}

#[test]
fn an_edited_message_is_back_however_the_question_was_closed() {
    for (way, close) in WAYS_OUT.into_iter().enumerate() {
        let mut app = asked(question(Vec::new(), None));
        assert!(app.unsent_text().is_empty(), "nothing is written yet");
        app.navigation_save = None;
        send(&mut app, Action::Title("Mine (#1)".into()));
        assert!(app.navigation_save.is_some(), "typing alone saves it");
        replace_body(&mut app, "Why.\n\nHow.");
        close(&mut app);
        assert!(!app.merge_pull_request.is_open(), "way {way}");

        // Also in a window that comes back after a restart.
        let saved = app.persistent_workspace().unsent_text.clone();
        let mut restarted = crate::app::tests::context_inspector_test_app(true);
        restarted.restore_unsent_text(saved.clone());
        assert_eq!(restarted.unsent_text(), saved);
        for app in [&mut app, &mut restarted] {
            ask_again(app, question(Vec::new(), None));
            let back = dialog(app);
            assert_eq!(back.title, "Mine (#1)", "way {way}");
            assert_eq!(back.body.text().trim_end(), "Why.\n\nHow.", "way {way}");
            assert!(back.earlier.is_empty());
            assert_eq!(back.left_out.len(), 1, "what was left out stays on offer");
        }
    }
}

#[test]
fn an_edited_message_goes_once_it_merged_and_not_before() {
    let mut app = asked(question(Vec::new(), None));
    send(&mut app, Action::Title("Mine (#1)".into()));
    send(&mut app, Action::Confirm);
    send(&mut app, Action::Dismiss);
    let ticket = app.merge_pull_request.under_way[0].ticket;
    merge_answer(&mut app, ticket, Err("Offline.".into()));
    ask_again(&mut app, question(Vec::new(), None));
    assert_eq!(dialog(&mut app).title, "Mine (#1)");

    send(&mut app, Action::Confirm);
    let ticket = dialog(&mut app).ticket;
    let mut merged = test_support::pull_request(1);
    merged.state = RemoteValue("MERGED".into());
    let merged = Reply::Merged {
        pull_request: Box::new(merged),
        read: None,
    };
    merge_answer(&mut app, ticket, Ok(merged));
    assert!(app.persistent_workspace().unsent_text.is_empty());
    ask_again(&mut app, question(Vec::new(), None));
    assert_eq!(dialog(&mut app).title, "Keep the cache warm (#1)");

    // Merged on GitHub instead, it has no use either.
    send(&mut app, Action::Title("Mine (#1)".into()));
    send(&mut app, Action::Dismiss);
    assert!(!app.unsent_text().is_empty());
    ask_again(&mut app, question(Vec::new(), Some(Held::Merged)));
    assert!(app.unsent_text().is_empty());
}

#[test]
fn an_edited_message_is_put_back_to_its_own_pull_request_alone() {
    let mut app = asked(question(Vec::new(), None));
    send(&mut app, Action::Title("Mine (#1)".into()));
    send(&mut app, Action::Dismiss);
    let other = || Asked {
        pull_request: PullRequestKey { number: 2, ..key() },
        shown: None,
    };
    let second = || Question {
        pull_request: test_support::pull_request(2),
        ..question(Vec::new(), None)
    };
    drop(app.open_merge_question(other()));
    answer_with(&mut app, second());
    assert_eq!(dialog(&mut app).title, "Keep the cache warm (#1)");
    send(&mut app, Action::Title("The other (#2)".into()));
    send(&mut app, Action::Dismiss);

    ask_again(&mut app, question(Vec::new(), None));
    assert_eq!(dialog(&mut app).title, "Mine (#1)");
    drop(app.open_merge_question(other()));
    answer_with(&mut app, second());
    assert_eq!(dialog(&mut app).title, "The other (#2)");
}

/// What GitHub changed since shows as it is now, and the edit it takes the
/// place of is offered rather than lost or put over it.
#[test]
fn an_edited_message_never_hides_what_github_says_since() {
    let mut app = asked(saying("Warm (#1)", "One."));
    send(&mut app, Action::Title("Mine (#1)".into()));
    send(&mut app, Action::Dismiss);
    // The part that wasn't edited follows GitHub, and the edit stays.
    ask_again(&mut app, saying("Warm (#1)", "One.\nTwo."));
    let shown = dialog(&mut app);
    assert_eq!(shown.title, "Mine (#1)");
    assert_eq!(shown.body.text().trim_end(), "One.\nTwo.");
    assert!(shown.earlier.is_empty());
    send(&mut app, Action::Dismiss);

    ask_again(&mut app, saying("Hot (#1)", "One."));
    assert_eq!(dialog(&mut app).title, "Hot (#1)");
    assert_eq!(
        app.merge_pull_request_focus(),
        Some(close_focus_id()),
        "Enter doesn't merge past an edit that isn't in it"
    );
    // Typing here and leaving doesn't take the offer away.
    replace_body(&mut app, "New.");
    send(&mut app, Action::Dismiss);
    ask_again(&mut app, saying("Hot (#1)", "One."));
    assert_eq!(dialog(&mut app).body.text().trim_end(), "New.");
    send(&mut app, Action::UseEarlier);
    assert_eq!(dialog(&mut app).title, "Mine (#1)");
    assert_eq!(dialog(&mut app).body.text().trim_end(), "One.");
    // Nor does taking it lose what was typed instead.
    send(&mut app, Action::UseEarlier);
    assert_eq!(dialog(&mut app).title, "Hot (#1)");
    assert_eq!(dialog(&mut app).body.text().trim_end(), "New.");
}

/// What the open question says of its message to a screen reader as it comes
/// or changes.
fn announced(app: &Cagents) -> Vec<String> {
    let mut view = app.merge_pull_request_dialog().unwrap();
    crate::app::tests::accessible_nodes(
        &mut view,
        &crate::app::tests::headless_renderer(),
        iced::Size::new(1600.0, 1200.0),
    )
    .iter()
    .map(|node| node.node())
    .filter(|node| node.live() == Some(iced_accessibility::accesskit::Live::Polite))
    .filter_map(|node| node.value().or(node.label()).map(str::to_owned))
    .collect()
}

fn shows(app: &mut Cagents) -> (String, String) {
    let dialog = dialog(app);
    let body = dialog.body.text().trim_end().to_owned();
    (dialog.title.clone(), body)
}

fn message(title: &str, body: &str) -> (String, String) {
    (title.into(), body.into())
}

/// An edit that is put back is said to be, with the keyboard on the way out,
/// and GitHub's text and the edit can each be had again.
#[test]
fn an_edit_put_back_is_said_and_can_be_left_for_what_github_suggests() {
    use keyboard::key::Named;
    let mut app = asked(saying("Warm (#1)", "One."));
    send(&mut app, Action::Title("Mine (#1)".into()));
    assert!(announced(&app).is_empty(), "typing it is no news");
    send(&mut app, Action::Dismiss);
    ask_again(&mut app, saying("Warm (#1)", "One."));
    assert_eq!(announced(&app), ["Your earlier edit is back."]);
    assert_eq!(app.merge_pull_request_focus(), Some(close_focus_id()));

    let mut window = crate::app::tests::Keyboard::new(&mut app);
    window.focus(&use_suggested_focus_id());
    window.press(Named::Enter);
    assert_eq!(window.focused(), Some(title_focus_id()));
    assert_eq!(shows(window.app), message("Warm (#1)", "One."));
    assert_eq!(announced(window.app), ["Your edit is kept."]);

    dialog(window.app).put = None;
    window.focus(&use_edit_focus_id());
    window.press(Named::Enter);
    assert_eq!(window.focused(), Some(title_focus_id()));
    assert_eq!(shows(window.app), message("Mine (#1)", "One."));
    assert_eq!(announced(window.app), ["Your earlier edit is back."]);

    // GitHub's text, once chosen, is what comes back, with the edit beside it.
    send(&mut app, Action::UseSuggested);
    send(&mut app, Action::Dismiss);
    ask_again(&mut app, saying("Warm (#1)", "One."));
    assert_eq!(shows(&mut app), message("Warm (#1)", "One."));
    assert_eq!(announced(&app), ["Your edit is kept."]);
}

/// A second Enter or click on a button that put something into the message
/// does nothing with the one that came to its place.
#[test]
fn a_second_press_puts_nothing_else_into_the_message() {
    use keyboard::key::Named;
    let mut app = asked(saying("Warm (#1)", "One."));
    send(&mut app, Action::Title("Mine (#1)".into()));
    send(&mut app, Action::Dismiss);
    ask_again(&mut app, saying("Hot (#1)", "One."));
    let mut window = crate::app::tests::Keyboard::new(&mut app);
    window.focus(&use_edit_focus_id());
    for _ in 0..2 {
        window.press(Named::Enter);
        assert_eq!(window.focused(), Some(title_focus_id()));
        assert_eq!(shows(window.app), message("Mine (#1)", "One."));
    }
    for other in [put_back_focus_id(), use_suggested_focus_id()] {
        // However long the frames before it took.
        let put = &mut dialog(window.app).put;
        assert!(put.is_some());
        *put = Some(Instant::now() + Duration::from_secs(60));
        window.click(&other);
        assert_eq!(shows(window.app), message("Mine (#1)", "One."));
    }
    assert_eq!(dialog(window.app).left_out.len(), 1);

    // Pressed for itself, it does what it says.
    dialog(window.app).put = None;
    window.click(&put_back_focus_id());
    assert!(dialog(window.app).left_out.is_empty());
    assert_eq!(window.focused(), Some(title_focus_id()));
}

/// Every edit stays to be had, and what is offered is said to be what it is.
#[test]
fn a_second_edit_does_not_take_the_first_one_away() {
    const CHANGED: &str = "GitHub now suggests another message than the one you edited.";
    const BACK: &str = "Your earlier edit is back. Another one is kept.";
    let mut app = asked(saying("Warm (#1)", "One."));
    send(&mut app, Action::Title("First (#1)".into()));
    send(&mut app, Action::Dismiss);
    ask_again(&mut app, saying("Hot (#1)", "One."));
    assert_eq!(announced(&app), [CHANGED]);
    send(&mut app, Action::Title("Second (#1)".into()));
    assert_eq!(
        announced(&app),
        ["Your latest edit is shown. An earlier one is kept."],
        "what is shown is the person's, not GitHub's"
    );
    send(&mut app, Action::UseEarlier);
    assert_eq!(dialog(&mut app).title, "First (#1)");
    assert_eq!(announced(&app), [BACK]);
    send(&mut app, Action::UseEarlier);
    assert_eq!(dialog(&mut app).title, "Second (#1)");
    send(&mut app, Action::Dismiss);

    // GitHub changes the same part once more.
    ask_again(&mut app, saying("Cold (#1)", "One."));
    assert_eq!(dialog(&mut app).title, "Cold (#1)");
    assert_eq!(announced(&app), [CHANGED]);
    for title in ["Second (#1)", "First (#1)", "Second (#1)"] {
        send(&mut app, Action::UseEarlier);
        assert_eq!(dialog(&mut app).title, title);
    }
}

/// A shorter message brings the merge to where the button for it was, so a
/// double click on that button doesn't merge.
#[test]
fn a_press_meant_for_a_message_button_does_not_merge() {
    use keyboard::key::Named;
    let mut app = asked(saying("Warm (#1)", "One."));
    replace_body(&mut app, "Why.\n\nHow.\n\nWhat.");
    send(&mut app, Action::Dismiss);
    ask_again(&mut app, saying("Warm (#1)", "One."));
    let mut window = crate::app::tests::Keyboard::new(&mut app);
    for swap in [use_suggested_focus_id(), use_edit_focus_id()] {
        dialog(window.app).put = None;
        window.click(&swap);
        // However long the frames before it took.
        let put = &mut dialog(window.app).put;
        assert!(put.is_some());
        *put = Some(Instant::now() + Duration::from_secs(60));
        window.click(&confirm_focus_id());
        assert_eq!(dialog(window.app).doing, Doing::Waiting);
        window.focus(&confirm_focus_id());
        window.press(Named::Enter);
        assert_eq!(dialog(window.app).doing, Doing::Waiting);
    }
    // Pressed once that has passed, it merges. The request isn't sent.
    dialog(&mut app).put = Instant::now().checked_sub(SEEN);
    drop(app.update_merge_pull_request(Action::Confirm));
    assert_eq!(dialog(&mut app).doing, Doing::Merging);
}

/// A part the person never edited is GitHub's in every edit kept, not only in
/// the latest.
#[test]
fn a_part_never_edited_follows_github_in_every_edit() {
    let mut app = asked(saying("Warm (#1)", "One."));
    send(&mut app, Action::Title("First (#1)".into()));
    send(&mut app, Action::Dismiss);
    ask_again(&mut app, saying("Hot (#1)", "One."));
    send(&mut app, Action::Title("Second (#1)".into()));
    send(&mut app, Action::Dismiss);

    ask_again(&mut app, saying("Hot (#1)", "One.\nTwo."));
    assert_eq!(shows(&mut app), message("Second (#1)", "One.\nTwo."));
    send(&mut app, Action::UseEarlier);
    assert_eq!(shows(&mut app), message("First (#1)", "One.\nTwo."));

    // Also where GitHub changes it while the question is open.
    answer_with(&mut app, saying("Hot (#1)", "Three."));
    for title in ["Second (#1)", "First (#1)"] {
        send(&mut app, Action::UseEarlier);
        assert_eq!(shows(&mut app), message(title, "Three."));
    }
}

/// One that can't merge yet still has both texts to choose from.
#[test]
fn a_held_merge_keeps_offering_an_edit_that_does_not_show() {
    let held = || Question {
        standing: question(Vec::new(), Some(Held::Conflicts)).standing,
        ..saying("Warm (#1)", "One.")
    };
    let mut app = asked(held());
    send(&mut app, Action::Title("Mine (#1)".into()));
    send(&mut app, Action::Dismiss);
    ask_again(&mut app, held());
    let mut window = crate::app::tests::Keyboard::new(&mut app);
    window.click(&use_suggested_focus_id());
    assert_eq!(shows(window.app), message("Warm (#1)", "One."));
    dialog(window.app).put = None;
    window.click(&use_edit_focus_id());
    assert_eq!(shows(window.app), message("Mine (#1)", "One."));
}

/// Where GitHub changed one of two parts the person edited, the message is
/// said to be theirs only in part.
#[test]
fn an_edit_shown_in_part_is_said_to_be() {
    let mut app = asked(saying("Warm (#1)", "One."));
    send(&mut app, Action::Title("Mine (#1)".into()));
    replace_body(&mut app, "Why.");
    send(&mut app, Action::Dismiss);
    ask_again(&mut app, saying("Warm (#1)", "Two."));
    assert_eq!(shows(&mut app), message("Mine (#1)", "Two."));
    assert_eq!(
        announced(&app),
        ["Part of your edit is shown. GitHub has changed the rest."]
    );
    send(&mut app, Action::UseEarlier);
    assert_eq!(shows(&mut app), message("Mine (#1)", "Why."));
}

/// An edit goes once any reader sees its pull request merged. A closed one
/// may be opened again, and keeps it.
#[test]
fn an_edited_message_goes_when_its_pull_request_is_seen_merged_elsewhere() {
    let mut app = asked(question(Vec::new(), None));
    send(&mut app, Action::Title("Mine (#1)".into()));
    send(&mut app, Action::Dismiss);
    app.save_snapshot();
    assert!(!app.durable.unsent_text.merges.is_empty());
    for (at, number, state, kept) in [
        (1, 1, "OPEN", true),
        (2, 1, "CLOSED", true),
        (3, 2, "MERGED", true),
        (4, 1, "MERGED", false),
    ] {
        let mut found = test_support::pull_request(number);
        found.state = RemoteValue(state.into());
        let read = Some(crate::work::Read::new("me", at));
        app.observe_pull_requests(|seen| seen.take_listed([(&found, read)]));
        assert_eq!(
            !app.unsent_text().merges.is_empty(),
            kept,
            "{number} {state}"
        );
        assert_eq!(
            !app.durable.unsent_text.merges.is_empty(),
            kept,
            "{number} {state}, after a restart"
        );
    }
}

/// An older merge message kept aside in `window.unsent.aside` is offered as an
/// earlier edit without replacing the newer save.
#[test]
fn aside_merge_edit_is_offered_as_earlier_edit_without_clobbering_newer_edit() {
    let suggested = MergeMessage {
        title: "Warm (#1)".into(),
        body: "One.".into(),
    };
    let mut app = crate::app::tests::context_inspector_test_app(true);
    app.merge_pull_request
        .restore_unsent_messages(vec![crate::model::UnsentMerge {
            pull_request: key(),
            suggested: suggested.clone(),
            message: MergeMessage {
                title: "Newer (#1)".into(),
                body: "One.".into(),
            },
            earlier: Vec::new(),
        }]);
    app.merge_pull_request
        .restore_aside_messages(vec![crate::model::UnsentMerge {
            pull_request: key(),
            suggested: suggested.clone(),
            message: MergeMessage {
                title: "Older aside (#1)".into(),
                body: "One.".into(),
            },
            earlier: Vec::new(),
        }]);
    // Without touching the dialog, unsent_messages still reports only the newer save.
    assert_eq!(app.merge_pull_request.unsent_messages().len(), 1);
    assert_eq!(
        app.merge_pull_request.unsent_messages()[0].message.title,
        "Newer (#1)"
    );

    drop(app.open_merge_question(asking()));
    answer_with(&mut app, saying("Warm (#1)", "One."));
    assert_eq!(shows(&mut app), message("Newer (#1)", "One."));
    assert_eq!(
        announced(&app),
        ["Your earlier edit is back. Another one is kept."]
    );

    send(&mut app, Action::UseEarlier);
    assert_eq!(shows(&mut app), message("Older aside (#1)", "One."));
    send(&mut app, Action::UseEarlier);
    assert_eq!(shows(&mut app), message("Newer (#1)", "One."));
}

/// The description's editor stands in the question's dialog, as the one a pull
/// request is written in does.
#[test]
fn the_commit_description_fades_into_the_dialog() {
    use crate::ui_controls::accessibility_probe::assert_editors_fade_into_their_surface;

    let mut app = crate::app::tests::context_inspector_test_app(true);
    drop(app.open_merge_question(asking()));
    answer_with(&mut app, saying("A title", &"a line\n".repeat(60)));
    let faded = assert_editors_fade_into_their_surface(
        || app.merge_pull_request_dialog().unwrap(),
        iced::Size::new(1000, 900),
    );
    assert_eq!(faded, ["Commit description"]);
}
