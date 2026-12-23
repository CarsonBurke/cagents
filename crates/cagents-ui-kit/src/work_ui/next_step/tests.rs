use super::super::{
    Action as Work, Watch,
    tests::{board, connected, item, session, terminal, watched},
};
use super::*;
use crate::{
    agent::ActivityState,
    agent_execution::Lineage,
    work::{
        Checks, PullRequest, PullRequestState, Read, Relation, Review,
        holders::{Held, Holders, SentBack},
    },
};

/// `branch`, with an open pull request GitHub was just asked about: approved,
/// its checks passed.
fn ready(branch: &str, project: &str, number: u64) -> Item {
    let mut item = item(branch, project);
    item.pull_request = Some(PullRequest {
        number,
        title: format!("Pull request {number}"),
        url: format!("https://github.com/octo-org/{project}/pull/{number}"),
        state: PullRequestState::Open,
        draft: false,
        head_oid: format!("head-{number}"),
        contains_local_head: true,
        checks: Some(Checks {
            passed: 3,
            ..Default::default()
        }),
        review: Some(Review::Approved),
        updated_at: "2026-10-21T00:00:00Z".into(),
        read: Some(Read::new("someone", super::super::now_unix_ms())),
        size: None,
        created_at: Some("2026-10-20T00:00:00Z".into()),
        mergeable: Some(true),
    });
    item
}

fn with(mut item: Item, change: impl FnOnce(&mut PullRequest)) -> Item {
    change(item.pull_request.as_mut().unwrap());
    item
}

fn held(item: &Item, id: u128, state: Standing, title: &str) -> Held {
    Held {
        project: item.project.clone(),
        key: item.key.clone(),
        holder: Contributor {
            session: terminal(id),
            lineage: Lineage(terminal(id)),
            provider: Some(Provider::Claude),
            title: Some(title.into()),
            state,
            account: None,
            limit: None,
            cache: None,
            relation: Relation::Pushed,
            first_at_unix_ms: 0,
            last_at_unix_ms: 0,
            by_subagent: false,
            moved_on: false,
        },
    }
}

fn told(state: &mut State, holders: Holders) {
    state.update(Work::Watched(
        state.watch_generation(),
        Watch::Holders(holders),
    ));
}

/// A pane on a board of `items`, once the daemon said who holds them.
fn showing(items: Vec<Item>, holders: Holders) -> State {
    let mut state = State::default();
    connected(&mut state, 1, board(items));
    told(&mut state, holders);
    state
}

/// Everything the list says, a line each: a heading and its count, or a row's
/// title, why it stands there and its button.
fn lines(state: &State) -> Vec<String> {
    let board = state.board.as_ref().unwrap();
    state
        .next
        .lines
        .iter()
        .map(|line| match line {
            Line::Heading { heading, count, .. } => format!("{heading} {count}"),
            Line::Row(row) => {
                let row = &state.next.rows[*row];
                let act = row.act.as_ref().map_or("-", |(label, _)| label);
                let title = title(&board.items[row.index]);
                format!("{title} | {} | {act}", row.reason)
            }
        })
        .collect()
}

fn row(state: &State, number: u64) -> &Row {
    let board = state.board.as_ref().unwrap();
    state
        .next
        .rows
        .iter()
        .find(|row| {
            let pull_request = board.items[row.index].pull_request.as_ref();
            pull_request.is_some_and(|pull_request| pull_request.number == number)
        })
        .unwrap()
}

fn press(state: &mut State, card: &CardRef, press: Press) -> Option<Effect> {
    state.update(Work::Next(Action::Press(card.clone(), press)))
}

#[test]
fn work_opens_on_what_comes_next_and_remembers_only_what_the_person_chose() {
    let mut state = State::default();
    assert_eq!(state.layout(), Layout::NextStep);
    assert!(matches!(
        state.update(Work::Layout(Layout::List)),
        Some(Effect::Remember(Layout::List))
    ));
    // A command of its own leads to a view without choosing it.
    assert!(state.update(Work::Visit(Layout::Agents)).is_none());
    assert_eq!(state.layout(), Layout::Agents);
    // Candidates that are no longer offered give way.
    state.offer_candidates(false);
    state.show(Layout::Candidates);
    assert_eq!(state.layout(), Layout::NextStep);
}

#[test]
fn rows_stand_where_the_shared_rules_put_them_in_their_order_and_words() {
    let asks = {
        let mut asks = item("feat/rank", "atlas");
        asks.sessions = vec![session(1, Some(Provider::Claude), ActivityState::Question)];
        asks
    };
    let items = vec![
        with(ready("a", "atlas", 1), |it| {
            it.checks = Some(Checks {
                pending: 2,
                passed: 1,
                ..Default::default()
            });
        }),
        ready("b", "atlas", 2),
        with(ready("c", "atlas", 3), |it| {
            it.review = Some(Review::ChangesRequested);
        }),
        with(ready("d", "atlas", 4), |it| it.review = None),
        with(ready("e", "atlas", 5), |it| {
            it.review = None;
            it.checks = Some(Checks::default());
        }),
        with(ready("f", "atlas", 6), |it| {
            it.review = Some(Review::Required)
        }),
        with(ready("g", "atlas", 7), |it| it.draft = true),
        with(ready("h", "atlas", 8), |it| {
            it.state = PullRequestState::Merged
        }),
        asks,
        item("branch-without-a-pull-request", "atlas"),
    ];
    let state = showing(items, Holders::default());
    assert_eq!(
        lines(&state),
        [
            "Needs you 2",
            "Pull request 3 | A reviewer asks for changes | Read review",
            "feat/rank | Its agent waits for your answer | Answer",
            "Ready to merge 3",
            "Pull request 2 | Approved, checks passed | Merge",
            "Pull request 4 | Not reviewed, checks passed | Merge",
            "Pull request 5 | Not reviewed, no checks | Merge",
            "Under way 2",
            "Pull request 1 | 2 checks are running | -",
            "Pull request 6 | Waits for a review | -",
        ]
    );
    assert_eq!(state.next.counts, [2, 3, 2]);
}

#[test]
fn nothing_is_called_ready_before_it_is_known_who_is_on_it_or_once_its_checks_are_old() {
    let work = ready("a", "atlas", 1);
    let mut state = State::default();
    connected(&mut state, 1, board(vec![work.clone()]));
    assert!(state.next.rows.is_empty(), "nobody said who is on it");
    let drawn = draw(&state, 1200.0);
    assert!(
        drawn.contains(&"Reading your work…".to_owned()),
        "{drawn:?}"
    );

    // An agent is, elsewhere.
    told(
        &mut state,
        Holders {
            cards: vec![held(&work, 9, Standing::Working, "Fix it")],
            ..Default::default()
        },
    );
    assert_eq!(
        lines(&state),
        ["Under way 1", "Pull request 1 | An agent works on it | -"]
    );
    told(&mut state, Holders::default());
    assert_eq!(lines(&state)[0], "Ready to merge 1");

    // GitHub hasn't been heard from since.
    state.now_unix_ms += crate::work::next_step::FRESH_FOR_MS + 60_000;
    state.prepare_next();
    assert_eq!(
        lines(&state),
        [
            "Under way 1",
            "Pull request 1 | Waits for GitHub to say how it stands | -"
        ]
    );

    // What was said is dropped with the view: it isn't kept current elsewhere.
    state.update(Work::Layout(Layout::Board));
    state.update(Work::Layout(Layout::NextStep));
    assert!(state.next.rows.is_empty());
}

#[test]
fn merge_asks_about_the_commit_the_row_showed() {
    let mut state = showing(vec![ready("a", "atlas", 1)], Holders::default());
    let (card, merge) = {
        let row = row(&state, 1);
        (row.card.clone(), row.act.clone().unwrap().1)
    };
    let Some(Effect::Merge { url, head }) = press(&mut state, &card, merge.clone()) else {
        panic!("it asks");
    };
    assert_eq!(url, "https://github.com/octo-org/atlas/pull/1");
    assert_eq!(head, "head-1");

    // Another commit came: the press was for the one before.
    let pushed = with(ready("a", "atlas", 1), |it| it.head_oid = "head-2".into());
    watched(&mut state, 2, board(vec![pushed]));
    assert!(press(&mut state, &card, merge.clone()).is_none());
    // And one that isn't ready any more is not asked about at all.
    let failing = with(ready("a", "atlas", 1), |it| {
        it.checks = Some(Checks {
            failed: 1,
            ..Default::default()
        });
    });
    watched(&mut state, 3, board(vec![failing]));
    assert!(press(&mut state, &card, merge).is_none());
}

#[test]
fn a_row_says_who_is_on_it_and_opens_their_chat_or_else_the_pull_request() {
    let free = ready("a", "atlas", 1);
    let idle = ready("b", "atlas", 2);
    let exited = ready("c", "atlas", 3);
    let mut here = ready("d", "atlas", 4);
    here.sessions = vec![
        session(40, None, ActivityState::Unknown),
        crate::work::Session {
            title: Some("Look around".into()),
            ..session(41, Some(Provider::Codex), ActivityState::Idle)
        },
        crate::work::Session {
            title: Some("Pull request 4".into()),
            ..session(42, Some(Provider::Claude), ActivityState::Idle)
        },
    ];
    let holders = Holders {
        cards: vec![
            held(&idle, 20, Standing::Idle, "Sync edits"),
            held(&exited, 30, Standing::Exited, "Gone"),
            held(&here, 42, Standing::Idle, "Pull request 4"),
        ],
        ..Default::default()
    };
    let mut state = showing(vec![free, idle, exited, here], holders);
    let who = |state: &State, number| {
        row(state, number)
            .who
            .as_ref()
            .map(|who| (who.session, who.name.clone()))
    };
    assert_eq!(who(&state, 1), None);
    assert_eq!(who(&state, 2), Some((terminal(20), "Sync edits".into())));
    assert_eq!(who(&state, 3), None);
    // The one that did the work, not another in the same checkout; and not
    // the row's title over again.
    let claude = Provider::Claude.label().to_owned();
    assert_eq!(who(&state, 4), Some((terminal(42), claude)));

    let open = |state: &mut State, number| {
        let row = row(state, number);
        let (card, open) = (row.card.clone(), row.open.clone().unwrap());
        press(state, &card, open)
    };
    assert!(matches!(
        open(&mut state, 1),
        Some(Effect::OpenPullRequest { number: 1, .. })
    ));
    assert!(matches!(
        open(&mut state, 2),
        Some(Effect::FocusSession(id)) if id == terminal(20)
    ));
    assert!(draw(&state, 1200.0).contains(&"Sync edits".to_owned()));
}

#[test]
fn a_problem_offers_what_the_person_can_do_about_it() {
    let failing = |branch, number| {
        with(ready(branch, "atlas", number), |it| {
            it.checks = Some(Checks {
                failed: 1,
                ..Default::default()
            });
        })
    };
    let closed = failing("a", 1);
    let gave_up = failing("b", 2);
    let project = closed.project.clone();
    let holders = Holders {
        cards: vec![held(&gave_up, 20, Standing::Idle, "Fix the cache")],
        sent_back: vec![
            SentBack {
                project: project.clone(),
                number: 1,
                state: SendBack::AgentClosed,
            },
            SentBack {
                project,
                number: 2,
                state: SendBack::Fails {
                    check: "test".into(),
                    tries: 2,
                },
            },
        ],
        ..Default::default()
    };
    let mut state = showing(vec![closed, gave_up], holders);
    let act = |state: &mut State, number| {
        let row = row(state, number);
        let (card, (label, act)) = (row.card.clone(), row.act.clone().unwrap());
        (label, press(state, &card, act))
    };
    assert!(matches!(
        act(&mut state, 1),
        ("Start an agent", Some(Effect::StartAgent { number: 1, .. }))
    ));
    assert!(matches!(
        act(&mut state, 2),
        ("Open chat", Some(Effect::FocusSession(id))) if id == terminal(20)
    ));
}

#[test]
fn the_rows_are_worked_out_for_a_change_and_never_for_a_frame() {
    let mut state = showing(vec![ready("a", "atlas", 1)], Holders::default());
    let builds = state.next.builds;
    for width in [1200.0, 500.0, 1200.0] {
        draw(&state, width);
    }
    state.update(Work::Next(Action::Step { from: None, by: 1 }));
    state.place_sessions(Default::default());
    assert_eq!(state.next.builds, builds);
    // Another view shows none of them, so a board costs them nothing there.
    state.update(Work::Layout(Layout::Board));
    let builds = state.next.builds;
    watched(&mut state, 2, board(vec![ready("b", "atlas", 2)]));
    assert_eq!(state.next.builds, builds);
}

#[test]
fn the_scope_and_the_filter_narrow_the_rows_and_what_is_counted() {
    let mut state = showing(
        vec![ready("a", "atlas", 1), ready("b", "journal", 2)],
        Holders::default(),
    );
    let wide = draw(&state, 1200.0);
    assert!(wide.contains(&"2 ready to merge".to_owned()), "{wide:?}");
    assert!(wide.contains(&"journal".to_owned()), "{wide:?}");
    state.update(Work::Scope(Some("/repos/journal/.git".into())));
    assert_eq!(lines(&state).len(), 2);
    let scoped = draw(&state, 1200.0);
    assert!(
        scoped.contains(&"1 ready to merge".to_owned()),
        "{scoped:?}"
    );
    state.update(Work::Filter(super::super::SearchEvent::Input(
        "nothing".into(),
    )));
    assert!(draw(&state, 1200.0).contains(&"No cards match".to_owned()));
}

#[test]
fn with_nothing_next_it_says_so_and_where_the_rest_is() {
    let state = showing(vec![item("a", "atlas")], Holders::default());
    let drawn = draw(&state, 1200.0);
    assert!(drawn.contains(&"Nothing needs you".to_owned()), "{drawn:?}");
    assert!(drawn.contains(&"Open the board".to_owned()), "{drawn:?}");
}

/// The narrowest pane still says why a row stands there, its number and what
/// can be done; the project waits in its tooltip.
#[test]
fn a_narrow_pane_keeps_the_reason_and_the_button() {
    let work = ready("a", "atlas", 1);
    let mut state = showing(vec![work], Holders::default());
    for width in [1200.0, 760.0, 420.0] {
        let drawn = draw(&state, width);
        for said in ["Pull request 1", "Approved, checks passed", "Merge", "#1"] {
            assert!(drawn.contains(&said.to_owned()), "{width}: {drawn:?}");
        }
        assert_eq!(
            drawn.iter().filter(|text| *text == "atlas").count(),
            usize::from(width == 1200.0),
            "{width}: {drawn:?}"
        );
    }
    state.update(Work::Next(Action::Step { from: None, by: 1 }));
    let rows = Rows {
        state: &state,
        room: Room::of(420.0),
        enabled: true,
    };
    let board = state.board.as_ref().unwrap();
    assert!(
        rows.hidden(&state.next.rows[0], &board.items[0])
            .starts_with("atlas")
    );
}

#[test]
fn the_arrows_walk_the_rows_and_enter_opens_the_one_they_are_on() {
    let mut state = showing(
        vec![
            ready("a", "atlas", 1),
            with(ready("b", "atlas", 2), |it| it.mergeable = Some(false)),
        ],
        Holders::default(),
    );
    // As they are listed: what needs the person first.
    let (first, second) = (row(&state, 2).card.clone(), row(&state, 1).card.clone());
    let step =
        |state: &mut State, by| match state.update(Work::Next(Action::Step { from: None, by })) {
            Some(Effect::Focus(id)) => id,
            effect => panic!("{effect:?}"),
        };
    assert_eq!(step(&mut state, 1), row_id(&first));
    assert_eq!(step(&mut state, 1), row_id(&second));
    assert_eq!(step(&mut state, 1), row_id(&second), "the last one");
    assert!(matches!(
        state.update(Work::Next(Action::OpenCurrent)),
        Some(Effect::OpenPullRequest { number: 1, .. })
    ));
    assert_eq!(step(&mut state, -1), row_id(&first));

    // On the row, an arrow goes on from there wherever the last one left off.
    use iced::keyboard::key::Named;
    let pressed = keyed(&state, &second, Named::ArrowUp);
    assert!(
        matches!(
            &pressed[..],
            [Work::Rendered(_, action)] if matches!(
                action.as_ref(),
                Work::Next(Action::Step { from: Some(from), by: -1 }) if *from == second
            )
        ),
        "{pressed:?}"
    );
    let pressed = keyed(&state, &second, Named::Enter);
    assert!(
        matches!(
            &pressed[..],
            [Work::Rendered(_, action)] if matches!(
                action.as_ref(),
                Work::Next(Action::Press(card, Press::Open(_))) if *card == second
            )
        ),
        "{pressed:?}"
    );
}

/// Tab goes from a row to its button, so Merge is reached without the mouse.
#[test]
fn tab_reaches_a_rows_button_after_the_row() {
    let state = showing(vec![ready("a", "atlas", 1)], Holders::default());
    let card = row(&state, 1).card.clone();
    let pressed = keyed_after(&state, &card, 1, iced::keyboard::key::Named::Enter);
    assert!(
        matches!(
            &pressed[..],
            [Work::Rendered(_, action)] if matches!(
                action.as_ref(),
                Work::Next(Action::Press(on, Press::Merge { .. })) if *on == card
            )
        ),
        "{pressed:?}"
    );
}

/// What `key` does while `card`'s row has focus.
fn keyed(state: &State, card: &CardRef, key: iced::keyboard::key::Named) -> Vec<Work> {
    keyed_after(state, card, 0, key)
}

/// What `key` does once Tab, pressed `tabs` times, has left `card`'s row.
fn keyed_after(
    state: &State,
    card: &CardRef,
    tabs: usize,
    key: iced::keyboard::key::Named,
) -> Vec<Work> {
    use cosmic::iced::advanced::{Shell, clipboard, widget::operation};
    let size = iced::Size::new(1200.0, 700.0);
    let mut actions = Vec::new();
    laid_out(state, size, |element, tree, layout, renderer| {
        element.as_widget_mut().operate(
            tree,
            layout,
            renderer,
            &mut operation::focusable::focus::<()>(row_id(card)),
        );
        for _ in 0..tabs {
            let mut next: Option<Box<dyn operation::Operation<()>>> =
                Some(Box::new(operation::focusable::focus_next::<()>()));
            while let Some(mut operation) = next.take() {
                element
                    .as_widget_mut()
                    .operate(tree, layout, renderer, operation.as_mut());
                if let operation::Outcome::Chain(chained) = operation.finish() {
                    next = Some(chained);
                }
            }
        }
        let key = iced::keyboard::Key::Named(key);
        element.as_widget_mut().update(
            tree,
            &iced::Event::Keyboard(iced::keyboard::Event::KeyPressed {
                modified_key: key.clone(),
                key,
                physical_key: iced::keyboard::key::Physical::Unidentified(
                    iced::keyboard::key::NativeCode::Unidentified,
                ),
                location: iced::keyboard::Location::Standard,
                modifiers: iced::keyboard::Modifiers::default(),
                text: None,
                repeat: false,
            }),
            layout,
            iced::mouse::Cursor::Unavailable,
            renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut actions),
            &iced::Rectangle::with_size(size),
        );
    });
    actions
}

/// Every text the pane draws `width` wide.
fn draw(state: &State, width: f32) -> Vec<String> {
    struct Texts<'a>(&'a mut Vec<String>);
    impl iced::advanced::widget::Operation for Texts<'_> {
        fn traverse(
            &mut self,
            operate: &mut dyn FnMut(&mut dyn iced::advanced::widget::Operation<()>),
        ) {
            operate(self);
        }
        fn text(
            &mut self,
            _id: Option<&iced::advanced::widget::Id>,
            _bounds: iced::Rectangle,
            text: &str,
        ) {
            self.0.push(text.to_owned());
        }
    }
    let mut texts = Vec::new();
    laid_out(
        state,
        iced::Size::new(width, 700.0),
        |element, tree, layout, renderer| {
            element
                .as_widget_mut()
                .operate(tree, layout, renderer, &mut Texts(&mut texts));
        },
    );
    texts
}

fn laid_out(
    state: &State,
    size: iced::Size,
    then: impl FnOnce(
        &mut Element<'_, Work>,
        &mut iced::advanced::widget::Tree,
        iced::advanced::Layout<'_>,
        &cosmic::Renderer,
    ),
) {
    use cosmic::iced::advanced::{Layout, layout, widget::Tree};
    let shortcuts = crate::settings::KeyboardShortcuts::default();
    let health = crate::daemon_health::State::Responsive;
    let mut element = state.view(false, &shortcuts, &health);
    let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let mut tree = Tree::new(element.as_widget());
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(iced::Size::ZERO, size),
    );
    then(&mut element, &mut tree, Layout::new(&node), &renderer);
}
