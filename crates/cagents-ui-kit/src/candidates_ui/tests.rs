//! The candidates view's list and page, driven as the window drives them.

use std::sync::Arc;

use cosmic::iced::{
    keyboard::{self, Modifiers, key::Named},
    widget::text_editor,
};
use iced_accessibility::accesskit::Role;

use super::{
    rows::tests::{NOW, board, branch, conversation, edited, opened, pull_request},
    *,
};
use crate::{
    agent_execution::Lineage,
    candidates::{
        Author, Event, EventKind, Feedback, FeedbackDelivery, FeedbackDestination, FeedbackReceipt,
        StewardMode, TimelinePage,
    },
    model::TerminalId,
    work::{self, Checks, Column, Item, Size},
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

fn id(n: u128) -> CandidateId {
    uuid::Uuid::from_u128(n)
}

/// The work [`candidate`] files under this number.
fn filed(n: u128) -> CardRef {
    rows::card(&candidate(n, "", 0))
}

/// A board of no projects, from before any [`candidate`] was filed.
fn no_projects() -> Board {
    Board {
        generated_at_unix_ms: 0,
        ..board(&[], Vec::new())
    }
}

/// Two branches of one project, one of another, and one nobody touched for
/// long.
fn two_projects() -> Board {
    let mut old = branch("atlas", "old", "Left alone", 24 * 30);
    old.column = Column::Stale;
    board(
        &["atlas", "comet"],
        vec![
            branch("atlas", "a", "First", 1),
            branch("atlas", "b", "Second", 2),
            old,
            branch("comet", "c", "Third", 3),
        ],
    )
}

/// Reads what was filed again, which the daemon answers with this.
fn read(state: &mut State, answer: Result<Vec<Candidate>, String>) {
    let effects = state.update(Action::Refresh);
    let [Effect::List(ticket, _), ..] = effects[..] else {
        panic!("{effects:?}");
    };
    let answer = answer.map(|candidates| Some(Listed::new(candidates, Vec::new(), None)));
    state.update(Action::Listed(ticket, answer));
}

/// The list of a board's work and of what was filed, once both are read.
fn viewing(board: Board, candidates: Vec<Candidate>) -> State {
    let mut state = State::default();
    state.show_board(Some(&Arc::new(board)));
    read(&mut state, Ok(candidates));
    state
}

/// The list of candidates whose projects aren't open.
fn listed(candidates: Vec<Candidate>) -> State {
    viewing(no_projects(), candidates)
}

/// The list from top to bottom: a project's name after `# `, a row's title,
/// and how many merged and old rows there are.
fn shown(state: &State) -> Vec<String> {
    state
        .lines
        .iter()
        .map(|line| match line {
            Line::Group(group) => match &state.listing.groups[*group].key {
                GroupKey::Project(project) => format!("# {}", state.facts.project_name(project)),
                GroupKey::Kind { pull_request: true } => "# Pull requests".to_owned(),
                GroupKey::Kind {
                    pull_request: false,
                } => "# Local".to_owned(),
                GroupKey::All => "# All".to_owned(),
            },
            Line::Row(row) => state.rows[*row].title.clone(),
            Line::Fold(Fold::Merged) => format!("{} merged", state.listing.merged.len()),
            Line::Fold(Fold::Old) => format!("{} older", state.listing.old.len()),
        })
        .collect()
}

/// The line the keyboard is on.
fn current(state: &State) -> Option<String> {
    state
        .cursor_line()
        .map(|line| shown(state).swap_remove(line))
}

/// The titles selected, in the order they are acted on.
fn picked(state: &State) -> Vec<&str> {
    state
        .selected_rows()
        .into_iter()
        .map(|row| row.title.as_str())
        .collect()
}

fn pressing(key: &str, modifiers: Modifiers) -> keyboard::Event {
    use keyboard::{Key, Location, key};
    let key = match key {
        "Down" => Key::Named(Named::ArrowDown),
        "Up" => Key::Named(Named::ArrowUp),
        "Home" => Key::Named(Named::Home),
        "End" => Key::Named(Named::End),
        "Enter" => Key::Named(Named::Enter),
        "Escape" => Key::Named(Named::Escape),
        character => Key::Character(character.into()),
    };
    keyboard::Event::KeyPressed {
        key: key.clone(),
        modified_key: key,
        physical_key: key::Physical::Unidentified(key::NativeCode::Unidentified),
        location: Location::Standard,
        modifiers,
        text: None,
        repeat: false,
    }
}

/// Presses a key the view answers, and does what it asks for.
fn press(state: &mut State, key: &str, modifiers: Modifiers) -> Vec<Effect> {
    let action = state
        .key(&pressing(key, modifiers))
        .unwrap_or_else(|| panic!("{key} is left to the window"));
    state.update(action)
}

/// The list of [`two_projects`], opened from the Work section of a
/// conversation that has done `work`.
fn from_chat(work: ConversationPullRequests) -> State {
    let mut state = viewing(two_projects(), Vec::new());
    state.show_only(Only::Conversation(session(9)));
    state.show_chat(
        Some(("Rounding tiles", Provider::Claude)),
        Some(&Arc::new(work)),
    );
    state
}

fn merged(number: u64, title: &str) -> crate::work::PullRequest {
    crate::work::PullRequest {
        state: crate::work::PullRequestState::Merged,
        ..pull_request(number, title)
    }
}

/// A conversation's work follows the conversation: what narrowed the list
/// before lets go, work it starts later joins, and leaving it by the keyboard
/// keeps the row the keyboard was on.
#[test]
fn a_conversations_work_is_listed_alone_until_the_person_leaves_it() {
    let none = Modifiers::empty();
    let second = branch("atlas", "b", "Second", 2);
    let third = branch("comet", "c", "Third", 3);
    let did = |worktrees| {
        conversation(
            vec![opened("something", merged(41, "Turn the map"))],
            worktrees,
        )
    };
    let mut state = viewing(two_projects(), Vec::new());
    state.update(Action::Query("nothing like it".into()));
    state.show_only(Only::Conversation(session(9)));
    assert!(state.filter.query.is_empty());
    assert_eq!(state.chat(), Some(session(9)));
    assert!(!state.ready(), "the daemon has yet to say what it did");

    // Before it has read what the chat wrote, the daemon names nothing.
    let unread = ConversationPullRequests {
        transcript: TranscriptCoverage::Pending,
        ..conversation(Vec::new(), Vec::new())
    };
    let named = Some(("Rounding tiles", Provider::Claude));
    state.show_chat(named, Some(&Arc::new(unread.clone())));
    assert!(!state.ready());
    state.show_chat(named, Some(&Arc::new(did(vec![edited(&second, None)]))));
    assert!(state.ready());
    assert_eq!(shown(&state), ["Second", "1 merged"]);
    assert_eq!(current(&state).as_deref(), Some("Second"));
    let controls = header_controls(&state);
    for name in ["Open the chat Rounding tiles", "Show everything"] {
        assert!(controls.iter().any(|found| found == name), "{controls:?}");
    }

    // It goes on, and a daemon that starts again takes none of it back.
    let more = did(vec![edited(&third, None), edited(&second, None)]);
    state.show_chat(None, Some(&Arc::new(more)));
    state.show_chat(None, Some(&Arc::new(unread)));
    let listed = ["# atlas", "Second", "# comet", "Third", "1 merged"];
    assert_eq!(shown(&state), listed);

    // A merged pull request opens, but there is nothing here to select.
    press(&mut state, "End", none);
    press(&mut state, "Enter", none);
    press(&mut state, "Down", none);
    assert_eq!(current(&state).as_deref(), Some("Turn the map"));
    press(&mut state, " ", none);
    assert!(picked(&state).is_empty());
    let effects = press(&mut state, "Enter", none);
    assert!(
        matches!(
            &effects[..],
            [Effect::OpenPullRequest { number: 41, url, .. }] if url.ends_with("/pull/41")
        ),
        "{effects:?}"
    );
    state.update(Action::SelectAll);
    assert_eq!(picked(&state), ["Second", "Third"]);

    // Escape lets go of the selection first, then of the conversation.
    press(&mut state, "Home", none);
    press(&mut state, "Escape", none);
    assert_eq!(state.chat(), Some(session(9)));
    press(&mut state, "Escape", none);
    assert_eq!(state.chat(), None);
    assert_eq!(
        shown(&state),
        ["# atlas", "First", "Second", "# comet", "Third", "1 older"]
    );
    assert_eq!(current(&state).as_deref(), Some("Second"));
    assert!(state.key(&pressing("Escape", none)).is_none());
}

/// A conversation that only has merged work shows it, rather than a line that
/// folds everything away.
#[test]
fn a_conversations_merged_work_shows_when_there_is_nothing_else() {
    let mut state = from_chat(conversation(
        vec![opened("something", merged(41, "Turn the map"))],
        Vec::new(),
    ));
    assert_eq!(shown(&state), ["1 merged", "Turn the map"]);
    state.update(Action::ShowRest { typing: true });
    assert_eq!(state.chat(), None);

    // More of its work joins what the person is reading.
    let mut state = from_chat(conversation(
        vec![opened("something", merged(41, "Turn the map"))],
        Vec::new(),
    ));
    let second = branch("atlas", "b", "Second", 2);
    state.show_chat(
        None,
        Some(&Arc::new(conversation(
            vec![opened("something", merged(41, "Turn the map"))],
            vec![edited(&second, None)],
        ))),
    );
    assert_eq!(shown(&state), ["Second", "1 merged", "Turn the map"]);

    let nothing = from_chat(conversation(Vec::new(), Vec::new()));
    assert!(
        accessible_nodes(&nothing)
            .iter()
            .any(|node| node.node().label() == Some("This chat has no work yet"))
    );
}

/// A row opens the pull request it is listed as, whatever became of that. A
/// branch with commits made since one was closed is work of its own.
#[test]
fn a_closed_pull_request_opens_from_the_row_that_shows_it() {
    let mut closed = branch("atlas", "a", "First", 1);
    closed.pull_request = Some(work::PullRequest {
        state: work::PullRequestState::Closed,
        ..pull_request(12, "Turn the map")
    });
    let mut went_on = branch("atlas", "b", "Second", 2);
    went_on.pull_request = Some(work::PullRequest {
        contains_local_head: false,
        ..closed.pull_request.clone().unwrap()
    });
    let did = conversation(
        Vec::new(),
        vec![edited(&closed, None), edited(&went_on, None)],
    );
    let mut state = viewing(
        board(&["atlas"], vec![closed.clone(), went_on.clone()]),
        Vec::new(),
    );
    state.show_only(Only::Conversation(session(9)));
    state.show_chat(None, Some(&Arc::new(did)));
    let effects = state.update(Action::Click(CardRef::of(&closed)));
    assert!(
        matches!(
            &effects[..],
            [
                Effect::LeaveKeyboardOn(_),
                Effect::OpenPullRequest { number: 12, .. }
            ]
        ),
        "{effects:?}"
    );
    let went_on = CardRef::of(&went_on);
    let effects = state.update(Action::Click(went_on.clone()));
    assert!(
        matches!(&effects[..], [Effect::LeaveKeyboardOn(_), Effect::Show(card)] if *card == went_on),
        "{effects:?}"
    );
}

/// A pull request GitHub hasn't been asked about is still one.
#[test]
fn a_pull_request_not_read_yet_is_no_branch_only_here() {
    let state = from_chat(conversation(
        vec![crate::work::ConversationPullRequest {
            pull_request: None,
            ..opened("something", pull_request(9, "Unread"))
        }],
        Vec::new(),
    ));
    let names: Vec<_> = accessible_nodes(&state)
        .iter()
        .filter(|node| node.node().role() == Role::ListBoxOption)
        .filter_map(|node| node.node().label().map(str::to_owned))
        .collect();
    assert_eq!(names, ["Open Pull request #9, pull request #9"]);
}

/// Opened for a project, the list lets go of a conversation's work and of the
/// filters that would hide some of the project's.
#[test]
fn a_projects_work_is_listed_alone() {
    let mut state = from_chat(conversation(Vec::new(), Vec::new()));
    state.update(Action::PullRequests(PullRequestFilter::With));
    let effects = state.show_only(Only::Project("/comet/.git".into()));
    assert!(
        effects.iter().any(|effect| matches!(
            effect,
            Effect::SavePullRequestFilter(PullRequestFilter::Any)
        )),
        "{effects:?}"
    );
    assert_eq!(state.chat(), None);
    assert_eq!(shown(&state), ["Third"]);
}

/// Before both the board and what was filed are read, a list of either would
/// move under the person as the other came. When what was filed can't be
/// read, the branches and pull requests are still there to go through, and
/// the header says what is missing.
#[test]
fn the_list_waits_for_what_was_filed_and_goes_on_without_it_when_it_cannot_be_read() {
    let mut state = State::default();
    let Some(Effect::List(ticket, _)) = state.freshen() else {
        panic!("the first read is due");
    };
    state.show_board(Some(&Arc::new(two_projects())));
    assert!(!state.ready());
    state.update(Action::Listed(
        ticket,
        Err("The daemon is restarting.".into()),
    ));
    assert!(state.ready());
    let work = ["# atlas", "First", "Second", "# comet", "Third", "1 older"];
    assert_eq!(shown(&state), work);
    let controls = header_controls(&state);
    assert!(
        controls.iter().any(|name| name == "Try again"),
        "{controls:?}"
    );

    // Once it is read, what was filed names its work and nothing moves, and
    // the notice goes.
    let filed = Candidate {
        project: "/atlas/.git".into(),
        branch: "b".into(),
        ..candidate(1, "Second, as it was filed", NOW)
    };
    read(&mut state, Ok(vec![filed]));
    assert_eq!(
        shown(&state),
        [
            "# atlas",
            "First",
            "Second, as it was filed",
            "# comet",
            "Third",
            "1 older",
        ]
    );
    let controls = header_controls(&state);
    assert!(
        !controls.iter().any(|name| name == "Try again"),
        "{controls:?}"
    );
}

#[test]
fn a_read_overtaken_by_a_newer_one_is_dropped_and_none_is_doubled() {
    let mut state = State::default();
    state.show_board(Some(&Arc::new(no_projects())));
    let [Effect::List(first, _)] = state.update(Action::Refresh)[..] else {
        panic!("a read");
    };
    // The poll firing while the read is out asks for nothing more.
    assert!(state.update(Action::Refresh).is_empty());
    let answer = |candidate| Ok(Some(Listed::new(vec![candidate], Vec::new(), None)));
    state.update(Action::Listed(
        Ticket::outdated(),
        answer(candidate(1, "Stale", 1)),
    ));
    assert!(shown(&state).is_empty());
    assert!(state.reading());
    state.update(Action::Listed(first, answer(candidate(2, "Current", 2))));
    assert_eq!(shown(&state), ["Current"]);
    assert!(!state.reading());
}

#[test]
fn the_keyboard_walks_the_work_and_the_line_of_old_rows() {
    let none = Modifiers::empty();
    let mut state = viewing(two_projects(), Vec::new());
    // The first key finds the first row, a project's name is no stop, and a
    // key past the end stays there.
    let mut walked = Vec::new();
    for _ in 0..5 {
        press(&mut state, "Down", none);
        walked.extend(current(&state));
    }
    assert_eq!(walked, ["First", "Second", "Third", "1 older", "1 older"]);
    press(&mut state, "Home", none);
    assert_eq!(current(&state).as_deref(), Some("First"));
    press(&mut state, "End", none);
    assert_eq!(current(&state).as_deref(), Some("1 older"));

    // Enter there lists the old rows and scrolls until they show, and folds
    // them away again.
    let effects = press(&mut state, "Enter", none);
    assert!(
        matches!(effects[..], [Effect::RevealAfter(_)]),
        "{effects:?}"
    );
    assert_eq!(shown(&state)[5..], ["1 older", "Left alone"]);
    let effects = press(&mut state, "Enter", none);
    assert!(matches!(effects[..], [Effect::Reveal(_)]), "{effects:?}");
    assert_eq!(shown(&state)[5..], ["1 older"]);

    // On a row it opens the work, and the keyboard stays in the list.
    press(&mut state, "Up", none);
    let effects = press(&mut state, "Enter", none);
    let third = CardRef::of(&branch("comet", "c", "Third", 3));
    assert!(
        matches!(&effects[..], [Effect::Show(card)] if *card == third),
        "{effects:?}"
    );
    assert_eq!(current(&state).as_deref(), Some("Third"));
}

#[test]
fn leaving_a_page_returns_the_keyboard_to_its_row() {
    let none = Modifiers::empty();
    let long_ago = Candidate {
        project: "/atlas/.git".into(),
        branch: "old".into(),
        ..candidate(1, "Filed long ago", 1)
    };
    let third = Candidate {
        project: "/comet/.git".into(),
        branch: "c".into(),
        ..candidate(2, "Third", NOW)
    };
    let mut state = viewing(two_projects(), vec![long_ago, third]);
    press(&mut state, "Down", none);
    let effects = state.open_page(id(2));
    assert_eq!(state.page().map(Page::id), Some(id(2)));
    assert!(
        effects
            .iter()
            .any(|effect| matches!(effect, Effect::Page(page::Effect::Show { .. }))),
        "{effects:?}"
    );
    // On a page, c writes feedback and an arrow is not the list's.
    assert!(matches!(
        state.key(&pressing("c", none)),
        Some(Action::Page(page::Action::FocusComposer))
    ));
    assert!(state.key(&pressing("Down", none)).is_none());

    let effects = state.update(Action::Page(page::Action::Back));
    assert!(state.page().is_none());
    assert!(matches!(effects[..], [Effect::Reveal(_)]), "{effects:?}");
    assert_eq!(current(&state).as_deref(), Some("Third"));

    // A row folded away is unfolded to come back to.
    state.open_page(id(1));
    let effects = state.update(Action::Back);
    assert!(matches!(effects[..], [Effect::Reveal(_)]), "{effects:?}");
    assert_eq!(current(&state).as_deref(), Some("Filed long ago"));
}

/// What is typed finds work and Enter opens the first that matches. The
/// field gives the row the keyboard was on back once it is empty.
#[test]
fn typing_finds_work_and_enter_opens_the_first() {
    let mut state = viewing(two_projects(), Vec::new());
    state.update(Action::Step(1));
    // As the project's name does.
    state.update(Action::Query("s".into()));
    assert_eq!(shown(&state), ["First", "Second", "1 older"]);
    let effects = state.update(Action::OpenCurrent);
    let first = CardRef::of(&branch("atlas", "a", "First", 1));
    assert!(
        matches!(&effects[..], [Effect::Show(card)] if *card == first),
        "{effects:?}"
    );

    // With nothing else to show, the old rows that match are not folded.
    state.update(Action::Query("alone".into()));
    assert_eq!(shown(&state), ["1 older", "Left alone"]);
    let effects = state.update(Action::OpenCurrent);
    let old = CardRef::of(&branch("atlas", "old", "Left alone", 24 * 30));
    assert!(
        matches!(&effects[..], [Effect::Show(card)] if *card == old),
        "{effects:?}"
    );
    state.update(Action::Query("nothing like it".into()));
    assert!(shown(&state).is_empty());
    assert!(state.update(Action::OpenCurrent).is_empty());

    // Escape empties the field, then leaves it for the list.
    state.update(Action::Query("third".into()));
    state.update(Action::Step(1));
    let effects = state.update(Action::ClearFilter);
    assert!(matches!(effects[..], [Effect::Focus(_)]), "{effects:?}");
    assert_eq!(shown(&state).len(), 6);
    assert_eq!(current(&state).as_deref(), Some("Third"));
    let effects = state.update(Action::ClearFilter);
    assert!(matches!(effects[..], [Effect::Reveal(_)]), "{effects:?}");
}

/// With nothing listed, the view says what was looked for, or which choices
/// leave nothing. Work that only those hide is one press away, and what is
/// typed stays.
#[test]
fn an_empty_list_says_what_hides_the_work_and_offers_it_again() {
    let says = |state: &State, words: &str| {
        accessible_nodes(state)
            .iter()
            .any(|node| node.node().label() == Some(words))
    };
    let mut state = viewing(two_projects(), Vec::new());
    state.update(Action::Query("no such thing".into()));
    assert!(says(&state, "Nothing matches “no such thing”"));
    assert!(!says(&state, "Show all"), "there is nothing more to show");

    let project = |name: &str| Action::Project(Some(format!("/{name}/.git").into()));
    let with = || Action::PullRequests(PullRequestFilter::With);
    let without = || Action::PullRequests(PullRequestFilter::Without);
    for (choices, words) in [
        (vec![with()], "Nothing with a pull request"),
        (vec![Action::WorkedOn(true)], "Nothing being worked on"),
        (
            vec![Action::WorkedOn(true), without()],
            "Nothing matches these filters",
        ),
        (
            vec![project("atlas"), with()],
            "Nothing with a pull request in atlas",
        ),
        (vec![project("empty")], "Nothing in empty"),
    ] {
        let mut state = viewing(two_projects(), Vec::new());
        for choice in choices {
            state.update(choice);
        }
        assert!(shown(&state).is_empty(), "{words}");
        assert!(says(&state, words), "{words}");
        assert!(says(&state, "Show all"), "{words}");
        state.update(Action::ShowAll);
        assert_eq!(shown(&state).len(), 6, "{words}");
    }

    // The keyboard goes on in the list, and the choice the Worktrees view
    // shares is let go of there too.
    let mut state = viewing(two_projects(), Vec::new());
    state.update(with());
    state.update(Action::Query("third".into()));
    assert!(says(&state, "Nothing matches “third”"));
    let effects = state.update(Action::ShowAll);
    assert!(
        matches!(
            effects[..],
            [
                Effect::Reveal(_),
                Effect::SavePullRequestFilter(PullRequestFilter::Any)
            ]
        ),
        "{effects:?}"
    );
    assert_eq!(shown(&state), ["Third"]);
    assert_eq!(current(&state).as_deref(), Some("Third"));
}

/// While someone goes through the list, work that changes stays where it is
/// and new work joins the end of its project. It is put in order again when
/// they come back to it.
#[test]
fn rows_hold_their_places_until_the_person_comes_back() {
    let mut state = viewing(two_projects(), Vec::new());
    state.update(Action::Step(1));
    state.update(Action::Step(1));
    assert_eq!(current(&state).as_deref(), Some("Second"));
    let changed = board(
        &["atlas", "comet"],
        vec![
            branch("atlas", "d", "Fourth", 0),
            branch("atlas", "b", "Second", 0),
            branch("atlas", "a", "First", 1),
            branch("comet", "c", "Third", 3),
        ],
    );
    state.show_board(Some(&Arc::new(changed)));
    assert_eq!(
        shown(&state),
        ["# atlas", "First", "Second", "Fourth", "# comet", "Third"]
    );
    assert_eq!(current(&state).as_deref(), Some("Second"));

    // The row under the keyboard is landed elsewhere: it stays in its place.
    let landed = board(
        &["atlas", "comet"],
        vec![
            branch("atlas", "d", "Fourth", 0),
            branch("atlas", "a", "First", 1),
            branch("comet", "c", "Third", 3),
        ],
    );
    state.show_board(Some(&Arc::new(landed)));
    assert_eq!(current(&state).as_deref(), Some("Fourth"));

    // Left with some selected, they are found as they were.
    state.update(Action::ToggleCurrent);
    state.shown_again(true);
    assert_eq!(shown(&state)[..3], ["# atlas", "First", "Fourth"]);
    state.update(Action::ClearSelection);
    state.shown_again(true);
    assert_eq!(shown(&state)[..3], ["# atlas", "Fourth", "First"]);
}

/// What a screen reader finds in the list as `state` draws it.
fn accessible_nodes(state: &State) -> Vec<iced_accessibility::A11yNode> {
    use cosmic::iced::advanced::{Layout, layout, mouse, widget::Tree};
    let work = work_ui::State::default();
    let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let mut element = state.view(&work, false, &crate::daemon_health::State::Responsive);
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
/// a list box that says whether it is selected and where it is among them
/// all, and is the same node each time the list is drawn: a node made anew
/// for each frame would be focus moving to a new control.
#[test]
fn the_rows_are_options_the_keyboard_moves_through_and_keep_their_node() {
    use iced_accessibility::{A11yId, accesskit::NodeId};
    let mut state = viewing(two_projects(), Vec::new());
    state.update(Action::Step(1));
    let effects = state.update(Action::Step(1));
    let focused = match effects.as_slice() {
        [Effect::Reveal(id)] => NodeId::from(A11yId::from(id.clone())),
        effects => panic!("{effects:?}"),
    };
    state.update(Action::ToggleCurrent);
    let nodes = accessible_nodes(&state);
    let list = nodes
        .iter()
        .find(|node| node.node().role() == Role::ListBox)
        .expect("the rows sit in a list box");
    assert_eq!(list.node().label(), Some("Candidates"));
    // The projects' names are no options.
    let options = nodes
        .iter()
        .filter(|node| node.node().role() == Role::ListBoxOption)
        .collect::<Vec<_>>();
    assert_eq!(options.len(), 4);
    for (index, option) in options.iter().enumerate() {
        let node = option.node();
        assert_eq!(node.is_selected(), Some(index == 1));
        assert_eq!(node.position_in_set(), Some(index));
        assert_eq!(node.size_of_set(), Some(4));
    }
    // The control the keyboard focused is the second option's node, and it
    // stays that node when the list is drawn again.
    assert_eq!(NodeId::from(options[1].id().clone()), focused);
    let again = accessible_nodes(&state);
    assert!(again.iter().any(|node| {
        NodeId::from(node.id().clone()) == focused && node.node().is_selected() == Some(true)
    }));
}

/// Beneath its title a row says what holds its work up before what it is
/// about, and only while GitHub's word on it is recent. A screen reader
/// hears the row as it is drawn.
#[test]
fn a_row_says_what_holds_its_work_up_before_what_it_is_about() {
    let name = |item: &Item| {
        let state = viewing(board(&["atlas"], vec![item.clone()]), Vec::new());
        accessible_nodes(&state)
            .iter()
            .find(|node| node.node().role() == Role::ListBoxOption)
            .and_then(|node| node.node().label().map(str::to_owned))
            .expect("the row")
    };
    let mut item = branch("atlas", "feat/labels", "wip", 2);
    let local = name(&item);
    assert!(local.starts_with("Open wip, local, "), "{local}");

    item.summary = Some("Labels stay upright while the map turns.".to_owned());
    item.pull_request = Some(work::PullRequest {
        checks: Some(Checks {
            passed: 3,
            ..Checks::default()
        }),
        size: Some(Size {
            additions: 40,
            deletions: 2,
            files: 3,
        }),
        read: Some(work::Read {
            at_unix_ms: NOW,
            reader: 1,
        }),
        ..pull_request(48, "Keep labels upright")
    });
    let passing = name(&item);
    assert!(
        passing.starts_with(
            "Open Keep labels upright, open pull request #48, \
             Labels stay upright while the map turns., Checks: 3 passed, \
             3 files, 40 lines added, 2 lines removed, "
        ),
        "{passing}"
    );
    let set = |item: &mut Item, change: fn(&mut work::PullRequest)| {
        change(item.pull_request.as_mut().unwrap());
    };
    set(&mut item, |pull_request| {
        pull_request.checks.as_mut().unwrap().failed = 2;
    });
    let failing = name(&item);
    assert!(
        failing.contains("#48, 2 checks fail, Checks: 2 failing, 3 passed, 3 files"),
        "{failing}"
    );
    set(&mut item, |pull_request| {
        pull_request.mergeable = Some(false);
    });
    let conflicting = name(&item);
    assert!(
        conflicting.contains("#48, Has merge conflicts, Checks: 2 failing, 3 passed, 3 files"),
        "{conflicting}"
    );
    item.sessions = vec![work::Session {
        id: TerminalId::new(),
        provider: Some(Provider::Claude),
        title: None,
        state: ActivityState::Question,
    }];
    let asking = name(&item);
    assert!(
        asking.contains("#48, Waiting for your answer, Has merge conflicts, Checks: "),
        "{asking}"
    );

    // Nothing says it still conflicts.
    item.sessions.clear();
    set(&mut item, |pull_request| pull_request.read = None);
    let lapsed = name(&item);
    assert!(lapsed.contains(", Labels stay upright"), "{lapsed}");
}

/// A page on `candidate`, read once.
fn page_on(candidate: Candidate, events: Vec<Event>) -> State {
    let id = candidate.id;
    let mut state = listed(vec![candidate.clone()]);
    let ticket = state
        .open_page(id)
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
    let opened = state.open_page(id);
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
    let mut opened = branch("atlas", "b", "wip", 2);
    opened.pull_request = Some(pull_request(48, "Keep labels upright"));
    let board = board(&["atlas"], vec![branch("atlas", "a", "First", 1), opened]);
    let mut state = viewing(board, Vec::new());
    let effects = state.update(Action::PullRequests(PullRequestFilter::With));
    assert!(matches!(
        effects[..],
        [Effect::SavePullRequestFilter(PullRequestFilter::With)]
    ));
    assert_eq!(shown(&state), ["Keep labels upright"]);
    state.set_pull_request_filter(PullRequestFilter::Without);
    assert_eq!(shown(&state), ["First"]);
}

/// What the Display menu changes is remembered, and only a change of order
/// moves the rows. The menu stays open for the next switch.
#[test]
fn the_display_menu_sorts_groups_and_remembers() {
    let mut state = viewing(two_projects(), Vec::new());
    state.update(Action::DisplayMenu(true));
    let saved = |effects: Vec<Effect>| match <[Effect; 1]>::try_from(effects) {
        Ok([Effect::SaveDisplay(display)]) => display,
        effects => panic!("{effects:?}"),
    };
    let display = saved(state.update(Action::Group(CandidateGroup::None)));
    assert_eq!(display.group, CandidateGroup::None);
    assert_eq!(shown(&state), ["First", "Second", "Third", "1 older"]);

    // The sort in use turns around when pressed again, and another starts
    // the way it reads.
    let display = saved(state.update(Action::Sort(CandidateSort::Changed)));
    assert!(display.reversed);
    assert_eq!(shown(&state), ["Third", "Second", "First", "1 older"]);
    let display = saved(state.update(Action::Sort(CandidateSort::Size)));
    assert!(!display.reversed);

    let display = saved(state.update(Action::Show(CandidateProperty::Lines, false)));
    assert!(!display.shows(CandidateProperty::Lines));
    let display = saved(state.update(Action::Show(CandidateProperty::Lines, true)));
    assert!(display.properties.is_empty(), "as it is from the start");
    assert_eq!(state.menu, Some(DISPLAY_CONTROL_ID));

    // A fresh list takes what was remembered.
    let mut again = viewing(two_projects(), Vec::new());
    again.set_display(&CandidatesDisplay {
        reversed: true,
        ..CandidatesDisplay::default()
    });
    assert_eq!(
        shown(&again),
        ["# atlas", "Second", "First", "# comet", "Third", "1 older"]
    );
}

/// A row says what its properties show, to a screen reader as well.
#[test]
fn a_row_says_the_properties_that_are_on() {
    let mut item = branch("atlas", "feat/labels", "wip", 2);
    item.sessions = vec![work::Session {
        id: TerminalId::new(),
        provider: Some(Provider::Claude),
        title: None,
        state: ActivityState::Idle,
    }];
    item.pull_request = Some(work::PullRequest {
        review: Some(work::Review::Approved),
        size: Some(Size {
            additions: 40,
            deletions: 2,
            files: 3,
        }),
        read: Some(work::Read {
            at_unix_ms: NOW,
            reader: 1,
        }),
        created_at: Some("2026-11-30T00:00:00Z".to_owned()),
        ..pull_request(48, "Keep labels upright")
    });
    let mut state = viewing(board(&["atlas"], vec![item]), Vec::new());
    let name = |state: &State| {
        accessible_nodes(state)
            .iter()
            .find(|node| node.node().role() == Role::ListBoxOption)
            .and_then(|node| node.node().label().map(str::to_owned))
            .expect("the row")
    };
    let extras = ["feat/labels · Claude", "Approved", "Started "];
    let plain = name(&state);
    assert!(plain.contains("3 files"), "{plain}");
    for extra in extras {
        assert!(!plain.contains(extra), "{plain}");
    }
    // Which pull request it is, once, whether or not its number has a column.
    assert_eq!(plain.matches("#48").count(), 1, "{plain}");
    for property in CandidateProperty::ALL {
        state.update(Action::Show(property, !property.default_shown()));
    }
    let other = name(&state);
    assert!(!other.contains("3 files"), "{other}");
    assert!(!other.contains("lines added"), "{other}");
    assert_eq!(other.matches("#48").count(), 1, "{other}");
    for extra in extras {
        assert!(other.contains(extra), "{other}");
    }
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
    state.open_page(first.id);
    let left = state.page_visit().expect("a page is open");
    state.update(Action::Back);
    state.open_page(second.id);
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
    state.open_page(id(1));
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
    let results = (1..=6)
        .map(|n| {
            (
                id(n),
                Err("Couldn't change candidates.\ndatabase is locked".to_owned()),
            )
        })
        .collect();
    let effects = state.update(Action::Dismissed {
        delete_worktrees: false,
        results,
    });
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
    state.open_page(first.id);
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
    state.open_page(first.id);
    assert_eq!(state.page().unwrap().composer_text().trim(), "");
}

#[test]
fn escape_closes_a_page_menu_before_leaving_the_page() {
    let mut state = page_on(candidate(1, "Fix", 100), Vec::new());
    state.update(Action::Page(page::Action::DestinationMenu(true)));
    let escape = pressing("Escape", Modifiers::empty());
    assert!(matches!(
        state.key(&escape),
        Some(Action::Page(page::Action::Dismiss(_)))
    ));
    state.update(state.key(&escape).unwrap());
    assert!(matches!(state.key(&escape), Some(Action::Back)));
}

/// Six open candidates, newest first: 1 is the newest.
fn six_candidates() -> Vec<Candidate> {
    (1..=6)
        .map(|n| candidate(n, &format!("Candidate {n}"), 1_000 - n as u64))
        .collect()
}

fn inbox() -> State {
    listed(six_candidates())
}

#[test]
fn the_keyboard_selects_rows_ranges_and_everything_listed_and_escape_clears() {
    let none = Modifiers::empty();
    let mut state = viewing(two_projects(), Vec::new());
    // Space before the keyboard has moved takes the first row.
    press(&mut state, " ", none);
    assert_eq!(picked(&state), ["First"]);
    // Shift with an arrow selects as it walks, past what is no row.
    for _ in 0..3 {
        press(&mut state, "Down", Modifiers::SHIFT);
    }
    assert_eq!(current(&state).as_deref(), Some("1 older"));
    assert_eq!(picked(&state), ["First", "Second", "Third"]);
    // Space again takes the row under the keyboard out.
    press(&mut state, "Up", none);
    press(&mut state, " ", none);
    assert_eq!(picked(&state), ["First", "Second"]);
    // Ctrl+A selects every row listed, which those folded away are not.
    press(&mut state, "a", Modifiers::CTRL);
    assert_eq!(picked(&state), ["First", "Second", "Third"]);
    press(&mut state, "Escape", none);
    assert!(picked(&state).is_empty());
    assert!(
        state.key(&pressing("Escape", none)).is_none(),
        "Escape with nothing selected is left to the window"
    );
}

#[test]
fn a_projects_mark_selects_all_of_its_rows_and_lets_them_go() {
    let mut state = viewing(two_projects(), Vec::new());
    let mark = |state: &mut State, project: &str| {
        state.update(Action::CheckGroup(GroupKey::Project(project.into())));
    };
    state.update(Action::Step(1));
    state.update(Action::ToggleCurrent);
    mark(&mut state, "/atlas/.git");
    assert_eq!(picked(&state), ["First", "Second"]);
    mark(&mut state, "/comet/.git");
    assert_eq!(picked(&state), ["First", "Second", "Third"]);
    mark(&mut state, "/atlas/.git");
    assert_eq!(picked(&state), ["Third"]);
}

#[test]
fn a_click_opens_and_ctrl_or_shift_clicks_select() {
    let mut state = inbox();
    state.set_modifiers(Modifiers::CTRL);
    let effects = state.update(Action::Click(filed(2)));
    assert!(
        matches!(&effects[..], [Effect::LeaveKeyboardOn(row)] if *row == row_id(&filed(2))),
        "a Ctrl-click never opens: {effects:?}"
    );
    state.set_modifiers(Modifiers::SHIFT);
    state.update(Action::Click(filed(4)));
    assert_eq!(state.selected(), [filed(2), filed(3), filed(4)]);
    state.set_modifiers(Modifiers::CTRL);
    state.update(Action::Click(filed(3)));
    assert_eq!(state.selected(), [filed(2), filed(4)]);
    state.set_modifiers(Modifiers::empty());
    let effects = state.update(Action::Click(filed(5)));
    assert!(
        matches!(
            &effects[..],
            [Effect::LeaveKeyboardOn(row), Effect::Show(card)]
                if *row == row_id(&filed(5)) && *card == filed(5)
        ),
        "{effects:?}"
    );
    assert_eq!(
        state.selected(),
        [filed(2), filed(4)],
        "opening work keeps the selection"
    );
}

#[test]
fn the_selection_outlasts_reads_and_filters_and_drops_what_is_gone() {
    let mut state = inbox();
    for n in [1, 4, 5] {
        state.update(Action::Check(filed(n)));
    }
    // The next read: 4 was dismissed elsewhere, and a new candidate came.
    let mut candidates = six_candidates();
    candidates[3].state = CandidateState::Discarded;
    candidates.push(candidate(7, "Arrived", 2_000));
    read(&mut state, Ok(candidates));
    assert_eq!(state.selected(), [filed(1), filed(5)]);

    // A filter hides rows without letting them go: they follow those listed.
    state.update(Action::Query("candidate 5".into()));
    assert_eq!(shown(&state), ["Candidate 5"]);
    assert_eq!(state.selected(), [filed(5), filed(1)]);
}

/// A candidate queued before stewarding was a prompt is still there to
/// dismiss. One the daemon refuses stays selected, to look at and try again.
#[test]
fn dismissing_takes_what_is_open_one_batch_at_a_time_and_keeps_refusals_selected() {
    let mut filed_ones = six_candidates();
    filed_ones[1].state = CandidateState::Queued {
        mode: StewardMode::Merge,
        attempt: uuid::Uuid::from_u128(9),
    };
    let mut state = listed(filed_ones);
    state.update(Action::SelectAll);
    let effects = state.update(Action::DismissSelected);
    let [Effect::ConfirmDismiss(targets)] = &effects[..] else {
        panic!("{effects:?}");
    };
    let ids: Vec<_> = targets.iter().map(|target| target.id).collect();
    assert_eq!(ids, (1..=6).map(id).collect::<Vec<_>>());
    let confirmed = || Action::DismissConfirmed {
        ids: ids.clone(),
        delete_worktrees: false,
    };
    assert!(matches!(
        state.update(confirmed())[..],
        [Effect::Discard { .. }]
    ));
    assert!(state.update(confirmed()).is_empty(), "one batch at a time");
    let results = (1..=6)
        .map(|n| {
            let mut dismissed = candidate(n, "Dismissed", 1);
            dismissed.state = CandidateState::Discarded;
            let refused = || Err("The daemon refused".to_owned());
            (
                id(n),
                if n == 3 {
                    refused()
                } else {
                    Ok(Box::new(dismissed))
                },
            )
        })
        .collect();
    let effects = state.update(Action::Dismissed {
        delete_worktrees: false,
        results,
    });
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
        text.starts_with("Dismissed 5 of 6 candidates. The other stays selected."),
        "{text}"
    );
    assert_eq!(state.selected(), [filed(3)]);
}

#[test]
fn dragging_down_the_marks_selects_the_rows_passed() {
    let mut state = viewing(two_projects(), Vec::new());
    let card = |project, name| CardRef::of(&branch(project, name, "", 0));
    state.update(Action::Check(card("atlas", "a")));
    // Past the name of another project, and back.
    state.update(Action::CheckTo(card("comet", "c")));
    assert_eq!(picked(&state), ["First", "Second", "Third"]);
    state.update(Action::CheckTo(card("atlas", "b")));
    assert_eq!(picked(&state), ["First", "Second"]);
    assert_eq!(current(&state).as_deref(), Some("Second"));
    let effects = state.update(Action::CheckEnd);
    assert!(
        matches!(&effects[..], [Effect::LeaveKeyboardOn(row)] if *row == row_id(&card("atlas", "b"))),
        "{effects:?}"
    );
    state.update(Action::CheckTo(card("comet", "c")));
    assert_eq!(picked(&state), ["First", "Second"], "the drag was over");

    // A press with Shift takes a range, which moving on leaves alone.
    state.set_modifiers(Modifiers::SHIFT);
    state.update(Action::Check(card("comet", "c")));
    state.update(Action::CheckTo(card("atlas", "b")));
    assert_eq!(picked(&state), ["First", "Second", "Third"]);
}

/// Shift with the arrows selects from the row it began on to the one it
/// reaches, so going back lets rows go, but not those selected before.
#[test]
fn shift_and_the_arrows_select_up_to_the_row_reached() {
    let (none, shift) = (Modifiers::empty(), Modifiers::SHIFT);
    let mut state = viewing(two_projects(), Vec::new());
    press(&mut state, "End", none);
    press(&mut state, "Up", none);
    press(&mut state, " ", none);
    assert_eq!(picked(&state), ["Third"]);
    press(&mut state, "Home", none);
    press(&mut state, "Down", shift);
    press(&mut state, "Down", shift);
    assert_eq!(picked(&state), ["First", "Second", "Third"]);
    press(&mut state, "Up", shift);
    press(&mut state, "Up", shift);
    assert_eq!(picked(&state), ["First", "Third"]);
    // On to the line that folds the old rows away, and back.
    press(&mut state, "End", shift);
    assert_eq!(picked(&state), ["First", "Second", "Third"]);
    press(&mut state, "Home", shift);
    assert_eq!(picked(&state), ["First", "Third"]);

    // Any other key settles it: the next begins where the keyboard is.
    press(&mut state, "Down", shift);
    press(&mut state, "Down", none);
    press(&mut state, "Up", shift);
    assert_eq!(picked(&state), ["First", "Second", "Third"]);
    press(&mut state, "Down", shift);
    assert_eq!(picked(&state), ["First", "Second", "Third"]);
}

/// Before the list is drawn, no key acts on rows nobody sees.
#[test]
fn keys_wait_for_the_list() {
    let mut state = State::default();
    state.show_board(Some(&Arc::new(two_projects())));
    for key in ["Down", " ", "Enter"] {
        assert!(state.key(&pressing(key, Modifiers::empty())).is_none());
    }
    assert!(state.key(&pressing("a", Modifiers::CTRL)).is_none());
    assert!(state.update(Action::OpenCurrent).is_empty());
    assert!(state.update(Action::Step(1)).is_empty());
    read(&mut state, Ok(Vec::new()));
    assert_eq!(press(&mut state, "Down", Modifiers::empty()).len(), 1);
}

/// Reading down the list with the wheel keeps the rows where they are, as
/// anything else done there does.
#[test]
fn scrolling_holds_the_rows() {
    let mut state = viewing(two_projects(), Vec::new());
    let long_ago = Instant::now().checked_sub(SETTLED * 2);
    state.touched = long_ago;
    assert!(!state.holds(Instant::now()));
    state.update(Action::Tick);
    assert!(!state.holds(Instant::now()), "nobody did anything");
    state.scrolled.set(true);
    state.update(Action::Tick);
    assert!(state.holds(Instant::now()));
    assert!(!state.scrolled.get());
}

#[test]
fn dismissing_asks_once_then_deletes_the_worktrees_of_those_dismissed() {
    let mut state = inbox();
    state.update(Action::Check(filed(2)));
    state.update(Action::Check(filed(5)));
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
    let effects = state.update(Action::Dismissed {
        delete_worktrees: true,
        results: vec![(id(2), Ok(dismissed(2))), (id(5), Ok(dismissed(5)))],
    });
    assert!(state.selected().is_empty());
    assert_eq!(shown(&state).len(), 4, "dismissed work leaves the list");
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

/// The names of the controls over the list.
fn header_controls(state: &State) -> Vec<String> {
    let work = work_ui::State::default();
    let view = list::View {
        state,
        work: &work,
        modal_open: false,
        daemon_health: &crate::daemon_health::State::Responsive,
    };
    crate::ui_controls::accessibility_probe::control_bounds(view.header(), 900.0)
        .into_iter()
        .map(|(name, _)| name)
        .collect()
}

/// A later read that fails keeps the candidates read earlier, says why and
/// offers Try again, as a list that never loaded does.
#[test]
fn a_failed_later_read_offers_try_again_beside_the_earlier_list() {
    let mut state = listed(vec![candidate(1, "Fix the login redirect", 1)]);
    read(&mut state, Err("The daemon is restarting.".into()));
    assert_eq!(shown(&state), ["Fix the login redirect"]);
    let controls = header_controls(&state);
    assert!(
        controls.iter().any(|name| name == "Try again"),
        "{controls:?}"
    );
    assert!(
        matches!(state.update(Action::Refresh)[..], [Effect::List(..)]),
        "Try again reads what was filed"
    );
}

/// #7925, #7962: in a pane beside a chat, the controls over the list wrap
/// beneath the filter rather than run past the pane's edge or squeeze it,
/// and so does what can be done with the work selected.
#[test]
fn every_control_stays_whole_inside_a_narrow_pane() {
    use crate::ui_controls::accessibility_probe::assert_controls_whole;
    let mut opened = branch("comet", "d", "wip", 1);
    opened.pull_request = Some(pull_request(48, "Keep labels upright"));
    opened.sessions = vec![work::Session {
        id: TerminalId::new(),
        provider: Some(Provider::Claude),
        title: None,
        state: ActivityState::Working,
    }];
    let mut board = two_projects();
    board.items.push(opened);
    let filed = Candidate {
        project: "/atlas/.git".into(),
        branch: "a".into(),
        ..candidate(1, "Fix the login redirect", NOW)
    };
    let card = rows::card(&filed);
    let mut state = viewing(board, vec![filed]);
    state.update(Action::Check(card));
    let work = work_ui::State::default();
    let view = list::View {
        state: &state,
        work: &work,
        modal_open: false,
        daemon_health: &crate::daemon_health::State::Responsive,
    };
    let widths = [900.0, 360.0, 285.0];
    let header = assert_controls_whole(|| view.header(), 1_200.0, &widths);
    for expected in [
        "Filter 4 candidates",
        "Choose project",
        "Display",
        "Board",
        "Worktrees",
        "Candidates",
        "Only what an agent is on, 1 candidate",
        "Only here, no pull request yet, 3 candidates",
        "Pull requests, 1 candidate",
    ] {
        assert!(header.iter().any(|name| name == expected), "{header:?}");
    }
    let selection = assert_controls_whole(
        || view.selection_bar().expect("a row is selected"),
        1_200.0,
        &widths,
    );
    assert_eq!(selection, ["Select all 4", "Dismiss…", "Clear selection",]);
}

/// A long name leaves half the filter field to type in, and keeps its cross.
#[test]
fn a_conversations_long_name_leaves_room_to_type() {
    let mut state = from_chat(conversation(Vec::new(), Vec::new()));
    let name = "Work out why the tiles are rounded twice when a map is turned";
    state.show_chat(Some((name, Provider::Claude)), None);
    state.update(Action::Query("rounding".into()));
    let work = work_ui::State::default();
    let view = list::View {
        state: &state,
        work: &work,
        modal_open: false,
        daemon_health: &crate::daemon_health::State::Responsive,
    };
    for width in [1_200.0, 360.0, 285.0] {
        let controls =
            crate::ui_controls::accessibility_probe::control_bounds(view.header(), width);
        let find = |name: &str| {
            controls
                .iter()
                .find(|(found, _)| found == name)
                .unwrap_or_else(|| panic!("{width}: no {name} in {controls:?}"))
                .1
        };
        let field = find("Filter");
        let chat = find(&format!("Open the chat {name}"));
        let cross = find("Show everything");
        assert!(chat.width >= 48.0, "{width}: {chat:?}");
        assert!(chat.x + chat.width <= cross.x, "{width}: {controls:?}");
        assert!(
            (cross.width - crate::design::LINE_BODY).abs() < 0.5,
            "{cross:?}"
        );
        assert!(
            cross.x + cross.width <= field.center_x() + 0.5,
            "{width}: {controls:?}"
        );
    }
}

#[test]
fn failed_candidate_page_and_tabs_offer_try_again_and_recover_on_reopen_or_poll() {
    let page_controls = |state: &State| {
        let work = work_ui::State::default();
        crate::ui_controls::accessibility_probe::control_bounds(
            state.view(&work, false, &crate::daemon_health::State::Responsive),
            900.0,
        )
        .into_iter()
        .map(|(name, _)| name)
        .collect::<Vec<_>>()
    };

    // 1. Page-level candidate read failure offers Try again and rereads.
    let mut missing = State::default();
    let open_effects = missing.open_page(id(1));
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
    let open_effects = state.open_page(id(1));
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

/// What was filed, read at a revision, is checked against it before it is
/// all read again, stays when nothing changed, and is read in full at least
/// once a minute.
#[test]
fn an_unchanged_list_is_kept_and_read_in_full_once_a_minute() {
    let revision = crate::candidates::Revision {
        epoch: uuid::Uuid::from_u128(7),
        sequence: 3,
    };
    let mut state = State::default();
    state.show_board(Some(&Arc::new(no_projects())));
    let [Effect::List(ticket, None)] = state.update(Action::Refresh)[..] else {
        panic!("a full first read");
    };
    state.update(Action::Listed(
        ticket,
        Ok(Some(Listed::new(
            vec![candidate(1, "Kept", 1)],
            Vec::new(),
            Some(revision),
        ))),
    ));

    state.age_list(LIST_POLL);
    let [Effect::List(ticket, Some(known))] = state.update(Action::Tick)[..] else {
        panic!("a revision check");
    };
    assert_eq!(known, revision);
    state.update(Action::Listed(ticket, Ok(None)));
    assert_eq!(shown(&state), ["Kept"]);
    assert!(!state.reading());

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
    let open = state.open_page(id(1));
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
    let controls = |state: &State, health: &crate::daemon_health::State| {
        let work = work_ui::State::default();
        crate::ui_controls::accessibility_probe::control_bounds(
            state.view(&work, false, health),
            900.0,
        )
        .into_iter()
        .map(|(name, _)| name)
        .collect::<Vec<_>>()
    };

    let mut state = State::default();
    let open = state.open_page(id(1));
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
