use super::super::candidate_page::going_through_the_list;
use super::super::tests::ready_app_messages;
use super::*;
use cosmic::iced::widget::text_editor;

fn act(app: &mut Cagents, card: CardId, action: Action) -> Task<Message> {
    app.update(Message::PullRequestComments(Event::Page { card, action }))
}

fn typed(app: &mut Cagents, card: CardId, text: &str) {
    drop(act(
        app,
        card,
        Action::Edit(text_editor::Action::Edit(text_editor::Edit::Paste(
            Arc::new(text.to_owned()),
        ))),
    ));
}

/// What isn't the daemon's yet, as the window saves it.
fn saved(app: &Cagents) -> String {
    serde_json::to_string(&app.capture_window_view().comment_drafts).unwrap()
}

fn goes_to(task: Task<Message>, card: CardId) -> bool {
    ready_app_messages(task)
        .iter()
        .any(|message| matches!(message, Message::FocusCard(to) if *to == card))
}

/// Down in the field keeps the comment with the pull request it was written
/// on and goes on to the next, with the keyboard in its field.
#[test]
fn down_keeps_the_comment_and_goes_on_to_the_next() {
    let (mut app, list, page) = going_through_the_list();
    let first = app.commented(page).expect("it is a pull request");
    assert_eq!(app.card_keyboard_focus(page), field_id(page));
    typed(&mut app, page, "Looks right");

    let walked = act(&mut app, page, Action::Step(1));
    let next = app.commented(page).expect("so is the next");
    assert_ne!(next.key(), first.key());
    assert_eq!(app.list_page(), Some(page));
    assert!(!goes_to(walked, list), "the keyboard stays on the page");
    assert!(saved(&app).contains("Looks right"));

    // It is on the first still, and the next is empty.
    drop(act(&mut app, page, Action::Step(-1)));
    assert_eq!(
        app.commented(page).map(|about| about.key().clone()),
        Some(first.key().clone())
    );
    assert_eq!(app.comments.drafts().len(), 1);
}

/// Before the first row there is nothing to go to: the comment is still
/// being written.
#[test]
fn an_arrow_at_the_end_of_the_list_leaves_the_comment_in_the_field() {
    let (mut app, _, page) = going_through_the_list();
    let first = app.commented(page).unwrap();
    typed(&mut app, page, "Half");
    let before = saved(&app);
    drop(act(&mut app, page, Action::Step(-1)));
    assert_eq!(app.commented(page).as_ref(), Some(&first));
    assert_eq!(saved(&app), before);
}

/// Enter keeps it and stays on the pull request, and both it and Escape give
/// the keyboard back to the list.
#[test]
fn enter_and_escape_go_back_to_the_list() {
    let (mut app, list, page) = going_through_the_list();
    let shown = app.shown_candidate().cloned();
    typed(&mut app, page, "Fine");
    let kept = act(&mut app, page, Action::Keep);
    assert!(goes_to(kept, list));
    assert_eq!(app.shown_candidate(), shown.as_ref());
    let left = act(&mut app, page, Action::Leave);
    assert!(goes_to(left, list));
}

/// A comment that isn't finished waits where it was written, through other
/// pull requests and a restart.
#[test]
fn an_unfinished_comment_is_there_again_after_moving_away_and_a_restart() {
    let (mut app, _, page) = going_through_the_list();
    let first = app.commented(page).unwrap();
    typed(&mut app, page, "Not done");
    drop(app.update_candidates_ui(crate::candidates_ui::Action::Step(1)));
    assert_ne!(app.commented(page).as_ref(), Some(&first));

    let view: WindowView =
        serde_json::from_str(&serde_json::to_string(&app.capture_window_view()).unwrap()).unwrap();
    app.comments = State::restored(Some(&view));
    assert!(saved(&app).contains("Not done"));
    assert!(app.comments.pages.keep(&first), "it can still be kept");
}

/// A pull request pane the list doesn't turn has the field too, where the
/// arrows only move through the text.
#[test]
fn the_arrows_stay_in_the_field_of_another_pane() {
    let (mut app, card) = super::super::tests::pull_request_test_app(&[7, 8]);
    assert!(app.commented(card).is_none());
    drop(app.update(Message::PullRequestReview {
        card,
        action: pull_request_review::Action::OpenNumber(7),
    }));
    drop(app.update(Message::PullRequestReview {
        card,
        action: pull_request_review::Action::ShowDescription(7),
    }));
    assert!(app.shows_comments(card));
    assert_eq!(app.comment_focus(card), None);
    typed(&mut app, card, "Here");
    drop(act(&mut app, card, Action::Step(1)));
    assert!(app.commented(card).is_some());
    assert!(saved(&app).contains("Here"));
}

/// Only a failure on a page nobody sees needs a notice of its own.
#[test]
fn a_comment_that_wasnt_kept_says_so_where_it_can_be_seen() {
    let (mut app, _, page) = going_through_the_list();
    let first = app.commented(page).unwrap().key().clone();
    let failed = |page: &Key| {
        Message::PullRequestComments(Event::Answered {
            page: page.clone(),
            result: Err("no daemon".to_owned()),
        })
    };
    // The read that the page began with, and then the comment.
    typed(&mut app, page, "Kept?");
    drop(act(&mut app, page, Action::Keep));
    drop(app.update(failed(&first)));
    app.status = None;
    drop(app.update(failed(&first)));
    assert!(app.status.is_none(), "its page says so");

    drop(act(&mut app, page, Action::Again));
    drop(act(&mut app, page, Action::Step(1)));
    assert_ne!(app.commented(page).unwrap().key(), &first);
    drop(app.update(failed(&first)));
    assert!(app.status.is_some(), "its page is out of view");
}
