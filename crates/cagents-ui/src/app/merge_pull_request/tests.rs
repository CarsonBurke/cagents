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

fn confirmed(app: &Cagents) -> Option<Confirmed> {
    let dialog = app.merge_pull_request.dialog.as_ref()?;
    let local = app.local_merge_warnings_for_dialog();
    dialog.confirmed(&local)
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
    let app = asked(new("c"));
    assert!(confirmed(&app).is_none());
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
    assert!(confirmed(&app).is_none());
    // Ticked for one commit, it isn't for the next.
    send(&mut app, Action::Anyway(true));
    assert!(confirmed(&app).is_some());
    answer_with(&mut app, new("e"));
    assert!(confirmed(&app).is_none());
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
    assert!(confirmed(&app).is_none());
    let shown = dialog(&mut app);
    assert_eq!(shown.failure.as_deref(), Some("The answer was lost."));
    assert_eq!(shown.title, "Mine");
    assert!(shown.may_ask_again());
    assert_eq!(shown.heading(), "#1 can't be merged now");
    send(&mut app, Action::Confirm);
    assert_eq!(dialog(&mut app).doing, Doing::Unanswered);
    assert!(!confirms(&typed(&app, confirm_focus_id(), enter(false))));

    send(&mut app, Action::AskAgain);
    answer_with(&mut app, question(Vec::new(), None));
    assert_eq!(confirmed(&app).unwrap().head, "a".repeat(40));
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
        assert!(confirmed(&app).is_none());
        let dialog = dialog(&mut app);
        assert_eq!(dialog.heading(), "#1 can't be merged now");
        assert!(dialog.may_ask_again());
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
    assert!(confirmed(&app).is_none());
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
    assert!(confirmed(&app).is_some());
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
    assert!(confirmed(&app).is_none());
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
    assert!(confirmed(&app).is_none());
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
    let confirmed_merge = confirmed(&app).unwrap();
    assert_eq!(confirmed_merge.pull_request, key());
    assert_eq!(confirmed_merge.head, "a".repeat(40));
    assert_eq!(confirmed_merge.base, "main");
    assert_eq!(confirmed_merge.method, MergeMethod::Squash);
    let message = confirmed_merge.message.unwrap();
    assert_eq!(message.title, "Warm cache (#1)");
    assert_eq!(message.body, "Reads it once.");
    assert!(confirmed_merge.despite.is_empty());

    // Without a title there is no commit to make.
    send(&mut app, Action::Title("  ".into()));
    assert!(confirmed(&app).is_none());
}

#[test]
fn lines_left_out_come_back_only_when_asked_for() {
    let mut app = asked(question(Vec::new(), None));
    assert!(!dialog(&mut app).body.text().contains("Claude"));
    send(&mut app, Action::PutBack);
    assert!(dialog(&mut app).left_out.is_empty());
    assert_eq!(
        confirmed(&app).unwrap().message.unwrap().body,
        "Reads it once.\n\nCo-authored-by: Claude <noreply@example.com>"
    );
}

#[test]
fn what_stands_against_it_needs_a_choice_of_its_own() {
    let mut app = asked(question(vec![objection("PRR_1")], None));
    assert!(confirmed(&app).is_none());
    send(&mut app, Action::Confirm);
    assert_eq!(dialog(&mut app).doing, Doing::Waiting, "nothing is sent");

    send(&mut app, Action::Anyway(true));
    let confirmed_merge = confirmed(&app).unwrap();
    assert_eq!(confirmed_merge.despite, [objection("PRR_1")]);

    // Read again with nothing new against it, the choice stands; with a
    // second "no", it has to be made again.
    answer_with(&mut app, question(vec![objection("PRR_1")], None));
    assert!(confirmed(&app).is_some());
    answer_with(
        &mut app,
        question(vec![objection("PRR_1"), objection("PRR_2")], None),
    );
    assert!(confirmed(&app).is_none());
}

#[test]
fn one_held_back_has_nothing_to_confirm() {
    let mut app = asked(question(Vec::new(), Some(Held::Conflicts)));
    send(&mut app, Action::Anyway(true));
    assert!(confirmed(&app).is_none());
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
    assert!(confirmed(&app).is_none(), "merging anyway is asked again");
    let dialog = dialog(&mut app);
    assert_eq!(dialog.failure.as_deref(), Some("It has new commits."));
    assert_eq!(dialog.title, "Mine");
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
    assert!(confirmed(&app).is_none());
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

fn push_board_item(app: &mut Cagents, revision: u64, item: crate::work::Item) {
    let board = crate::work::Board {
        generated_at_unix_ms: 1_000,
        stale_after_days: 7,
        projects: vec![crate::work::Project {
            repository: item.project.clone(),
            name: item.project_name.clone(),
            root: item.worktree.as_ref().map(|wt| wt.path.clone()),
            base: Some("origin/main".into()),
            scanned_at_unix_ms: Some(1_000),
            scan_error: None,
            forge: crate::work::Forge::NotGitHub,
        }],
        items: vec![item],
        linear_unavailable: None,
    };
    let generation = app.work_ui.watch_generation();
    drop(app.update_work_ui(crate::work_ui::Action::Watched(
        generation,
        crate::work_ui::Watch::Board {
            version: crate::work_ui::BoardVersion {
                daemon: Arc::new(crate::model::DaemonRun::from(HostSessionProof {
                    host_session_id: crate::model::HostSessionId::new("host"),
                    boot_id: crate::model::BootId::new("boot"),
                    host_incarnation: crate::model::HostIncarnation::new("one"),
                })),
                revision,
            },
            board: Arc::new(board),
            first: revision == 1,
        },
    )));
}

fn board_item_for_pr1() -> crate::work::Item {
    crate::work::Item {
        project: "/repo/.git".into(),
        project_name: "r".into(),
        key: crate::work::ItemKey::Branch("feature".into()),
        branch: Some("feature".into()),
        worktree: Some(crate::work::Worktree {
            path: "/repo/wt-feature".into(),
            primary: false,
            locked: false,
            created_at_unix_ms: Some(500),
        }),
        head: Some(crate::work::Head {
            oid: "a".repeat(40),
            committed_at_unix_ms: Some(500),
        }),
        comparison: None,
        dirty: None,
        pull_request: Some(crate::work::PullRequest {
            number: 1,
            title: "Change 1".into(),
            url: "https://github.com/o/r/pull/1".into(),
            state: crate::work::PullRequestState::Open,
            draft: false,
            head_oid: "a".repeat(40),
            contains_local_head: true,
            checks: None,
            review: None,
            updated_at: "2026-01-01T00:00:00Z".into(),
            read: None,
            size: None,
            created_at: None,
            mergeable: Some(true),
        }),
        linear: None,
        sessions: Vec::new(),
        last_activity: None,
        error: None,
        column: crate::work::Column::InReview,
        derived: crate::work::Column::InReview,
        pinned: false,
        head_comparison: None,
        subject: None,
        summary: None,
        size: None,
    }
}

fn add_sidebar_worktree(
    app: &mut Cagents,
    repo_owner: &str,
    repo_name: &str,
    branch: &str,
    path: &str,
) {
    let project_id = ProjectId::new();
    let repo_key = crate::github::GitHubRepoKey::new("github.com", None, repo_owner, repo_name)
        .expect("valid repo key");
    let mut worktree = crate::sidebar::SidebarWorktree::from_durable(
        crate::model::WorktreeId::new(),
        path.into(),
        Some(branch.into()),
    );
    worktree.head_repository = Some(repo_key.clone());
    app.sidebar_model.projects.push(SidebarProject::new(
        project_id,
        RepositoryId::new(),
        repo_name.into(),
        format!("/{repo_name}/.git").into(),
        vec![worktree],
        Vec::new(),
    ));
    app.repository_load.github_availability.insert(
        project_id,
        GitHubAvailability::Ready {
            repository_key: repo_key,
            pull_requests: Vec::new(),
            read: None,
        },
    );
}

fn dialog_texts(app: &Cagents) -> Vec<String> {
    crate::app::chat_ui::tests::texts(
        app.merge_pull_request_dialog().unwrap(),
        iced::Size::new(1200.0, 800.0),
    )
}

/// Semantic tones distinguish failures/objections (error red), running checks
/// (calm muted), and genuine cautions including local work (warning yellow).
#[test]
fn against_lines_assigns_semantic_tones() {
    let lines = against_lines(
        &[
            Against::NewCommits("b".repeat(40)),
            objection("PRR_1"),
            Against::FailedCheck("ci".into()),
            Against::RunningCheck("lint".into()),
            Against::Checks,
            Against::ChecksMayStart,
            Against::UnlistedChecks(2),
        ],
        &[
            LocalWarning::AgentWorking,
            LocalWarning::StewardActive,
            LocalWarning::UnpushedCommits(Some(1)),
            LocalWarning::UnpushedCommits(Some(3)),
            LocalWarning::UnpushedCommits(None),
            LocalWarning::UncommittedChanges,
        ],
    );
    assert_eq!(
        lines
            .iter()
            .map(|line| (line.text.as_str(), line.tone))
            .collect::<Vec<_>>(),
        [
            (
                "It has new commits, which weren't there when you opened it",
                NoticeTone::Warning,
            ),
            (
                "ann asked for changes at bbbbbbbbbbbb (2 commits since)",
                NoticeTone::Error,
            ),
            ("1 check didn't pass: ci", NoticeTone::Error),
            ("1 check is still running: lint", NoticeTone::Muted),
            ("Not every check has passed", NoticeTone::Warning),
            (
                "It changed a few minutes ago, so checks may still start",
                NoticeTone::Warning,
            ),
            (
                "2 checks weren't read, and may have failed",
                NoticeTone::Warning,
            ),
            (
                "An agent is still working on this branch",
                NoticeTone::Warning,
            ),
            (
                "A steward run is active on this branch",
                NoticeTone::Warning,
            ),
            ("1 local commit isn't pushed", NoticeTone::Warning),
            ("3 local commits aren't pushed", NoticeTone::Warning),
            ("Local commits aren't pushed", NoticeTone::Warning),
            ("Uncommitted changes in this worktree", NoticeTone::Warning),
        ]
    );
}

/// An agent still mid-turn on the PR's branch keeps initial focus on Cancel
/// and requires ticking "Merge anyway" even when GitHub reports clean.
#[test]
fn working_agent_on_branch_blocks_autofocus_and_requires_merge_anyway() {
    let mut app = crate::app::tests::context_inspector_test_app(true);
    let mut item = board_item_for_pr1();
    item.sessions.push(crate::work::Session {
        id: crate::model::TerminalId::new(),
        provider: Some(crate::agent::Provider::Claude),
        title: Some("Fix".into()),
        state: crate::agent::ActivityState::Working,
        background: None,
        standing: None,
    });
    push_board_item(&mut app, 1, item);

    drop(app.open_merge_question(asking()));
    let arrives = answer_now(&mut app, question(Vec::new(), None));
    assert_eq!(
        crate::app::tests::focused_element(app.merge_pull_request_dialog().unwrap(), arrives),
        None,
        "must not move focus to Confirm while an agent is working"
    );
    assert_eq!(app.merge_pull_request_focus(), Some(close_focus_id()));
    assert!(confirmed(&app).is_none());
    let texts = dialog_texts(&app);
    assert!(
        texts
            .iter()
            .any(|text| text == "An agent is still working on this branch"),
        "{texts:?}"
    );
    assert!(texts.iter().any(|text| text == "Merge anyway"), "{texts:?}");
    assert!(!confirms(&typed(&app, confirm_focus_id(), enter(false))));

    send(&mut app, Action::Anyway(true));
    assert_eq!(app.merge_pull_request_focus(), Some(close_focus_id()));
    assert!(confirmed(&app).is_some());
    assert!(confirms(&typed(&app, confirm_focus_id(), enter(false))));
}

/// Idle or finished agents (including one that left a dev server running or
/// scheduled a future turn) and plain shells do not trigger the working guard.
#[test]
fn idle_finished_or_non_agent_sessions_do_not_warn() {
    for (provider, state, standing) in [
        (
            Some(crate::agent::Provider::Claude),
            crate::agent::ActivityState::Idle,
            None,
        ),
        (
            Some(crate::agent::Provider::Claude),
            crate::agent::ActivityState::LeftRunning,
            Some(crate::agent::standing::Standing::Background),
        ),
        (
            Some(crate::agent::Provider::Claude),
            crate::agent::ActivityState::Scheduled,
            None,
        ),
        (
            Some(crate::agent::Provider::Claude),
            crate::agent::ActivityState::Working,
            Some(crate::agent::standing::Standing::Idle),
        ),
        (None, crate::agent::ActivityState::Working, None),
    ] {
        let mut app = crate::app::tests::context_inspector_test_app(true);
        let mut item = board_item_for_pr1();
        item.sessions.push(crate::work::Session {
            id: crate::model::TerminalId::new(),
            provider,
            title: None,
            state,
            background: None,
            standing,
        });
        push_board_item(&mut app, 1, item);
        drop(app.open_merge_question(asking()));
        drop(answer_now(&mut app, question(Vec::new(), None)));
        assert_eq!(
            app.merge_pull_request_focus(),
            Some(confirm_focus_id()),
            "({provider:?}, {state:?}, {standing:?}) should not block clean merge"
        );
        assert!(confirmed(&app).is_some());
    }
}

/// An open chat/agent card in the PR's worktree whose live activity is
/// unfinished triggers the working-agent guard even without a board snapshot.
#[test]
fn live_working_card_in_pr_worktree_guards_merge() {
    let mut app = crate::app::tests::context_inspector_test_app(true);
    add_sidebar_worktree(&mut app, "o", "r", "feature", "/r/wt-feature");
    let mut card = crate::app::tests::terminal_card_state();
    let CardKind::Terminal(session) = &mut card.kind else {
        unreachable!()
    };
    session.launch.working_directory = "/r/wt-feature/sub".into();
    let card_id = card.id;
    Arc::make_mut(&mut app.durable).cards.push(card);
    app.sidebar_state.set_card_activity(
        card_id,
        crate::agent::Activity::new(
            crate::agent::Provider::Claude,
            crate::agent::ActivityState::Approval,
        ),
    );

    drop(app.open_merge_question(asking()));
    drop(answer_now(&mut app, question(Vec::new(), None)));
    assert_eq!(app.merge_pull_request_focus(), Some(close_focus_id()));
    assert!(confirmed(&app).is_none());
    assert!(
        dialog_texts(&app)
            .iter()
            .any(|text| text == "An agent is still working on this branch")
    );
}

/// An active steward run on this PR or branch guards merging, while queued or
/// finished steward entries do not.
#[test]
fn active_steward_run_guards_merge_while_done_or_queued_does_not() {
    use crate::candidates::{
        items::ItemRef,
        steward::{Entry, Mode, Queue, State as StewardState},
    };
    let make_entry = |state, firing| Entry {
        id: uuid::Uuid::new_v4(),
        item: ItemRef::of_pull_request("https://github.com/o/r/pull/1".into(), "feature"),
        mode: Mode::Soft,
        state,
        queued_at_unix_ms: 100,
        queued_by: None,
        finished_at_unix_ms: None,
        automation: None,
        firing,
        agent: None,
        note: None,
    };

    for (entry, expects_guard) in [
        (make_entry(StewardState::Running, None), true),
        (
            make_entry(StewardState::NeedsMe, Some(uuid::Uuid::new_v4())),
            true,
        ),
        (make_entry(StewardState::Queued, None), false),
        (make_entry(StewardState::Done, None), false),
    ] {
        let mut app = crate::app::tests::context_inspector_test_app(true);
        app.steward.queue = Some(Arc::new(Queue {
            entries: vec![entry],
        }));
        drop(app.open_merge_question(asking()));
        drop(answer_now(&mut app, question(Vec::new(), None)));
        if expects_guard {
            assert_eq!(app.merge_pull_request_focus(), Some(close_focus_id()));
            assert!(confirmed(&app).is_none());
            assert!(
                dialog_texts(&app)
                    .iter()
                    .any(|text| text == "A steward run is active on this branch")
            );
        } else {
            assert_eq!(app.merge_pull_request_focus(), Some(confirm_focus_id()));
            assert!(confirmed(&app).is_some());
        }
    }
}

/// Unpushed local commits (with count from sidebar worktree or fallback from
/// Work board head comparison) and uncommitted edits guard merging, without
/// false positives from unrelated repos, forks, or upstream-only ahead counts
/// when the board confirms the PR already has the local head.
#[test]
fn unpushed_commits_and_uncommitted_edits_guard_merge() {
    // Sidebar worktree ahead count + uncommitted edits.
    let mut app = crate::app::tests::context_inspector_test_app(true);
    add_sidebar_worktree(&mut app, "o", "r", "feature", "/r/wt-feature");
    {
        let wt = &mut app.sidebar_model.projects[0].worktrees[0];
        wt.ahead = Some(2);
        wt.upstream = Some("origin/feature".into());
        wt.dirty = Some(crate::repository::DirtyState {
            unstaged: 1,
            ..Default::default()
        });
    }
    drop(app.open_merge_question(asking()));
    drop(answer_now(&mut app, question(Vec::new(), None)));
    assert_eq!(app.merge_pull_request_focus(), Some(close_focus_id()));
    assert!(confirmed(&app).is_none());
    let texts = dialog_texts(&app);
    assert!(
        texts
            .iter()
            .any(|text| text == "2 local commits aren't pushed"),
        "{texts:?}"
    );
    assert!(
        texts
            .iter()
            .any(|text| text == "Uncommitted changes in this worktree"),
        "{texts:?}"
    );

    // If a new local warning appears after "Merge anyway" was ticked, the
    // confirmation gate resets until the person ticks it again.
    send(&mut app, Action::Anyway(true));
    assert!(confirmed(&app).is_some());
    app.sidebar_model.projects[0].worktrees[0].ahead = Some(3);
    assert!(confirmed(&app).is_none());
    send(&mut app, Action::Anyway(true));
    assert!(confirmed(&app).is_some());

    // Board head_comparison unpushed=false suppresses a stale upstream ahead
    // count.
    let mut synced = board_item_for_pr1();
    synced.worktree.as_mut().unwrap().path = "/r/wt-feature".into();
    synced.head_comparison = Some(crate::work::HeadComparison {
        unpushed: Some(false),
        unpulled: Some(false),
    });
    app.sidebar_model.projects[0].worktrees[0].dirty = None;
    push_board_item(&mut app, 1, synced);
    drop(app.open_merge_question(asking()));
    drop(answer_now(&mut app, question(Vec::new(), None)));
    assert_eq!(app.merge_pull_request_focus(), Some(confirm_focus_id()));
    assert!(confirmed(&app).is_some());

    // Board-only unpushed & dirty worktree without any sidebar project.
    let mut app = crate::app::tests::context_inspector_test_app(true);
    let mut item = board_item_for_pr1();
    item.head.as_mut().unwrap().oid = "b".repeat(40);
    item.head_comparison = Some(crate::work::HeadComparison {
        unpushed: Some(true),
        unpulled: Some(false),
    });
    item.dirty = Some(crate::work::Dirty {
        paths: 1,
        conflicted: 0,
        newest_modified_at_unix_ms: None,
    });
    push_board_item(&mut app, 1, item);
    drop(app.open_merge_question(asking()));
    drop(answer_now(&mut app, question(Vec::new(), None)));
    assert_eq!(app.merge_pull_request_focus(), Some(close_focus_id()));
    assert!(confirmed(&app).is_none());
    let texts = dialog_texts(&app);
    assert!(
        texts
            .iter()
            .any(|text| text == "Local commits aren't pushed"),
        "{texts:?}"
    );
    assert!(
        texts
            .iter()
            .any(|text| text == "Uncommitted changes in this worktree"),
        "{texts:?}"
    );

    // Unrelated repository with the same branch name must not trigger warnings.
    let mut app = crate::app::tests::context_inspector_test_app(true);
    add_sidebar_worktree(&mut app, "other", "repo", "feature", "/repo/wt-feature");
    {
        let wt = &mut app.sidebar_model.projects[0].worktrees[0];
        wt.ahead = Some(5);
        wt.upstream = Some("origin/feature".into());
        wt.dirty = Some(crate::repository::DirtyState {
            staged: 2,
            ..Default::default()
        });
    }
    drop(app.open_merge_question(asking()));
    drop(answer_now(&mut app, question(Vec::new(), None)));
    assert_eq!(app.merge_pull_request_focus(), Some(confirm_focus_id()));
    assert!(confirmed(&app).is_some());
}

/// A branch made from `origin/main` may track it. How many commits it is ahead
/// of that is the pull request's own size, so it says nothing about a push,
/// also where the Work board has no row to tell.
#[test]
fn commits_ahead_of_another_branch_are_not_called_unpushed() {
    let mut app = crate::app::tests::context_inspector_test_app(true);
    add_sidebar_worktree(&mut app, "o", "r", "feature", "/r/wt-feature");
    for upstream in ["origin/main", "origin/my-feature"] {
        let wt = &mut app.sidebar_model.projects[0].worktrees[0];
        wt.ahead = Some(2);
        wt.upstream = Some(upstream.into());
        drop(app.open_merge_question(asking()));
        drop(answer_now(&mut app, question(Vec::new(), None)));
        assert_eq!(
            app.merge_pull_request_focus(),
            Some(confirm_focus_id()),
            "{upstream}"
        );
        assert!(confirmed(&app).is_some(), "{upstream}");
    }
}

/// An active agent inside a nested worktree (e.g. `/r/.worktrees/other-task`)
/// must not trigger a working-agent warning when merging a PR whose branch is
/// checked out in the primary checkout `/r`.
#[test]
fn nested_worktree_activity_does_not_false_match_primary_checkout_pr() {
    let mut app = crate::app::tests::context_inspector_test_app(true);
    add_sidebar_worktree(&mut app, "o", "r", "feature", "/r");
    let nested = crate::sidebar::SidebarWorktree::from_durable(
        crate::model::WorktreeId::new(),
        "/r/.worktrees/other-task".into(),
        Some("other-task".into()),
    );
    app.sidebar_model.projects[0].worktrees.push(nested);

    let mut card = crate::app::tests::terminal_card_state();
    let CardKind::Terminal(session) = &mut card.kind else {
        unreachable!()
    };
    session.launch.working_directory = "/r/.worktrees/other-task/src".into();
    let card_id = card.id;
    Arc::make_mut(&mut app.durable).cards.push(card);
    app.sidebar_state.set_card_activity(
        card_id,
        crate::agent::Activity::new(
            crate::agent::Provider::Claude,
            crate::agent::ActivityState::Working,
        ),
    );

    drop(app.open_merge_question(asking()));
    drop(answer_now(&mut app, question(Vec::new(), None)));
    assert_eq!(app.merge_pull_request_focus(), Some(confirm_focus_id()));
    assert!(confirmed(&app).is_some());
    assert!(
        !dialog_texts(&app)
            .iter()
            .any(|text| text == "An agent is still working on this branch")
    );

    // By contrast, an agent in a plain subdirectory of `/r` still guards `/r`.
    let mut sub_card = crate::app::tests::terminal_card_state();
    let CardKind::Terminal(sub_session) = &mut sub_card.kind else {
        unreachable!()
    };
    sub_session.launch.working_directory = "/r/crates/app".into();
    let sub_id = sub_card.id;
    Arc::make_mut(&mut app.durable).cards.push(sub_card);
    app.sidebar_state.set_card_activity(
        sub_id,
        crate::agent::Activity::new(
            crate::agent::Provider::Claude,
            crate::agent::ActivityState::Working,
        ),
    );
    assert_eq!(app.merge_pull_request_focus(), Some(close_focus_id()));
    assert!(confirmed(&app).is_none());
}

/// When `head_repository` is absent and `head_ref_name == base_ref_name`, the
/// PR is necessarily from a fork and must not match the maintainer's local
/// default branch or branch-only steward runs.
#[test]
fn fork_pr_with_missing_head_repository_and_same_branch_name_does_not_match_local_main() {
    use crate::candidates::{
        items::ItemRef,
        steward::{Entry, Mode, Queue, State as StewardState},
    };
    let mut app = crate::app::tests::context_inspector_test_app(true);
    add_sidebar_worktree(&mut app, "o", "r", "main", "/r");
    {
        let wt = &mut app.sidebar_model.projects[0].worktrees[0];
        wt.ahead = Some(4);
        wt.upstream = Some("origin/main".into());
        wt.dirty = Some(crate::repository::DirtyState {
            unstaged: 2,
            ..Default::default()
        });
    }
    app.steward.queue = Some(Arc::new(Queue {
        entries: vec![Entry {
            id: uuid::Uuid::new_v4(),
            item: ItemRef {
                project: "/r/.git".into(),
                key: crate::work::ItemKey::Branch("main".into()),
                pull_request: None,
            },
            mode: Mode::Soft,
            state: StewardState::Running,
            queued_at_unix_ms: 100,
            queued_by: None,
            finished_at_unix_ms: None,
            automation: None,
            firing: None,
            agent: None,
            note: None,
        }],
    }));

    let mut fork_question = question(Vec::new(), None);
    fork_question.pull_request.head_ref_name = "main".into();
    fork_question.pull_request.base_ref_name = "main".into();
    fork_question.pull_request.head_repository = None;
    fork_question.pull_request.head_repository_owner = None;

    drop(app.open_merge_question(asking()));
    drop(answer_now(&mut app, fork_question));
    assert_eq!(app.merge_pull_request_focus(), Some(confirm_focus_id()));
    assert!(confirmed(&app).is_some());
}

/// Immediately after pushing, GitHub's fresh `Question` already has the local
/// head OID even if the Work board's cached `head_comparison` still says
/// `unpushed: Some(true)` — do not show a stale unpushed-commits warning.
#[test]
fn matching_fresh_pr_head_oid_suppresses_stale_board_unpushed_warning() {
    let mut app = crate::app::tests::context_inspector_test_app(true);
    add_sidebar_worktree(&mut app, "o", "r", "feature", "/r/wt-feature");
    {
        let wt = &mut app.sidebar_model.projects[0].worktrees[0];
        wt.ahead = Some(2);
        wt.upstream = Some("origin/feature".into());
    }

    let mut item = board_item_for_pr1();
    item.worktree.as_mut().unwrap().path = "/r/wt-feature".into();
    item.head = Some(crate::work::Head {
        oid: "a".repeat(40),
        committed_at_unix_ms: Some(900),
    });
    item.head_comparison = Some(crate::work::HeadComparison {
        unpushed: Some(true),
        unpulled: Some(false),
    });
    item.pull_request.as_mut().unwrap().contains_local_head = false;
    push_board_item(&mut app, 1, item);

    // `question()` reports `pull_request.head_ref_oid == "aaaa..."`, matching `item.head.oid`.
    drop(app.open_merge_question(asking()));
    drop(answer_now(&mut app, question(Vec::new(), None)));
    assert_eq!(app.merge_pull_request_focus(), Some(confirm_focus_id()));
    assert!(confirmed(&app).is_some());
    assert!(
        !dialog_texts(&app)
            .iter()
            .any(|text| text.contains("isn't pushed") || text.contains("aren't pushed"))
    );
}
