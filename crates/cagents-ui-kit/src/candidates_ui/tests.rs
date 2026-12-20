//! The candidates view's list and page, driven as the window drives them.

use std::sync::Arc;

use cosmic::iced::widget::text_editor;

use super::*;
use crate::{
    agent_execution::Lineage,
    candidates::{
        Author, Event, EventKind, Feedback, FeedbackDelivery, FeedbackDestination, FeedbackReceipt,
        TimelinePage,
    },
    model::TerminalId,
};

fn session(id: u128) -> TerminalId {
    TerminalId::from_uuid(uuid::Uuid::from_u128(id))
}

fn candidate(id: u128, title: &str, created_ms: u64) -> Candidate {
    Candidate {
        id: uuid::Uuid::from_u128(id),
        title: title.into(),
        description: String::new(),
        project: "/src/acme/.git".into(),
        worktree: format!("/src/acme-{id}").into(),
        branch: format!("topic-{id}"),
        base_branch: "refs/heads/main".into(),
        author: Some(Author {
            session: session(id),
            lineage: Lineage(session(id)),
            channel: None,
            transcript_item: Some("item-1".into()),
            identity: None,
        }),
        created_ms,
        updated_ms: created_ms,
        state: CandidateState::Open,
        channel: None,
        last_viewed_ms: Some(created_ms),
        worktree_gone: false,
        session_ended: false,
    }
}

/// A view that has read `candidates`.
fn listed(candidates: Vec<Candidate>) -> State {
    let mut state = State::default();
    let ticket = match state.update(Action::Refresh).as_slice() {
        [Effect::List(ticket, _)] => *ticket,
        effects => panic!("{effects:?}"),
    };
    state.update(Action::Listed(
        ticket,
        Ok(Some(Listed {
            candidates,
            sessions: Vec::new(),
            truncated: false,
            revision: None,
        })),
    ));
    state
}

fn titles(state: &State) -> Vec<&str> {
    state
        .shown()
        .map(|candidate| candidate.title.as_str())
        .collect()
}

#[test]
fn the_list_shows_open_candidates_newest_first_and_closed_ones_apart() {
    let mut dismissed = candidate(3, "Dismissed", 300);
    dismissed.state = CandidateState::Discarded;
    let mut promoted = candidate(4, "Promoted", 50);
    promoted.state = CandidateState::Promoted {
        pull_request: "https://github.com/acme/acme/pull/7".into(),
    };
    let mut state = listed(vec![
        candidate(1, "Older", 100),
        candidate(2, "Newer", 200),
        dismissed,
        promoted,
    ]);
    assert_eq!(titles(&state), ["Newer", "Older"]);
    state.update(Action::Sort(Sort::Oldest));
    assert_eq!(titles(&state), ["Older", "Newer"]);
    state.update(Action::Tab(Tab::Closed));
    // The order chosen holds across tabs.
    assert_eq!(titles(&state), ["Promoted", "Dismissed"]);
}

#[test]
fn a_read_overtaken_by_a_newer_one_is_dropped_and_none_is_doubled() {
    let mut state = State::default();
    let [Effect::List(first, _)] = state.update(Action::Refresh)[..] else {
        panic!("a read");
    };
    // The poll firing while the read is out asks for nothing more.
    assert!(state.update(Action::Refresh).is_empty());
    state.update(Action::Listed(
        crate::live_read::Ticket::outdated(),
        Ok(Some(Listed {
            candidates: vec![candidate(1, "Stale", 1)],
            sessions: Vec::new(),
            truncated: false,
            revision: None,
        })),
    ));
    assert!(state.shown().next().is_none());
    assert!(state.reading());
    state.update(Action::Listed(
        first,
        Ok(Some(Listed {
            candidates: vec![candidate(2, "Current", 2)],
            sessions: Vec::new(),
            truncated: false,
            revision: None,
        })),
    ));
    assert_eq!(titles(&state), ["Current"]);
    assert!(!state.reading());
}

#[test]
fn the_keyboard_walks_the_rows_opens_one_and_comes_back_to_it() {
    let mut state = listed(vec![
        candidate(1, "First", 300),
        candidate(2, "Second", 200),
        candidate(3, "Third", 100),
    ]);
    let key = |state: &State, key: &str| {
        state.key(&cosmic::iced::keyboard::Event::KeyPressed {
            key: cosmic::iced::keyboard::Key::Character(key.into()),
            modified_key: cosmic::iced::keyboard::Key::Character(key.into()),
            physical_key: cosmic::iced::keyboard::key::Physical::Unidentified(
                cosmic::iced::keyboard::key::NativeCode::Unidentified,
            ),
            location: cosmic::iced::keyboard::Location::Standard,
            modifiers: cosmic::iced::keyboard::Modifiers::default(),
            text: None,
            repeat: false,
        })
    };
    // The first j lands on the first row; a move past the last stays there.
    for _ in 0..4 {
        let step = key(&state, "j").expect("j moves down");
        state.update(step);
    }
    let up = key(&state, "k").expect("k moves up");
    state.update(up);
    assert_eq!(state.cursor(), Some(uuid::Uuid::from_u128(2)));

    let effects = state.update(Action::OpenCurrent);
    assert_eq!(state.page().map(Page::id), Some(uuid::Uuid::from_u128(2)));
    assert!(
        effects
            .iter()
            .any(|effect| matches!(effect, Effect::Page(page::Effect::Show { .. }))),
        "{effects:?}"
    );
    // On a page, c writes feedback and j does nothing.
    assert!(matches!(
        key(&state, "c"),
        Some(Action::Page(page::Action::FocusComposer))
    ));
    assert!(key(&state, "j").is_none());

    let effects = state.update(Action::Page(page::Action::Back));
    assert!(state.page().is_none());
    assert!(matches!(&effects[..], [Effect::Reveal(_)]));
    assert_eq!(state.cursor(), Some(uuid::Uuid::from_u128(2)));
}

/// The rows a screen reader finds in the list as `state` draws it.
fn accessible_rows(state: &State) -> Vec<iced_accessibility::A11yNode> {
    use cosmic::iced::advanced::{Layout, layout, mouse, widget::Tree};
    let shortcuts = crate::settings::KeyboardShortcuts::default();
    let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let mut element = state.view(false, &shortcuts, &crate::daemon_health::State::Responsive);
    let mut tree = Tree::new(element.as_widget());
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(
            cosmic::iced::Size::ZERO,
            cosmic::iced::Size::new(900.0, 700.0),
        ),
    );
    let nodes =
        element
            .as_widget()
            .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
    nodes
        .root()
        .iter()
        .chain(nodes.children())
        .cloned()
        .collect()
}

/// The keyboard moves focus through the rows, so each row is an option of
/// a list box that says whether it is the one the keyboard is on and where
/// it is among them all, and is the same node each time the list is drawn:
/// a node made anew for each frame would be focus moving to a new control.
#[test]
fn the_rows_are_options_the_keyboard_selects_and_keep_their_node() {
    use iced_accessibility::{
        A11yId,
        accesskit::{NodeId, Role},
    };
    let mut state = listed(vec![
        candidate(1, "First", 300),
        candidate(2, "Second", 200),
        candidate(3, "Third", 100),
    ]);
    state.update(Action::Step(1));
    let effects = state.update(Action::Step(1));
    let second = uuid::Uuid::from_u128(2);
    assert_eq!(state.cursor(), Some(second));
    let focused = match effects.as_slice() {
        [Effect::Reveal(id)] => NodeId::from(A11yId::from(id.clone())),
        effects => panic!("{effects:?}"),
    };
    let rows = accessible_rows(&state);
    let list = rows
        .iter()
        .find(|node| node.node().role() == Role::ListBox)
        .expect("the rows sit in a list box");
    assert_eq!(list.node().label(), Some("Candidates"));
    let options = rows
        .iter()
        .filter(|node| node.node().role() == Role::ListBoxOption)
        .collect::<Vec<_>>();
    assert_eq!(options.len(), 3);
    for (index, option) in options.iter().enumerate() {
        let node = option.node();
        assert_eq!(node.is_selected(), Some(index == 1));
        assert_eq!(node.position_in_set(), Some(index));
        assert_eq!(node.size_of_set(), Some(3));
    }
    // The control the keyboard focused is the selected option's node, and
    // it stays that node when the list is drawn again.
    assert_eq!(NodeId::from(options[1].id().clone()), focused);
    let again = accessible_rows(&state);
    assert!(again.iter().any(|node| {
        NodeId::from(node.id().clone()) == focused && node.node().is_selected() == Some(true)
    }));
}

/// A page on `candidate`, read once.
fn page_on(candidate: Candidate, events: Vec<Event>) -> State {
    let id = candidate.id;
    let mut state = listed(vec![candidate.clone()]);
    let ticket = state
        .update(Action::Open(id))
        .into_iter()
        .find_map(|effect| match effect {
            Effect::Page(page::Effect::Show { ticket, .. }) => Some(ticket),
            _ => None,
        })
        .expect("the page reads its candidate");
    state.update(Action::Page(page::Action::Shown(
        ticket,
        Ok(Some(Box::new(page::Shown {
            candidate,
            timeline: TimelinePage {
                events,
                earlier: None,
                through_ms: None,
            },
            sessions: Vec::new(),
            revision: None,
        }))),
    )));
    state
}

fn write(state: &mut State, text: &str) {
    state.update(Action::Page(page::Action::Compose(
        text_editor::Action::Edit(text_editor::Edit::Paste(Arc::new(text.into()))),
    )));
}

fn sent(effects: &[Effect]) -> page::Outgoing {
    effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Page(page::Effect::Feedback { outgoing, .. }) => Some(outgoing.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("feedback is sent: {effects:?}"))
}

#[test]
fn feedback_goes_to_the_author_and_a_stopped_author_offers_a_new_session() {
    let mut state = page_on(candidate(1, "Fix", 100), Vec::new());
    write(&mut state, "Rename the flag");
    let outgoing = sent(&state.update(Action::Page(page::Action::Send)));
    assert_eq!(outgoing.destination, FeedbackDestination::Author);
    assert_eq!(
        outgoing.feedback,
        Feedback::Comment("Rename the flag".into())
    );

    // The daemon refuses a stopped author; trying again is the same
    // request, and a new session is a new one.
    state.update(Action::Page(page::Action::Sent(
        outgoing.id,
        Err("The authoring session has stopped.".into()),
    )));
    assert_eq!(
        state.page().map(Page::composer_text).as_deref(),
        Some("Rename the flag"),
        "the words survive a failure"
    );
    let retried = sent(&state.update(Action::Page(page::Action::Retry)));
    assert_eq!(retried, outgoing);
    state.update(Action::Page(page::Action::Sent(
        outgoing.id,
        Err("The authoring session has stopped.".into()),
    )));
    let elsewhere = sent(&state.update(Action::Page(page::Action::SendElsewhere)));
    assert_ne!(elsewhere.id, outgoing.id);
    assert_eq!(elsewhere.feedback, outgoing.feedback);
    assert_eq!(
        elsewhere.destination,
        FeedbackDestination::NewSession {
            provider: None,
            account: None,
        }
    );
    assert_eq!(
        state.page().map(Page::destination),
        Some(Destination::New(None))
    );
}

#[test]
fn an_author_whose_session_ended_is_not_the_default() {
    let mut ended = candidate(1, "Fix", 100);
    ended.session_ended = true;
    let mut state = page_on(ended, Vec::new());
    write(&mut state, "Carry on");
    let outgoing = sent(&state.update(Action::Page(page::Action::Send)));
    assert!(matches!(
        outgoing.destination,
        FeedbackDestination::NewSession { .. }
    ));
}

#[test]
fn sent_feedback_clears_the_composer_and_reads_the_page_again() {
    let mut state = page_on(candidate(1, "Fix", 100), Vec::new());
    write(&mut state, "Looks good");
    let outgoing = sent(&state.update(Action::Page(page::Action::Send)));
    let effects = state.update(Action::Page(page::Action::Sent(
        outgoing.id,
        Ok(FeedbackReceipt {
            event: Event {
                sequence: 5,
                at_ms: 200,
                kind: EventKind::Feedback {
                    id: outgoing.id,
                    feedback: outgoing.feedback.clone(),
                    destination: outgoing.destination.clone(),
                    delivery: FeedbackDelivery::Pending,
                },
            },
            delivery: FeedbackDelivery::Pending,
        }),
    )));
    let page = state.page().expect("still open");
    assert_eq!(page.composer_text().trim(), "");
    assert!(page.events().any(|event| event.sequence == 5));
    // The read that follows marks the user's own feedback seen.
    assert!(
        effects
            .iter()
            .any(|effect| matches!(effect, Effect::Page(page::Effect::Show { .. }))),
        "{effects:?}"
    );
}

#[test]
fn undelivered_feedback_is_sent_again_under_its_own_identity() {
    let feedback_id = uuid::Uuid::from_u128(77);
    let event = Event {
        sequence: 3,
        at_ms: 150,
        kind: EventKind::Feedback {
            id: feedback_id,
            feedback: Feedback::Comment("Add a test".into()),
            destination: FeedbackDestination::Author,
            delivery: FeedbackDelivery::Failed("stopped".into()),
        },
    };
    let mut state = page_on(candidate(1, "Fix", 100), vec![event]);
    let again = sent(&state.update(Action::Page(page::Action::Resend(3))));
    assert_eq!(again.id, feedback_id);
    assert_eq!(again.destination, FeedbackDestination::Author);
    state.update(Action::Page(page::Action::Sent(again.id, Err("no".into()))));
    let redirected = sent(&state.update(Action::Page(page::Action::Redirect(3))));
    assert_ne!(redirected.id, feedback_id);
    assert!(matches!(
        redirected.destination,
        FeedbackDestination::NewSession { .. }
    ));
}

#[test]
fn a_page_marks_its_candidate_seen_only_past_the_last_view() {
    let mut fresh = candidate(1, "Fix", 100);
    fresh.updated_ms = 400;
    fresh.last_viewed_ms = Some(100);
    let id = fresh.id;
    let mut state = listed(vec![fresh.clone()]);
    let shown = |state: &mut State, effects: Vec<Effect>, candidate: Candidate| {
        let ticket = effects
            .into_iter()
            .find_map(|effect| match effect {
                Effect::Page(page::Effect::Show { ticket, .. }) => Some(ticket),
                _ => None,
            })
            .expect("a read");
        state.update(Action::Page(page::Action::Shown(
            ticket,
            Ok(Some(Box::new(page::Shown {
                candidate,
                timeline: TimelinePage {
                    events: Vec::new(),
                    earlier: None,
                    through_ms: Some(400),
                },
                sessions: Vec::new(),
                revision: None,
            }))),
        )))
    };
    let opened = state.update(Action::Open(id));
    let effects = shown(&mut state, opened, fresh.clone());
    assert!(
        effects.iter().any(|effect| matches!(
            effect,
            Effect::Page(page::Effect::MarkViewed {
                through_ms: 400,
                ..
            })
        )),
        "{effects:?}"
    );
    fresh.last_viewed_ms = Some(400);
    state.age_page(page::PAGE_POLL);
    let again = state.update(Action::Tick);
    let effects = shown(&mut state, again, fresh);
    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, Effect::Page(page::Effect::MarkViewed { .. }))),
        "{effects:?}"
    );
}

#[test]
fn the_pull_request_filter_is_shared_and_remembered() {
    let mut state = listed(vec![candidate(1, "Fix", 100)]);
    let effects = state.update(Action::PullRequests(PullRequestFilter::With));
    assert!(matches!(
        &effects[..],
        [Effect::SavePullRequestFilter(PullRequestFilter::With)]
    ));
    // Its worktree has no pull request.
    assert!(state.shown().next().is_none());
    state.set_pull_request_filter(PullRequestFilter::Without);
    assert_eq!(titles(&state), ["Fix"]);
}

#[test]
fn a_worktree_links_to_its_open_candidate_over_a_closed_one() {
    let mut old = candidate(1, "Old", 100);
    old.state = CandidateState::Discarded;
    let mut new = candidate(2, "New", 50);
    new.worktree = old.worktree.clone();
    let linked = by_worktree(&[old.clone(), new]);
    assert_eq!(linked[&old.worktree].title, "New");
}

#[test]
fn an_answer_for_a_page_since_left_never_lands_on_another() {
    let first = candidate(1, "First", 100);
    let second = candidate(2, "Second", 200);
    let mut state = listed(vec![first.clone(), second.clone()]);
    state.update(Action::Open(first.id));
    let left = state.page_visit().expect("a page is open");
    state.update(Action::Back);
    state.update(Action::Open(second.id));
    assert_ne!(state.page_visit(), Some(left));
    state.update(Action::Answer(
        left,
        page::Action::Commits("topic-1".into(), Ok(Vec::new())),
    ));
    state.update(Action::Answer(
        left,
        page::Action::Shown(
            crate::live_read::Ticket::outdated(),
            Ok(Some(Box::new(page::Shown {
                candidate: first.clone(),
                timeline: TimelinePage {
                    events: Vec::new(),
                    earlier: None,
                    through_ms: None,
                },
                sessions: Vec::new(),
                revision: None,
            }))),
        ),
    ));
    let page = state.page().expect("the second page is open");
    assert_eq!(page.id(), second.id);
    assert_ne!(page.candidate().map(|c| c.id), Some(first.id));

    // A dismissal asked to delete its worktree still does, though its
    // page was left before the answer came.
    let mut gone = first.clone();
    gone.state = CandidateState::Discarded;
    let effects = state.update(Action::Answer(
        left,
        page::Action::Discarded(true, Ok(Box::new(gone))),
    ));
    assert!(
        matches!(effects.as_slice(), [Effect::Page(page::Effect::DeleteWorktree(path))] if *path == first.worktree),
        "{effects:?}"
    );
    // A dismissal that failed says so, though no page is left to show it.
    let effects = state.update(Action::Answer(
        left,
        page::Action::Discarded(true, Err("the daemon refused".into())),
    ));
    assert!(
        matches!(effects.as_slice(), [Effect::Notice { text, details: Some(details), warning: true }] if text == "The candidate couldn’t be dismissed." && details == "the daemon refused"),
        "{effects:?}"
    );
    // So does feedback that failed to send.
    let effects = state.update(Action::Answer(
        left,
        page::Action::Sent(uuid::Uuid::from_u128(9), Err("the author stopped".into())),
    ));
    assert!(
        matches!(effects.as_slice(), [Effect::Notice { text, details: Some(details), warning: true }] if text == "Your feedback couldn’t be sent." && details == "the author stopped"),
        "{effects:?}"
    );
}

/// A failed request arrives as its sentence with its report beneath. Under a
/// notice's own headline only the report adds anything, and in a bulk
/// summary only the sentence joins the line, with the report beneath it.
#[test]
fn a_failure_report_goes_beneath_the_notice_not_into_its_line() {
    let mut state = inbox();
    state.update(Action::Open(id(1)));
    let left = state.page_visit().expect("a page is open");
    state.update(Action::Back);
    let effects = state.update(Action::Answer(
        left,
        page::Action::Discarded(
            false,
            Err("Couldn't change candidates.\ndatabase is locked".into()),
        ),
    ));
    assert!(
        matches!(effects.as_slice(), [Effect::Notice { text, details: Some(details), .. }] if text == "The candidate couldn’t be dismissed." && details == "database is locked"),
        "{effects:?}"
    );

    state.update(Action::SelectAll);
    let [Effect::Queue { ids, .. }] = &state.update(Action::Steward(StewardMode::Soft))[..] else {
        panic!("stewarding queues the selection");
    };
    let results = ids
        .iter()
        .map(|&candidate_id| {
            (
                candidate_id,
                Err("Couldn't change candidates.\ndatabase is locked".to_owned()),
            )
        })
        .collect();
    let effects = state.update(Action::Changed(Bulk::Steward(StewardMode::Soft), results));
    let [Effect::Notice { text, details, .. }, Effect::List(..)] = &effects[..] else {
        panic!("{effects:?}");
    };
    assert!(
        text.ends_with(": Couldn't change candidates, and 5 more"),
        "{text}"
    );
    assert!(!text.contains("database is locked"), "{text}");
    assert_eq!(details.as_deref(), Some("database is locked"));
}

#[test]
fn a_review_sent_keeps_drafts_written_meanwhile_and_the_one_being_edited() {
    let mut state = page_on(candidate(1, "Fix", 100), Vec::new());
    let comparison = git::Comparison {
        head: "a".repeat(40),
        merge_base: "b".repeat(40),
        base_ref: "main".into(),
        directory: "/src/acme-1".into(),
        files: vec![crate::repository::DiffEntry {
            path: crate::repository::RepoPath::parse("src/lib.rs").unwrap(),
            old_path: None,
            kind: crate::repository::ChangeKind::Modified,
            added_lines: Some(1),
            removed_lines: Some(0),
        }],
        omitted: 0,
    };
    state.update(Action::Page(page::Action::Compared(Ok(Arc::new(
        comparison,
    )))));
    let draft = |state: &mut State, line: u32, text: &str| {
        state.update(Action::Page(page::Action::Comment(0, line)));
        state.update(Action::Page(page::Action::Draft(
            text_editor::Action::Edit(text_editor::Edit::Paste(Arc::new(text.into()))),
        )));
        state.update(Action::Page(page::Action::SaveDraft));
    };
    draft(&mut state, 3, "Rename this");
    let review = sent(&state.update(Action::Page(page::Action::SendReview)));
    // While the review is on its way: another comment, and an edit of the
    // draft being sent, still open when the review lands.
    draft(&mut state, 7, "And this");
    state.update(Action::Page(page::Action::EditDraft(0)));
    state.update(Action::Page(page::Action::Sent(
        review.id,
        Ok(FeedbackReceipt {
            event: Event {
                sequence: 5,
                at_ms: 200,
                kind: EventKind::Feedback {
                    id: review.id,
                    feedback: review.feedback.clone(),
                    destination: review.destination.clone(),
                    delivery: FeedbackDelivery::Pending,
                },
            },
            delivery: FeedbackDelivery::Pending,
        }),
    )));
    let lines = |state: &State| {
        state
            .page()
            .unwrap()
            .drafts()
            .iter()
            .map(|draft| (draft.line, draft.text.clone()))
            .collect::<Vec<_>>()
    };
    assert_eq!(lines(&state), [(7, "And this".to_owned())]);
    // The edit of the sent draft saves as a new one rather than panicking.
    state.update(Action::Page(page::Action::SaveDraft));
    assert_eq!(
        lines(&state),
        [(7, "And this".to_owned()), (3, "Rename this".to_owned())]
    );
}

#[test]
fn a_session_that_failed_to_start_is_tried_again_as_new_feedback() {
    let feedback_id = uuid::Uuid::from_u128(78);
    let event = Event {
        sequence: 3,
        at_ms: 150,
        kind: EventKind::Feedback {
            id: feedback_id,
            feedback: Feedback::Comment("Add a test".into()),
            destination: FeedbackDestination::NewSession {
                provider: None,
                account: None,
            },
            delivery: FeedbackDelivery::FailedToStart {
                agent: crate::model::AgentId::new(),
                reason: "no provider".into(),
            },
        },
    };
    let mut state = page_on(candidate(1, "Fix", 100), vec![event]);
    let again = sent(&state.update(Action::Page(page::Action::Resend(3))));
    assert_ne!(again.id, feedback_id);
    assert_eq!(again.feedback, Feedback::Comment("Add a test".into()));
}

#[test]
fn feedback_written_and_not_sent_survives_leaving_the_page() {
    let first = candidate(1, "First", 100);
    let mut state = page_on(first.clone(), Vec::new());
    write(&mut state, "Split this function");
    // Escape twice: the composer lets go of the keyboard, then the page.
    state.update(Action::Back);
    assert!(state.page().is_none());
    state.update(Action::Open(first.id));
    assert_eq!(
        state.page().unwrap().composer_text().trim(),
        "Split this function"
    );

    // What is on its way is not kept, so it is never sent twice.
    let outgoing = sent(&state.update(Action::Page(page::Action::Send)));
    assert_eq!(
        outgoing.feedback,
        Feedback::Comment("Split this function".into())
    );
    state.update(Action::Back);
    state.update(Action::Open(first.id));
    assert_eq!(state.page().unwrap().composer_text().trim(), "");
}

#[test]
fn escape_closes_a_page_menu_before_leaving_the_page() {
    let mut state = page_on(candidate(1, "Fix", 100), Vec::new());
    state.update(Action::Page(page::Action::DestinationMenu(true)));
    let escape = cosmic::iced::keyboard::Event::KeyPressed {
        key: cosmic::iced::keyboard::Key::Named(cosmic::iced::keyboard::key::Named::Escape),
        modified_key: cosmic::iced::keyboard::Key::Named(
            cosmic::iced::keyboard::key::Named::Escape,
        ),
        physical_key: cosmic::iced::keyboard::key::Physical::Unidentified(
            cosmic::iced::keyboard::key::NativeCode::Unidentified,
        ),
        location: cosmic::iced::keyboard::Location::Standard,
        modifiers: cosmic::iced::keyboard::Modifiers::empty(),
        text: None,
        repeat: false,
    };
    assert!(matches!(
        state.key(&escape),
        Some(Action::Page(page::Action::Dismiss(_)))
    ));
    state.update(state.key(&escape).unwrap());
    assert!(matches!(state.key(&escape), Some(Action::Back)));
}

fn press(state: &State, key: &str, modifiers: cosmic::iced::keyboard::Modifiers) -> Option<Action> {
    use cosmic::iced::keyboard::{Event, Key, Location, key};
    let key = match key {
        "Escape" => Key::Named(key::Named::Escape),
        key => Key::Character(key.into()),
    };
    state.key(&Event::KeyPressed {
        key: key.clone(),
        modified_key: key,
        physical_key: key::Physical::Unidentified(key::NativeCode::Unidentified),
        location: Location::Standard,
        modifiers,
        text: None,
        repeat: false,
    })
}

fn id(n: u128) -> CandidateId {
    uuid::Uuid::from_u128(n)
}

/// Six open candidates, newest first: 1 is the newest.
fn inbox() -> State {
    listed(
        (1..=6)
            .map(|n| candidate(n, &format!("Candidate {n}"), 1_000 - n as u64))
            .collect(),
    )
}

#[test]
fn the_keyboard_selects_rows_ranges_and_everything_shown_and_escape_clears() {
    use cosmic::iced::keyboard::Modifiers;
    let mut state = inbox();
    // x on no row starts at the first.
    let x = press(&state, "x", Modifiers::empty()).expect("x selects");
    state.update(x);
    assert_eq!(state.selected(), [id(1)]);
    // Shift+j selects as it walks.
    for _ in 0..2 {
        let extend = press(&state, "J", Modifiers::SHIFT).expect("Shift+j extends");
        state.update(extend);
    }
    assert_eq!(state.selected(), [id(1), id(2), id(3)]);
    assert_eq!(state.cursor(), Some(id(3)));
    // x again takes the row under the keyboard out.
    let x = press(&state, "x", Modifiers::empty()).unwrap();
    state.update(x);
    assert_eq!(state.selected(), [id(1), id(2)]);
    // Ctrl+A selects every row shown; Escape clears.
    let all = press(&state, "a", Modifiers::CTRL).expect("Ctrl+A selects all");
    state.update(all);
    assert_eq!(state.selected().len(), 6);
    let clear = press(&state, "Escape", Modifiers::empty()).expect("Escape clears");
    state.update(clear);
    assert!(state.selected().is_empty());
    assert!(
        press(&state, "Escape", Modifiers::empty()).is_none(),
        "Escape with nothing selected is left to the window"
    );
}

#[test]
fn a_click_opens_and_ctrl_or_shift_clicks_select() {
    use cosmic::iced::keyboard::Modifiers;
    let mut state = inbox();
    state.set_modifiers(Modifiers::CTRL);
    state.update(Action::Click(id(2)));
    assert!(state.page().is_none(), "a Ctrl-click never opens");
    state.set_modifiers(Modifiers::SHIFT);
    state.update(Action::Click(id(4)));
    assert_eq!(state.selected(), [id(2), id(3), id(4)]);
    state.set_modifiers(Modifiers::CTRL);
    state.update(Action::Click(id(3)));
    assert_eq!(state.selected(), [id(2), id(4)]);
    state.set_modifiers(Modifiers::empty());
    state.update(Action::Click(id(5)));
    assert_eq!(state.page().map(Page::id), Some(id(5)));
    assert_eq!(
        state.selected(),
        [id(2), id(4)],
        "opening a page keeps the selection to come back to"
    );
}

#[test]
fn the_selection_survives_a_new_read_and_drops_only_what_leaves_the_list() {
    let mut state = inbox();
    state.update(Action::Check(id(1)));
    state.update(Action::Check(id(4)));
    // The next poll: 4 was dismissed elsewhere, and a new candidate came.
    let ticket = match state.update(Action::Refresh).as_slice() {
        [Effect::List(ticket, _), ..] => *ticket,
        effects => panic!("{effects:?}"),
    };
    let mut candidates: Vec<_> = (1..=6)
        .map(|n| candidate(n, &format!("Candidate {n}"), 1_000 - n as u64))
        .collect();
    candidates[3].state = CandidateState::Discarded;
    candidates.push(candidate(7, "Arrived", 2_000));
    state.update(Action::Listed(
        ticket,
        Ok(Some(Listed {
            candidates,
            sessions: Vec::new(),
            truncated: false,
            revision: None,
        })),
    ));
    assert_eq!(state.selected(), [id(1)]);
    // A filter that hides a selected row takes it out, so no action can
    // reach a candidate the person can't see.
    state.update(Action::Filter(SearchEvent::Open));
    state.update(Action::Filter(SearchEvent::Input("Arrived".into())));
    assert!(state.selected().is_empty());
}

#[test]
fn stewarding_queues_only_open_candidates_and_keeps_refusals_selected() {
    let mut state = inbox();
    state.update(Action::SelectAll);
    let effects = state.update(Action::Steward(StewardMode::Merge));
    let [Effect::Queue { ids, mode }] = &effects[..] else {
        panic!("{effects:?}");
    };
    assert_eq!(*mode, StewardMode::Merge);
    assert_eq!(ids.len(), 6);
    assert!(
        state.update(Action::Steward(StewardMode::Soft)).is_empty(),
        "one bulk action at a time"
    );
    let results = ids
        .iter()
        .map(|candidate_id| {
            if *candidate_id == id(3) {
                (*candidate_id, Err("The daemon refused".to_owned()))
            } else {
                let mut queued = candidate(candidate_id.as_u128(), "Queued", 1);
                queued.state = CandidateState::Queued {
                    mode: StewardMode::Merge,
                    attempt: uuid::Uuid::new_v4(),
                };
                (*candidate_id, Ok(Box::new(queued)))
            }
        })
        .collect();
    let effects = state.update(Action::Changed(Bulk::Steward(StewardMode::Merge), results));
    let [
        Effect::Notice {
            text,
            warning: true,
            ..
        },
        // The list is read again, superseding any read the batch overtook.
        Effect::List(..),
    ] = &effects[..]
    else {
        panic!("{effects:?}");
    };
    assert!(
        text.starts_with("Queued 5 of 6 candidates for stewarding to merge"),
        "{text}"
    );
    assert_eq!(state.selected(), [id(3)], "the refused one stays selected");
    // Already queued candidates are not queued again.
    state.update(Action::SelectAll);
    let effects = state.update(Action::Steward(StewardMode::Soft));
    let [Effect::Queue { ids, .. }] = &effects[..] else {
        panic!("{effects:?}");
    };
    assert_eq!(ids, &[id(3)]);
}

#[test]
fn dismissing_asks_once_then_deletes_the_worktrees_of_those_dismissed() {
    let mut state = inbox();
    state.update(Action::Check(id(2)));
    state.update(Action::Check(id(5)));
    let effects = state.update(Action::DismissSelected);
    let [Effect::ConfirmDismiss(targets)] = &effects[..] else {
        panic!("{effects:?}");
    };
    assert_eq!(
        targets.iter().map(|c| c.id).collect::<Vec<_>>(),
        [id(2), id(5)]
    );
    let effects = state.update(Action::DismissConfirmed {
        ids: vec![id(2), id(5)],
        delete_worktrees: true,
    });
    assert!(matches!(
        &effects[..],
        [Effect::Discard {
            delete_worktrees: true,
            ..
        }]
    ));
    let dismissed = |n: u128| {
        let mut candidate = candidate(n, "Dismissed", 1);
        candidate.state = CandidateState::Discarded;
        Box::new(candidate)
    };
    let effects = state.update(Action::Changed(
        Bulk::Dismiss {
            delete_worktrees: true,
        },
        vec![(id(2), Ok(dismissed(2))), (id(5), Ok(dismissed(5)))],
    ));
    assert!(state.selected().is_empty());
    assert_eq!(state.shown().count(), 4, "dismissed candidates leave Open");
    assert!(matches!(
        &effects[..],
        [
            Effect::DeleteWorktrees {
                dismissed,
                warning: false,
                ..
            },
            Effect::List(..),
        ] if dismissed == &[id(2), id(5)]
    ));
}

/// Catching the view up reads the open page only once its last read is as
/// old as asked, so closing a dialog doesn't read it every time.
#[test]
fn catching_up_reads_the_open_page_only_when_due() {
    let mut state = page_on(candidate(1, "Fix", 100), Vec::new());
    assert!(state.freshen_page().is_empty(), "just read");
    state.age_page(page::PAGE_POLL);
    assert!(
        state
            .freshen_page()
            .iter()
            .any(|effect| matches!(effect, Effect::Page(page::Effect::Show { .. }))),
        "due"
    );
}

/// A later read that fails keeps the candidates read earlier, says why and
/// offers Try again, as a list that never loaded does.
#[test]
fn a_failed_later_read_offers_try_again_beside_the_earlier_list() {
    let mut state = listed(vec![candidate(1, "Fix the login redirect", 1)]);
    let ticket = match state.update(Action::Refresh).as_slice() {
        [Effect::List(ticket, _)] => *ticket,
        effects => panic!("{effects:?}"),
    };
    let shortcuts = crate::settings::KeyboardShortcuts::default();
    let names = |state: &State| {
        let view = View {
            state,
            modal_open: false,
            shortcuts: &shortcuts,
            daemon_health: &crate::daemon_health::State::Responsive,
        };
        crate::ui_controls::accessibility_probe::control_bounds(view.header(), 900.0)
            .into_iter()
            .map(|(name, _)| name)
            .collect::<Vec<_>>()
    };
    state.update(Action::Listed(
        ticket,
        Err("The daemon is restarting.".into()),
    ));
    let shown = names(&state);
    assert!(shown.iter().any(|name| name == "Try again"), "{shown:?}");
    assert!(
        matches!(state.update(Action::Refresh).as_slice(), [Effect::List(..)]),
        "Try again reads the list"
    );
}

/// #7925, #7962: in a pane beside a chat, the header's controls wrap
/// beneath the title, and the pickers beneath the Open and Closed tabs,
/// rather than run past the pane's edge or take the tabs' room.
#[test]
fn every_header_control_stays_whole_inside_a_narrow_pane() {
    let mut state = listed(vec![
        candidate(1, "Fix the login redirect", 1),
        candidate(2, "Cache the board", 2),
    ]);
    let shortcuts = crate::settings::KeyboardShortcuts::default();
    let whole = |state: &State| {
        let view = View {
            state,
            modal_open: false,
            shortcuts: &shortcuts,
            daemon_health: &crate::daemon_health::State::Responsive,
        };
        crate::ui_controls::accessibility_probe::assert_controls_whole(
            || view.header(),
            1200.0,
            &[900.0, 360.0, 285.0],
        )
    };
    let names = whole(&state);
    // The view reads itself again, so the header has no control for it.
    assert!(
        !names.iter().any(|name| name.contains("again")),
        "{names:?}"
    );
    for expected in [
        "Board",
        "Worktrees",
        "Candidates",
        "Candidates waiting for review",
        "Candidates that became pull requests",
        "Filter by pull request",
        "Sort candidates",
    ] {
        assert!(
            names.iter().any(|name| name.starts_with(expected)),
            "{expected}: {names:?}"
        );
    }
    // With a candidate selected, what can be done to it stays whole too.
    state.update(Action::Check(id(1)));
    let names = whole(&state);
    for expected in ["Select all", "Dismiss…", "Clear selection"] {
        assert!(
            names.iter().any(|name| name.starts_with(expected)),
            "{expected}: {names:?}"
        );
    }
}

#[test]
fn failed_candidate_page_and_tabs_offer_try_again_and_recover_on_reopen_or_poll() {
    let shortcuts = crate::settings::KeyboardShortcuts::default();
    let page_controls = |state: &State| {
        crate::ui_controls::accessibility_probe::control_bounds(
            state.view(false, &shortcuts, &crate::daemon_health::State::Responsive),
            900.0,
        )
        .into_iter()
        .map(|(name, _)| name)
        .collect::<Vec<_>>()
    };

    // 1. Page-level candidate read failure offers Try again and rereads.
    let mut missing = State::default();
    let open_effects = missing.update(Action::Open(id(1)));
    let initial_ticket = open_effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Page(page::Effect::Show { ticket, .. }) => Some(*ticket),
            _ => None,
        })
        .expect("opening a candidate requests Show");
    missing.update(Action::Page(page::Action::Shown(
        initial_ticket,
        Err("The daemon is restarting.".into()),
    )));
    let shown = page_controls(&missing);
    assert!(
        shown.iter().any(|name| name == "Try again"),
        "failed candidate page offers Try again: {shown:?}"
    );
    let retried = missing.update(Action::Page(page::Action::RetryRead));
    assert!(
        retried
            .iter()
            .any(|effect| matches!(effect, Effect::Page(page::Effect::Show { .. }))),
        "Try again rereads the candidate: {retried:?}"
    );

    // 2. Failed Commits tab offers Try again and auto-recovers on tab switch and poll.
    let mut state = listed(vec![candidate(1, "Fix the login redirect", 1)]);
    state.set_local(true);
    let open_effects = state.update(Action::Open(id(1)));
    let ticket = open_effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Page(page::Effect::Show { ticket, .. }) => Some(*ticket),
            _ => None,
        })
        .unwrap();
    let shown_reply = || {
        Box::new(page::Shown {
            candidate: candidate(1, "Fix the login redirect", 1),
            timeline: TimelinePage {
                events: Vec::new(),
                earlier: None,
                through_ms: None,
            },
            sessions: Vec::new(),
            revision: None,
        })
    };
    state.update(Action::Page(page::Action::Shown(
        ticket,
        Ok(Some(shown_reply())),
    )));

    let effects = state.update(Action::Page(page::Action::Tab(PageTab::Commits)));
    assert!(
        effects
            .iter()
            .any(|effect| matches!(effect, Effect::Page(page::Effect::Commits(_)))),
        "opening Commits starts a read: {effects:?}"
    );
    state.update(Action::Page(page::Action::Commits(
        "topic-1".into(),
        Err("git rev-list failed".into()),
    )));
    let shown = page_controls(&state);
    assert!(
        shown.iter().any(|name| name == "Try again"),
        "failed Commits tab offers Try again: {shown:?}"
    );
    let retried = state.update(Action::Page(page::Action::RetryRead));
    assert!(
        retried
            .iter()
            .any(|effect| matches!(effect, Effect::Page(page::Effect::Commits(_)))),
        "Try again rereads Commits: {retried:?}"
    );
    // Fail again, then switch away and back: showing the tab retries automatically.
    state.update(Action::Page(page::Action::Commits(
        "topic-1".into(),
        Err("git rev-list failed again".into()),
    )));
    state.update(Action::Page(page::Action::Tab(PageTab::Conversation)));
    let switched = state.update(Action::Page(page::Action::Tab(PageTab::Commits)));
    assert!(
        switched
            .iter()
            .any(|effect| matches!(effect, Effect::Page(page::Effect::Commits(_)))),
        "switching back to a failed Commits tab retries automatically: {switched:?}"
    );
    // Fail three consecutive times on scheduled polls (backoff 2 s, 4 s, 8 s):
    // after the 3rd failure, a 5-second page poll skips retrying until the
    // 8-second backoff elapses, while an explicit RetryRead still retries at once.
    state.update(Action::Page(page::Action::Commits(
        "topic-1".into(),
        Err("still unavailable 1".into()),
    )));
    // 1st failure wait is 2 s (< 5 s PAGE_POLL), so the first 5 s poll retries.
    state.age_page(page::PAGE_POLL);
    let poll_ticket = state
        .freshen_page()
        .iter()
        .find_map(|effect| match effect {
            Effect::Page(page::Effect::Show { ticket, .. }) => Some(*ticket),
            _ => None,
        })
        .expect("poll refreshes the candidate");
    let retried_1 = state.update(Action::Page(page::Action::Shown(
        poll_ticket,
        Ok(Some(shown_reply())),
    )));
    assert!(
        retried_1
            .iter()
            .any(|effect| matches!(effect, Effect::Page(page::Effect::Commits(_)))),
        "page poll retries Commits once its 2 s backoff elapses: {retried_1:?}"
    );
    // 2nd failure (4 s wait) -> 5 s poll retries.
    state.update(Action::Page(page::Action::Commits(
        "topic-1".into(),
        Err("still unavailable 2".into()),
    )));
    state.age_page(page::PAGE_POLL);
    let poll_ticket = state
        .freshen_page()
        .iter()
        .find_map(|effect| match effect {
            Effect::Page(page::Effect::Show { ticket, .. }) => Some(*ticket),
            _ => None,
        })
        .unwrap();
    let retried_2 = state.update(Action::Page(page::Action::Shown(poll_ticket, Ok(None))));
    assert!(
        retried_2
            .iter()
            .any(|effect| matches!(effect, Effect::Page(page::Effect::Commits(_)))),
        "page poll retries Commits once its 4 s backoff elapses: {retried_2:?}"
    );
    // 3rd failure (8 s wait) -> a 5 s poll must NOT hammer Git yet.
    state.update(Action::Page(page::Action::Commits(
        "topic-1".into(),
        Err("still unavailable 3".into()),
    )));
    state.age_page(page::PAGE_POLL);
    let poll_ticket = state
        .freshen_page()
        .iter()
        .find_map(|effect| match effect {
            Effect::Page(page::Effect::Show { ticket, .. }) => Some(*ticket),
            _ => None,
        })
        .unwrap();
    let backed_off = state.update(Action::Page(page::Action::Shown(poll_ticket, Ok(None))));
    assert!(
        !backed_off
            .iter()
            .any(|effect| matches!(effect, Effect::Page(page::Effect::Commits(_)))),
        "5 s poll must respect the 8 s backoff after 3 failures: {backed_off:?}"
    );
    // Once the remaining 3 s of the 8 s wait elapses on the next 5 s poll,
    // the scheduled poll retries Commits without needing RetryRead.
    state.age_page(page::PAGE_POLL);
    let poll_ticket = state
        .freshen_page()
        .iter()
        .find_map(|effect| match effect {
            Effect::Page(page::Effect::Show { ticket, .. }) => Some(*ticket),
            _ => None,
        })
        .unwrap();
    let recovered = state.update(Action::Page(page::Action::Shown(poll_ticket, Ok(None))));
    assert!(
        recovered
            .iter()
            .any(|effect| matches!(effect, Effect::Page(page::Effect::Commits(_)))),
        "page poll retries Commits once the 8 s backoff elapses: {recovered:?}"
    );
    // 4th failure (16 s wait) -> an explicit RetryRead still bypasses backoff
    // immediately.
    state.update(Action::Page(page::Action::Commits(
        "topic-1".into(),
        Err("still unavailable 4".into()),
    )));
    let explicit = state.update(Action::Page(page::Action::RetryRead));
    assert!(
        explicit
            .iter()
            .any(|effect| matches!(effect, Effect::Page(page::Effect::Commits(_)))),
        "explicit RetryRead must bypass backoff: {explicit:?}"
    );

    // 3. Failed Files tab offers Try again and auto-recovers on tab switch and poll.
    let effects = state.update(Action::Page(page::Action::Tab(PageTab::Files)));
    assert!(
        effects
            .iter()
            .any(|effect| matches!(effect, Effect::Page(page::Effect::Compare(_)))),
        "opening Files starts a comparison: {effects:?}"
    );
    state.update(Action::Page(page::Action::Compared(Err(
        "git diff failed".into()
    ))));
    let shown = page_controls(&state);
    assert!(
        shown.iter().any(|name| name == "Try again"),
        "failed Files tab offers Try again: {shown:?}"
    );
    let retried = state.update(Action::Page(page::Action::RetryRead));
    assert!(
        retried
            .iter()
            .any(|effect| matches!(effect, Effect::Page(page::Effect::Compare(_)))),
        "Try again rereads Files: {retried:?}"
    );
    state.update(Action::Page(page::Action::Compared(Err(
        "git diff failed again".into(),
    ))));
    state.update(Action::Page(page::Action::Tab(PageTab::Conversation)));
    let switched = state.update(Action::Page(page::Action::Tab(PageTab::Files)));
    assert!(
        switched
            .iter()
            .any(|effect| matches!(effect, Effect::Page(page::Effect::Compare(_)))),
        "switching back to a failed Files tab retries automatically: {switched:?}"
    );
    state.update(Action::Page(page::Action::Compared(Err(
        "still unavailable".into(),
    ))));
    state.age_page(page::PAGE_POLL);
    let poll_effects = state.freshen_page();
    let poll_ticket = poll_effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Page(page::Effect::Show { ticket, .. }) => Some(*ticket),
            _ => None,
        })
        .unwrap();
    let recovered = state.update(Action::Page(page::Action::Shown(
        poll_ticket,
        Ok(Some(shown_reply())),
    )));
    assert!(
        recovered
            .iter()
            .any(|effect| matches!(effect, Effect::Page(page::Effect::Compare(_)))),
        "page poll retries a failed Files tab automatically: {recovered:?}"
    );
}

/// A list read at a revision checks it before reading everything again,
/// keeps the rows when nothing changed, asks again for the changed-line
/// counts, and reads in full at least once a minute.
#[test]
fn an_unchanged_list_is_kept_and_read_in_full_once_a_minute() {
    let revision = crate::candidates::Revision {
        epoch: uuid::Uuid::from_u128(7),
        sequence: 3,
    };
    let mut state = State::default();
    state.set_local(true);
    let [Effect::List(ticket, None)] = state.update(Action::Refresh)[..] else {
        panic!("a full first read");
    };
    let effects = state.update(Action::Listed(
        ticket,
        Ok(Some(Listed {
            candidates: vec![candidate(1, "Kept", 1)],
            sessions: Vec::new(),
            truncated: false,
            revision: Some(revision),
        })),
    ));
    assert!(matches!(effects[..], [Effect::Stats(_)]), "{effects:?}");
    state.update(Action::Stats(Vec::new()));

    state.age_list(LIST_POLL);
    let [Effect::List(ticket, Some(known))] = state.update(Action::Tick)[..] else {
        panic!("a revision check");
    };
    assert_eq!(known, revision);
    let effects = state.update(Action::Listed(ticket, Ok(None)));
    assert_eq!(titles(&state), ["Kept"]);
    assert!(!state.reading());
    assert!(matches!(effects[..], [Effect::Stats(_)]), "{effects:?}");
    state.update(Action::Stats(Vec::new()));

    state.age_list(crate::live_read::FULL_READ_EVERY);
    assert!(
        matches!(state.update(Action::Tick)[..], [Effect::List(_, None)]),
        "a minute after the last full read, the next reads everything"
    );
}

#[test]
fn an_unchanged_page_is_kept_and_read_in_full_once_a_minute() {
    let revision = crate::candidates::Revision {
        epoch: uuid::Uuid::from_u128(9),
        sequence: 5,
    };
    let mut state = State::default();
    state.set_local(true);
    let open = state.update(Action::Open(id(1)));
    let ticket = open
        .iter()
        .find_map(|effect| match effect {
            Effect::Page(page::Effect::Show {
                ticket,
                known: None,
                ..
            }) => Some(*ticket),
            _ => None,
        })
        .expect("opening a candidate performs a full first read");
    let shown_effects = state.update(Action::Page(page::Action::Shown(
        ticket,
        Ok(Some(Box::new(page::Shown {
            candidate: candidate(1, "Kept page", 10),
            timeline: crate::candidates::TimelinePage {
                events: vec![crate::candidates::Event {
                    sequence: 1,
                    at_ms: 10,
                    kind: crate::candidates::EventKind::Comment {
                        session: None,
                        text: "Ready".into(),
                    },
                }],
                earlier: None,
                through_ms: Some(20),
            },
            sessions: Vec::new(),
            revision: Some(revision),
        }))),
    )));
    assert!(
        shown_effects
            .iter()
            .any(|effect| matches!(effect, Effect::Page(page::Effect::MarkViewed { .. })))
    );

    // After PAGE_POLL, the page asks using its known revision; Ok(None) keeps
    // candidate & events, clears reading, and does not re-emit MarkViewed.
    state.age_page(page::PAGE_POLL);
    let poll = state.freshen_page();
    let poll_ticket = poll
        .iter()
        .find_map(|effect| match effect {
            Effect::Page(page::Effect::Show {
                ticket,
                known: Some(known),
                ..
            }) if *known == revision => Some(*ticket),
            _ => None,
        })
        .expect("scheduled poll checks against the known revision");
    let unchanged = state.update(Action::Page(page::Action::Shown(poll_ticket, Ok(None))));
    assert!(
        !unchanged
            .iter()
            .any(|effect| matches!(effect, Effect::Page(page::Effect::MarkViewed { .. }))),
        "unchanged page must not re-mark viewed: {unchanged:?}"
    );
    let page = state.page().unwrap();
    assert!(!page.reading());
    assert_eq!(page.candidate().unwrap().title, "Kept page");
    assert_eq!(page.events().count(), 1);

    // Once FULL_READ_EVERY elapses, the next poll forces a full read (known: None).
    state.age_page(crate::live_read::FULL_READ_EVERY);
    let full = state.freshen_page();
    assert!(
        full.iter()
            .any(|effect| matches!(effect, Effect::Page(page::Effect::Show { known: None, .. }))),
        "page must read in full at least once a minute: {full:?}"
    );
}

#[test]
fn page_stale_notice_offers_try_again_and_defers_during_daemon_outage() {
    let shortcuts = crate::settings::KeyboardShortcuts::default();
    let controls = |state: &State, health: &crate::daemon_health::State| {
        crate::ui_controls::accessibility_probe::control_bounds(
            state.view(false, &shortcuts, health),
            900.0,
        )
        .into_iter()
        .map(|(name, _)| name)
        .collect::<Vec<_>>()
    };

    let mut state = State::default();
    let open = state.update(Action::Open(id(1)));
    let ticket = open
        .iter()
        .find_map(|effect| match effect {
            Effect::Page(page::Effect::Show { ticket, .. }) => Some(*ticket),
            _ => None,
        })
        .unwrap();
    state.update(Action::Page(page::Action::Shown(
        ticket,
        Ok(Some(Box::new(page::Shown {
            candidate: candidate(1, "Loaded", 10),
            timeline: crate::candidates::TimelinePage {
                events: Vec::new(),
                earlier: None,
                through_ms: None,
            },
            sessions: Vec::new(),
            revision: None,
        }))),
    )));

    // 1. Non-outage failure ("database is locked") shows Try again even if the
    // daemon is unreachable; clicking RetryRead starts a Show and switches the
    // button to "Trying again…".
    state.age_page(page::PAGE_POLL);
    let poll_ticket = state
        .freshen_page()
        .iter()
        .find_map(|effect| match effect {
            Effect::Page(page::Effect::Show { ticket, .. }) => Some(*ticket),
            _ => None,
        })
        .unwrap();
    state.update(Action::Page(page::Action::Shown(
        poll_ticket,
        Err("Couldn't view candidates.\ndatabase is locked".into()),
    )));
    let offline = crate::daemon_health::State::Unreachable {
        since: std::time::SystemTime::UNIX_EPOCH,
    };
    let shown = controls(&state, &offline);
    assert!(
        shown.iter().any(|name| name == "Try again"),
        "non-outage error must still offer Try again: {shown:?}"
    );
    let retry = state.update(Action::Page(page::Action::RetryRead));
    let retry_ticket = retry
        .iter()
        .find_map(|effect| match effect {
            Effect::Page(page::Effect::Show { ticket, .. }) => Some(*ticket),
            _ => None,
        })
        .expect("Try again starts a Show read");
    let while_trying = controls(&state, &crate::daemon_health::State::Responsive);
    assert!(
        while_trying.iter().any(|name| name == "Trying again…"),
        "in-flight retry shows Trying again…: {while_trying:?}"
    );

    // 2. Transport failure during a daemon outage defers to the bottom daemon
    // banner and omits the competing Try again button; when daemon_health is
    // Responsive, Try again is still offered.
    state.update(Action::Page(page::Action::Shown(
        retry_ticket,
        Err(
            "Couldn't view candidates.\ncould not connect to the daemon: No such file or directory"
                .into(),
        ),
    )));
    let deferred = controls(&state, &offline);
    assert!(
        !deferred.iter().any(|name| name == "Try again"),
        "outage transport failure defers to daemon banner without competing Try again: {deferred:?}"
    );
    let responsive = controls(&state, &crate::daemon_health::State::Responsive);
    assert!(
        responsive.iter().any(|name| name == "Try again"),
        "without an active outage banner, Try again remains available: {responsive:?}"
    );
}

#[test]
fn recounting_changed_lines_tracks_counted_unchanged_missing_and_avoids_overlap() {
    let mut state = State::default();
    state.set_local(true);
    let [Effect::List(ticket, None)] = state.update(Action::Refresh)[..] else {
        panic!("expected initial list");
    };
    let effects = state.update(Action::Listed(
        ticket,
        Ok(Some(Listed {
            candidates: vec![candidate(1, "One", 1)],
            sessions: Vec::new(),
            truncated: false,
            revision: Some(crate::candidates::Revision {
                epoch: uuid::Uuid::from_u128(3),
                sequence: 1,
            }),
        })),
    ));
    let [Effect::Stats(requests)] = &effects[..] else {
        panic!("expected initial stats request: {effects:?}");
    };
    assert_eq!(requests.len(), 1);
    assert!(requests[0].known.is_none());

    // While counting is in flight, an unchanged list must not start an
    // overlapping Effect::Stats.
    state.age_list(LIST_POLL);
    let [Effect::List(poll_ticket, Some(_))] = state.update(Action::Tick)[..] else {
        panic!("expected revision check");
    };
    let overlapping = state.update(Action::Listed(poll_ticket, Ok(None)));
    assert!(
        !overlapping
            .iter()
            .any(|effect| matches!(effect, Effect::Stats(_))),
        "must not start overlapping stats while counting: {overlapping:?}"
    );

    // Missing marks the candidate unresolved; a subsequent Counted clears it
    // and records tips so the next request carries `known: Some(tips)`.
    state.update(Action::Stats(vec![(id(1), git::Stat::Missing)]));
    state.age_list(LIST_POLL);
    let [Effect::List(poll_ticket, Some(_))] = state.update(Action::Tick)[..] else {
        panic!("expected second revision check");
    };
    let recount = state.update(Action::Listed(poll_ticket, Ok(None)));
    assert!(matches!(&recount[..], [Effect::Stats(_)]), "{recount:?}");
    let tips = git::Tips::of("head-1", "base-1");
    let stat = git::DiffStat {
        files: 2,
        added: 12,
        removed: 3,
    };
    state.update(Action::Stats(vec![(
        id(1),
        git::Stat::Counted(tips.clone(), stat),
    )]));

    state.age_list(LIST_POLL);
    let [Effect::List(poll_ticket, Some(_))] = state.update(Action::Tick)[..] else {
        panic!("expected third revision check");
    };
    let recount = state.update(Action::Listed(poll_ticket, Ok(None)));
    let [Effect::Stats(requests)] = &recount[..] else {
        panic!("expected stats recount: {recount:?}");
    };
    assert_eq!(requests[0].known, Some(tips));
    state.update(Action::Stats(vec![(id(1), git::Stat::Unchanged)]));
}
