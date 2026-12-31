//! The candidates view's list and page, driven as the window drives them.

use std::sync::Arc;

use cosmic::iced::{
    keyboard::{self, Modifiers, key::Named},
    widget::text_editor,
};
use iced_accessibility::accesskit::Role;

use super::{
    test_support::{NOW, board, branch, pull_request, read, viewing},
    *,
};
use crate::{
    agent_execution::Lineage,
    candidates::{
        Author, CommentOutcome, Event, EventKind, Feedback, FeedbackDelivery, FeedbackDestination,
        FeedbackReceipt, StewardMode, TimelinePage,
    },
    model::TerminalId,
    work::{self, Checks, Column, Item, Size},
};

fn session(id: u128) -> TerminalId {
    TerminalId::from_uuid(uuid::Uuid::from_u128(id))
}

pub(super) fn candidate(id: u128, title: &str, created_ms: u64) -> Candidate {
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

/// The list of candidates whose projects aren't open.
fn listed(candidates: Vec<Candidate>) -> State {
    viewing(no_projects(), candidates)
}

/// The list from top to bottom: a project's name after `# `, a row's title,
/// and how many old rows there are.
fn shown(state: &State) -> Vec<String> {
    state
        .lines
        .iter()
        .map(|line| match line {
            Line::Project(group) => {
                let project = &state.listing.groups[*group].project;
                format!("# {}", state.facts.project_name(project))
            }
            Line::Row(row) => state.rows[*row].title.clone(),
            Line::Fold(Fold::Old) => format!("{} older", state.listing.folded(Fold::Old).len()),
            Line::Fold(Fold::Finished) => {
                format!("{} finished", state.listing.folded(Fold::Finished).len())
            }
        })
        .collect()
}

/// What a step from an open pull request goes through: the ones listed, as
/// they are filtered, around it or around where it was before it landed.
#[test]
fn pull_requests_are_listed_around_an_open_one() {
    let with = |project: &str, name: &str, number, hours| {
        let mut item = branch(project, name, name, hours);
        let mut open = pull_request(number, name);
        open.updated_at = String::new();
        item.pull_request = Some(open);
        item
    };
    let items = vec![
        with("atlas", "a", 4, 1),
        branch("atlas", "b", "No pull request", 2),
        with("atlas", "c", 9, 3),
        with("comet", "d", 4, 1),
    ];
    let mut state = viewing(board(&["atlas", "comet"], items.clone()), Vec::new());
    state.set_pull_request_filter(PullRequestFilter::With);
    let beside = |state: &State, project: &str, number, forward| -> Vec<u64> {
        let project = format!("/{project}/.git");
        (state
            .pull_requests_beside(Path::new(&project), number, forward)
            .into_iter())
        .map(|(_, number)| number)
        .collect()
    };
    assert_eq!(beside(&state, "atlas", 4, true), [9, 4]);
    assert!(beside(&state, "comet", 4, true).is_empty());
    assert_eq!(beside(&state, "comet", 4, false), [9, 4]);

    // The one in the middle lands while it is read: the next is still next.
    state.go_on_from(CardRef::of(&items[2]));
    let left = [&items[0], &items[1], &items[3]].map(Clone::clone);
    state.show_board(Some(&Arc::new(board(&["atlas", "comet"], left.into()))));
    assert_eq!(beside(&state, "atlas", 9, true), [4]);
    assert_eq!(beside(&state, "atlas", 9, false), [4]);

    // One branch checked out twice has two rows, and is passed over once.
    let twice = vec![
        with("atlas", "a", 5, 1),
        with("atlas", "b", 6, 2),
        with("atlas", "c", 5, 3),
        with("atlas", "d", 7, 4),
    ];
    let mut state = viewing(board(&["atlas"], twice.clone()), Vec::new());
    state.set_pull_request_filter(PullRequestFilter::With);
    state.go_on_from(CardRef::of(&twice[0]));
    assert_eq!(beside(&state, "atlas", 5, true), [6, 7]);
    state.go_on_from(CardRef::of(&twice[2]));
    assert_eq!(beside(&state, "atlas", 5, true), [7]);
    assert_eq!(beside(&state, "atlas", 5, false), [6]);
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
        "PageDown" => Key::Named(Named::PageDown),
        "PageUp" => Key::Named(Named::PageUp),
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

/// The key of `code` pressed on a layout that types `character` with it.
fn typing(character: &str, code: keyboard::key::Code, modifiers: Modifiers) -> keyboard::Event {
    let mut event = pressing(character, modifiers);
    if let keyboard::Event::KeyPressed { physical_key, .. } = &mut event {
        *physical_key = keyboard::key::Physical::Code(code);
    }
    event
}

/// Presses a key the view answers, and does what it asks for.
fn press(state: &mut State, key: &str, modifiers: Modifiers) -> Vec<Effect> {
    let action = state
        .key(&pressing(key, modifiers))
        .unwrap_or_else(|| panic!("{key} is left to the window"));
    state.update(action)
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
        matches!(&effects[..], [Effect::Show(card), Effect::Opened(_)] if *card == third),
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

    // A row the filter hides isn't folded away, so nothing unfolds for it.
    state.update(Action::Query("first".into()));
    state.open_page(id(2));
    state.update(Action::Back);
    assert_eq!(shown(&state), ["# atlas", "First"]);
    state.update(Action::Query(String::new()));
    assert!(!state.unfolds(Fold::Old));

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
    state.update(Action::Step(ListStep::Next));
    // As the project's name does.
    state.update(Action::Query("s".into()));
    assert_eq!(shown(&state), ["# atlas", "First", "Second", "1 older"]);
    assert!(row_name(&state).contains("atlas"));
    let effects = state.update(Action::OpenCurrent);
    let first = CardRef::of(&branch("atlas", "a", "First", 1));
    assert!(
        matches!(&effects[..], [Effect::Show(card), Effect::Opened(_)] if *card == first),
        "{effects:?}"
    );

    // With nothing else to show, the old rows that match are not folded.
    state.update(Action::Query("alone".into()));
    assert_eq!(shown(&state), ["1 older", "Left alone"]);
    let old = accessible_nodes(&state)
        .into_iter()
        .find(|node| {
            node.node()
                .label()
                .is_some_and(|name| name.starts_with("Left alone,"))
        })
        .expect("the old row");
    assert_eq!(old.node().label().unwrap().matches("atlas").count(), 1);
    let effects = state.update(Action::OpenCurrent);
    let old = CardRef::of(&branch("atlas", "old", "Left alone", 24 * 30));
    assert!(
        matches!(&effects[..], [Effect::Show(card), Effect::Opened(_)] if *card == old),
        "{effects:?}"
    );
    state.update(Action::Query("nothing like it".into()));
    assert!(shown(&state).is_empty());
    assert!(state.update(Action::OpenCurrent).is_empty());

    // Escape empties the field, then leaves it for the list.
    state.update(Action::Query("third".into()));
    state.update(Action::Step(ListStep::Next));
    let effects = state.update(Action::ClearFilter);
    assert!(matches!(effects[..], [Effect::Focus(_)]), "{effects:?}");
    assert_eq!(shown(&state).len(), 6);
    assert_eq!(current(&state).as_deref(), Some("Third"));
    let effects = state.update(Action::ClearFilter);
    assert!(matches!(effects[..], [Effect::Reveal(_)]), "{effects:?}");
}

/// Whether the view draws or announces these words.
fn says(state: &State, words: &str) -> bool {
    accessible_nodes(state)
        .iter()
        .any(|node| node.node().label() == Some(words))
}

/// The list doesn't say there are no pull requests before GitHub has been
/// asked, nor when it couldn't be.
#[test]
fn a_list_of_pull_requests_waits_for_github_before_it_says_there_are_none() {
    let on = |forge: work::Forge, scan_error: Option<&str>| {
        let mut board = two_projects();
        board.projects[0].forge = forge;
        board.projects[0].scan_error = scan_error.map(str::to_owned);
        let mut state = viewing(board, Vec::new());
        state.update(Action::PullRequests(PullRequestFilter::With));
        assert!(shown(&state).is_empty());
        state
    };
    let none = "No open pull requests";
    let mut state = on(work::Forge::Pending, None);
    assert!(says(&state, "Reading your work…"));
    assert!(!says(&state, none) && !says(&state, "Show 3 branches"));
    // The other project's have been read.
    state.update(Action::Project(Some("/comet/.git".into())));
    state.update(Action::PullRequests(PullRequestFilter::With));
    assert!(says(&state, "No open pull requests in comet"));

    // Git couldn't be read, so GitHub won't be asked.
    assert!(says(
        &on(work::Forge::Pending, Some("not a repository")),
        none
    ));

    let unavailable = || work::Forge::Unavailable {
        reason: "gh is not signed in".into(),
    };
    let mut state = on(unavailable(), None);
    assert!(says(&state, "Couldn’t read the pull requests"));
    assert!(says(&state, "Show 3 branches"));
    // Nor does a search hide the cause, which may be for one of those.
    state.update(Action::Query("nowhere".into()));
    assert!(says(&state, "The pull requests couldn’t be read."));

    // With no branch to offer in their place either.
    let mut board = two_projects();
    board.items.clear();
    board.projects[0].forge = unavailable();
    let mut state = viewing(board, Vec::new());
    state.update(Action::PullRequests(PullRequestFilter::With));
    assert!(says(&state, "Couldn’t read the pull requests"));
    assert!(!says(&state, "No candidates"));

    let synced = work::Forge::Synced {
        at_unix_ms: NOW,
        error: None,
    };
    assert!(says(&on(synced, None), none));
}

/// Two projects' branches, and one pull request of the second.
fn with_a_pull_request() -> Board {
    let mut board = two_projects();
    let mut opened = branch("comet", "d", "wip", 1);
    opened.pull_request = Some(pull_request(48, "Keep labels upright"));
    board.items.push(opened);
    board
}

/// Work that has no pull request yet is not behind an empty list: it opens on
/// the branches, and on the pull requests again once there is one.
#[test]
fn a_project_without_a_pull_request_opens_on_its_branches() {
    let mut state = viewing(two_projects(), Vec::new());
    state.set_pull_request_filter(PullRequestFilter::With);
    assert_eq!(state.pull_request_filter(), PullRequestFilter::Without);
    assert_eq!(shown(&state).len(), 6);

    state.show_board(Some(&Arc::new(with_a_pull_request())));
    state.shown_again();
    assert_eq!(state.pull_request_filter(), PullRequestFilter::With);
    assert_eq!(shown(&state), ["# comet", "Keep labels upright"]);

    // So does each project, and the choice that is kept stays what it was.
    let project = |name: &str| Action::Project(Some(format!("/{name}/.git").into()));
    assert!(state.update(project("atlas")).is_empty());
    assert_eq!(state.pull_request_filter(), PullRequestFilter::Without);
    state.update(project("comet"));
    assert_eq!(state.pull_request_filter(), PullRequestFilter::With);

    // Letting go of it lists both, and that is kept.
    let effects = state.update(Action::PullRequests(PullRequestFilter::Any));
    assert!(
        matches!(
            effects[..],
            [Effect::SavePullRequestFilter(PullRequestFilter::Any)]
        ),
        "{effects:?}"
    );
    assert_eq!(shown(&state), ["Keep labels upright", "Third"]);
    state.set_pull_request_filter(PullRequestFilter::With);

    // Nor is that chosen by looking for a branch in the other projects.
    state.update(project("atlas"));
    state.update(Action::Query("third".into()));
    assert!(says(&state, "Look in all projects"));
    let effects = state.update(Action::ShowElsewhere);
    assert!(matches!(effects[..], [Effect::Reveal(_)]), "{effects:?}");
    assert_eq!(shown(&state), ["# comet", "Third"]);
    // The window hands over what the settings keep after every change.
    state.set_pull_request_filter(PullRequestFilter::With);
    state.shown_again();
    assert_eq!(shown(&state), ["# comet", "Third"]);
    state.update(Action::Query(String::new()));

    // Someone who asks for the pull requests is shown that there are none.
    state.update(project("atlas"));
    state.update(Action::PullRequests(PullRequestFilter::With));
    assert!(says(&state, "No open pull requests in atlas"));
    state.show_board(Some(&Arc::new(two_projects())));
    state.shown_again();
    assert_eq!(state.pull_request_filter(), PullRequestFilter::With);

    // GitHub may still have some.
    for forge in [
        work::Forge::Pending,
        work::Forge::Unavailable {
            reason: "gh is not signed in".into(),
        },
    ] {
        let mut board = two_projects();
        board.projects[0].forge = forge;
        let mut state = viewing(board, Vec::new());
        state.set_pull_request_filter(PullRequestFilter::With);
        assert_eq!(state.pull_request_filter(), PullRequestFilter::With);
    }
}

/// With nothing listed, the view says what there is none of. Work that the
/// choices in the header leave out is one press away, and what is typed
/// stays.
#[test]
fn an_empty_list_says_what_it_lacks_and_where_there_is_work() {
    let mut state = viewing(two_projects(), Vec::new());
    state.update(Action::Query("no such thing".into()));
    assert!(says(&state, "Nothing matches “no such thing”"));
    assert!(state.elsewhere().is_none(), "there is nothing more to show");
    assert!(state.update(Action::ShowElsewhere).is_empty());

    let with = || Action::PullRequests(PullRequestFilter::With);
    let mut state = viewing(two_projects(), Vec::new());
    state.update(with());
    assert!(says(&state, "No open pull requests"));
    // The old row is not counted, as the header doesn't count it.
    assert!(says(&state, "Show 3 branches"));
    let effects = state.update(Action::ShowElsewhere);
    assert!(
        matches!(
            effects[..],
            [
                Effect::Reveal(_),
                Effect::SavePullRequestFilter(PullRequestFilter::Without)
            ]
        ),
        "{effects:?}"
    );
    assert_eq!(shown(&state).len(), 6);

    // The keyboard goes on in the list.
    state.update(with());
    state.update(Action::Query("third".into()));
    assert!(says(&state, "Nothing matches “third”"));
    assert!(says(&state, "Show 1 branch"));
    state.update(Action::ShowElsewhere);
    assert_eq!(shown(&state), ["# comet", "Third"]);
    assert_eq!(current(&state).as_deref(), Some("Third"));

    // It is in another project, which no setting keeps.
    state.update(Action::Project(Some("/atlas/.git".into())));
    assert!(says(&state, "Nothing matches “third”"));
    assert!(says(&state, "Look in all projects"));
    let effects = state.update(Action::ShowElsewhere);
    assert!(matches!(effects[..], [Effect::Reveal(_)]), "{effects:?}");
    assert_eq!(state.filter.project, None);
    assert_eq!(shown(&state), ["# comet", "Third"]);

    let mut state = viewing(two_projects(), Vec::new());
    state.update(Action::PullRequests(PullRequestFilter::Without));
    state.update(Action::Project(Some("/empty/.git".into())));
    assert!(says(&state, "No branches without a pull request in empty"));
    assert!(says(&state, "Look in all projects"));

    // No agent is on any of it.
    let mut state = viewing(two_projects(), Vec::new());
    state.update(Action::WorkedOn(true));
    assert!(says(&state, "No agent is at work"));
    assert!(says(&state, "Show 3 candidates without an agent"));
    state.update(with());
    assert!(says(&state, "No agent is at work"));
    assert!(says(&state, "Show 3 branches without an agent"));
    state.update(Action::ShowElsewhere);
    assert_eq!(shown(&state).len(), 6);
}

/// The daemon sends the board again each time it has read the projects. The
/// rows are worked out again only when that found something.
#[test]
fn a_board_with_the_same_work_leaves_the_rows_alone() {
    let mut state = viewing(two_projects(), Vec::new());
    state.rows[0].title = "As it was".into();
    let mut later = two_projects();
    later.generated_at_unix_ms += 5_000;
    later.projects[0].scanned_at_unix_ms = Some(NOW + 5_000);
    state.show_board(Some(&Arc::new(later.clone())));
    assert_eq!(state.rows[0].title, "As it was");
    assert_eq!(state.board.as_deref(), Some(&later), "but it is the board");
    later.items[0].subject = Some("Reworded".into());
    state.show_board(Some(&Arc::new(later)));
    assert!(state.rows.iter().all(|row| row.title != "As it was"));
}

/// While someone goes through the list, work that changes stays where it is
/// and new work joins the end of its project. It is put in order again when
/// they come back to it.
#[test]
fn rows_hold_their_places_until_the_person_comes_back() {
    let mut state = viewing(two_projects(), Vec::new());
    state.update(Action::Pointed(true));
    state.update(Action::Step(ListStep::Next));
    state.update(Action::Step(ListStep::Next));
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
    state.shown_again();
    assert_eq!(shown(&state)[..3], ["# atlas", "First", "Fourth"]);
    state.update(Action::ClearSelection);
    state.shown_again();
    assert_eq!(shown(&state)[..3], ["# atlas", "Fourth", "First"]);
}

/// What a screen reader finds in the list as `state` draws it.
fn accessible_nodes(state: &State) -> Vec<iced_accessibility::A11yNode> {
    accessible_nodes_with(state, &work_ui::State::default())
}

/// The same where the watch of the work has told `work`.
fn accessible_nodes_with(
    state: &State,
    work: &work_ui::State,
) -> Vec<iced_accessibility::A11yNode> {
    let health = crate::daemon_health::State::Responsive;
    nodes_of(state.view(work, Folders::default(), false, &health))
}

fn nodes_of<Message>(mut element: Element<'_, Message>) -> Vec<iced_accessibility::A11yNode> {
    use cosmic::iced::advanced::{Layout, layout, mouse, widget::Tree};
    let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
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

/// With no project there is one thing to do, and its button is there.
#[test]
fn no_project_offers_a_folder_to_open() {
    let nodes = accessible_nodes(&viewing(board(&[], Vec::new()), Vec::new()));
    assert!(nodes.iter().any(|node| {
        node.node().role() == Role::Button && node.node().label() == Some("Open folder")
    }));
}

/// The keyboard moves focus through the rows, so each row is an option of
/// a list box that says whether it is selected and where it is among them
/// all, and is the same node each time the list is drawn: a node made anew
/// for each frame would be focus moving to a new control.
#[test]
fn the_rows_are_options_the_keyboard_moves_through_and_keep_their_node() {
    use iced_accessibility::{A11yId, accesskit::NodeId};
    let mut state = viewing(two_projects(), Vec::new());
    state.update(Action::Step(ListStep::Next));
    let effects = state.update(Action::Step(ListStep::Next));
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

/// Beneath its title a row says what its work is about, and beside that what
/// holds it up, only while GitHub's word on it is recent. A screen reader
/// hears the row as it is drawn.
#[test]
fn a_row_says_what_holds_its_work_up_beside_what_it_is_about() {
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
    assert!(local.starts_with("wip, local, "), "{local}");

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
            checks_at_unix_ms: NOW,
        }),
        ..pull_request(48, "Keep labels upright")
    });
    let passing = name(&item);
    assert!(
        passing.starts_with(
            "Keep labels upright, open pull request #48, \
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
        failing.contains(
            "#48, Labels stay upright while the map turns., 2 checks fail, \
             Checks: 2 failing, 3 passed, 3 files"
        ),
        "{failing}"
    );
    // GitHub was asked whether it conflicts, and doesn't know yet.
    set(&mut item, |pull_request| {
        pull_request.created_at = Some("2026-10-20T00:00:00Z".to_owned());
    });
    let checking = name(&item);
    assert!(
        checking.contains(
            ", 2 checks fail, Checks: 2 failing, 3 passed, Checking for merge conflicts, "
        ),
        "{checking}"
    );
    set(&mut item, |pull_request| {
        pull_request.mergeable = Some(false);
    });
    let conflicting = name(&item);
    assert!(
        conflicting.contains("turns., Has merge conflicts, Checks: 2 failing, 3 passed, 3 files"),
        "{conflicting}"
    );
    set(&mut item, |pull_request| {
        pull_request.mergeable = Some(true);
        pull_request.review = Some(work::Review::ChangesRequested);
    });
    let reviewed = name(&item);
    assert!(
        reviewed.contains("turns., Changes requested, Checks: 2 failing, 3 passed, 3 files"),
        "{reviewed}"
    );
    set(&mut item, |pull_request| {
        pull_request.mergeable = Some(false);
        pull_request.review = None;
    });
    item.sessions = vec![work::Session {
        id: TerminalId::new(),
        provider: Some(Provider::Claude),
        title: None,
        state: ActivityState::Question,
        background: None,
        standing: None,
    }];
    let asking = name(&item);
    assert!(
        asking.contains("turns., Waiting for your answer, Has merge conflicts, Checks: "),
        "{asking}"
    );

    // Nothing says it still conflicts.
    item.sessions.clear();
    set(&mut item, |pull_request| pull_request.read = None);
    let lapsed = name(&item);
    assert!(lapsed.contains(", Labels stay upright"), "{lapsed}");
    set(&mut item, |pull_request| pull_request.mergeable = None);
    let lapsed = name(&item);
    assert!(!lapsed.contains("merge conflicts"), "{lapsed}");
}

/// A comment is said on its row before anything else until it has arrived,
/// for its text may be lost, and what holds the work up is still said.
#[test]
fn a_row_says_first_that_a_comment_has_not_arrived() {
    let mut item = branch("atlas", "feat/labels", "wip", 2);
    let mut conflicting = pull_request(48, "Keep labels upright");
    conflicting.mergeable = Some(false);
    conflicting.read = Some(work::Read {
        at_unix_ms: NOW,
        reader: 1,
        checks_at_unix_ms: NOW,
    });
    let address = conflicting.url.clone();
    item.pull_request = Some(conflicting);
    let mut state = viewing(board(&["atlas"], vec![item]), Vec::new());
    let comment = state.send_comment(address, "Split this".to_owned());
    let name = row_name(&state);
    assert!(
        name.contains("#48, Sending your comment…, Has merge conflicts, "),
        "{name}"
    );
    let lost = CommentOutcome::NotSent("no agent has it".to_owned());
    assert!(state.comment_answered(comment, Err(lost)).is_some());
    let name = row_name(&state);
    assert!(
        name.contains("#48, Your comment wasn’t sent: no agent has it, Has merge conflicts, "),
        "{name}"
    );
    state.comment_answered(comment, Ok(()));
    let name = row_name(&state);
    assert!(
        name.contains("#48, Your comment was sent, Has merge conflicts, "),
        "{name}"
    );
}

/// A chat nobody asked to stop, as the daemon says it.
fn cut_off(at_ms: Option<u64>) -> Halt {
    Halt::Stopped(crate::chat::unfinished::Fact {
        kind: crate::chat::unfinished::CUT_OFF.into(),
        words: "cut off".into(),
        unfinished: true,
        at_ms,
        detail: Some("1 command was still running: Run the tests".into()),
        restarted_at_ms: None,
        pull_request: None,
    })
}

/// The titles of the rows that tell of an agent that can't go on.
fn halted_rows(state: &State) -> Vec<String> {
    let mut halted: Vec<_> = state
        .rows
        .iter()
        .filter(|row| state.halt(row).is_some())
        .map(|row| row.title.clone())
        .collect();
    halted.sort();
    halted
}

fn row_name(state: &State) -> String {
    row_name_with(state, &work_ui::State::default())
}

fn row_name_with(state: &State, work: &work_ui::State) -> String {
    accessible_nodes_with(state, work)
        .iter()
        .find(|node| node.node().role() == Role::ListBoxOption)
        .and_then(|node| node.node().label().map(str::to_owned))
        .expect("the row")
}

/// An agent that can't go on is said on its row: the one in the worktree, or
/// the one that filed the work, whose exited chat the board no longer lists.
/// Another at work there speaks for the row instead.
#[test]
fn a_row_says_that_its_agent_stopped_or_has_no_usage_left() {
    let mut filed_work = candidate(1, "Filed", NOW);
    filed_work.project = "/atlas/.git".into();
    filed_work.branch = "feat/labels".into();
    let mut item = branch("atlas", "feat/labels", "wip", 2);
    let state = |item: &Item, halts: &[(TerminalId, Halt)]| {
        let mut state = viewing(
            board(&["atlas"], vec![item.clone()]),
            vec![filed_work.clone()],
        );
        state.set_halts(halts.iter().cloned().collect());
        state
    };
    let limit = Halt::OutOfUsage {
        words: "Out of usage until 17:00".into(),
        goes_on: false,
    };

    let author = state(&item, &[(session(1), cut_off(None))]);
    let name = row_name(&author);
    assert!(
        name.starts_with("Filed, local, Cut off. Open its chat to carry on, "),
        "{name}"
    );
    let stranger = state(&item, &[(session(2), cut_off(None))]);
    assert!(!row_name(&stranger).contains("Cut off"));

    let agent = |id, state| work::Session {
        id: session(id),
        provider: Some(Provider::Claude),
        title: None,
        state,
        background: None,
        standing: None,
    };
    // A limit is told from work even where the provider still says it works.
    item.sessions = vec![agent(2, ActivityState::Working)];
    let limited = state(&item, &[(session(2), limit.clone())]);
    let name = row_name(&limited);
    assert!(name.contains(", Out of usage until 17:00, "), "{name}");
    assert!(!name.contains("an agent is working"), "{name}");
    let both = state(
        &item,
        &[(session(1), cut_off(None)), (session(2), limit.clone())],
    );
    assert!(row_name(&both).contains(", Cut off. "));
    item.sessions = vec![agent(2, ActivityState::Idle)];
    let mut two = state(
        &item,
        &[(session(1), cut_off(None)), (session(2), cut_off(None))],
    );
    two.update(Action::SelectAll);
    let effects = two.update(Action::SettleSelected);
    let [Effect::Settle(settled), ..] = &effects[..] else {
        panic!("both stopped");
    };
    let mut settled = settled.clone();
    settled.sort();
    assert_eq!(settled, [session(1), session(2)]);
    item.sessions = vec![agent(2, ActivityState::Approval)];
    let mut waits = state(&item, &[(session(2), limit.clone())]);
    let asking = row_name(&waits);
    assert!(asking.contains("Waiting for your permission"), "{asking}");
    assert!(!asking.contains("Out of usage"), "{asking}");
    // Its question is answered in its chat, a key away.
    waits.update(Action::Step(ListStep::Next));
    let opens = waits.key(&pressing("c", Modifiers::empty()));
    assert!(matches!(opens, Some(Action::OpenChat(chat)) if chat == session(2)));

    // Tried again, it is at work before the daemon takes its record back.
    item.sessions = vec![agent(2, ActivityState::Working)];
    let again = row_name(&state(&item, &[(session(2), cut_off(None))]));
    assert!(again.contains("an agent is working"), "{again}");
    assert!(!again.contains("Cut off"), "{again}");
    // A command it left running doesn't make up for a turn that ended early.
    item.sessions = vec![agent(2, ActivityState::LeftRunning)];
    assert!(row_name(&state(&item, &[(session(2), cut_off(None))])).contains(", Cut off. "));

    item.sessions = vec![agent(3, ActivityState::Working)];
    let carried_on = state(&item, &[(session(1), cut_off(None))]);
    assert!(!row_name(&carried_on).contains("Cut off"));
}

/// An agent that filed several pieces of work stopped on one of them.
#[test]
fn a_stop_marks_only_the_work_its_agent_was_last_on() {
    let by_one = |id: u128, created_ms| Candidate {
        project: "/atlas/.git".into(),
        worktree: format!("/trees/atlas-{id}").into(),
        branch: id.to_string(),
        author: candidate(1, "", 0).author,
        ..candidate(id, &format!("Work {id}"), created_ms)
    };
    let filed = vec![by_one(1, NOW - 2), by_one(2, NOW - 1), by_one(3, NOW)];
    let marked = |items: Vec<Item>, filed: &[Candidate]| {
        let mut state = viewing(board(&["atlas"], items), filed.to_vec());
        state.set_halts(HashMap::from([(session(1), cut_off(None))]));
        halted_rows(&state)
    };
    let items = || ["1", "2", "3"].map(|name| branch("atlas", name, "wip", 1));
    // Once it exits, the last it filed is all there is to go by.
    assert_eq!(marked(items().to_vec(), &filed), ["Work 3"]);
    let there = || work::Session {
        id: session(1),
        provider: Some(Provider::Claude),
        title: None,
        state: ActivityState::Idle,
        background: None,
        standing: None,
    };
    let edited = |item: &mut Item, at| {
        item.dirty = Some(work::Dirty {
            paths: 1,
            conflicted: 0,
            newest_modified_at_unix_ms: Some(at),
        });
    };
    // It went back to the first, which its changes there tell, whether or not
    // its chat is still listed.
    let mut back = items();
    edited(&mut back[0], NOW + 1);
    assert_eq!(marked(back.to_vec(), &filed), ["Work 1"]);
    // Changes another agent there can have made tell nothing of it.
    back[0].sessions = vec![work::Session {
        id: session(9),
        ..there()
    }];
    assert_eq!(marked(back.to_vec(), &filed), ["Work 3"]);
    back[0].sessions = vec![there()];
    assert_eq!(marked(back.to_vec(), &filed), ["Work 1"]);

    // It went on to work nobody filed.
    let mut on = items().to_vec();
    let mut started_in = branch("atlas", "4", "Work 4", 1);
    started_in.sessions = vec![there()];
    on.push(started_in);
    let mut unfiled = on.clone();
    edited(&mut unfiled[3], NOW + 1);
    assert_eq!(marked(unfiled, &filed), ["Work 4"]);
    // Having only started there, it stopped on what it filed from elsewhere.
    assert!(marked(on.clone(), &filed).contains(&"Work 3".to_owned()));
    // The main checkout is where it filed from, not other work.
    on[3].worktree.as_mut().unwrap().primary = true;
    assert!(marked(on, &filed).contains(&"Work 3".to_owned()));
}

/// The board that follows can have the same work and chats in other places.
#[test]
fn a_stop_follows_its_work_to_where_the_next_board_has_it() {
    let filed = [(1, NOW), (2, NOW + 1)].map(|(id, at)| Candidate {
        project: "/atlas/.git".into(),
        worktree: format!("/trees/atlas-{id}").into(),
        branch: id.to_string(),
        author: candidate(1, "", 0).author,
        ..candidate(id, &format!("Work {id}"), at)
    });
    let edited = |name: &str, title: &str, at| {
        let mut item = branch("atlas", name, title, 1);
        item.dirty = Some(work::Dirty {
            paths: 1,
            conflicted: 0,
            newest_modified_at_unix_ms: Some(at),
        });
        item
    };
    let mut state = viewing(
        board(
            &["atlas"],
            vec![edited("1", "wip", NOW + 20), branch("atlas", "2", "wip", 1)],
        ),
        filed.to_vec(),
    );
    state.set_halts(HashMap::from([(session(1), cut_off(None))]));
    assert_eq!(halted_rows(&state), ["Work 1"]);

    let mut unfiled = edited("3", "Work 3", NOW + 30);
    unfiled.sessions = vec![work::Session {
        id: session(1),
        provider: Some(Provider::Claude),
        title: None,
        state: ActivityState::Idle,
        background: None,
        standing: None,
    }];
    let other = branch("atlas", "other", "Other", 1);
    let mut next = vec![
        other,
        unfiled,
        edited("2", "wip", NOW + 25),
        edited("1", "wip", NOW + 20),
    ];
    state.show_board(Some(&Arc::new(board(&["atlas"], next.clone()))));
    assert_eq!(halted_rows(&state), ["Work 3"]);
    // The chat is no longer listed, so its last filed work with changes is it.
    next.remove(1);
    state.show_board(Some(&Arc::new(board(&["atlas"], next))));
    assert_eq!(halted_rows(&state), ["Work 2"]);
    state.show_board(None);
    assert_eq!(state.places.chats.len() + state.places.worktrees.len(), 0);
}

/// Changes made once an agent had stopped are someone else's. When one that
/// was cut off had stopped isn't known as closely.
#[test]
fn work_changed_after_its_agent_stopped_is_not_where_it_stopped() {
    let filed = [(1, NOW), (2, NOW + 1)].map(|(id, at)| Candidate {
        project: "/atlas/.git".into(),
        worktree: format!("/trees/atlas-{id}").into(),
        branch: id.to_string(),
        author: candidate(1, "", 0).author,
        ..candidate(id, &format!("Work {id}"), at)
    });
    let mut items = ["1", "2"].map(|name| branch("atlas", name, "wip", 1));
    items[0].dirty = Some(work::Dirty {
        paths: 1,
        conflicted: 0,
        newest_modified_at_unix_ms: Some(NOW + 20),
    });
    let marked = |kind: &str| {
        let mut state = viewing(board(&["atlas"], items.to_vec()), filed.to_vec());
        let Halt::Stopped(fact) = cut_off(Some(NOW + 10)) else {
            panic!("it stopped");
        };
        let halt = Halt::Stopped(Fact {
            kind: kind.into(),
            ..fact
        });
        state.set_halts(HashMap::from([(session(1), halt)]));
        halted_rows(&state)
    };
    assert_eq!(marked("failed"), ["Work 2"]);
    assert_eq!(marked(CUT_OFF), ["Work 1"]);
}

/// An agent that went on by itself, there or in another session, has not
/// stopped, though the record of its stop is still around.
#[test]
fn an_agent_that_went_on_is_not_said_to_have_stopped() {
    let mut filed = candidate(1, "Filed", NOW);
    filed.project = "/atlas/.git".into();
    filed.branch = "labels".into();
    let labels = branch("atlas", "labels", "wip", 1);
    let says_stopped = |id: u128, activity: ActivityState| {
        let mut home = branch("atlas", "home", "Home", 1);
        home.sessions = vec![work::Session {
            id: session(id),
            provider: Some(Provider::Claude),
            title: None,
            state: activity,
            background: None,
            standing: None,
        }];
        let mut state = viewing(
            board(&["atlas"], vec![labels.clone(), home]),
            vec![filed.clone()],
        );
        // The second session carries the conversation of the first on.
        state.sessions = [1, 2]
            .map(|id| Session {
                id: session(id),
                lineage: session(1),
                title: None,
                provider: Some(Provider::Claude),
                state: activity,
                worktree: None,
                channel: None,
            })
            .to_vec();
        state.set_halts(HashMap::from([(session(1), cut_off(None))]));
        halted_rows(&state).contains(&"Filed".to_owned())
    };
    for id in [1, 2] {
        assert!(!says_stopped(id, ActivityState::Working), "{id}");
        assert!(says_stopped(id, ActivityState::Idle), "{id}");
    }
    assert!(says_stopped(3, ActivityState::Working), "another agent");
}

/// The keyboard reaches the chat of an agent that stopped as the pointer does.
#[test]
fn c_opens_the_chat_of_the_agent_that_stopped_on_the_row() {
    let none = Modifiers::empty();
    let mut state = listed(vec![candidate(1, "One", 10), candidate(2, "Two", 20)]);
    state.set_halts(HashMap::from([(session(1), cut_off(None))]));
    press(&mut state, "Home", none);
    assert_eq!(current(&state).as_deref(), Some("Two"));
    assert!(state.key(&pressing("c", none)).is_none(), "nobody stopped");
    press(&mut state, "Down", none);
    let effects = press(&mut state, "c", none);
    assert!(
        matches!(&effects[..], [Effect::OpenChat(chat)] if *chat == session(1)),
        "{effects:?}"
    );
    assert!(
        state.key(&pressing("c", Modifiers::CTRL)).is_none(),
        "copying is left alone"
    );
}

/// Its agent having stopped doesn't hide what blocks the work.
#[test]
fn a_row_says_both_that_its_agent_stopped_and_what_blocks_the_work() {
    let mut item = branch("atlas", "feat/labels", "wip", 2);
    item.pull_request = Some(work::PullRequest {
        read: Some(work::Read {
            at_unix_ms: NOW,
            reader: 1,
            checks_at_unix_ms: NOW,
        }),
        ..pull_request(48, "Labels")
    });
    item.sessions = vec![work::Session {
        id: session(2),
        provider: Some(Provider::Claude),
        title: None,
        state: ActivityState::Idle,
        background: None,
        standing: None,
    }];
    let name = |change: fn(&mut work::PullRequest), halt: Halt| {
        let mut item = item.clone();
        change(item.pull_request.as_mut().unwrap());
        let mut state = viewing(board(&["atlas"], vec![item]), Vec::new());
        state.set_halts(HashMap::from([(session(2), halt)]));
        row_name(&state)
    };
    let conflicting = name(
        |pull_request| pull_request.mergeable = Some(false),
        cut_off(None),
    );
    assert!(
        conflicting.contains(", Cut off, Has merge conflicts, "),
        "{conflicting}"
    );
    assert_eq!(conflicting.matches("merge conflicts").count(), 1);
    let reviewed = name(
        |pull_request| pull_request.review = Some(work::Review::ChangesRequested),
        Halt::OutOfUsage {
            words: "Out of usage".into(),
            goes_on: false,
        },
    );
    assert!(
        reviewed.contains(", Out of usage, Changes requested, "),
        "{reviewed}"
    );
}

/// The person can be done with what an agent left without opening its chat.
#[test]
fn the_selected_work_whose_agents_stopped_is_marked_as_done() {
    let mut state = listed(vec![candidate(1, "One", 10), candidate(2, "Two", 20)]);
    state.set_halts(HashMap::from([
        (session(1), cut_off(None)),
        (
            session(2),
            Halt::OutOfUsage {
                words: "Out of usage".into(),
                goes_on: false,
            },
        ),
    ]));
    assert!(state.update(Action::SettleSelected).is_empty());
    state.update(Action::SelectAll);
    let effects = state.update(Action::SettleSelected);
    assert!(
        matches!(
            &effects[..],
            [Effect::Settle(chats), Effect::LeaveKeyboardOn(_)] if *chats == [session(1)]
        ),
        "{effects:?}"
    );
    // It is shown as done from here on, so only the other is still selected.
    assert_eq!(state.selected(), [filed(2)]);
}

/// A page on `candidate`, read once.
fn page_on(candidate: Candidate, events: Vec<Event>) -> State {
    let mut state = listed(vec![candidate.clone()]);
    show(&mut state, candidate, events);
    state
}

/// Opens `candidate`'s page in `state` and answers its read.
fn show(state: &mut State, candidate: Candidate, events: Vec<Event>) {
    let id = candidate.id;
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

/// When the project was last looked at, for a list that says so.
const SCANNED: u64 = NOW - 60 * 1000;

/// The titles of the unread rows, from top to bottom.
fn unread(state: &State) -> Vec<&str> {
    let rows = state.lines.iter().filter_map(|line| match line {
        Line::Row(row) => Some(&state.rows[*row]),
        Line::Project(_) | Line::Fold(_) => None,
    });
    rows.filter(|row| state.unread.contains(&row.card))
        .map(|row| row.title.as_str())
        .collect()
}

/// Reads the list again from a daemon that has these looks.
fn read_looks(state: &mut State, candidates: Vec<Candidate>, looks: Looks) {
    let effects = state.update(Action::Refresh);
    let [Effect::List(ticket, _), ..] = effects[..] else {
        panic!("{effects:?}");
    };
    let listed = Listed::new(candidates, Vec::new(), None).with_looks(Some(looks));
    state.update(Action::Listed(ticket, Ok(Some(listed))));
}

/// What the look at a row of `item` is kept under.
fn named(item: &Item) -> ItemRef {
    let mut name = ItemRef::of(item);
    if name.pull_request.is_some() {
        name.project = PathBuf::new();
    }
    name
}

/// Each of these as last looked at an hour and a half ago, at this commit.
fn looked_at(items: &[Item], commit: &str) -> Looks {
    let look = Look {
        at_unix_ms: NOW - 90 * 60 * 1000,
        head: Some(commit.repeat(40)),
    };
    let look = |item| (named(item), Some(look.clone()));
    items.iter().map(look).collect()
}

fn show_items(state: &mut State, items: &[Item]) {
    state.show_board(Some(&Arc::new(board(&["atlas"], items.to_vec()))));
}

#[test]
fn work_is_unread_until_opened_and_again_once_it_changes() {
    let mut items = vec![branch("atlas", "a", "First", 1), {
        let mut opened = branch("atlas", "b", "wip", 2);
        opened.pull_request = Some(pull_request(48, "Second"));
        opened
    }];
    let mut state = viewing(board(&["atlas"], items.clone()), Vec::new());
    assert!(unread(&state).is_empty(), "nothing says what was opened");

    let never = items.iter().map(|item| (named(item), None)).collect();
    read_looks(&mut state, Vec::new(), never);
    assert_eq!(unread(&state), ["First", "Second"]);

    // A worktree is seen as it opens, and a pull request once it has loaded.
    let effects = state.update(Action::Click(CardRef::of(&items[0])));
    let [
        Effect::LeaveKeyboardOn(_),
        Effect::Show(_),
        Effect::Opened(read),
    ] = &effects[..]
    else {
        panic!("{effects:?}");
    };
    let [(seen, look)] = &read.items[..] else {
        panic!("{read:?}");
    };
    assert_eq!(*seen, named(&items[0]));
    assert_eq!(look.head, Some("a".repeat(40)));
    let effects = state.update(Action::Click(CardRef::of(&items[1])));
    assert!(
        matches!(effects[..], [Effect::LeaveKeyboardOn(_), Effect::Show(_)]),
        "{effects:?}"
    );
    assert_eq!(unread(&state), ["Second"]);

    read_looks(&mut state, Vec::new(), looked_at(&items, "a"));
    assert!(unread(&state).is_empty());
    // Changes in a worktree show in it, but not on a pull request's page.
    let since = crate::live_read::now_ms().max(NOW) + 1;
    for item in &mut items {
        item.dirty = Some(work::Dirty {
            paths: 1,
            newest_modified_at_unix_ms: Some(since),
            ..work::Dirty::default()
        });
    }
    show_items(&mut state, &items);
    assert_eq!(unread(&state), ["First"]);
    items[0].dirty = None;
    items[1].pull_request.as_mut().unwrap().head_oid = "b".repeat(40);
    show_items(&mut state, &items);
    assert_eq!(unread(&state), ["Second"]);
}

#[test]
fn a_look_at_a_branch_is_none_at_the_pull_request_opened_from_it() {
    let mut items = vec![branch("atlas", "a", "First", 1)];
    let mut state = viewing(board(&["atlas"], items.clone()), Vec::new());
    read_looks(&mut state, Vec::new(), looked_at(&items, "a"));
    assert!(unread(&state).is_empty());

    let seen = ItemRef::of(&items[0]);
    let mut shown = pull_request(48, "First");
    shown.head_oid = "a".repeat(40);
    items[0].pull_request = Some(shown);
    show_items(&mut state, &items);
    let asked = state.items();
    assert_eq!(asked, [named(&items[0])]);
    assert_ne!(asked[0], seen);
    let looks = asked.into_iter().map(|item| (item, None)).collect();
    read_looks(&mut state, Vec::new(), looks);
    assert_eq!(unread(&state), ["First"]);
}

#[test]
fn new_work_has_its_last_look_read_though_nothing_was_filed() {
    let mut items = vec![branch("atlas", "a", "First", 1)];
    let mut state = viewing(board(&["atlas"], items.clone()), Vec::new());
    read_looks(&mut state, Vec::new(), looked_at(&items, "a"));
    assert!(!state.list_owed());
    items.push(branch("atlas", "b", "Second", 2));
    show_items(&mut state, &items);
    assert!(state.list_owed());
    assert!(unread(&state).is_empty(), "not known yet");
    assert_eq!(state.items().len(), 2);
    read_looks(&mut state, Vec::new(), looked_at(&items, "b"));
    assert!(!state.list_owed());
    assert_eq!(unread(&state), ["First", "Second"]);
}

#[test]
fn a_pull_request_seen_since_the_board_read_it_is_read() {
    let mut opened = branch("atlas", "b", "wip", 2);
    let mut shown = pull_request(48, "Second");
    shown.read = Some(work::Read::new("me", NOW - 2));
    opened.pull_request = Some(shown);
    let mut items = vec![opened];
    let mut state = viewing(board(&["atlas"], items.clone()), Vec::new());
    // Its page loaded a commit that the board has yet to hear of.
    let newer = Look {
        at_unix_ms: NOW - 1,
        head: Some("b".repeat(40)),
    };
    let looks = HashMap::from([(named(&items[0]), Some(newer))]);
    read_looks(&mut state, Vec::new(), looks);
    assert!(unread(&state).is_empty());

    let mut read_again = |head: &str| {
        let shown = items[0].pull_request.as_mut().unwrap();
        shown.read = Some(work::Read::new("me", NOW));
        shown.head_oid = head.repeat(40);
        show_items(&mut state, &items);
        unread(&state).len()
    };
    assert_eq!(read_again("b"), 0);
    assert_eq!(read_again("c"), 1);

    // GitHub, where it can open instead, doesn't tell what it showed.
    let url = items[0].pull_request.as_ref().unwrap().url.clone();
    assert_eq!(
        state.opened_on_github("https://github.com/acme/other"),
        None
    );
    let read = state.opened_on_github(&url).expect("it is listed");
    assert_eq!(read.items[0].1.head, Some("c".repeat(40)));
    assert!(unread(&state).is_empty());
    assert_eq!(state.opened_on_github(&url), None, "read already");
}

#[test]
fn work_opened_while_its_looks_are_unknown_is_still_recorded() {
    let items = vec![branch("atlas", "a", "First", 1)];
    let mut state = viewing(board(&["atlas"], items.clone()), Vec::new());
    let effects = state.update(Action::Click(CardRef::of(&items[0])));
    assert!(
        matches!(effects[..], [_, _, Effect::Opened(_)]),
        "{effects:?}"
    );
}

#[test]
fn a_look_outlives_answers_that_miss_it_but_not_a_refusal() {
    let items = vec![branch("atlas", "a", "First", 1)];
    let never = || HashMap::from([(named(&items[0]), None)]);
    let mut state = viewing(board(&["atlas"], items.clone()), Vec::new());
    read_looks(&mut state, Vec::new(), never());
    state.update(Action::SelectAll);
    state.update(Action::ReadSelected);
    // This answer left the daemon before it was told.
    read_looks(&mut state, Vec::new(), never());
    assert!(unread(&state).is_empty());

    // One without the looks says nothing about them.
    let effects = state.update(Action::Refresh);
    let [Effect::List(ticket, _), ..] = effects[..] else {
        panic!("{effects:?}");
    };
    let revision = crate::candidates::Revision {
        epoch: uuid::Uuid::from_u128(1),
        sequence: 1,
    };
    let listed = Listed::new(Vec::new(), Vec::new(), Some(revision));
    state.update(Action::Listed(ticket, Ok(Some(listed))));
    assert!(unread(&state).is_empty());

    let effects = state.update(Action::MarkedRead(
        vec![CardRef::of(&items[0])],
        Err("gone".into()),
    ));
    // The refused look moved no revision, so the read may not name one.
    let [Effect::List(ticket, None), ..] = effects[..] else {
        panic!("{effects:?}");
    };
    let listed = Listed::new(Vec::new(), Vec::new(), None).with_looks(Some(never()));
    state.update(Action::Listed(ticket, Ok(Some(listed))));
    assert_eq!(unread(&state), ["First"]);
}

#[test]
fn a_branch_with_nothing_to_open_stays_unread() {
    let mut left = branch("atlas", "a", "First", 1);
    left.worktree = None;
    let items = vec![left];
    let mut state = viewing(board(&["atlas"], items.clone()), Vec::new());
    let never = items.iter().map(|item| (named(item), None)).collect();
    read_looks(&mut state, Vec::new(), never);
    let effects = state.update(Action::Click(CardRef::of(&items[0])));
    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, Effect::Opened(_))),
        "{effects:?}"
    );
    assert_eq!(unread(&state), ["First"]);

    // Where Git is at hand it opens on what it changes.
    state.set_local(true);
    let effects = state.update(Action::Click(CardRef::of(&items[0])));
    assert!(
        matches!(&effects[..], [.., Effect::Show(_), Effect::Opened(_)]),
        "{effects:?}"
    );
    assert!(unread(&state).is_empty());
}

/// What a screen reader finds on the page of a branch.
fn branch_nodes(state: &State, page: &BranchPage) -> Vec<String> {
    let health = crate::daemon_health::State::Responsive;
    crate::ui_controls::accessibility_probe::control_bounds(
        state.view_branch(page, false, &health),
        900.0,
    )
    .into_iter()
    .map(|(name, _)| name)
    .collect()
}

/// Whether the page of a branch draws these words, among others.
fn branch_says(state: &State, page: &BranchPage, words: &str) -> bool {
    let health = crate::daemon_health::State::Responsive;
    nodes_of(state.view_branch(page, false, &health))
        .iter()
        .any(|node| node.node().label().is_some_and(|said| said.contains(words)))
}

/// The page says what it couldn't list, over the files it could and without
/// any, where it doesn't claim that nothing changed.
#[test]
fn a_branch_says_which_changes_it_does_not_show() {
    let item = branch("atlas", "fix/zoom", "Keep the zoom", 1);
    let mut state = viewing(board(&["atlas"], vec![item.clone()]), Vec::new());
    state.set_local(true);
    let (mut page, _) = state.open_branch(&CardRef::of(&item)).unwrap();
    for gap in [
        git::Gap::NoSharedHistory,
        git::Gap::Uncommitted,
        git::Gap::Untracked,
    ] {
        let some = git::Comparison {
            gaps: vec![gap],
            ..one_changed_file()
        };
        let none = git::Comparison {
            files: Vec::new(),
            ..some.clone()
        };
        page.update(page::Action::Compared(Ok(Arc::new(some))));
        assert!(branch_says(&state, &page, gap.words()));
        assert!(branch_says(&state, &page, "src/lib.rs"));
        page.update(page::Action::Compared(Ok(Arc::new(none))));
        assert!(branch_says(&state, &page, gap.words()));
        assert!(!branch_says(&state, &page, "No changes against"));
    }
    let nothing = git::Comparison {
        files: Vec::new(),
        ..one_changed_file()
    };
    page.update(page::Action::Compared(Ok(Arc::new(nothing))));
    assert!(branch_says(&state, &page, "No changes against main"));
}

/// A branch without a pull request opens on its commits and files, with what
/// isn't committed named, and nothing there is for an agent that filed it.
#[test]
fn a_branch_opens_on_what_it_changes() {
    use crate::repository::{ChangeKind, DiffEntry, RepoPath};
    let item = branch("atlas", "fix/zoom", "Keep the zoom", 1);
    let mut state = viewing(board(&["atlas"], vec![item.clone()]), Vec::new());
    let card = CardRef::of(&item);
    assert!(state.open_branch(&card).is_none(), "Git is elsewhere");
    state.set_local(true);
    let (mut page, effects) = state.open_branch(&card).unwrap();
    let [page::Effect::CompareBranch(asked)] = &effects[..] else {
        panic!("{effects:?}");
    };
    assert_eq!(asked.branch, "fix/zoom");
    assert_eq!(asked.base_branch, "origin/main");
    assert_eq!(asked.worktree, Path::new("/trees/atlas-fix-zoom"));

    let committed = one_changed_file();
    let nothing = git::Comparison {
        files: Vec::new(),
        ..committed.clone()
    };
    page.update(page::Action::Compared(Ok(Arc::new(nothing))));
    let shown = branch_nodes(&state, &page);
    assert!(
        shown.iter().any(|name| name == "Open worktree"),
        "{shown:?}"
    );
    for absent in ["Conversation", "Dismiss", "pull request"] {
        assert!(!shown.iter().any(|name| name.contains(absent)), "{shown:?}");
    }

    let mut written = committed.files.clone();
    written.push(DiffEntry {
        path: RepoPath::parse("src/new.rs").unwrap(),
        old_path: None,
        kind: ChangeKind::Untracked,
        added_lines: None,
        removed_lines: None,
    });
    let both = git::Comparison {
        files: written,
        uncommitted: vec![git::Uncommitted::for_test(
            crate::repository::ChangeArea::Untracked,
        )],
        ..committed
    };
    page.update(page::Action::Compared(Ok(Arc::new(both))));
    let shown = branch_nodes(&state, &page);
    for name in ["Collapse src/lib.rs", "Collapse src/new.rs, uncommitted"] {
        assert!(shown.iter().any(|shown| shown == name), "{name}: {shown:?}");
    }
}

/// A pull request opened from the branch meanwhile is said and led to, for as
/// long as it is open.
#[test]
fn an_open_branch_says_when_it_gets_a_pull_request() {
    let item = branch("atlas", "fix/zoom", "Keep the zoom", 1);
    let mut state = viewing(board(&["atlas"], vec![item.clone()]), Vec::new());
    state.set_local(true);
    let (page, _) = state.open_branch(&CardRef::of(&item)).unwrap();
    let said = "This branch now has pull request #48";
    assert!(!branch_says(&state, &page, said));

    let mut reviewed = item;
    reviewed.pull_request = Some(pull_request(48, "Keep the zoom"));
    let with = Arc::new(board(&["atlas"], vec![reviewed.clone()]));
    state.show_board(Some(&with));
    assert!(branch_says(&state, &page, said));
    let shown = branch_nodes(&state, &page);
    assert!(
        shown.iter().any(|name| name == "Open pull request"),
        "{shown:?}"
    );

    if let Some(pull_request) = &mut reviewed.pull_request {
        pull_request.state = work::PullRequestState::Merged;
    }
    let merged = Arc::new(board(&["atlas"], vec![reviewed]));
    state.show_board(Some(&merged));
    assert!(!branch_says(&state, &page, said));
}

/// Up and Down go through the branches as they are listed, past what has a
/// page of its own, and Escape goes back to them.
#[test]
fn the_arrows_go_from_a_branch_to_the_one_beside_it() {
    let mut reviewed = branch("atlas", "b", "Second", 2);
    reviewed.pull_request = Some(pull_request(48, "Second"));
    let items = [
        branch("atlas", "a", "First", 1),
        reviewed,
        branch("atlas", "c", "Third", 3),
    ];
    let mut state = viewing(board(&["atlas"], items.to_vec()), Vec::new());
    state.set_local(true);
    let [first, _, third] = items.each_ref().map(CardRef::of);
    assert_eq!(state.branch_beside(&first, true), Some(third.clone()));
    assert_eq!(state.branch_beside(&third, false), Some(first.clone()));
    assert_eq!(state.branch_beside(&third, true), None);
    assert_eq!(state.branch_beside(&first, false), None);

    let key = |key, modifiers| BranchPage::key(&pressing(key, modifiers));
    let none = Modifiers::empty();
    assert_eq!(key("Down", none), Some(BranchKey::Step { forward: true }));
    assert_eq!(key("Up", none), Some(BranchKey::Step { forward: false }));
    assert_eq!(key("Escape", none), Some(BranchKey::Back));
    assert_eq!(key("Down", Modifiers::SHIFT), None);
}

/// Nothing tells the page that a file was written, so it asks Git again, and
/// keeps what it shows until another answer comes.
#[test]
fn an_open_branch_is_read_again_on_its_schedule() {
    let item = branch("atlas", "fix/zoom", "Keep the zoom", 1);
    let mut state = viewing(board(&["atlas"], vec![item.clone()]), Vec::new());
    state.set_local(true);
    let (mut page, _) = state.open_branch(&CardRef::of(&item)).unwrap();
    page.update(page::Action::Compared(Ok(Arc::new(one_changed_file()))));
    assert!(state.freshen_branch(&mut page).is_empty());
    page.page_mut().age(Duration::from_secs(60));
    let effects = state.freshen_branch(&mut page);
    assert!(
        matches!(&effects[..], [page::Effect::CompareBranch(_)]),
        "{effects:?}"
    );
    // A read that fails leaves the changes and their diffs as they are.
    page.update(page::Action::Compared(Err("busy".into())));
    page.page_mut().age(Duration::from_secs(60));
    let effects = state.freshen_branch(&mut page);
    assert!(
        matches!(&effects[..], [page::Effect::CompareBranch(_)]),
        "{effects:?}"
    );
    let effects = page.update(page::Action::Compared(Ok(Arc::new(one_changed_file()))));
    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, page::Effect::Render { .. })),
        "{effects:?}"
    );
}

/// One failed read is made up for by the next. From the second in a row the
/// page says that what it shows is out of date, until Git answers again.
#[test]
fn a_branch_that_keeps_failing_says_it_is_out_of_date() {
    let item = branch("atlas", "fix/zoom", "Keep the zoom", 1);
    let mut state = viewing(board(&["atlas"], vec![item.clone()]), Vec::new());
    state.set_local(true);
    let (mut page, _) = state.open_branch(&CardRef::of(&item)).unwrap();
    let gone = "The branch fix/zoom no longer exists";
    let compared = |answer: Result<git::Comparison, &str>| {
        page::Action::Compared(answer.map(Arc::new).map_err(str::to_owned))
    };
    page.update(compared(Ok(one_changed_file())));
    page.update(compared(Err(gone)));
    assert!(!branch_says(&state, &page, gone));
    page.page_mut().age(Duration::from_secs(60));
    state.freshen_branch(&mut page);
    page.update(compared(Err(gone)));
    assert!(branch_says(&state, &page, gone));
    assert!(branch_says(&state, &page, "src/lib.rs"), "it stays shown");

    // Trying again reads it at once, and the reason stays until it answers.
    let effects = page.update(page::Action::RetryRead);
    assert!(
        matches!(&effects[..], [page::Effect::CompareBranch(_)]),
        "{effects:?}"
    );
    assert!(branch_says(&state, &page, "Trying again…"));
    assert!(branch_says(&state, &page, gone));
    page.update(compared(Ok(one_changed_file())));
    assert!(!branch_says(&state, &page, gone));
    page.update(compared(Err(gone)));
    assert!(!branch_says(&state, &page, gone), "counted from the start");

    // Its commits are held to the same.
    page.update(page::Action::Tab(PageTab::Commits));
    page.update(page::Action::Commits(Ok(git::Log {
        tips: git::Tips {
            head: "a".repeat(40),
            merge_base: None,
        },
        commits: Vec::new(),
    })));
    page.update(page::Action::Tips(Err(gone.into())));
    assert!(!branch_says(&state, &page, gone));
    page.update(page::Action::Tips(Err(gone.into())));
    assert!(branch_says(&state, &page, gone));
}

#[test]
fn a_selection_is_marked_as_read() {
    let items = vec![
        branch("atlas", "a", "First", 1),
        branch("atlas", "b", "Second", 2),
    ];
    let mut fresh = candidate(1, "Filed", NOW);
    fresh.last_viewed_ms = None;
    let mut scanned = board(&["atlas"], items.clone());
    scanned.projects[0].scanned_at_unix_ms = Some(SCANNED);
    let mut state = viewing(scanned, vec![fresh.clone()]);
    let mut looks = looked_at(&items, "a");
    looks.insert(named(&items[1]), None);
    read_looks(&mut state, vec![fresh.clone()], looks);
    state.update(Action::SelectAll);
    let effects = state.update(Action::ReadSelected);
    let [Effect::MarkRead(marked), Effect::LeaveKeyboardOn(_)] = &effects[..] else {
        panic!("{effects:?}");
    };
    let look = Look {
        at_unix_ms: SCANNED,
        head: Some("a".repeat(40)),
    };
    // Each row by itself, so that one refused doesn't hold up the others.
    let second = CardRef::of(&items[1]);
    let of = |card: &CardRef| {
        let mut marked = marked.iter();
        &marked.find(|(row, _)| row == card).expect("it is marked").1
    };
    assert_eq!(marked.len(), 2);
    assert_eq!(of(&second).items, [(named(&items[1]), look)]);
    assert_eq!(of(&filed(1)).filed, [(fresh.id, fresh.updated_ms)]);
    assert!(unread(&state).is_empty());
    assert!(state.update(Action::ReadSelected).is_empty());

    let rows: Vec<_> = marked.iter().map(|(row, _)| row.clone()).collect();
    let refused = Action::MarkedRead(rows.clone(), Err("gone".into()));
    let effects = state.update(refused);
    assert!(
        matches!(
            effects[..],
            [Effect::List(..), Effect::Notice { warning: true, .. }]
        ),
        "{effects:?}"
    );
    assert_eq!(
        picked(&state).len(),
        3,
        "a refusal leaves them all selected"
    );
    let refused = vec![(second.clone(), "It is gone".to_owned())];
    let effects = state.update(Action::MarkedRead(rows, Ok(refused)));
    let [
        ..,
        Effect::Notice {
            text,
            details: Some(details),
            warning: true,
        },
    ] = &effects[..]
    else {
        panic!("{effects:?}");
    };
    assert_eq!(text, "“Second” couldn’t be marked as read.");
    assert_eq!(details, "It is gone");
    assert_eq!(picked(&state).len(), 2, "only the refused one stays");
    assert!(
        state
            .update(Action::MarkedRead(vec![second], Ok(Vec::new())))
            .is_empty()
    );
    assert_eq!(
        picked(&state),
        ["First"],
        "what it was done to is let go of"
    );
}

/// A look the daemon didn't keep leaves the work unread, without a notice about
/// something the person never asked for. One older than the last changes nothing.
#[test]
fn a_look_that_was_not_kept_leaves_the_work_unread() {
    let items = vec![branch("atlas", "a", "First", 1)];
    let mut scanned = board(&["atlas"], items.clone());
    scanned.projects[0].scanned_at_unix_ms = Some(SCANNED);
    let mut state = viewing(scanned, Vec::new());
    let unopened = || HashMap::from([(named(&items[0]), None)]);
    read_looks(&mut state, Vec::new(), unopened());
    let read = |head: &str, at_unix_ms| Read {
        items: vec![(
            named(&items[0]),
            Look {
                at_unix_ms,
                head: Some(head.repeat(40)),
            },
        )],
        filed: Vec::new(),
    };
    state.take_read(&read("a", SCANNED));
    assert!(unread(&state).is_empty());
    state.take_read(&read("b", SCANNED - 1));
    assert!(unread(&state).is_empty(), "the later look stands");

    let effects = state.update(Action::LookKept(Err("gone".into())));
    let [Effect::List(ticket, _)] = effects[..] else {
        panic!("{effects:?}");
    };
    let listed = Listed::new(Vec::new(), Vec::new(), None).with_looks(Some(unopened()));
    state.update(Action::Listed(ticket, Ok(Some(listed))));
    assert_eq!(unread(&state), ["First"]);
}

/// A scan that began before the person last opened the work can be what shows
/// its new commit, and the daemon keeps only a later look.
#[test]
fn work_marked_as_read_is_so_later_than_it_was_last_opened() {
    let opened = Look {
        at_unix_ms: SCANNED + 1_000,
        head: Some("b".repeat(40)),
    };
    let items = vec![branch("atlas", "a", "First", 1)];
    let mut scanned = board(&["atlas"], items.clone());
    scanned.projects[0].scanned_at_unix_ms = Some(SCANNED);
    let mut state = viewing(scanned, Vec::new());
    let known = || HashMap::from([(named(&items[0]), Some(opened.clone()))]);
    read_looks(&mut state, Vec::new(), known());
    assert_eq!(unread(&state), ["First"]);
    state.update(Action::SelectAll);
    let effects = state.update(Action::ReadSelected);
    let [Effect::MarkRead(marked), ..] = &effects[..] else {
        panic!("{effects:?}");
    };
    assert!(marked[0].1.items[0].1.at_unix_ms > opened.at_unix_ms);
    // An answer that missed it doesn't undo it.
    read_looks(&mut state, Vec::new(), known());
    assert!(unread(&state).is_empty());
}

#[test]
fn the_pull_request_filter_is_remembered() {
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
        page::Action::Commits(Ok(git::Log {
            tips: git::Tips {
                head: "a".repeat(40),
                merge_base: None,
            },
            commits: Vec::new(),
        })),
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

    // A channel created for a page since left updates the list without
    // opening that channel over the other open page.
    let channel_id = ChannelId::from_uuid(uuid::Uuid::from_u128(42));
    let mut with_channel = first.clone();
    with_channel.channel = Some(channel_id);
    let effects = state.update(Action::Answer(
        left,
        page::Action::ChannelReady(Ok(Box::new(with_channel))),
    ));
    assert!(
        matches!(effects.as_slice(), [Effect::List(..)]),
        "{effects:?}"
    );
    assert_eq!(
        state
            .candidates()
            .iter()
            .find(|c| c.id == first.id)
            .and_then(|c| c.channel),
        Some(channel_id)
    );
    assert_eq!(state.page().map(Page::id), Some(second.id));
    assert_eq!(
        state
            .page()
            .and_then(Page::candidate)
            .and_then(|c| c.channel),
        None
    );

    // A dismissal asked to delete its worktree still does, and updates the
    // list without touching the other open page.
    let mut gone = first.clone();
    gone.state = CandidateState::Discarded;
    let effects = state.update(Action::Answer(
        left,
        page::Action::Discarded(true, Ok(Box::new(gone))),
    ));
    assert!(
        matches!(
            effects.as_slice(),
            [Effect::Page(page::Effect::DeleteWorktree(path)), Effect::List(..)]
                if *path == first.worktree
        ),
        "{effects:?}"
    );
    assert_eq!(shown(&state), ["Second"]);
    assert_eq!(
        state
            .candidates()
            .iter()
            .find(|c| c.id == first.id)
            .map(|c| &c.state),
        Some(&CandidateState::Discarded)
    );
    assert_eq!(state.page().map(Page::id), Some(second.id));
    // A dismissal that failed says so, though no page is left to show it.
    let effects = state.update(Action::Answer(
        left,
        page::Action::Discarded(true, Err("the background service refused".into())),
    ));
    assert!(
        matches!(effects.as_slice(), [Effect::Notice { text, details: Some(details), warning: true }] if text == "The candidate couldn’t be dismissed." && details == "the background service refused"),
        "{effects:?}"
    );
    // So does feedback that failed to send.
    let effects = state.update(Action::Answer(
        left,
        page::Action::Sent(uuid::Uuid::from_u128(9), Err("the author stopped".into())),
    ));
    assert!(
        matches!(effects.as_slice(), [Effect::Notice { text, details: Some(details), warning: true }] if text.starts_with("Your feedback may not have arrived.") && details == "the author stopped"),
        "{effects:?}"
    );
}

#[test]
fn dismissing_a_candidate_and_going_back_before_the_daemon_answers_updates_the_list() {
    let first = candidate(1, "First", 200);
    let second = candidate(2, "Second", 100);
    let mut state = listed(vec![first.clone(), second.clone()]);
    state.update(Action::Check(filed(1)));
    assert_eq!(picked(&state), ["First"]);
    let stale_effects = state.update(Action::Refresh);
    let [Effect::List(stale_ticket, _)] = stale_effects[..] else {
        panic!("{stale_effects:?}");
    };
    state.open_page(first.id);
    let left = state.page_visit().expect("a page is open");
    press(&mut state, "Escape", Modifiers::empty());
    assert!(state.page().is_none());
    assert_eq!(shown(&state), ["First", "Second"]);
    assert_eq!(current(&state).as_deref(), Some("First"));

    // Keeping the worktree still drops the candidate from the list and
    // selection, cancels the stale in-flight read, and starts a fresh one.
    let mut gone = first.clone();
    gone.state = CandidateState::Discarded;
    let effects = state.update(Action::Answer(
        left,
        page::Action::Discarded(false, Ok(Box::new(gone.clone()))),
    ));
    let [Effect::List(fresh_ticket, _)] = effects[..] else {
        panic!("{effects:?}");
    };
    assert_ne!(fresh_ticket, stale_ticket);
    assert_eq!(shown(&state), ["Second"]);
    assert!(state.selected().is_empty());
    assert_eq!(current(&state).as_deref(), Some("Second"));
    assert_eq!(
        state
            .candidates()
            .iter()
            .find(|c| c.id == first.id)
            .map(|c| &c.state),
        Some(&CandidateState::Discarded)
    );
    state.update(Action::Listed(
        stale_ticket,
        Ok(Some(Listed::new(
            vec![first.clone(), second.clone()],
            Vec::new(),
            None,
        ))),
    ));
    assert_eq!(shown(&state), ["Second"]);

    // Deleting the worktree still emits DeleteWorktree alongside updating the
    // list and reading it again.
    let mut state = listed(vec![first.clone(), second.clone()]);
    state.update(Action::Check(filed(1)));
    state.open_page(first.id);
    let left = state.page_visit().expect("a page is open");
    state.update(Action::Back);
    let effects = state.update(Action::Answer(
        left,
        page::Action::Discarded(true, Ok(Box::new(gone.clone()))),
    ));
    assert!(
        matches!(
            effects.as_slice(),
            [Effect::Page(page::Effect::DeleteWorktree(path)), Effect::List(..)]
                if *path == first.worktree
        ),
        "{effects:?}"
    );
    assert_eq!(shown(&state), ["Second"]);
    assert!(state.selected().is_empty());

    // When the worktree is already gone, no deletion is requested, yet the
    // list still updates and refreshes.
    let mut state = listed(vec![first.clone(), second.clone()]);
    state.open_page(first.id);
    let left = state.page_visit().expect("a page is open");
    state.update(Action::Back);
    let mut already_gone = gone.clone();
    already_gone.worktree_gone = true;
    let effects = state.update(Action::Answer(
        left,
        page::Action::Discarded(true, Ok(Box::new(already_gone))),
    ));
    assert!(
        matches!(effects.as_slice(), [Effect::List(..)]),
        "{effects:?}"
    );
    assert_eq!(shown(&state), ["Second"]);

    // Reopening the same candidate before the dismissal answers updates both
    // the reopened page and the list, and cancels stale in-flight List and
    // Show reads so neither can revert it back to open.
    let mut state = listed(vec![first.clone(), second.clone()]);
    state.update(Action::Check(filed(1)));
    let stale_list_effects = state.update(Action::Refresh);
    let [Effect::List(stale_list_ticket, _)] = stale_list_effects[..] else {
        panic!("{stale_list_effects:?}");
    };
    state.open_page(first.id);
    let left = state.page_visit().expect("a page is open");
    state.update(Action::Back);
    let reopened_effects = state.open_page(first.id);
    let [
        Effect::Page(page::Effect::Show {
            ticket: stale_page_ticket,
            ..
        }),
    ] = reopened_effects[..]
    else {
        panic!("{reopened_effects:?}");
    };
    let reopened = state.page_visit().expect("the reopened page is open");
    assert_ne!(reopened, left);
    let effects = state.update(Action::Answer(
        left,
        page::Action::Discarded(true, Ok(Box::new(gone))),
    ));
    let [
        Effect::Page(page::Effect::Show {
            ticket: fresh_page_ticket,
            ..
        }),
        Effect::Page(page::Effect::DeleteWorktree(path)),
        Effect::List(fresh_list_ticket, _),
    ] = effects.as_slice()
    else {
        panic!("{effects:?}");
    };
    assert_eq!(*path, first.worktree);
    assert_ne!(*fresh_page_ticket, stale_page_ticket);
    assert_ne!(*fresh_list_ticket, stale_list_ticket);
    assert_eq!(
        state.page().and_then(Page::candidate).map(|c| &c.state),
        Some(&CandidateState::Discarded)
    );
    assert_eq!(shown(&state), ["Second"]);
    assert!(state.selected().is_empty());

    // Neither the pre-dismissal Shown nor the pre-dismissal Listed can revert
    // the reopened page or the list back to open.
    state.update(Action::Answer(
        reopened,
        page::Action::Shown(
            stale_page_ticket,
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
    state.update(Action::Listed(
        stale_list_ticket,
        Ok(Some(Listed::new(vec![first, second], Vec::new(), None))),
    ));
    assert_eq!(
        state.page().and_then(Page::candidate).map(|c| &c.state),
        Some(&CandidateState::Discarded)
    );
    assert_eq!(shown(&state), ["Second"]);

    // Dismissing on an open page whose candidate isn't in `self.candidates`
    // yet (`newer` is `None`) still clears its row from the selection.
    let item = branch("atlas", "a", "First", 1);
    let mut state = viewing(board(&["atlas"], vec![item.clone()]), Vec::new());
    state.update(Action::Check(CardRef::of(&item)));
    assert_eq!(picked(&state), ["First"]);
    let mut unlisted = candidate(1, "First", 200);
    unlisted.project = "/atlas/.git".into();
    unlisted.branch = "a".into();
    state.open_page(unlisted.id);
    let visit = state.page_visit().expect("a page is open");
    unlisted.state = CandidateState::Discarded;
    let effects = state.update(Action::Answer(
        visit,
        page::Action::Discarded(false, Ok(Box::new(unlisted))),
    ));
    assert!(
        matches!(
            effects.as_slice(),
            [Effect::Page(page::Effect::Show { .. }), Effect::List(..)]
        ),
        "{effects:?}"
    );
    assert!(state.selected().is_empty());
}

#[test]
fn opening_a_channel_on_the_current_page_opens_it_but_a_late_reply_after_back_does_not() {
    let first = candidate(1, "First", 200);
    let second = candidate(2, "Second", 100);
    let channel_id = ChannelId::from_uuid(uuid::Uuid::from_u128(42));
    let mut with_channel = first.clone();
    with_channel.channel = Some(channel_id);

    // Staying on the candidate page that asked opens the channel when the
    // daemon answers, updates both page and list, and refreshes them.
    let mut state = listed(vec![first.clone(), second.clone()]);
    state.open_page(first.id);
    let current_visit = state.page_visit().expect("a page is open");
    let ask_effects = state.update(Action::Page(page::Action::OpenChannel));
    assert!(
        matches!(
            ask_effects.as_slice(),
            [Effect::Page(page::Effect::EnsureChannel(id))] if *id == first.id
        ),
        "{ask_effects:?}"
    );
    let effects = state.update(Action::Answer(
        current_visit,
        page::Action::ChannelReady(Ok(Box::new(with_channel.clone()))),
    ));
    let [
        Effect::Page(page::Effect::Show { .. }),
        Effect::Page(page::Effect::OpenChannel(opened)),
        Effect::List(..),
    ] = effects.as_slice()
    else {
        panic!("{effects:?}");
    };
    assert_eq!(*opened, channel_id);
    assert_eq!(
        state
            .page()
            .and_then(Page::candidate)
            .and_then(|c| c.channel),
        Some(channel_id)
    );
    assert_eq!(
        state
            .candidates()
            .iter()
            .find(|c| c.id == first.id)
            .and_then(|c| c.channel),
        Some(channel_id)
    );

    // After pressing Back, a late ChannelReady updates the list and cancels
    // stale reads without emitting OpenChannel to pull focus away.
    let mut state = listed(vec![first.clone(), second.clone()]);
    let stale_effects = state.update(Action::Refresh);
    let [Effect::List(stale_ticket, _)] = stale_effects[..] else {
        panic!("{stale_effects:?}");
    };
    state.open_page(first.id);
    let left = state.page_visit().expect("a page is open");
    state.update(Action::Back);

    let effects = state.update(Action::Answer(
        left,
        page::Action::ChannelReady(Ok(Box::new(with_channel.clone()))),
    ));
    let [Effect::List(fresh_ticket, _)] = effects[..] else {
        panic!("{effects:?}");
    };
    assert_ne!(fresh_ticket, stale_ticket);
    assert_eq!(
        state
            .candidates()
            .iter()
            .find(|c| c.id == first.id)
            .and_then(|c| c.channel),
        Some(channel_id)
    );
    // The pre-channel list read arriving late cannot clear the channel.
    state.update(Action::Listed(
        stale_ticket,
        Ok(Some(Listed::new(
            vec![first.clone(), second.clone()],
            Vec::new(),
            None,
        ))),
    ));
    assert_eq!(
        state
            .candidates()
            .iter()
            .find(|c| c.id == first.id)
            .and_then(|c| c.channel),
        Some(channel_id)
    );

    // A failure to open the channel still surfaces as a notice after leaving.
    let effects = state.update(Action::Answer(
        left,
        page::Action::ChannelReady(Err("the daemon refused".into())),
    ));
    assert!(
        matches!(
            effects.as_slice(),
            [Effect::Notice { text, details: Some(details), warning: true }]
                if text == "The channel couldn’t be opened." && details == "the daemon refused"
        ),
        "{effects:?}"
    );

    // Switching to a different candidate after Back also updates the list
    // without emitting OpenChannel or touching the other open page.
    let mut state = listed(vec![first.clone(), second.clone()]);
    state.open_page(first.id);
    let left = state.page_visit().expect("a page is open");
    state.update(Action::Back);
    state.open_page(second.id);
    let effects = state.update(Action::Answer(
        left,
        page::Action::ChannelReady(Ok(Box::new(with_channel.clone()))),
    ));
    assert!(
        matches!(effects.as_slice(), [Effect::List(..)]),
        "{effects:?}"
    );
    assert_eq!(
        state
            .candidates()
            .iter()
            .find(|c| c.id == first.id)
            .and_then(|c| c.channel),
        Some(channel_id)
    );
    assert_eq!(state.page().map(Page::id), Some(second.id));
    assert_eq!(
        state
            .page()
            .and_then(Page::candidate)
            .and_then(|c| c.channel),
        None
    );

    // Reopening the same candidate before the departed channel answer arrives
    // updates the reopened page and the list, cancels stale in-flight List and
    // Show reads so neither can clear the channel, and does not auto-open the
    // channel from the left visit.
    let mut state = listed(vec![first.clone(), second.clone()]);
    let stale_list_effects = state.update(Action::Refresh);
    let [Effect::List(stale_list_ticket, _)] = stale_list_effects[..] else {
        panic!("{stale_list_effects:?}");
    };
    state.open_page(first.id);
    let left = state.page_visit().expect("a page is open");
    state.update(Action::Back);
    let reopened_effects = state.open_page(first.id);
    let [
        Effect::Page(page::Effect::Show {
            ticket: stale_page_ticket,
            ..
        }),
    ] = reopened_effects[..]
    else {
        panic!("{reopened_effects:?}");
    };
    let reopened = state.page_visit().expect("the reopened page is open");
    assert_ne!(reopened, left);
    let effects = state.update(Action::Answer(
        left,
        page::Action::ChannelReady(Ok(Box::new(with_channel))),
    ));
    let [
        Effect::Page(page::Effect::Show {
            ticket: fresh_page_ticket,
            ..
        }),
        Effect::List(fresh_list_ticket, _),
    ] = effects.as_slice()
    else {
        panic!("{effects:?}");
    };
    assert_ne!(*fresh_page_ticket, stale_page_ticket);
    assert_ne!(*fresh_list_ticket, stale_list_ticket);
    assert_eq!(
        state
            .page()
            .and_then(Page::candidate)
            .and_then(|c| c.channel),
        Some(channel_id)
    );
    assert_eq!(
        state
            .candidates()
            .iter()
            .find(|c| c.id == first.id)
            .and_then(|c| c.channel),
        Some(channel_id)
    );

    // Neither the pre-channel Shown nor the pre-channel Listed can clear the
    // channel on the reopened page or in the list.
    state.update(Action::Answer(
        reopened,
        page::Action::Shown(
            stale_page_ticket,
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
    state.update(Action::Listed(
        stale_list_ticket,
        Ok(Some(Listed::new(
            vec![first.clone(), second],
            Vec::new(),
            None,
        ))),
    ));
    assert_eq!(
        state
            .page()
            .and_then(Page::candidate)
            .and_then(|c| c.channel),
        Some(channel_id)
    );
    assert_eq!(
        state
            .candidates()
            .iter()
            .find(|c| c.id == first.id)
            .and_then(|c| c.channel),
        Some(channel_id)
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

fn one_changed_file() -> git::Comparison {
    git::Comparison {
        head: "a".repeat(40),
        merge_base: Some("b".repeat(40)),
        base_ref: "main".into(),
        directory: "/src/acme/.git".into(),
        worktree: "/src/acme-1".into(),
        uncommitted: Vec::new(),
        files: vec![crate::repository::DiffEntry {
            path: crate::repository::RepoPath::parse("src/lib.rs").unwrap(),
            old_path: None,
            kind: crate::repository::ChangeKind::Modified,
            added_lines: Some(1),
            removed_lines: Some(0),
        }],
        omitted: 0,
        gaps: Vec::new(),
    }
}

#[test]
fn a_review_sent_keeps_drafts_written_meanwhile_and_the_one_being_edited() {
    let mut state = page_on(candidate(1, "Fix", 100), Vec::new());
    state.update(Action::Page(page::Action::Compared(Ok(Arc::new(
        one_changed_file(),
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
    // draft being sent, still open with new text when the review lands.
    draft(&mut state, 7, "And this");
    state.update(Action::Page(page::Action::EditDraft(0)));
    state.update(Action::Page(page::Action::Draft(
        text_editor::Action::Edit(text_editor::Edit::Paste(Arc::new("Please: ".into()))),
    )));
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
        [
            (7, "And this".to_owned()),
            (3, "Please: Rename this".to_owned())
        ]
    );
}

#[test]
fn send_review_button_counts_saved_drafts_and_open_editor_without_double_counting() {
    let mut state = page_on(candidate(1, "Fix", 100), Vec::new());
    state.set_local(true);
    state.update(Action::Page(page::Action::Tab(PageTab::Files)));
    state.update(Action::Page(page::Action::Compared(Ok(Arc::new(
        one_changed_file(),
    )))));
    let send_review_labels = |state: &mut State, tab: PageTab| {
        state.update(Action::Page(page::Action::Tab(tab)));
        let work = work_ui::State::default();
        crate::ui_controls::accessibility_probe::control_bounds(
            state.view(
                &work,
                Folders::default(),
                false,
                &crate::daemon_health::State::Responsive,
            ),
            900.0,
        )
        .into_iter()
        .filter_map(|(name, _)| name.starts_with("Send review").then_some(name))
        .collect::<Vec<_>>()
    };
    let paste = |state: &mut State, text: &str| {
        state.update(Action::Page(page::Action::Draft(
            text_editor::Action::Edit(text_editor::Edit::Paste(Arc::new(text.into()))),
        )));
    };
    let clear = |state: &mut State| {
        state.update(Action::Page(page::Action::Draft(
            text_editor::Action::SelectAll,
        )));
        state.update(Action::Page(page::Action::Draft(
            text_editor::Action::Edit(text_editor::Edit::Delete),
        )));
    };

    assert!(send_review_labels(&mut state, PageTab::Files).is_empty());
    assert!(send_review_labels(&mut state, PageTab::Conversation).is_empty());

    // Unsaved non-empty inline comment is counted on both tabs.
    state.update(Action::Page(page::Action::Comment(0, 3)));
    paste(&mut state, "First");
    assert_eq!(
        send_review_labels(&mut state, PageTab::Files),
        ["Send review (1) to the authoring agent"]
    );
    assert_eq!(
        send_review_labels(&mut state, PageTab::Conversation),
        ["Send review (1)"]
    );

    // Saving keeps the count at 1, and editing the saved draft does not double-count.
    state.update(Action::Page(page::Action::SaveDraft));
    state.update(Action::Page(page::Action::EditDraft(0)));
    assert_eq!(
        send_review_labels(&mut state, PageTab::Files),
        ["Send review (1) to the authoring agent"]
    );
    assert_eq!(
        send_review_labels(&mut state, PageTab::Conversation),
        ["Send review (1)"]
    );

    // Opening a new unsaved comment alongside the saved draft counts both.
    state.update(Action::Page(page::Action::Comment(0, 7)));
    paste(&mut state, "Second");
    assert_eq!(
        send_review_labels(&mut state, PageTab::Files),
        ["Send review (2) to the authoring agent"]
    );
    assert_eq!(
        send_review_labels(&mut state, PageTab::Conversation),
        ["Send review (2)"]
    );

    // Clearing the unsaved comment leaves only the saved draft counted.
    clear(&mut state);
    assert_eq!(
        send_review_labels(&mut state, PageTab::Files),
        ["Send review (1) to the authoring agent"]
    );
    assert_eq!(
        send_review_labels(&mut state, PageTab::Conversation),
        ["Send review (1)"]
    );

    // Clearing the only saved draft hides the button.
    state.update(Action::Page(page::Action::EditDraft(0)));
    clear(&mut state);
    assert!(send_review_labels(&mut state, PageTab::Files).is_empty());
    assert!(send_review_labels(&mut state, PageTab::Conversation).is_empty());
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
                reason: "no agent".into(),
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

    // What is on its way is still on its way there, so it is never sent
    // twice, and its answer settles it.
    let outgoing = sent(&state.update(Action::Page(page::Action::Send)));
    assert_eq!(
        outgoing.feedback,
        Feedback::Comment("Split this function".into())
    );
    let left = state.page_visit().expect("a page is open");
    state.update(Action::Back);
    state.open_page(first.id);
    assert_eq!(state.page().unwrap().sending(), Some(&outgoing));
    assert!(
        state.update(Action::Page(page::Action::Send)).is_empty(),
        "one send at a time"
    );
    state.update(Action::Answer(
        left,
        page::Action::Sent(outgoing.id, Ok(receipt(&outgoing))),
    ));
    let page = state.page().unwrap();
    assert_eq!(page.sending(), None);
    assert_eq!(page.composer_text().trim(), "");
}

/// Only feedback on its way holds the window: what isn't sent is saved with
/// it, and comes back where it was written.
#[test]
fn unsent_feedback_comes_back_with_the_window() {
    let first = candidate(1, "First", 100);
    let second = candidate(2, "Second", 100);
    let mut state = page_on(first.clone(), Vec::new());
    write(&mut state, "Split this function");
    state.open_page(second.id);
    write(&mut state, "Rename this");
    assert_eq!(state.close_blocker(), None);

    let saved = state.unsent_feedback();
    let mut back = State::with_unsent_feedback(saved.clone());
    assert_eq!(back.unsent_feedback(), saved);
    for (id, words) in [
        (first.id, "Split this function"),
        (second.id, "Rename this"),
    ] {
        back.open_page(id);
        assert_eq!(back.page().unwrap().composer_text().trim(), words);
    }

    let outgoing = sent(&state.update(Action::Page(page::Action::Send)));
    assert!(state.close_blocker().is_some());
    let left = state.page_visit().expect("a page is open");
    state.update(Action::Back);
    assert!(state.close_blocker().is_some());
    state.update(Action::Answer(
        left,
        page::Action::Sent(outgoing.id, Err("the author stopped".into())),
    ));
    assert_eq!(state.close_blocker(), None);
    assert_eq!(state.unsent_feedback().len(), 2);
}

/// A window that won't come back asks about every candidate's feedback, and
/// can't drop what is on its way.
#[test]
fn unsent_feedback_can_be_dropped_unless_it_is_on_its_way() {
    let first = candidate(1, "First", 100);
    let second = candidate(2, "Second", 100);
    let mut state = page_on(first.clone(), Vec::new());
    assert_eq!(state.unsent_blocker(), None);
    write(&mut state, "Split this function");
    let one = state.unsent_blocker();
    assert!(one.is_some());
    state.open_page(second.id);
    write(&mut state, "Rename this");
    assert_ne!(state.unsent_blocker(), one);
    assert_eq!(
        state.unsent_candidates().collect::<Vec<_>>(),
        [second.id, first.id]
    );

    let outgoing = sent(&state.update(Action::Page(page::Action::Send)));
    assert!(!state.discard_unsent());
    state.update(Action::Page(page::Action::Sent(
        outgoing.id,
        Err("the author stopped".into()),
    )));
    assert!(state.discard_unsent());
    assert_eq!(state.unsent_blocker(), None);
    state.open_page(first.id);
    assert_eq!(state.page().unwrap().composer_text().trim(), "");
}

/// Feedback on its way when the window went may have arrived. It is sent again
/// only as the same request, and goes once the timeline shows it.
#[test]
fn feedback_nobody_heard_the_end_of_is_settled_by_the_timeline() {
    let first = candidate(1, "First", 100);
    let mut state = page_on(first.clone(), Vec::new());
    write(&mut state, "Split this function");
    let outgoing = sent(&state.update(Action::Page(page::Action::Send)));
    let saved = state.unsent_feedback();

    // The words are in the composer too, and sending them from there is the
    // same request.
    for again in [page::Action::Retry, page::Action::Send] {
        let mut back = State::with_unsent_feedback(saved.clone());
        show(&mut back, first.clone(), Vec::new());
        assert_eq!(sent(&back.update(Action::Page(again))), outgoing);
    }
    let mut back = State::with_unsent_feedback(saved.clone());
    show(&mut back, first.clone(), Vec::new());
    write(&mut back, "And that one. ");
    let other = sent(&back.update(Action::Page(page::Action::Send)));
    assert_ne!(other.id, outgoing.id, "other words are another request");

    let mut back = State::with_unsent_feedback(saved);
    back.open_page(first.id);
    back.update(Action::Page(page::Action::EarlierRead(Ok(TimelinePage {
        events: vec![receipt(&outgoing).event],
        earlier: None,
        through_ms: None,
    }))));
    assert_eq!(back.page().unwrap().composer_text().trim(), "");
    assert!(back.unsent_feedback().is_empty());
}

/// The answer to feedback can be lost though it arrived. The timeline says so
/// before or after, and then nothing offers to send it again.
#[test]
fn feedback_that_arrived_is_not_offered_again_when_its_answer_is_lost() {
    use crate::{
        agent_execution::mailbox,
        model::{AgentId, MessageId},
    };
    let message = MessageId::from_uuid(uuid::Uuid::from_u128(5));
    let posted = |state| FeedbackDelivery::AuthorMailbox { message, state };
    let agent = AgentId::new();
    let started = FeedbackDelivery::Started {
        agent,
        session: None,
    };
    let unstarted = FeedbackDelivery::FailedToStart {
        agent,
        reason: "no agent".into(),
    };
    for (delivery, arrived) in [
        (FeedbackDelivery::Sent { message }, true),
        (started, true),
        (posted(Some(mailbox::State::Pending)), true),
        (posted(None), false),
        (FeedbackDelivery::Pending, false),
        (FeedbackDelivery::Failed("stopped".into()), false),
        (unstarted, false),
    ] {
        for read_first in [true, false] {
            let mut state = page_on(candidate(1, "First", 100), Vec::new());
            write(&mut state, "Split this function");
            let outgoing = sent(&state.update(Action::Page(page::Action::Send)));
            let mut event = receipt(&outgoing).event;
            if let EventKind::Feedback { delivery: now, .. } = &mut event.kind {
                *now = delivery.clone();
            }
            let read = Action::Page(page::Action::EarlierRead(Ok(TimelinePage {
                events: vec![event],
                earlier: None,
                through_ms: None,
            })));
            let lost = Action::Page(page::Action::Sent(
                outgoing.id,
                Err("the connection was lost".into()),
            ));
            let answers = if read_first {
                [read, lost]
            } else {
                [lost, read]
            };
            for answer in answers {
                state.update(answer);
            }
            assert_eq!(
                state.unsent_feedback().is_empty(),
                arrived,
                "{delivery:?}, read first: {read_first}"
            );
            assert_eq!(
                state.page().unwrap().composer_text().trim(),
                if arrived { "" } else { "Split this function" }
            );
        }
    }
}

/// A failed send whose words were then cleared leaves nothing unsent once it
/// is dismissed; words still there stay.
#[test]
fn a_failed_send_can_be_dismissed_on_its_page() {
    let mut state = page_on(candidate(1, "First", 100), Vec::new());
    write(&mut state, "Split this function");
    let outgoing = sent(&state.update(Action::Page(page::Action::Send)));
    let visit = state.page_visit().expect("a page is open");
    state.update(Action::Answer(
        visit,
        page::Action::Sent(outgoing.id, Err("the author stopped".into())),
    ));
    state.update(Action::Page(page::Action::DismissFailure));
    assert_eq!(
        state.page().unwrap().composer_text().trim(),
        "Split this function"
    );
    assert!(!state.unsent_feedback().is_empty());
    for edit in [
        text_editor::Action::SelectAll,
        text_editor::Action::Edit(text_editor::Edit::Delete),
    ] {
        state.update(Action::Page(page::Action::Compose(edit)));
    }
    assert!(state.unsent_feedback().is_empty());
}

/// A review is sent from Files changed, so its failure is said there too, once
/// on each tab, with its comments still to be sent.
#[test]
fn a_review_that_failed_says_so_on_every_tab() {
    let mut state = page_on(candidate(1, "First", 100), Vec::new());
    state.set_local(true);
    state.update(Action::Page(page::Action::Tab(PageTab::Files)));
    state.update(Action::Page(page::Action::Compared(Ok(Arc::new(
        one_changed_file(),
    )))));
    state.update(Action::Page(page::Action::Comment(0, 3)));
    state.update(Action::Page(page::Action::Draft(
        text_editor::Action::Edit(text_editor::Edit::Paste(Arc::new("Rename this".into()))),
    )));
    state.update(Action::Page(page::Action::SaveDraft));
    let review = sent(&state.update(Action::Page(page::Action::SendReview)));
    state.update(Action::Page(page::Action::Sent(
        review.id,
        Err("the review is too long".into()),
    )));
    for tab in [PageTab::Files, PageTab::Commits, PageTab::Conversation] {
        state.update(Action::Page(page::Action::Tab(tab)));
        let work = work_ui::State::default();
        let controls = crate::ui_controls::accessibility_probe::control_bounds(
            state.view(
                &work,
                Folders::default(),
                false,
                &crate::daemon_health::State::Responsive,
            ),
            900.0,
        );
        for name in ["Try again", "Send to a new chat", "Dismiss this error"] {
            assert_eq!(
                controls.iter().filter(|(shown, _)| shown == name).count(),
                1,
                "{name} on {tab:?}: {controls:?}"
            );
        }
    }
    assert_eq!(state.page().unwrap().drafts()[0].text, "Rename this");

    // Dismissing it leaves the keyboard on something the tab shows.
    for (tab, focused) in [
        (PageTab::Conversation, page::COMPOSER_ID),
        (PageTab::Files, page::BACK_ID),
    ] {
        state.update(Action::Page(page::Action::Tab(tab)));
        let effects = state.update(Action::Page(page::Action::DismissFailure));
        assert!(
            matches!(&effects[..], [Effect::Page(page::Effect::Focus(id))]
                if *id == widget::Id::new(focused)),
            "{effects:?}"
        );
    }
    assert_eq!(state.page().unwrap().drafts().len(), 1);
}

/// The daemon's word that it took `outgoing` and is delivering it.
fn receipt(outgoing: &page::Outgoing) -> FeedbackReceipt {
    FeedbackReceipt {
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
    }
}

#[test]
fn feedback_that_fails_after_its_page_was_left_is_kept_to_send_again() {
    let first = candidate(1, "First", 100);
    let mut state = page_on(first.clone(), Vec::new());
    write(&mut state, "Split this function");
    let outgoing = sent(&state.update(Action::Page(page::Action::Send)));
    let left = state.page_visit().expect("a page is open");
    state.update(Action::Back);
    let effects = state.update(Action::Answer(
        left,
        page::Action::Sent(outgoing.id, Err("the author stopped".into())),
    ));
    assert!(
        matches!(effects.as_slice(), [Effect::Notice { details: Some(details), warning: true, .. }] if details == "the author stopped"),
        "{effects:?}"
    );
    state.open_page(first.id);
    assert_eq!(
        state.page().unwrap().composer_text().trim(),
        "Split this function"
    );
    let retried = sent(&state.update(Action::Page(page::Action::Retry)));
    assert_eq!(
        retried, outgoing,
        "the same request, so it is recorded once"
    );

    // Once it does arrive, nothing is left to send.
    let left = state.page_visit().expect("a page is open");
    state.update(Action::Back);
    let effects = state.update(Action::Answer(
        left,
        page::Action::Sent(outgoing.id, Ok(receipt(&outgoing))),
    ));
    assert!(effects.is_empty(), "{effects:?}");
    assert!(state.unsent.is_empty());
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

/// It does with the keyboard anywhere on the page, not only in the comment.
#[test]
fn escape_closes_a_line_comment_before_leaving_the_page() {
    let mut state = page_on(candidate(1, "Fix", 100), Vec::new());
    state.update(Action::Page(page::Action::Compared(Ok(Arc::new(
        one_changed_file(),
    )))));
    state.update(Action::Page(page::Action::Comment(0, 3)));
    let escape = pressing("Escape", Modifiers::empty());
    assert!(matches!(
        state.key(&escape),
        Some(Action::Page(page::Action::CloseDraft))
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
        state.update(Action::CheckProject(project.into()));
    };
    state.update(Action::Step(ListStep::Next));
    state.update(Action::ToggleCurrent);
    mark(&mut state, "/atlas/.git");
    assert_eq!(picked(&state), ["First", "Second"]);
    mark(&mut state, "/comet/.git");
    assert_eq!(picked(&state), ["First", "Second", "Third"]);
    mark(&mut state, "/atlas/.git");
    assert_eq!(picked(&state), ["Third"]);
}

/// A project can have hundreds of worktrees nobody needs any more. One press
/// selects them all, and they are asked about together.
#[test]
fn finished_worktrees_are_selected_and_asked_about_together() {
    let mut merged = branch("atlas", "fix/done", "Done", 1);
    merged.pull_request = Some(work::PullRequest {
        state: work::PullRequestState::Merged,
        ..pull_request(4, "Done")
    });
    let mut open = branch("atlas", "feat/open", "Open", 1);
    open.pull_request = Some(pull_request(5, "Open"));
    let items = vec![open, branch("atlas", "a", "First", 2), merged];
    let mut state = viewing(board(&["atlas"], items), Vec::new());
    state.set_pull_request_filter(PullRequestFilter::With);
    assert_eq!(shown(&state), ["Open"]);
    state.update(Action::SelectAll);
    assert!(state.update(Action::DeleteSelected).is_empty());
    state.update(Action::ClearSelection);

    state.set_pull_request_filter(PullRequestFilter::Without);
    assert_eq!(shown(&state), ["First", "1 finished"]);
    let done = work::ItemKey::Branch("fix/done".to_owned());
    assert!(state.items().iter().all(|item| item.key != done));
    state.update(Action::CheckFold(Fold::Finished));
    assert_eq!(shown(&state), ["First", "1 finished", "Done"]);
    assert_eq!(picked(&state), ["Done"]);
    let effects = state.update(Action::DeleteSelected);
    let [Effect::ConfirmDelete(asked)] = &effects[..] else {
        panic!("{effects:?}");
    };
    assert_eq!(
        asked[..],
        [Clearable {
            title: "Done".to_owned(),
            detail: "atlas · fix/done".to_owned(),
            worktree: "/trees/atlas-fix-done".into(),
        }]
    );
    // The line has the keyboard, where Space is its mark.
    state.update(Action::ToggleCurrent);
    assert!(picked(&state).is_empty());
    state.update(Action::ToggleCurrent);
    assert_eq!(picked(&state), ["Done"]);

    // One that is being deleted says so, and isn't asked about again.
    let deleting = |shown| HashMap::from([(PathBuf::from("/trees/atlas-fix-done"), shown)]);
    state.set_deletions(deleting(RowDeletion::Deleting));
    assert!(picked(&state).is_empty());
    state.update(Action::CheckFold(Fold::Finished));
    assert!(picked(&state).is_empty());
    let says = |state: &State, words: &str| {
        accessible_nodes(state)
            .iter()
            .any(|node| node.node().label().is_some_and(|name| name.contains(words)))
    };
    assert!(says(&state, "Deleting its worktree"));
    state.set_deletions(deleting(RowDeletion::Failed {
        reason: "Git is busy.".into(),
        can_keep: true,
        review: false,
    }));
    assert!(says(
        &state,
        "Its worktree couldn’t be deleted: Git is busy"
    ));
}

/// Given the keyboard, the list takes it on a row, where Enter opens it: the
/// first, or the one the keyboard was last on.
#[test]
fn the_keyboard_arrives_on_a_row() {
    assert_eq!(State::default().keyboard_focus(), None, "nothing is listed");
    let mut state = inbox();
    let first = state.shown[0].clone();
    assert_eq!(state.keyboard_focus(), Some(row_id(&first)));
    state.update(Action::Step(ListStep::Next));
    state.update(Action::Step(ListStep::Next));
    let second = state.shown[1].clone();
    assert_eq!(state.keyboard_focus(), Some(row_id(&second)));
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

    // A filter hides rows without letting them go, and nothing is done to
    // them unseen.
    state.update(Action::Query("candidate 5".into()));
    assert_eq!(shown(&state), ["Candidate 5"]);
    assert_eq!(state.selected(), [filed(5)]);
    assert!(says(&state, "2 selected, 1 hidden"));
    let effects = state.update(Action::DismissSelected);
    let [Effect::ConfirmDismiss(targets)] = &effects[..] else {
        panic!("{effects:?}");
    };
    assert_eq!(targets.iter().map(|it| it.id).collect::<Vec<_>>(), [id(5)]);

    state.update(Action::Query("candidate 3".into()));
    assert!(says(&state, "2 selected, 2 hidden"));
    assert!(state.update(Action::DismissSelected).is_empty());

    state.update(Action::Query(String::new()));
    assert_eq!(state.selected(), [filed(1), filed(5)]);
    assert!(says(&state, "2 selected"));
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

/// The page keys go as far as still shows the row they left, and select with
/// Shift as the arrows do.
#[test]
fn page_keys_step_by_what_the_list_shows() {
    let none = Modifiers::empty();
    let mut state = inbox();
    // Room for three rows.
    let height = list::height_of(&[Line::Row(0), Line::Row(1), Line::Row(2)]);
    state.scroll.set((0.0, height));
    press(&mut state, "Home", none);
    let mut walked = Vec::new();
    for key in ["PageDown", "PageDown", "PageDown", "PageUp"] {
        press(&mut state, key, none);
        walked.extend(current(&state));
    }
    assert_eq!(
        walked,
        ["Candidate 3", "Candidate 5", "Candidate 6", "Candidate 4"]
    );
    press(&mut state, "Home", none);
    press(&mut state, "PageDown", Modifiers::SHIFT);
    assert_eq!(
        picked(&state),
        ["Candidate 1", "Candidate 2", "Candidate 3"]
    );
}

/// The letters the view answers are found by their keys on a layout of
/// another script.
#[test]
fn letters_answer_on_cyrillic_and_greek_layouts() {
    use keyboard::key::Code;
    let none = Modifiers::empty();
    let mut state = listed(vec![candidate(1, "One", 10)]);
    state.set_halts(HashMap::from([(session(1), cut_off(None))]));
    press(&mut state, "Home", none);
    assert!(matches!(
        state.key(&typing("ф", Code::KeyA, Modifiers::CTRL)),
        Some(Action::SelectAll)
    ));
    for character in ["с", "ψ"] {
        assert!(matches!(
            state.key(&typing(character, Code::KeyC, none)),
            Some(Action::OpenChat(chat)) if chat == session(1)
        ));
    }
    state.open_page(id(1));
    assert!(matches!(
        state.key(&typing("с", Code::KeyC, none)),
        Some(Action::Page(page::Action::FocusComposer))
    ));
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
    assert!(state.update(Action::Step(ListStep::Next)).is_empty());
    read(&mut state, Ok(Vec::new()));
    assert_eq!(press(&mut state, "Down", Modifiers::empty()).len(), 1);
}

/// Rows stay under the pointer while it is over the list. Without it, what
/// an agent is at now goes first at once, whatever the person did here before,
/// and the keyboard stays on its row.
#[test]
fn rows_hold_their_places_under_the_pointer_only() {
    let listing = |first: u64, second: u64| {
        let items = vec![
            branch("atlas", "a", "First", first),
            branch("atlas", "b", "Second", second),
        ];
        Arc::new(board(&["atlas"], items))
    };
    let mut state = viewing(Board::clone(&listing(1, 2)), Vec::new());
    state.update(Action::Step(ListStep::Next));
    assert_eq!(current(&state).as_deref(), Some("First"));
    state.update(Action::Pointed(true));
    state.show_board(Some(&listing(2, 1)));
    assert_eq!(shown(&state), ["First", "Second"]);

    // A board that brings nothing new is the moment to sort them.
    state.update(Action::Pointed(false));
    state.show_board(Some(&listing(2, 1)));
    assert_eq!(shown(&state), ["Second", "First"]);
    assert_eq!(current(&state).as_deref(), Some("First"));
    state.show_board(Some(&listing(1, 2)));
    assert_eq!(shown(&state), ["First", "Second"]);

    // A pointer that was there when the list went away may be anywhere.
    state.update(Action::Pointed(true));
    state.shown_again();
    state.show_board(Some(&listing(2, 1)));
    assert_eq!(shown(&state), ["Second", "First"]);
}

/// A list of branches stays one when the first of them gets a pull request,
/// which would else take every other row away while it is read.
#[test]
fn a_first_pull_request_leaves_the_branches_listed() {
    let mut state = viewing(two_projects(), Vec::new());
    state.set_pull_request_filter(PullRequestFilter::With);
    assert_eq!(
        state.filter.pull_requests,
        PullRequestFilter::Without,
        "there is no pull request"
    );
    let mut changed = two_projects();
    changed.items[0].pull_request = Some(pull_request(48, "Keep labels upright"));
    state.show_board(Some(&Arc::new(changed)));
    assert_eq!(state.filter.pull_requests, PullRequestFilter::Without);
    state.shown_again();
    assert_eq!(state.filter.pull_requests, PullRequestFilter::With);
}

/// A dismissed branch still has its changes to read, though its agent is
/// there; one that has none opens the agent's chat.
#[test]
fn a_finished_branch_opens_what_there_is_of_it() {
    for (ahead, chat) in [(2, false), (0, true)] {
        let mut item = branch("atlas", "idea", "idea", 1);
        item.comparison.as_mut().unwrap().ahead = ahead;
        item.dirty = Some(work::Dirty::default());
        item.sessions = vec![work::Session {
            id: session(7),
            provider: Some(Provider::Claude),
            title: None,
            state: ActivityState::Idle,
            background: None,
            standing: None,
        }];
        let mut dismissed = candidate(1, "Idea", NOW);
        dismissed.project = "/atlas/.git".into();
        dismissed.branch = "idea".into();
        dismissed.state = CandidateState::Discarded;
        let mut state = viewing(board(&["atlas"], vec![item.clone()]), vec![dismissed]);
        assert!(!state.rows[0].is_work());
        let opens = state.update(Action::Click(CardRef::of(&item)));
        assert_eq!(
            matches!(opens.last(), Some(Effect::OpenChat(_))),
            chat,
            "{ahead} ahead: {opens:?}"
        );
    }
}

/// A comment makes its pull request the latest touched. The list keeps its
/// order all the same while one opened from it is read, so that the next is
/// one not read yet.
#[test]
fn reading_what_was_opened_holds_the_rows() {
    let listing = |first: u64, second: u64| {
        let items = vec![
            branch("atlas", "a", "First", first),
            branch("atlas", "b", "Second", second),
        ];
        Arc::new(board(&["atlas"], items))
    };
    let mut state = viewing(Board::clone(&listing(1, 2)), Vec::new());
    state.go_on_from(state.shown[1].clone());
    state.show_board(Some(&listing(2, 1)));
    assert_eq!(shown(&state), ["First", "Second"]);
    state.shown_again();
    assert_eq!(shown(&state), ["First", "Second"]);

    state.done_reading();
    state.shown_again();
    assert_eq!(shown(&state), ["Second", "First"]);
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
        folders: Folders::default(),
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
        background: None,
        standing: None,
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
        folders: Folders::default(),
        modal_open: false,
        daemon_health: &crate::daemon_health::State::Responsive,
    };
    let widths = [900.0, 360.0, 285.0];
    let header = assert_controls_whole(|| view.header(), 1_200.0, &widths);
    for expected in [
        "Filter 4 candidates",
        "Choose project",
        "Only what an agent is on, 1 candidate",
        "Only branches without a pull request, 3 candidates",
        "Open pull requests and agents at work, 1 candidate",
    ] {
        assert!(header.iter().any(|name| name == expected), "{header:?}");
    }
    let selection = assert_controls_whole(
        || view.selection_bar().expect("a row is selected"),
        1_200.0,
        &widths,
    );
    assert_eq!(selection, ["Clear selection", "Select all 4", "Dismiss"]);

    // With all there is to offer, each says how many it is about.
    state.set_steward(Some(Arc::default()));
    state.update(Action::SelectAll);
    let view = list::View {
        state: &state,
        work: &work,
        folders: Folders::default(),
        modal_open: false,
        daemon_health: &crate::daemon_health::State::Responsive,
    };
    let selection = assert_controls_whole(
        || view.selection_bar().expect("rows are selected"),
        1_200.0,
        &widths,
    );
    assert_eq!(
        selection,
        [
            "Clear selection",
            "Dismiss 1 filed for review",
            "Steward",
            "Steward and merge",
            "Delete 2 worktrees",
        ]
    );
}

/// The pull requests of others are no work of the person's, but those that
/// wait for their review are a press or two away, whatever project they are in.
#[test]
fn the_list_leads_to_the_pull_requests_that_wait_for_a_review() {
    let mut state = viewing(two_projects(), Vec::new());
    let review = |name: &str, number| Review {
        project: format!("/{name}/.git").into(),
        number,
        title: format!("{name} {number}"),
        url: format!("https://github.com/fixture/{name}/pull/{number}"),
    };
    state.facts.reviews = vec![review("atlas", 1), review("comet", 2), review("comet", 3)];
    let all = "3 pull requests wait for your review";
    assert!(says(&state, all));

    state.update(Action::ReviewsMenu(true));
    assert_eq!(state.menu, Some(REVIEWS_CONTROL_ID));
    let work = work_ui::State::default();
    let view = list::View {
        state: &state,
        work: &work,
        folders: Folders::default(),
        modal_open: false,
        daemon_health: &crate::daemon_health::State::Responsive,
    };
    let choices = nodes_of(view.review_choices(state.reviews().collect()));
    let names: Vec<_> = choices
        .iter()
        .filter(|node| node.node().role() == Role::Button)
        .filter_map(|node| node.node().label().map(str::to_owned))
        .collect();
    assert_eq!(names, ["atlas 1", "comet 2", "comet 3"]);
    let opened = state.update(Action::OpenReview(review("comet", 3)));
    assert!(
        matches!(
            &opened[..],
            [Effect::Board(work_ui::Effect::OpenPullRequest {
                number: 3,
                ..
            })]
        ),
        "{opened:?}"
    );
    assert_eq!(state.menu, None);

    state.update(Action::Project(Some("/atlas/.git".into())));
    assert!(says(&state, "1 pull request waits for your review"));
    assert!(!says(&state, all));

    // Above a list still being read it would move what comes.
    let mut unread = State::default();
    unread.facts.reviews = vec![review("atlas", 1)];
    assert!(!says(&unread, "1 pull request waits for your review"));
}

/// An agent on what is no work yet is listed for as long as it is at work or
/// needs the person, by what the window knows of it rather than what its
/// provider last reported.
#[test]
fn what_an_agent_needs_is_told_by_its_standing() {
    use crate::agent::standing::{Failure, Standing as Doing};
    for (reported, standing, says) in [
        (ActivityState::Working, None, Some("an agent is working")),
        (
            ActivityState::Question,
            None,
            Some("Waiting for your answer"),
        ),
        (
            ActivityState::Idle,
            Some(Doing::Approval),
            Some("Waiting for your permission"),
        ),
        (
            ActivityState::Idle,
            Some(Doing::Failed(Failure::Crashed)),
            Some(Failure::Failed.label()),
        ),
        (
            ActivityState::Idle,
            Some(Doing::Limited),
            Some("Out of usage"),
        ),
        (ActivityState::Idle, None, None),
    ] {
        let mut item = branch("atlas", "idea", "idea", 1);
        item.comparison.as_mut().unwrap().ahead = 0;
        item.sessions = vec![work::Session {
            id: session(7),
            provider: Some(Provider::Claude),
            title: None,
            state: reported,
            background: None,
            standing,
        }];
        let mut state = viewing(board(&["atlas"], vec![item]), Vec::new());
        state.update(Action::PullRequests(PullRequestFilter::With));
        assert_eq!(state.counts.open, shown(&state).len(), "{standing:?}");
        let Some(words) = says else {
            assert!(shown(&state).is_empty(), "{standing:?}");
            continue;
        };
        assert_eq!(shown(&state).len(), 1, "{standing:?}");
        let name = row_name(&state);
        assert!(name.contains(words), "{standing:?}: {name}");
        state.update(Action::Step(ListStep::Next));
        let opens = state.update(Action::OpenCurrent);
        assert!(
            matches!(opens[..], [Effect::OpenChat(chat)] if chat == session(7)),
            "{standing:?}: {opens:?}"
        );
    }
}

/// An agent that waits for the person is listed wherever it is, with its chat
/// a key away, and one at work in a new worktree before it changes anything.
/// What it is in is no work, and can't be deleted from under it.
#[test]
fn an_agent_is_listed_where_there_is_no_work_yet() {
    let doing = |name: &str, state| {
        let mut item = branch("atlas", name, name, 1);
        item.comparison.as_mut().unwrap().ahead = 0;
        item.sessions = vec![work::Session {
            id: session(7),
            provider: Some(Provider::Claude),
            title: None,
            state,
            background: None,
            standing: None,
        }];
        item
    };
    let on_main = |state| {
        let mut item = doing("main", state);
        item.worktree.as_mut().unwrap().primary = true;
        item
    };
    let dismissed = |state| {
        let mut item = doing("again", state);
        item.comparison.as_mut().unwrap().ahead = 2;
        item
    };
    let filed = Candidate {
        project: "/atlas/.git".into(),
        branch: "again".into(),
        state: CandidateState::Discarded,
        ..candidate(1, "Dismissed", NOW)
    };
    let list = |item| viewing(board(&["atlas"], vec![item]), vec![filed.clone()]);
    for (item, waits) in [
        (on_main(ActivityState::Approval), true),
        (doing("idea", ActivityState::Approval), true),
        (dismissed(ActivityState::Approval), true),
        (doing("idea", ActivityState::Working), false),
    ] {
        let mut state = list(item);
        assert_eq!(shown(&state).len(), 1);
        assert!(!state.rows[0].is_finished());
        let name = row_name(&state);
        assert_eq!(
            name.contains("Waiting for your permission"),
            waits,
            "{name}"
        );
        assert!(state.items().is_empty(), "it is no work to have looked at");

        state.update(Action::Step(ListStep::Next));
        let opens = state.key(&pressing("c", Modifiers::empty()));
        assert_eq!(
            matches!(opens, Some(Action::OpenChat(chat)) if chat == session(7)),
            waits
        );
        let opens = state.update(Action::OpenCurrent);
        assert!(matches!(opens[..], [Effect::OpenChat(chat)] if chat == session(7)));
        let card = state.rows[0].card.clone();
        let opens = state.update(Action::OnRow(card, RowCommand::OpenSession(session(7))));
        assert!(matches!(
            opens[..],
            [Effect::Board(work_ui::Effect::FocusSession(chat))] if chat == session(7)
        ));
        state.set_steward(Some(Arc::default()));
        state.update(Action::SelectAll);
        assert_eq!(picked(&state).len(), 1);
        assert_eq!(state.clearable().count(), 0);
        assert_eq!(state.stewardable().count(), 0);
        assert!(says(&state, "An agent is still there"));
    }
    assert!(shown(&list(on_main(ActivityState::Working))).is_empty());
    assert!(shown(&list(dismissed(ActivityState::Working))).is_empty());
}

/// A row says what became of the problems sent back to its agent, in the words
/// of `cagents work`, unless it says as much another way.
#[test]
fn a_row_says_what_became_of_the_problems_sent_back_to_its_agent() {
    use crate::{
        steward_ui::test_support::entry,
        work::holders::{SendBack, SentBack},
    };
    use steward::{Queue, State as Stage};

    let mut item = branch("atlas", "feat/labels", "wip", 2);
    item.summary = Some("Labels stay upright.".to_owned());
    item.pull_request = Some(pull_request(48, "Labels"));
    let told = |became: SendBack| {
        let mut work = work_ui::State::default();
        work.update(work_ui::Action::Watched(
            work.watch_generation(),
            work_ui::Watch::SentBack(vec![SentBack {
                project: "/atlas/.git".into(),
                number: 48,
                state: became,
            }]),
        ));
        work
    };
    let fails = SendBack::Fails {
        check: "test".into(),
        tries: 2,
    };
    let needs_you = "Needs you: `test` still fails after two tries";
    let row = |item: &Item| viewing(board(&["atlas"], vec![item.clone()]), Vec::new());
    let sent = row_name_with(&row(&item), &told(SendBack::Sent));
    assert!(
        sent.contains(", Labels stay upright., Sent back to its agent, "),
        "{sent}"
    );
    let stuck = row_name_with(&row(&item), &told(fails.clone()));
    assert!(stuck.contains(&format!(", {needs_you}, ")), "{stuck}");

    // What is being stewarded, or will be, doesn't need the person yet.
    let stewarded = |stage| {
        let mut state = row(&item);
        state.set_steward(Some(Arc::new(Queue {
            entries: vec![entry(ItemRef::of(&item), stage)],
        })));
        state
    };
    for stage in [Stage::Queued, Stage::Running, Stage::NeedsMe] {
        let taken = row_name_with(&stewarded(stage), &told(fails.clone()));
        assert!(!taken.contains("Needs you:"), "{taken}");
    }
    let runs = row_name_with(&stewarded(Stage::Running), &told(SendBack::Sent));
    assert!(!runs.contains("Sent back"), "{runs}");
    let failed = row_name_with(&stewarded(Stage::Failed), &told(fails.clone()));
    assert!(failed.contains(needs_you), "{failed}");

    // Its agent says it, there and stopped or waiting.
    let mut at_work = item.clone();
    let agent = |state| work::Session {
        id: session(2),
        provider: Some(Provider::Claude),
        title: None,
        state,
        background: None,
        standing: None,
    };
    at_work.sessions = vec![agent(ActivityState::Idle)];
    let mut stopped = row(&at_work);
    stopped.set_halts(HashMap::from([(session(2), cut_off(None))]));
    let name = row_name_with(&stopped, &told(SendBack::AgentCutOff));
    assert!(name.contains(", Cut off. "), "{name}");
    assert!(!name.contains("Needs you"), "{name}");
    let name = row_name_with(&stopped, &told(fails.clone()));
    assert!(name.contains(needs_you), "{name}");
    at_work.sessions = vec![agent(ActivityState::Approval)];
    let asks = row_name_with(&row(&at_work), &told(fails));
    assert!(asks.contains("Waiting for your permission"), "{asks}");
    assert!(!asks.contains("Needs you"), "{asks}");
}

#[test]
fn failed_candidate_page_and_tabs_offer_try_again_and_recover_on_reopen_or_poll() {
    let page_controls = |state: &State| {
        let work = work_ui::State::default();
        crate::ui_controls::accessibility_probe::control_bounds(
            state.view(
                &work,
                Folders::default(),
                false,
                &crate::daemon_health::State::Responsive,
            ),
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
    state.update(Action::Page(page::Action::Commits(Err(
        "git rev-list failed".into(),
    ))));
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
    state.update(Action::Page(page::Action::Commits(Err(
        "git rev-list failed again".into(),
    ))));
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
    state.update(Action::Page(page::Action::Commits(Err(
        "still unavailable 1".into(),
    ))));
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
    state.update(Action::Page(page::Action::Commits(Err(
        "still unavailable 2".into(),
    ))));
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
    state.update(Action::Page(page::Action::Commits(Err(
        "still unavailable 3".into(),
    ))));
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
    state.update(Action::Page(page::Action::Commits(Err(
        "still unavailable 4".into(),
    ))));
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

/// A chat's start moves no revision, so the page reads everything until it
/// shows the start, but not for ever where nothing will tell of one.
#[test]
fn a_page_reads_in_full_while_a_chat_is_to_start() {
    use crate::candidates::SessionStatus;

    let revision = crate::candidates::Revision {
        epoch: uuid::Uuid::from_u128(9),
        sequence: 5,
    };
    let agent = crate::model::AgentId::new();
    // Feedback sent to a new agent, and the link to its chat.
    let events = |chat: Option<TerminalId>, status: SessionStatus| {
        [
            EventKind::Feedback {
                id: uuid::Uuid::from_u128(7),
                feedback: Feedback::Comment("Keep the order".into()),
                destination: FeedbackDestination::NewSession {
                    provider: None,
                    account: None,
                },
                delivery: FeedbackDelivery::Started {
                    agent,
                    session: chat,
                },
            },
            EventKind::SessionLinked {
                agent: Some(agent),
                session: chat,
                status,
            },
        ]
        .into_iter()
        .zip(1..)
        .map(|(kind, sequence)| Event {
            sequence,
            at_ms: 10,
            kind,
        })
        .collect::<Vec<_>>()
    };
    let show = |effects: Vec<Effect>| {
        effects
            .into_iter()
            .find_map(|effect| match effect {
                Effect::Page(page::Effect::Show { ticket, known, .. }) => Some((ticket, known)),
                _ => None,
            })
            .expect("the page is read")
    };
    let answer = |state: &mut State, ticket, events| {
        state.update(Action::Page(page::Action::Shown(
            ticket,
            Ok(Some(Box::new(page::Shown {
                candidate: candidate(1, "Waits", 10),
                timeline: TimelinePage {
                    events,
                    earlier: None,
                    through_ms: None,
                },
                sessions: Vec::new(),
                revision: Some(revision),
            }))),
        )));
    };
    let poll = |state: &mut State| {
        state.age_page(page::PAGE_POLL);
        show(state.freshen_page())
    };

    let mut state = State::default();
    let (ticket, _) = show(state.open_page(id(1)));
    answer(&mut state, ticket, events(None, SessionStatus::Pending));
    let (ticket, known) = poll(&mut state);
    assert_eq!(known, None, "a check would not tell that the chat started");

    // One that never starts is waited for no longer for being read again.
    state.age_page(page::STARTS_WITHIN);
    answer(&mut state, ticket, events(None, SessionStatus::Pending));
    let (_, known) = poll(&mut state);
    assert_eq!(known, Some(revision), "the wait for a start ends");

    // An older daemon never adds the chat to the feedback, but its link tells.
    for chat in [Some(session(3)), None] {
        let mut state = State::default();
        let (ticket, _) = show(state.open_page(id(1)));
        answer(&mut state, ticket, events(None, SessionStatus::Pending));
        let (ticket, _) = poll(&mut state);
        answer(&mut state, ticket, events(chat, SessionStatus::Running));
        let (_, known) = poll(&mut state);
        assert_eq!(known, Some(revision), "{chat:?} has started");
    }
}

#[test]
fn page_stale_notice_offers_try_again_and_defers_during_daemon_outage() {
    let controls = |state: &State, health: &crate::daemon_health::State| {
        let work = work_ui::State::default();
        crate::ui_controls::accessibility_probe::control_bounds(
            state.view(&work, Folders::default(), false, health),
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

/// A row says where its work is in the steward queue, which stays so as the
/// board is read again, and nothing of the queue shows without one.
#[test]
fn a_row_says_where_its_work_is_in_the_steward_queue() {
    use crate::steward_ui::test_support::entry;
    use steward::{Queue, State as Stage};
    let items = [
        branch("atlas", "a", "First", 1),
        branch("atlas", "b", "Second", 2),
    ];
    let mut state = viewing(board(&["atlas"], items.to_vec()), Vec::new());
    assert!(!row_name(&state).contains("steward"));
    let queue = Queue {
        entries: vec![
            entry(ItemRef::of(&items[1]), Stage::Queued),
            entry(ItemRef::of(&items[0]), Stage::Queued),
        ],
    };
    state.set_steward(Some(Arc::new(queue)));
    let said = "Queued 2 in the steward queue";
    assert!(row_name(&state).contains(said), "{}", row_name(&state));
    state.show_board(Some(&Arc::new(board(&["atlas"], vec![items[0].clone()]))));
    assert!(row_name(&state).contains(said), "{}", row_name(&state));
    state.set_steward(None);
    assert!(!row_name(&state).contains("steward"));
}

/// Work that was to be merged says that no pull request was found from its
/// branch once GitHub was read after its run ended.
#[test]
fn a_row_to_be_merged_says_that_no_pull_request_was_found_for_it() {
    use crate::steward_ui::test_support::entry;
    use steward::{Mode, Queue, State as Stage};
    let item = branch("atlas", "a", "First", 1);
    let detached = Item {
        key: work::ItemKey::Worktree("/trees/atlas-a".into()),
        ..item.clone()
    };
    let name = |item: &Item, forge: work::Forge| {
        let mut done = entry(ItemRef::of(item), Stage::Done);
        done.mode = Mode::Merge;
        done.finished_at_unix_ms = Some(NOW);
        let mut board = board(&["atlas"], vec![item.clone()]);
        board.projects[0].forge = forge;
        let mut state = viewing(board, Vec::new());
        state.set_steward(Some(Arc::new(Queue {
            entries: vec![done],
        })));
        row_name(&state)
    };
    let synced = |at_unix_ms| work::Forge::Synced {
        at_unix_ms,
        error: None,
    };
    let known = "Finished · no pull request found in the steward queue";
    let unknown = "Finished in the steward queue";
    let later = NOW + 5 * 60_000;
    for (item, forge, said) in [
        (&item, synced(later), known),
        (&item, synced(NOW), unknown),
        (&item, work::Forge::Pending, unknown),
        (&item, work::Forge::NotGitHub, unknown),
        (&detached, synced(later), unknown),
    ] {
        let name = name(item, forge);
        assert!(name.contains(said), "{name}");
    }
}

#[test]
fn a_menu_opened_on_one_of_several_selected_rows_marks_them_all() {
    let items = [
        branch("atlas", "a", "First", 1),
        branch("atlas", "b", "Second", 2),
    ];
    let mut state = viewing(board(&["atlas"], items.to_vec()), Vec::new());
    let queue = steward::Queue::default();
    let marked = |state: &State, selected| {
        let choices = state.steward_choices(&queue, &items[0], selected);
        let Some(steward_ui::Command::Ask(steward::Request::Mark { items, .. })) =
            choices[0].command.clone()
        else {
            panic!("the first marks");
        };
        items
    };
    let all: Vec<_> = items.iter().map(ItemRef::of).collect();
    assert_eq!(marked(&state, false), all[..1]);
    state.update(Action::SelectAll);
    assert_eq!(marked(&state, true), all);
    assert_eq!(marked(&state, false), all[..1], "one outside the selection");
}

/// The selected rows are marked together, in the list's order, and stay
/// selected until the queue has them. The keyboard goes to the row it was on,
/// as the bar goes with the selection.
#[test]
fn the_selected_work_is_marked_for_the_steward_queue() {
    use crate::steward_ui::test_support::entry;
    let items = [
        branch("atlas", "a", "First", 1),
        branch("atlas", "b", "Second", 2),
    ];
    let mut state = viewing(board(&["atlas"], items.to_vec()), Vec::new());
    state.update(Action::SelectAll);
    let mark = Action::StewardSelected(steward::Mode::Merge);
    assert!(state.update(mark.clone()).is_empty(), "there is no queue");
    state.set_steward(Some(Arc::default()));
    let effects = state.update(mark);
    let [
        Effect::Steward(steward_ui::Command::Ask(asked), rows),
        Effect::LeaveKeyboardOn(_),
    ] = &effects[..]
    else {
        panic!("{effects:?}");
    };
    assert_eq!(
        *asked,
        steward::Request::Mark {
            items: items.iter().map(ItemRef::of).collect(),
            mode: steward::Mode::Merge,
        }
    );
    assert_eq!(picked(&state), ["First", "Second"]);

    // The second is still worked on without its merge, so it stays.
    let marked = |item, mode, stage| steward::Entry {
        mode,
        ..entry(ItemRef::of(item), stage)
    };
    let queue = steward::Queue {
        entries: vec![
            marked(&items[1], steward::Mode::Soft, steward::State::Running),
            marked(&items[0], steward::Mode::Merge, steward::State::Queued),
        ],
    };
    state.steward_answered(rows, asked, &queue);
    assert_eq!(picked(&state), ["Second"]);
}

/// One key puts the row it is on in the steward queue and takes it off again,
/// or does so for all that are selected.
#[test]
fn s_marks_for_stewarding_and_takes_the_mark_back() {
    use crate::steward_ui::test_support::entry;
    use steward::{Queue, Request, State as Stage};
    let items = [
        branch("atlas", "a", "First", 1),
        branch("atlas", "b", "Second", 2),
    ];
    let mut state = viewing(board(&["atlas"], items.to_vec()), Vec::new());
    state.update(Action::Step(ListStep::Next));
    let key = pressing("s", Modifiers::empty());
    assert!(state.key(&key).is_none(), "there is no queue");
    let asked = |state: &mut State| match &press(state, "s", Modifiers::empty())[..] {
        [] => None,
        [Effect::Steward(steward_ui::Command::Ask(asked), _)] => Some(asked.clone()),
        effects => panic!("{effects:?}"),
    };
    let marks = |items: &[Item]| {
        Some(Request::Mark {
            items: items.iter().map(ItemRef::of).collect(),
            mode: steward::Mode::Soft,
        })
    };
    state.set_steward(Some(Arc::default()));
    assert_eq!(asked(&mut state), marks(&items[..1]));

    let waiting = entry(ItemRef::of(&items[0]), Stage::Queued);
    let ids = vec![waiting.id];
    state.set_steward(Some(Arc::new(Queue {
        entries: vec![waiting],
    })));
    assert_eq!(asked(&mut state), Some(Request::Remove { ids }));
    // Of two selected, the one not marked yet is. Both are let go of then, or
    // the key would take the first off again.
    state.update(Action::SelectAll);
    let effects = press(&mut state, "s", Modifiers::empty());
    let [Effect::Steward(steward_ui::Command::Ask(request), rows)] = &effects[..] else {
        panic!("{effects:?}");
    };
    assert_eq!(Some(request.clone()), marks(&items[1..]));
    let queue = Queue {
        entries: items
            .iter()
            .map(|item| entry(ItemRef::of(item), Stage::Queued))
            .collect(),
    };
    state.steward_answered(rows, request, &queue);
    assert!(state.selected().is_empty());

    // One that an agent took meanwhile is still on the queue, so it stays.
    state.update(Action::SelectAll);
    let taken = entry(ItemRef::of(&items[0]), Stage::Running);
    let request = Request::Remove {
        ids: vec![taken.id],
    };
    let rows: Vec<_> = items.iter().map(CardRef::of).collect();
    let queue = Queue {
        entries: vec![taken],
    };
    state.steward_answered(&rows, &request, &queue);
    assert_eq!(picked(&state), ["First"]);

    // An agent has it, so there is nothing to take back.
    state.update(Action::ClearSelection);
    state.set_steward(Some(Arc::new(Queue {
        entries: vec![entry(ItemRef::of(&items[0]), Stage::Running)],
    })));
    assert_eq!(asked(&mut state), None);
}

/// What a row's own menu offers, a list for each group.
fn menu(state: &State, folders: Folders<'_>) -> Vec<Vec<String>> {
    let health = crate::daemon_health::State::Responsive;
    let view = list::View {
        state,
        work: &work_ui::State::default(),
        folders,
        modal_open: false,
        daemon_health: &health,
    };
    view.offered(&state.rows[0])
}

/// A line stands between two groups of a row's menu, and nowhere else.
#[test]
fn a_rows_menu_sets_its_groups_apart() {
    use cosmic::widget::menu;
    let entries = |item: &Item| {
        let state = viewing(board(&["atlas"], vec![item.clone()]), Vec::new());
        let health = crate::daemon_health::State::Responsive;
        let view = list::View {
            state: &state,
            work: &work_ui::State::default(),
            folders: Folders::default(),
            modal_open: false,
            daemon_health: &health,
        };
        let steward = menu::items(
            &HashMap::new(),
            vec![menu::Item::Button("Steward", None, Nothing)],
        );
        let choices = menu(&state, Folders::default());
        let bare = view.row_menu(&state.rows[0], item, Vec::new()).len();
        let stewarded = view.row_menu(&state.rows[0], item, steward).len();
        (choices.len(), choices.concat().len(), bare, stewarded)
    };
    let mut item = branch("atlas", "a", "First", 1);
    let (groups, choices, bare, stewarded) = entries(&item);
    assert_eq!(groups, 3, "the worktree, what is copied, and deleting it");
    assert_eq!(bare, choices + 2);
    assert_eq!(stewarded, choices + 1 + 3);
    item.worktree = None;
    let (groups, choices, bare, stewarded) = entries(&item);
    assert_eq!((groups, choices, bare), (1, 1, 1));
    assert_eq!(stewarded, 3);
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Nothing;

impl cosmic::widget::menu::Action for Nothing {
    type Message = Action;

    fn message(&self) -> Action {
        Action::Refresh
    }
}

/// Why a worktree is still there is read to its end, on as many lines as that
/// takes, while the other rows stay as they are.
#[test]
fn a_row_grows_with_why_its_worktree_was_kept() {
    let items = vec![
        branch("atlas", "a", "First", 1),
        branch("atlas", "b", "Second", 2),
    ];
    let path = items[1].worktree.as_ref().expect("a worktree").path.clone();
    let mut state = viewing(board(&["atlas"], items), Vec::new());
    let heights = |state: &State| -> Vec<f64> {
        (accessible_nodes(state).iter())
            .filter(|node| node.node().role() == Role::ListBoxOption)
            .map(|node| node.node().bounds().expect("it is laid out").height())
            .collect()
    };
    let even = heights(&state);
    assert_eq!(even.len(), 2);
    assert!((even[0] - even[1]).abs() < 0.5, "{even:?}");
    let mut failed = |reason: String| {
        let failure = RowDeletion::Failed {
            reason: reason.into(),
            can_keep: true,
            review: true,
        };
        state.set_deletions(HashMap::from([(path.clone(), failure)]));
        heights(&state)
    };
    let short = failed("Git is busy.".into());
    assert!((short[1] - even[1]).abs() < 0.5, "{short:?}");
    let long = failed("What’s in the worktree changed after you confirmed. ".repeat(8));
    assert!((long[0] - even[0]).abs() < 0.5, "{long:?}");
    assert!(long[1] > even[1] + 20.0, "{long:?}");
}

/// A row tells of a failed deletion where the list has it in view, with room
/// beneath for the row to grow in.
#[test]
fn the_list_shows_a_failed_deletion_whose_row_is_in_view() {
    let items = (1..=9)
        .map(|n| branch("atlas", &format!("b{n}"), &format!("Branch {n}"), n))
        .collect();
    let mut state = viewing(board(&["atlas"], items), Vec::new());
    let [first, second, last] = ["b1", "b2", "b9"].map(|name| format!("/trees/atlas-{name}"));
    let shows = |state: &State, tree: &str| state.shows_failed_deletion(Path::new(tree));
    let one = list::height_of(&[Line::Row(0)]);
    let two = list::height_of(&[Line::Row(0), Line::Row(1)]);
    let room = list::failure_growth();
    test_support::scrolled(&state, 0.0, two + room);
    assert!(shows(&state, &first) && shows(&state, &second) && !shows(&state, &last));
    assert!(!shows(&state, "/trees/elsewhere"));
    // At the bottom edge, why it failed would be under it.
    test_support::scrolled(&state, 0.0, two);
    assert!(shows(&state, &first) && !shows(&state, &second));
    let all = list::height_of(&state.lines);
    test_support::scrolled(&state, all - one, one + room);
    assert!(!shows(&state, &first) && shows(&state, &last));

    // A row that grew pushes those beneath it out of view.
    let failure = RowDeletion::Failed {
        reason: "What’s in the worktree changed after you confirmed. "
            .repeat(8)
            .into(),
        can_keep: true,
        review: true,
    };
    state.set_deletions(HashMap::from([(first.clone().into(), failure)]));
    test_support::scrolled(&state, 0.0, two + room);
    assert!(!shows(&state, &second));

    state.update(Action::Query("Branch 2".to_owned()));
    test_support::scrolled(&state, 0.0, two + room);
    assert!(!shows(&state, &first) && shows(&state, &second));
}

fn agent(id: u128, provider: Option<Provider>, title: Option<&str>) -> work::Session {
    work::Session {
        id: session(id),
        provider,
        title: title.map(str::to_owned),
        state: ActivityState::Idle,
        background: None,
        standing: None,
    }
}

/// A row's menu leads where its work is, and only there.
#[test]
fn a_rows_menu_offers_the_places_its_work_has() {
    let filed = branch("atlas", "a", "First", 1);
    let mut reviewed = branch("atlas", "b", "Second", 2);
    reviewed.pull_request = Some(pull_request(48, "Keep labels upright"));
    reviewed.worktree = None;
    let editors = ["Zed", "Code"].map(|name| crate::sidebar::SidebarEditor {
        id: name.to_lowercase(),
        name: name.to_owned(),
        icon: String::new(),
    });
    let folders = Folders {
        editors: &editors,
        device: None,
    };
    let one = |item: &Item| viewing(board(&["atlas"], vec![item.clone()]), Vec::new());
    let of = |item: &Item| menu(&one(item), folders);
    assert_eq!(
        of(&filed),
        [
            vec![
                "Open worktree",
                "Open in Zed",
                "Open in Code",
                "Show in file manager"
            ],
            vec!["Copy branch name", "Copy path"],
            vec!["Delete worktree"],
        ]
    );
    assert_eq!(
        of(&reviewed),
        [vec!["Open on GitHub"], vec!["Copy branch name"]]
    );
    // Another device's folders open in cagents' own browser.
    let device = Folders {
        editors: &[],
        device: Some("workshop"),
    };
    let there = menu(&one(&filed), device);
    assert_eq!(there[0], ["Open worktree", "Browse files on workshop"]);
    // The main checkout is the repository itself.
    let mut primary = filed.clone();
    primary.worktree.as_mut().expect("a worktree").primary = true;
    assert!(
        !of(&primary)
            .concat()
            .contains(&"Delete worktree".to_owned())
    );
    // Nor is a worktree deleted from under its agent.
    let mut busy = filed.clone();
    busy.sessions = vec![agent(7, Some(Provider::Claude), None)];
    busy.sessions[0].state = ActivityState::Working;
    let of_busy = of(&busy);
    assert_eq!(of_busy[0], ["Open chat"]);
    assert!(!of_busy.concat().contains(&"Delete worktree".to_owned()));
    // Nobody is led into a folder that is going, nor deletes it twice.
    let mut state = one(&filed);
    let path = filed.worktree.as_ref().expect("a worktree").path.clone();
    state.set_deletions(HashMap::from([(path, RowDeletion::Deleting)]));
    assert_eq!(menu(&state, folders), [["Copy branch name"]]);
    let card = CardRef::of(&filed);
    for command in [
        RowCommand::OpenWorktree,
        RowCommand::OpenEditor("zed".to_owned()),
        RowCommand::Reveal,
        RowCommand::CopyPath,
        RowCommand::DeleteWorktree,
    ] {
        let answered = state.update(Action::OnRow(card.clone(), command));
        assert!(answered.is_empty(), "{answered:?}");
    }
}

/// What is chosen in a row's menu is done with the worktree of its work.
#[test]
fn a_rows_menu_acts_on_the_worktree_of_its_work() {
    use crate::sidebar::ProjectCommand;
    let filed = branch("atlas", "a", "First", 1);
    let worktree = filed.worktree.as_ref().expect("a worktree");
    let mut state = viewing(board(&["atlas"], vec![filed.clone()]), Vec::new());
    let mut choose = |command| {
        let card = CardRef::of(&filed);
        state.update(Action::OnRow(card, command))
    };
    let opened = choose(RowCommand::OpenWorktree);
    let [Effect::Board(work_ui::Effect::OpenWorktree { project, path })] = &opened[..] else {
        panic!("{opened:?}");
    };
    assert_eq!((project, path), (&filed.project, &worktree.path));
    assert!(choose(RowCommand::OpenOnGitHub).is_empty());
    for (chosen, done) in [
        (RowCommand::DeleteWorktree, ProjectCommand::Delete),
        (RowCommand::Reveal, ProjectCommand::Reveal),
        (RowCommand::CopyPath, ProjectCommand::CopyPath),
        (
            RowCommand::OpenEditor("zed".to_owned()),
            ProjectCommand::OpenEditor("zed".to_owned()),
        ),
    ] {
        let effects = choose(chosen);
        let [
            Effect::Board(work_ui::Effect::OnWorktree {
                project,
                path,
                command,
            }),
        ] = &effects[..]
        else {
            panic!("{effects:?}");
        };
        assert_eq!((project, path), (&filed.project, &worktree.path));
        assert_eq!(command, &done);
    }
}

/// Where several sessions share a worktree, its row's menu leads to each by
/// name, terminals too, the one that needs the person first.
#[test]
fn a_rows_menu_names_each_of_several_sessions() {
    let mut shared = branch("atlas", "a", "First", 1);
    shared.sessions = vec![
        agent(1, None, None),
        agent(2, Some(Provider::Codex), Some("Round the seams")),
        agent(3, Some(Provider::Claude), None),
    ];
    shared.sessions[2].state = ActivityState::Question;
    let mut state = viewing(board(&["atlas"], vec![shared.clone()]), Vec::new());
    assert_eq!(
        menu(&state, Folders::default())[0],
        ["Claude Code", "Terminal", "Round the seams"]
    );
    let mut choose = |id| {
        let command = RowCommand::OpenSession(session(id));
        state.update(Action::OnRow(CardRef::of(&shared), command))
    };
    let opened = choose(1);
    assert!(
        matches!(&opened[..], [Effect::Board(work_ui::Effect::FocusSession(id))] if *id == session(1)),
        "{opened:?}"
    );
    // One that ended while the menu was open.
    assert!(choose(9).is_empty());

    shared.sessions.truncate(1);
    let state = viewing(board(&["atlas"], vec![shared]), Vec::new());
    assert_eq!(menu(&state, Folders::default())[0], ["Open terminal"]);
}

/// What was left in a project's own checkout is listed under its branch, with
/// how much there is, and isn't offered for stewarding or deleting.
#[test]
fn what_was_left_in_the_main_checkout_is_listed() {
    let changes = |paths| {
        Some(work::Dirty {
            paths,
            ..work::Dirty::default()
        })
    };
    let mut main = branch("atlas", "main", "Its first commit", 1);
    main.worktree.as_mut().expect("a worktree").primary = true;
    main.sessions = vec![agent(1, Some(Provider::Claude), Some("Look around"))];
    let ahead = |item: &mut Item, ahead| {
        item.comparison.as_mut().expect("compared").ahead = ahead;
    };
    ahead(&mut main, 0);
    main.dirty = changes(0);
    let of = |item: &Item| viewing(board(&["atlas"], vec![item.clone()]), Vec::new());
    assert!(of(&main).rows.is_empty(), "a clean main checkout");

    main.dirty = changes(3);
    let mut state = of(&main);
    assert_eq!(state.rows[0].title, "main");
    assert!(state.rows[0].is_work());
    assert_eq!(state.rows[0].size.files, 3);
    assert!(state.item_to_steward(&state.rows[0]).is_none());
    state.set_steward(Some(Arc::new(steward::Queue {
        entries: Vec::new(),
    })));
    assert_eq!(
        menu(&state, Folders::default()).concat(),
        [
            "Open chat",
            "Open worktree",
            "Show in file manager",
            "Copy branch name",
            "Copy path"
        ]
    );
    assert_eq!(rows::left_on_default_branch(&main), "3 uncommitted changes");
    ahead(&mut main, 2);
    assert_eq!(
        rows::left_on_default_branch(&main),
        "2 commits ahead of origin/main, 3 uncommitted changes"
    );
    main.dirty = changes(0);
    assert_eq!(of(&main).rows.len(), 1, "commits nobody pushed");

    // On a branch that was merged, what isn't committed is what is left.
    let mut merged = branch("atlas", "fix/a", "Fix", 1);
    merged.worktree.as_mut().expect("a worktree").primary = true;
    let mut pull_request = pull_request(48, "Keep labels upright");
    pull_request.state = work::PullRequestState::Merged;
    merged.pull_request = Some(pull_request);
    merged.dirty = changes(0);
    assert!(of(&merged).rows.is_empty());
    merged.dirty = changes(1);
    assert!(of(&merged).rows[0].is_work());
    assert_eq!(
        rows::earlier_pull_request(&merged).as_deref(),
        Some("Merged as #48, but for 1 uncommitted change")
    );
}

/// How far a branch has gone from its base is on its row. A pull request says
/// on GitHub what it is compared with.
#[test]
fn a_branchs_row_says_how_far_it_is_from_its_base() {
    let mut item = branch("atlas", "a", "wip", 1);
    // Work to go through, however far from its base.
    item.dirty = Some(work::Dirty {
        paths: 1,
        ..Default::default()
    });
    let name = |item: &Item| row_name(&viewing(board(&["atlas"], vec![item.clone()]), Vec::new()));
    let mut from_base = |ahead, behind| {
        item.comparison = Some(work::Comparison {
            base: "main".to_owned(),
            ahead,
            behind,
        });
        name(&item)
    };
    let both = from_base(3, 1);
    assert!(both.contains("3 commits ahead of main, 1 behind"), "{both}");
    assert!(from_base(1, 0).contains("1 commit ahead of main"));
    assert!(from_base(0, 2).contains("2 commits behind main"));
    let level = from_base(0, 0);
    assert!(!level.contains("main") && level.contains("1 uncommitted change"));
    item.pull_request = Some(pull_request(48, "Keep labels upright"));
    assert!(!name(&item).contains("ahead of"));
}

/// A row tells what Git and GitHub know of its work, never that the work is
/// finished because its agent is: one that is done has no mark and no words.
/// A merged or closed pull request is named, and that it may lack commits.
#[test]
fn a_row_tells_what_became_of_its_work_and_not_that_its_agent_is_done() {
    let mut item = branch("atlas", "a", "wip", 1);
    let name = |item: &Item| row_name(&viewing(board(&["atlas"], vec![item.clone()]), Vec::new()));
    let alone = name(&item);
    item.sessions = vec![work::Session {
        id: TerminalId::new(),
        provider: Some(Provider::Claude),
        title: None,
        state: ActivityState::Idle,
        background: None,
        standing: None,
    }];
    assert_eq!(
        name(&item),
        alone,
        "nothing is said of an agent that is done"
    );
    assert!(
        !alone.contains("inished") && !alone.contains("erged"),
        "{alone}"
    );

    let mut past = |state| {
        item.pull_request = Some(work::PullRequest {
            state,
            contains_local_head: false,
            ..pull_request(48, "Keep labels upright")
        });
        name(&item)
    };
    let merged = past(work::PullRequestState::Merged);
    assert!(
        merged.contains(", #48 was merged, maybe without every commit here, "),
        "{merged}"
    );
    let closed = past(work::PullRequestState::Closed);
    assert!(
        closed.contains(", #48 was closed without merging, "),
        "{closed}"
    );
}

/// A pull request that lacks commits made in its worktree is not all there is
/// to review. A branch without one has nothing to be behind.
#[test]
fn a_row_says_that_commits_of_its_pull_request_were_not_pushed() {
    let said = "Has commits that aren’t pushed";
    let mut item = branch("atlas", "a", "wip", 1);
    item.head_comparison = Some(work::HeadComparison {
        unpushed: Some(true),
        unpulled: None,
    });
    let name = |item: &Item| row_name(&viewing(board(&["atlas"], vec![item.clone()]), Vec::new()));
    assert!(!name(&item).contains(said));
    item.pull_request = Some(pull_request(48, "Keep labels upright"));
    assert!(name(&item).contains(said), "{}", name(&item));

    // Beside feedback the person hasn't sent, its mark still says so.
    let filed = Candidate {
        project: "/atlas/.git".into(),
        branch: "a".into(),
        ..candidate(1, "Filed", NOW)
    };
    let mut state = viewing(board(&["atlas"], vec![item.clone()]), vec![filed.clone()]);
    show(&mut state, filed, Vec::new());
    write(&mut state, "Split this function");
    state.update(Action::Back);
    let both = row_name(&state);
    let unsent = "You have feedback you haven’t sent";
    assert!(both.contains(&format!(", {unsent}, {said}, ")), "{both}");

    item.head_comparison = Some(work::HeadComparison {
        unpushed: Some(false),
        unpulled: Some(true),
    });
    assert!(!name(&item).contains(said));
}

/// An agent at work may yet push its commits, as may one that goes on once there
/// is usage again. Left behind, they are the person's to push, or merging leaves
/// them out.
#[test]
fn commits_not_pushed_are_yellow_once_they_are_left_for_the_person() {
    use crate::agent::standing::Standing as Doing;

    let theme = cosmic::Theme::dark();
    let yellow = design::warning_color(&theme);
    let quiet = design::muted_icon_color(&theme);
    let claude = |state, standing| work::Session {
        state,
        standing,
        ..agent(2, Some(Provider::Claude), None)
    };
    let mut terminal = claude(ActivityState::Working, None);
    terminal.provider = None;
    let limited = claude(ActivityState::Idle, Some(Doing::Limited));
    for (there, draft, look) in [
        (None, false, yellow),
        // It isn't about to be merged.
        (None, true, quiet),
        (Some(claude(ActivityState::Idle, None)), false, yellow),
        (Some(claude(ActivityState::Working, None)), false, quiet),
        (Some(limited), false, quiet),
        // Nobody knows what a terminal without an agent will do.
        (Some(terminal), false, yellow),
    ] {
        let mut item = branch("atlas", "a", "wip", 1);
        item.summary = Some("Labels stay upright.".to_owned());
        item.pull_request = Some(work::PullRequest {
            draft,
            ..pull_request(48, "Keep labels upright")
        });
        item.head_comparison = Some(work::HeadComparison {
            unpushed: Some(true),
            unpulled: None,
        });
        item.sessions = there.iter().cloned().collect();
        let mut state = viewing(board(&["atlas"], vec![item]), Vec::new());
        // The row says beside the commits that an agent is out of usage.
        let limited = there.as_ref().filter(|there| there.standing.is_some());
        let out_of_usage = Halt::OutOfUsage {
            words: "Out of usage until 17:00".into(),
            goes_on: false,
        };
        state.set_halts(
            limited
                .map(|there| (there.id, out_of_usage))
                .into_iter()
                .collect(),
        );
        let view = list::View {
            state: &state,
            work: &work_ui::State::default(),
            folders: Folders::default(),
            modal_open: false,
            daemon_health: &crate::daemon_health::State::Responsive,
        };
        let calendar = crate::ui_controls::Calendar::at_unix_ms(NOW);
        let said = view.hindered(&state.rows[0], &calendar, &theme);
        let unpushed = "Has commits that aren’t pushed".to_owned();
        // The mark has the color, and the words beside it none.
        let words = design::muted_text(&theme).color;
        assert_eq!(said, words.map(|color| (unpushed, color)));
        assert_eq!(
            view.status_color(&state.rows[0], &theme),
            Some(look),
            "{there:?}, draft: {draft}"
        );
    }
}

/// Why the queue couldn't be changed is said on the page that asked, or by
/// the window once that page is gone.
#[test]
fn a_failed_change_of_the_queue_is_said_where_it_was_asked() {
    let mut state = page_on(candidate(1, "Filed", NOW), Vec::new());
    let visit = state.page_visit().unwrap();
    let what = "The item couldn’t be taken off the queue.";
    let failed = || {
        let error = "It is running.".into();
        Action::Answer(visit, page::Action::StewardFailed { what, error })
    };
    assert!(failed().is_reply());
    assert!(state.update(failed()).is_empty());
    state.update(Action::Back);
    assert!(matches!(
        &state.update(failed())[..],
        [Effect::Notice { text, warning: true, .. }] if text == what
    ));
}
