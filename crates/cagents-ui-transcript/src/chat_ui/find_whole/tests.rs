use super::*;
use crate::chat::find::Match;

const EPOCH: u64 = 7;

fn place(item: i64) -> Place {
    Place {
        item,
        ..Place::default()
    }
}
fn answer(start: u64, end: u64, at: &[u64], done: bool) -> Found {
    Found {
        matches: at.iter().map(|at| found(*at)).collect(),
        start,
        end,
        next: place(end as i64),
        known: None,
        newest: Some(place(start as i64 - 1)),
        since: None,
        done,
        earlier: Earlier::None,
        words: false,
    }
}
fn found(at: u64) -> Match {
    Match {
        item: name(at),
        index: at,
        ..Match::default()
    }
}
fn name(at: u64) -> String {
    format!("item-{at}")
}
/// The window over `items`, with its own matches at `at`.
fn show(whole: &mut Whole, items: Range<u64>, count: u64, at: &[u64]) {
    show_named(whole, items, count, at, name);
}
fn show_named(
    whole: &mut Whole,
    items: Range<u64>,
    count: u64,
    at: &[u64],
    name: impl Fn(u64) -> String,
) {
    let places = items.clone().map(|at| (name(at), at)).collect();
    whole.window(
        Window {
            newest: items.end == count,
            oldest: items.start == 0,
            items,
        },
        places,
        at.iter()
            .map(|at| (*at, name(*at), Arc::default()))
            .collect(),
    );
}
fn rows_fit(rows: usize) -> Fits {
    Fits {
        rows,
        last_line: true,
    }
}
/// Asks as the window does, and takes `found` for the answer.
fn reply(whole: &mut Whole, found: Found) -> Start {
    let now = Instant::now();
    let ask = whole.ask(EPOCH, 1, None, now).expect("more to ask for");
    whole.answer(EPOCH, EPOCH, ask, Some(Ok(Some(found))), now);
    ask.from
}
/// Typed in a conversation of 100 items, its last 20 loaded and the last
/// five of those on screen.
fn typed(at: &[u64]) -> Whole {
    let mut whole = Whole::default();
    whole.begin();
    whole.set_origin(Some((95, 99)));
    show(&mut whole, 80..100, 100, at);
    whole
}

#[test]
fn a_count_is_given_once_the_whole_conversation_is_searched() {
    let mut whole = typed(&[85, 97]);
    assert_eq!(whole.go(), Some(97), "a match on screen needs no wait");
    assert!(!whole.settled());
    assert_eq!(
        reply(&mut whole, answer(100, 40, &[97, 85, 50], false)),
        Start::Newest
    );
    assert!(!whole.settled(), "part of the conversation is no count");
    assert_eq!(
        reply(&mut whole, answer(40, 0, &[3], true)),
        Start::Before(place(40)),
        "the next part goes on where the last ended"
    );
    assert!(whole.settled());
    assert_eq!((whole.rank(), whole.len()), (Some(1), 4));
    assert!(whole.ask(EPOCH, 2, None, Instant::now()).is_none());
}

#[test]
fn the_nearest_match_above_comes_first_and_one_below_only_without_it() {
    let mut whole = typed(&[]);
    assert_eq!(whole.go(), None);
    reply(&mut whole, answer(100, 60, &[70, 62], false));
    assert_eq!(whole.go(), Some(70), "found before the count is known");

    let mut whole = Whole::default();
    whole.begin();
    whole.set_origin(Some((82, 84)));
    show(&mut whole, 80..100, 100, &[90, 95]);
    assert_eq!(whole.go(), None, "one above may still turn up");
    reply(&mut whole, answer(100, 0, &[95, 90], true));
    assert_eq!(whole.go(), Some(90));
}

#[test]
fn a_reader_whose_screen_told_nothing_is_at_the_end() {
    let mut whole = Whole::default();
    whole.begin();
    show(&mut whole, 0..3, 3, &[0, 1]);
    assert_eq!(whole.go(), None, "where they are is not known yet");
    whole.set_origin(None);
    assert_eq!(whole.go(), Some(1));
}

#[test]
fn stepping_waits_for_what_could_be_nearer_and_wraps_at_the_ends() {
    let mut whole = typed(&[85, 97]);
    whole.go();
    whole.step(false);
    assert_eq!(whole.go(), Some(85), "both are loaded");
    whole.step(false);
    assert_eq!(whole.go(), None);
    reply(&mut whole, answer(100, 40, &[97, 85, 50], false));
    assert_eq!(whole.go(), Some(50));
    whole.step(false);
    assert_eq!(whole.go(), None);
    reply(&mut whole, answer(40, 0, &[], true));
    assert_eq!(whole.go(), Some(97), "before the first is the last");
    whole.step(true);
    assert_eq!(whole.go(), Some(50), "after the last is the first");
    whole.step(true);
    assert_eq!(whole.go(), Some(85));
}

#[test]
fn a_match_the_reader_moved_away_from_keeps_its_place() {
    let mut whole = typed(&[85, 97]);
    whole.go();
    whole.step(false);
    whole.stay();
    assert_eq!(whole.go(), None, "their own scrolling is not undone");
    assert!(whole.needs_origin());
    assert_eq!(whole.rank(), Some(1));
}

#[test]
fn a_match_that_goes_moves_no_reader_who_has_left_it() {
    let mut whole = typed(&[85, 97]);
    whole.go();
    reply(&mut whole, answer(100, 0, &[85, 3], true));
    whole.stay_put();
    show(&mut whole, 80..100, 100, &[85]);
    whole.stay_put();
    assert_eq!((whole.rank(), whole.len()), (Some(1), 2));
    assert_eq!(whole.current().unwrap().item, name(85));
    assert_eq!((whole.go(), whole.arriving()), (None, None));
    assert!(whole.needs_origin(), "they are not there");
}

#[test]
fn a_search_that_starts_over_goes_on_to_the_match_it_was_going_to() {
    let mut whole = typed(&[85, 97]);
    whole.go();
    whole.return_to_match();
    whole.restart();
    assert_eq!(whole.arriving(), Some(97));
    show(&mut whole, 80..100, 100, &[85, 97]);
    assert_eq!((whole.go(), whole.arriving()), (None, Some(97)));
}

#[test]
fn what_an_agent_adds_is_counted_and_what_it_rewrites_is_not() {
    let mut whole = typed(&[85, 97]);
    whole.go();
    reply(&mut whole, answer(100, 0, &[97, 85, 3], true));
    show(&mut whole, 82..102, 102, &[85, 97, 101]);
    assert_eq!((whole.rank(), whole.len()), (Some(2), 4));
    assert!(
        whole.ask(EPOCH, 5, None, Instant::now()).is_none(),
        "the window finds what comes at its own end"
    );
    // Text only the window found, which it no longer finds.
    show(&mut whole, 82..102, 102, &[85, 97]);
    assert_eq!((whole.rank(), whole.len()), (Some(1), 3));
    // An item that went, whose neighbor takes its place in the count.
    show_named(&mut whole, 82..102, 102, &[85, 97], |at| {
        if at == 97 {
            "rewritten".into()
        } else {
            name(at)
        }
    });
    assert_eq!(whole.go(), Some(97));
    assert_eq!(whole.current().unwrap().item, "rewritten");
    assert_eq!(whole.len(), 3);
}

#[test]
fn additions_outside_the_window_are_searched_for_at_most_every_two_seconds() {
    let mut whole = typed(&[]);
    reply(&mut whole, answer(100, 0, &[3], true));
    show(&mut whole, 0..20, 100, &[3]);
    let now = Instant::now();
    let ask = whole.ask(EPOCH, 5, None, now).unwrap();
    assert_eq!(
        (ask.from, ask.after),
        (Start::After(place(99)), Duration::ZERO),
        "the last item may have grown since"
    );
    let mut more = answer(99, 103, &[101], true);
    more.newest = Some(place(102));
    whole.answer(EPOCH, EPOCH, ask, Some(Ok(Some(more))), now);
    assert_eq!(whole.len(), 2);
    assert!(whole.settled());
    assert!(
        whole.ask(EPOCH, 5, None, now).is_none(),
        "nothing has changed"
    );
    let ask = whole.ask(EPOCH, 6, None, now).unwrap();
    assert_eq!(ask.after, NEWER_PAUSE);
    assert_eq!(ask.from, Start::After(place(102)));
    // An answer that ran out goes on at once from where it ended.
    let part = answer(102, 110, &[], false);
    whole.answer(EPOCH, EPOCH, ask, Some(Ok(Some(part))), now);
    let ask = whole.ask(EPOCH, 6, None, now).unwrap();
    assert_eq!(
        (ask.from, ask.after),
        (Start::After(place(110)), Duration::ZERO)
    );
}

#[test]
fn earlier_messages_that_arrive_move_every_match() {
    let mut whole = typed(&[85, 97]);
    whole.go();
    reply(&mut whole, answer(100, 60, &[97, 85, 70], false));
    // The provider gave ten more, ahead of all of these.
    let mut rest = answer(70, 0, &[], true);
    rest.matches = vec![found(4)];
    reply(&mut whole, rest);
    assert_eq!((whole.rank(), whole.len()), (Some(1), 4));
    assert_eq!(whole.hit(107).unwrap().item, name(97));
    assert_eq!(whole.hit(80).unwrap().item, name(70));
    // The window learns of them on its own.
    show_named(&mut whole, 90..110, 110, &[95, 107], |at| name(at - 10));
    assert_eq!((whole.rank(), whole.len()), (Some(1), 4));
}

#[test]
fn a_jump_that_earlier_messages_overtake_keeps_its_attempts_and_says_when_it_fails() {
    let mut whole = typed(&[97]);
    whole.go();
    reply(&mut whole, answer(100, 20, &[97, 30], false));
    whole.step(false);
    assert_eq!(whole.go(), Some(30));
    let mut at = 30;
    for _ in 0..5 {
        assert!(whole.arrive(at), "it has moved, so it is asked for anew");
        // Ten more came before all of these.
        reply(&mut whole, answer(30, 20, &[], false));
        at = whole.arriving().expect("still on the way");
    }
    assert_eq!(at, 80);
    for _ in 0..3 {
        assert!(whole.arrive(at));
    }
    assert!(!whole.unreached());
    assert!(!whole.arrive(at), "the window never came");
    assert!(whole.unreached());
    whole.try_again();
    assert!(!whole.unreached());
    assert_eq!(whole.arriving(), Some(at));
    assert!(whole.arrive(at));
}

#[test]
fn a_window_that_shares_nothing_known_waits_for_the_next_answer() {
    let mut whole = typed(&[97]);
    whole.go();
    reply(&mut whole, answer(100, 20, &[97, 30], false));
    whole.step(false);
    assert_eq!(whole.go(), Some(30));
    whole.await_window(30);
    // Forty more came before the window was brought to where the match was.
    let window = |whole: &mut Whole| {
        show_named(whole, 20..40, 140, &[], |at| format!("earlier-{at}"));
    };
    window(&mut whole);
    assert!(!whole.window_searched());
    assert_eq!(
        whole.hit(30).map(|hit| hit.item.as_str()),
        Some("item-30"),
        "a match is not gone because the window is not where it was thought"
    );
    reply(&mut whole, answer(60, 50, &[], false));
    assert_eq!(whole.arriving(), Some(70));
    window(&mut whole);
    assert!(whole.window_searched());
    assert_eq!(whole.current().unwrap().item, "item-30");
    assert_eq!(whole.go(), None, "they still go to the same match");
}

#[test]
fn a_window_that_has_not_heard_of_earlier_messages_counts_each_match_once() {
    let window = |whole: &mut Whole| show(whole, 80..100, 100, &[85, 97]);
    // The search of the window can end on either side of the answer.
    for early in [true, false] {
        let mut whole = Whole::default();
        whole.begin();
        whole.set_origin(Some((95, 99)));
        whole.know(&(80..100).map(|at| (name(at), at)).collect());
        assert_eq!(whole.known(), Some("item-80"));
        if early {
            window(&mut whole);
        }
        // Ten more came before all of these.
        let mut all = answer(110, 0, &[], true);
        all.known = Some(90);
        all.matches = [97, 85, 3]
            .map(|at| Match {
                index: at + 10,
                ..found(at)
            })
            .into();
        reply(&mut whole, all);
        for _ in 0..2 {
            window(&mut whole);
            assert_eq!(whole.len(), 3);
            assert_eq!(whole.hit(107).unwrap().item, name(97));
        }
        assert_eq!(whole.go(), Some(107));
        assert_eq!(whole.rank(), Some(1));
        whole.step(false);
        assert_eq!(whole.go(), Some(95));
    }
}

/// The row the reader is at stays in a list that gets shorter, and one that
/// gets longer is filled.
#[test]
fn the_list_shows_the_match_in_whatever_room_there_is() {
    let mut whole = typed(&(80..100).collect::<Vec<_>>());
    reply(&mut whole, answer(100, 0, &[], true));
    whole.go();
    for _ in 0..19 {
        whole.step(false);
        whole.go();
    }
    let shown = |rows| {
        whole.fit(rows_fit(rows));
        whole.shown()
    };
    assert_eq!(whole.index(), Some(19));
    assert_eq!(shown(8), 12..20);
    assert_eq!(shown(2), 18..20);
    assert_eq!(shown(30), 0..20);
}

#[test]
fn a_conversation_that_lost_items_is_searched_again() {
    let mut whole = typed(&[85, 97]);
    whole.go();
    reply(&mut whole, answer(100, 0, &[97, 85, 3], true));
    // The window is elsewhere when ten items go from before the match.
    let window = |whole: &mut Whole| show(whole, 0..20, 90, &[3]);
    window(&mut whole);
    reply(&mut whole, answer(89, 90, &[], true));
    assert!(!whole.settled());
    assert_eq!(whole.count(), Some((Some(1), 3)), "it said so before");
    window(&mut whole);
    whole.step(false);
    assert_eq!(whole.go(), None, "a press waits for the search");
    let now = Instant::now();
    let ask = whole.ask(EPOCH, 1, None, now).unwrap();
    assert_eq!((ask.from, ask.after), (Start::Newest, EARLIER_PAUSE));
    let mut all = answer(90, 0, &[], true);
    all.matches = [(87, 97), (75, 85), (3, 3)]
        .map(|(index, item)| Match {
            index,
            ..found(item)
        })
        .into();
    whole.answer(EPOCH, EPOCH, ask, Some(Ok(Some(all))), now);
    assert_eq!(whole.go(), Some(75), "the match before the same one");
    assert_eq!(whole.count(), Some((Some(2), 3)));
}

#[test]
fn a_window_that_has_not_heard_of_lost_items_is_not_searched_over_and_over() {
    let mut whole = typed(&[85, 97]);
    whole.go();
    let mut pauses = Vec::new();
    for _ in 0..3 {
        whole.know(&(80..100).map(|at| (name(at), at)).collect());
        let now = Instant::now();
        let ask = whole.ask(EPOCH, 1, None, now).unwrap();
        pauses.push(ask.after);
        let mut less = answer(90, 0, &[], true);
        less.known = Some(70);
        whole.answer(EPOCH, EPOCH, ask, Some(Ok(Some(less))), now);
        show(&mut whole, 80..100, 100, &[85, 97]);
    }
    assert_eq!(pauses, [Duration::ZERO, EARLIER_PAUSE, NEWER_PAUSE]);
    // The match they were at went with the others.
    show(&mut whole, 70..90, 90, &[75]);
    whole.know(&(70..90).map(|at| (name(at), at)).collect());
    let mut all = answer(90, 0, &[75], true);
    all.known = Some(70);
    reply(&mut whole, all);
    assert_eq!(whole.go(), Some(75), "its neighbor takes its place");
    assert_eq!(whole.count(), Some((Some(1), 1)));
}

#[test]
fn a_longer_query_starts_from_the_match_stepped_to() {
    for (stepped, expected) in [(false, 97), (true, 85)] {
        let mut whole = typed(&[85, 90, 97]);
        whole.go();
        if stepped {
            whole.step(false);
            whole.go();
            whole.step(false);
            assert_eq!(whole.go(), Some(85));
        }
        whole.begin();
        assert!(!whole.needs_origin());
        show(&mut whole, 80..100, 100, &[85, 97]);
        assert_eq!(whole.go(), Some(expected));
    }
}

#[test]
fn earlier_messages_on_their_way_are_waited_for_and_said() {
    let mut whole = typed(&[]);
    let mut part = answer(100, 0, &[3], true);
    part.earlier = Earlier::Loading;
    reply(&mut whole, part.clone());
    assert!(!whole.settled());
    let now = Instant::now();
    assert_eq!(whole.missing(now), None);
    assert_eq!(whole.missing(now + EARLIER_SAID), Some(Missing::Reading));
    let ask = whole.ask(EPOCH, 1, None, now).unwrap();
    assert_eq!(
        (ask.from, ask.after),
        (Start::Before(place(0)), EARLIER_PAUSE)
    );
    part = answer(0, 0, &[], true);
    part.earlier = Earlier::Failed;
    part.since = Some(9);
    whole.answer(EPOCH, EPOCH, ask, Some(Ok(Some(part))), now);
    assert!(whole.settled());
    assert_eq!(whole.missing(now), Some(Missing::Unread(Some(9))));
    whole.try_again();
    assert!(!whole.settled());
    assert!(whole.ask(EPOCH, 1, None, now).unwrap().retry);
    assert!(!whole.settled(), "until it is answered");
}

#[test]
fn a_step_that_waits_for_earlier_messages_is_said_and_taken_once_they_are_read() {
    let waiting = |forward: bool| {
        let mut whole = typed(&[85, 97]);
        whole.go();
        let mut part = answer(100, 0, &[97, 85], true);
        part.earlier = Earlier::Loading;
        reply(&mut whole, part);
        if !forward {
            whole.step(false);
            assert_eq!(whole.go(), Some(85));
        }
        assert_eq!(whole.held(), None, "nothing was pressed");
        whole.step(forward);
        assert_eq!(whole.go(), None);
        whole
    };
    // Ten more, with a match among them, and nothing before those.
    let rest = || answer(10, 0, &[4], true);

    let mut whole = waiting(true);
    assert_eq!(whole.held(), Some(Held::Next));
    reply(&mut whole, rest());
    assert_eq!(whole.held(), None);
    assert_eq!(whole.go(), Some(4), "the first of the whole conversation");

    let mut whole = waiting(false);
    assert_eq!(whole.held(), Some(Held::Previous));
    reply(&mut whole, rest());
    assert_eq!(whole.go(), Some(4), "the one before it");

    for drop_it in [Whole::begin as fn(&mut Whole), Whole::clear, Whole::stay] {
        let mut whole = waiting(true);
        drop_it(&mut whole);
        assert_eq!(whole.held(), None);
        assert_ne!(whole.want, Some(Want::Next));
    }
}

#[test]
fn an_older_daemon_leaves_the_loaded_part() {
    let now = Instant::now();
    for told in [true, false] {
        let mut whole = typed(&[85, 97]);
        if told {
            assert_eq!(whole.ask(EPOCH, 1, Some(Loaded::Older), now), None);
        } else {
            // The chat's own process predates the search.
            let ask = whole.ask(EPOCH, 1, None, now).unwrap();
            whole.answer(EPOCH, EPOCH, ask, Some(Ok(None)), now);
        }
        assert!(whole.settled());
        assert_eq!(whole.missing(now), Some(Missing::Older));
        assert_eq!(whole.go(), Some(97));
        whole.step(true);
        assert_eq!(whole.go(), Some(85));
        // All of a short conversation is loaded, so nothing is left out.
        show(&mut whole, 0..100, 100, &[85, 97]);
        assert_eq!(whole.missing(now), None);
    }
}

#[test]
fn a_failed_search_can_be_tried_again() {
    let now = Instant::now();
    let mut whole = typed(&[97]);
    let ask = whole.ask(EPOCH, 1, None, now).unwrap();
    whole.answer(EPOCH, EPOCH, ask, Some(Err("gone".into())), now);
    assert_eq!(whole.missing(now), Some(Missing::Failed));
    whole.try_again();
    assert_eq!(whole.ask(EPOCH, 1, None, now).unwrap().from, Start::Newest);
}

#[test]
fn what_is_no_longer_saved_is_told_from_a_search_that_failed() {
    let now = Instant::now();
    let mut whole = typed(&[97]);
    let ask = whole.ask(EPOCH, 1, None, now).unwrap();
    whole.answer(EPOCH, EPOCH, ask, Some(Err(HISTORY_NOT_SAVED.into())), now);
    assert_eq!(whole.missing(now), Some(Missing::Gone));
    // Nothing is left out of a conversation that is all loaded.
    show(&mut whole, 0..100, 100, &[97]);
    assert_eq!(whole.missing(now), None);
}

#[test]
fn an_answer_to_an_older_query_is_dropped() {
    let now = Instant::now();
    let mut whole = typed(&[]);
    let old = whole.ask(EPOCH, 1, None, now).unwrap();
    whole.begin();
    assert_eq!(
        whole.ask(EPOCH + 1, 1, None, now),
        None,
        "one search at a time"
    );
    whole.answer(
        EPOCH,
        EPOCH + 1,
        old,
        Some(Ok(Some(answer(100, 0, &[3], true)))),
        now,
    );
    assert_eq!(whole.len(), 0);
    assert!(whole.ask(EPOCH + 1, 1, None, now).is_some());
}

#[test]
fn what_the_window_holds_but_does_not_draw_is_not_counted() {
    let mut whole = typed(&[]);
    let mut part = answer(100, 0, &[3], true);
    part.matches.push(Match {
        item: "undrawn".into(),
        index: 90,
        ..Match::default()
    });
    reply(&mut whole, part);
    assert_eq!(whole.len(), 1);
}

#[test]
fn what_was_written_is_counted_apart_from_commands_and_their_output() {
    use crate::chat::find::Author;
    let by = |at: u64, author| Match {
        author,
        ..found(at)
    };
    let mut whole = Whole::default();
    whole.begin();
    whole.set_origin(Some((95, 99)));
    whole.list_steps(false);
    show(&mut whole, 80..100, 100, &[]);
    let mut part = answer(100, 40, &[], false);
    part.matches = vec![
        by(97, Some(Author::Output)),
        by(90, Some(Author::Agent)),
        by(70, Some(Author::Step)),
        by(50, None),
    ];
    reply(&mut whole, part);
    assert_eq!(
        whole.apart(),
        (2, 2),
        "an older daemon's are not passed over"
    );
    let mut rest = answer(40, 0, &[], true);
    rest.matches = vec![by(30, Some(Author::Output)), by(3, Some(Author::Person))];
    reply(&mut whole, rest);
    assert_eq!((whole.len(), whole.apart()), (3, (3, 3)));
    // Only what was written is stepped through.
    assert_eq!(whole.go(), Some(90));
    let back = |whole: &mut Whole| {
        whole.step(false);
        whole.go()
    };
    assert_eq!(back(&mut whole), Some(50));
    assert_eq!(back(&mut whole), Some(3));
    assert_eq!(whole.rank(), Some(3));
    assert_eq!(back(&mut whole), Some(90), "around to the newest");

    whole.list_steps(true);
    assert_eq!((whole.rank(), whole.len()), (Some(2), 6));
    assert_eq!(whole.apart(), (3, 3));
    assert_eq!(back(&mut whole), Some(70));
    whole.step(true);
    whole.go();
    whole.step(true);
    assert_eq!(whole.go(), Some(97));
    // Earlier messages move them all alike.
    whole.shift(10);
    assert_eq!((whole.current, whole.rank()), (Some(107), Some(1)));
}

/// The items of the rows the list shows.
fn rows(whole: &Whole) -> Vec<u64> {
    whole
        .shown()
        .map(|index| {
            let item = &whole.listed(index).unwrap().item;
            item.strip_prefix("item-").unwrap().parse().unwrap()
        })
        .collect()
}
/// Where the current match is among the rows shown.
fn slot(whole: &Whole) -> Option<usize> {
    let current = whole.index()?;
    whole.shown().position(|index| index == current)
}

/// The row the reader is at stays the same one in the same place, whatever
/// is found or added on either side of it.
#[test]
fn rows_arrive_around_the_row_the_reader_is_at() {
    let mut whole = typed(&[85, 90, 97]);
    whole.fit(rows_fit(4));
    whole.go();
    whole.step(false);
    assert_eq!(whole.go(), Some(90));
    assert_eq!((rows(&whole), slot(&whole)), (vec![97, 90, 85], Some(1)));
    assert!(
        !whole.settled(),
        "the rows are shown before the count is known"
    );

    // Older ones are found.
    reply(&mut whole, answer(100, 40, &[97, 90, 85, 50, 45], false));
    assert_eq!(
        (rows(&whole), slot(&whole)),
        (vec![97, 90, 85, 50], Some(1))
    );
    // The agent goes on, and more match.
    show(&mut whole, 83..103, 103, &[85, 90, 97, 100, 102]);
    assert_eq!(
        (rows(&whole), slot(&whole)),
        (vec![97, 90, 85, 50], Some(1))
    );
    // The provider's earlier messages move every place.
    let mut rest = answer(50, 0, &[], true);
    rest.matches = vec![found(4)];
    reply(&mut whole, rest);
    assert_eq!(whole.current().unwrap().item, name(90));
    assert_eq!(
        (rows(&whole), slot(&whole)),
        (vec![97, 90, 85, 50], Some(1))
    );
    assert_eq!((whole.rank(), whole.len()), (Some(4), 8));
}

/// A list too short to fill its rows can't hold the reader's row still while
/// newer matches arrive above it, but does from then on.
#[test]
fn a_row_that_newer_matches_pushed_down_stays_there() {
    let mut whole = typed(&[85]);
    whole.fit(rows_fit(8));
    assert_eq!(whole.go(), Some(85));
    assert_eq!(slot(&whole), Some(0));
    show(&mut whole, 80..103, 103, &[85, 91, 93, 95, 97, 99]);
    assert_eq!(slot(&whole), Some(5));
    let older: Vec<u64> = (41..51).rev().collect();
    reply(&mut whole, answer(100, 40, &older, false));
    assert_eq!((slot(&whole), rows(&whole).len()), (Some(5), 8));
    assert_eq!(whole.current().unwrap().item, name(85));
}

#[test]
fn the_list_follows_the_reader_a_row_at_a_time() {
    let mut whole = typed(&[81, 83, 85, 87, 90, 97]);
    whole.fit(rows_fit(3));
    reply(&mut whole, answer(100, 0, &[], true));
    let mut at = |forward| {
        whole.step(forward);
        whole.go();
        (rows(&whole), slot(&whole))
    };
    assert_eq!(at(false), (vec![97, 90, 87], Some(0)), "the first one");
    assert_eq!(at(false), (vec![97, 90, 87], Some(1)));
    assert_eq!(at(false), (vec![97, 90, 87], Some(2)));
    assert_eq!(at(false), (vec![90, 87, 85], Some(2)));
    assert_eq!(at(true), (vec![90, 87, 85], Some(1)));
    assert_eq!(at(true), (vec![90, 87, 85], Some(0)));
    assert_eq!(at(true), (vec![97, 90, 87], Some(0)));
    assert_eq!(
        at(true),
        (vec![85, 83, 81], Some(2)),
        "around to the oldest"
    );

    // The wheel moves the list, not the reader, and a row can be taken there.
    whole.scroll(-2);
    assert_eq!((rows(&whole), slot(&whole)), (vec![90, 87, 85], None));
    assert_eq!(whole.current, Some(81));
    whole.scroll(-20);
    assert_eq!(rows(&whole), [97, 90, 87]);
    whole.scroll(20);
    assert_eq!(rows(&whole), [85, 83, 81]);
    whole.choose(&name(83));
    assert_eq!((whole.arriving(), whole.rank()), (Some(83), Some(5)));
    assert_eq!((rows(&whole), slot(&whole)), (vec![85, 83, 81], Some(1)));
}

/// Down on the oldest row goes on to the last line, which lists commands and
/// output around the row the reader is at.
#[test]
fn going_on_past_the_oldest_row_lists_commands_and_their_output() {
    use crate::chat::find::Author;
    let by = |at: u64, author| Match {
        author: Some(author),
        ..found(at)
    };
    let search = |matches: Vec<Match>| {
        let mut whole = Whole::default();
        whole.list_steps(false);
        whole.begin();
        whole.set_origin(Some((95, 99)));
        whole.fit(rows_fit(4));
        show(&mut whole, 80..100, 100, &[]);
        let mut all = answer(100, 0, &[], true);
        all.matches = matches;
        reply(&mut whole, all);
        whole.go();
        whole
    };
    let written = || {
        vec![
            by(75, Author::Output),
            by(70, Author::Agent),
            by(60, Author::Output),
            by(50, Author::Person),
            by(40, Author::Step),
        ]
    };
    let mut whole = search(written());
    assert_eq!((rows(&whole), whole.more()), (vec![70, 50], Some(3)));
    whole.step_in_list(false);
    assert_eq!(whole.go(), Some(50));
    whole.step_in_list(false);
    assert_eq!(whole.go(), Some(40), "the next older one of them all");
    assert_eq!((whole.rank(), whole.len()), (Some(5), 5));
    assert_eq!(whole.more(), None);

    // With nothing older among them the reader stays where they are.
    let mut whole = search(written()[..4].to_vec());
    whole.step_in_list(false);
    whole.go();
    whole.step_in_list(false);
    assert_eq!(whole.go(), None);
    assert_eq!((whole.rank(), whole.len()), (Some(4), 4));
    // The next press goes around.
    whole.step_in_list(false);
    assert_eq!(whole.go(), Some(75));

    // Without the list there is no last line to go on to.
    let mut whole = search(written());
    whole.step(false);
    whole.go();
    whole.step(false);
    assert_eq!(whole.go(), Some(70));
    assert_eq!(whole.more(), Some(3));

    // Nothing written holds the text.
    let mut whole = search(vec![by(75, Author::Output), by(60, Author::Output)]);
    assert_eq!((whole.len(), whole.more()), (0, Some(2)));
    whole.step_in_list(false);
    assert_eq!(whole.go(), Some(75));
    assert_eq!((whole.rank(), whole.len()), (Some(1), 2));
}

#[test]
fn the_list_keeps_its_height_until_a_longer_text_has_an_answer() {
    let mut whole = typed(&[85, 90, 97]);
    assert_eq!(whole.rows(), 3);
    reply(&mut whole, answer(100, 0, &[97, 90, 85, 50, 45], true));
    assert_eq!(whole.rows(), 5);
    whole.begin();
    assert_eq!((whole.rows(), whole.shown().len()), (5, 0));
    show(&mut whole, 80..100, 100, &[97]);
    assert_eq!((whole.rows(), whole.shown().len()), (5, 1));
    reply(&mut whole, answer(100, 0, &[97], true));
    assert_eq!(whole.rows(), 1);
}

#[test]
fn listed_authors_tracks_only_authors_in_the_current_listing() {
    let by = |at: u64, author| Match {
        author,
        ..found(at)
    };
    let authors = |whole: &Whole| whole.listed_authors().iter().collect::<Vec<_>>();

    let mut whole = Whole::default();
    assert!(authors(&whole).is_empty());

    whole.begin();
    whole.list_steps(false);
    whole.set_origin(Some((95, 99)));
    show(&mut whole, 80..100, 100, &[]);

    // Older-daemon matches without an author leave the set empty.
    let mut part = answer(100, 60, &[], false);
    part.matches = vec![by(90, None)];
    reply(&mut whole, part);
    assert!(authors(&whole).is_empty());

    // Incremental older answer (`list_from`) adds listed authors while skipping
    // unlisted steps and output while `said_only` is active.
    let mut part = answer(60, 30, &[], false);
    part.matches = vec![
        by(55, Some(Author::Output)),
        by(50, Some(Author::Person)),
        by(40, Some(Author::Step)),
    ];
    reply(&mut whole, part);
    assert_eq!(authors(&whole), [Author::Person]);

    // Revealing steps adds Step and Output; hiding them drops both again.
    whole.list_steps(true);
    assert_eq!(
        authors(&whole),
        [Author::Person, Author::Step, Author::Output]
    );
    whole.list_steps(false);
    assert_eq!(authors(&whole), [Author::Person]);

    // A later older batch adds Agent.
    let mut rest = answer(30, 0, &[], true);
    rest.matches = vec![by(10, Some(Author::Agent))];
    reply(&mut whole, rest);
    assert_eq!(authors(&whole), [Author::Person, Author::Agent]);

    // Shifting preserves listed authors.
    whole.shift(5);
    assert_eq!(authors(&whole), [Author::Person, Author::Agent]);

    // Restarting keeps only the current match's author.
    assert_eq!(whole.go(), Some(95));
    whole.step(false);
    assert_eq!(whole.go(), Some(55));
    whole.restart();
    assert_eq!(authors(&whole), [Author::Person]);

    // Clearing and beginning a new search empty the set.
    whole.begin();
    assert!(authors(&whole).is_empty());
    let agent_row = Arc::new(Row {
        author: Some(Author::Agent),
        ..Row::default()
    });
    whole.window(
        Window {
            items: 80..100,
            newest: true,
            oldest: false,
        },
        (80..100).map(|at| (name(at), at)).collect(),
        vec![(97, name(97), agent_row)],
    );
    assert_eq!(authors(&whole), [Author::Agent]);
    show(&mut whole, 80..100, 100, &[]);
    assert!(authors(&whole).is_empty());
    whole.clear();
    assert!(authors(&whole).is_empty());
}

#[test]
fn retarget_clears_an_in_flight_daemon_search_so_future_epochs_can_ask() {
    let mut whole = typed(&[]);
    let now = Instant::now();
    let ask = whole.ask(EPOCH, 1, None, now).expect("initial search asks");
    assert_eq!(ask.from, Start::Newest);
    assert!(whole.has_asked());
    assert!(whole.ask(EPOCH + 1, 1, None, now).is_none());

    // Restarting alone keeps the in-flight search marker; retarget clears it.
    whole.restart();
    assert!(whole.has_asked());
    assert!(whole.ask(EPOCH + 1, 1, None, now).is_none());

    whole.retarget();
    assert!(!whole.has_asked());
    let next = whole
        .ask(EPOCH + 1, 1, None, now)
        .expect("retargeted search asks again");
    assert_eq!(next.from, Start::Newest);
}

#[test]
fn listed_timed_tracks_whether_any_listed_match_has_a_recorded_time() {
    let at_time = |index: u64, author, at| Match {
        author,
        at,
        ..found(index)
    };
    const STAMP: u64 = 1_760_000_000_000;

    let mut whole = Whole::default();
    assert!(!whole.listed_timed());

    whole.begin();
    whole.list_steps(false);
    whole.set_origin(Some((95, 99)));
    show(&mut whole, 80..100, 100, &[]);

    // Untimed matches (`None` and zero) do not reserve the time column.
    let mut part = answer(100, 60, &[], false);
    part.matches = vec![
        at_time(90, Some(Author::Person), None),
        at_time(85, Some(Author::Agent), Some(0)),
    ];
    reply(&mut whole, part);
    assert!(!whole.listed_timed());

    // A timed match hidden inside steps does not count while `said_only` is on,
    // and reveals when steps are listed.
    let mut part = answer(60, 30, &[], false);
    part.matches = vec![at_time(50, Some(Author::Output), Some(STAMP))];
    reply(&mut whole, part);
    assert!(!whole.listed_timed());
    whole.list_steps(true);
    assert!(whole.listed_timed());
    whole.list_steps(false);
    assert!(!whole.listed_timed());

    // An older timed message sets `listed_timed`, survives `shift`, and clears
    // on `restart` over an untimed current match, `begin`, and `clear`.
    let mut rest = answer(30, 0, &[], true);
    rest.matches = vec![at_time(10, Some(Author::Agent), Some(STAMP))];
    reply(&mut whole, rest);
    assert!(whole.listed_timed());
    whole.shift(5);
    assert!(whole.listed_timed());

    // Current match is 95 (shifted from 90, untimed), so restarting drops the
    // older timed match and clears `listed_timed`.
    assert_eq!(whole.go(), Some(95));
    whole.restart();
    assert!(!whole.listed_timed());

    let timed_row = Arc::new(Row {
        author: Some(Author::Agent),
        at: Some(STAMP),
        ..Row::default()
    });
    whole.window(
        Window {
            items: 80..100,
            newest: true,
            oldest: false,
        },
        (80..100).map(|at| (name(at), at)).collect(),
        vec![(97, name(97), timed_row)],
    );
    assert!(whole.listed_timed());
    show(&mut whole, 80..100, 100, &[]);
    assert!(!whole.listed_timed());
    whole.clear();
    assert!(!whole.listed_timed());
}
