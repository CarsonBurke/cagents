//! The decisions alone: who has the window after whatever happens whenever.

use std::{
    cell::RefCell,
    collections::BTreeMap,
    time::{Duration, Instant},
};

use serde_json::{Value, json};

use super::{
    Course, Do, Ended, Id, LAST_PICTURE, Sight, Start, TO_GONE, TO_READY, TO_SETTLE, TO_SHOW,
    UNASKED,
};

const CRASH: Ended = Ended {
    status: 139,
    signal: Some(11),
    meant: false,
};
const CRASHED: Option<&str> = Some("its window crashed (signal 11)");
const CLOSED: Ended = Ended {
    status: 0,
    signal: None,
    meant: true,
};

#[derive(Default)]
struct View {
    busy: bool,
    pictures: BTreeMap<Id, u32>,
    bare: bool,
}

impl Sight for View {
    fn quiet(&self) -> bool {
        !self.busy
    }
    fn pictures(&self, id: Id) -> u32 {
        self.pictures.get(&id).copied().unwrap_or_default()
    }
    fn stands(&self) -> bool {
        !self.bare
    }
}

fn start(program: &str, arguments: &[&str]) -> Start {
    Start {
        program: program.into(),
        arguments: arguments.iter().map(Into::into).collect(),
        tried: None,
        crashed: None,
    }
}

fn after(crashed: Option<&str>, start: Start) -> Do {
    Do::Start(Start {
        crashed: crashed.map(Into::into),
        ..start
    })
}

/// The old program once more, told what it needn't try again.
fn comes_back(crashed: Option<&str>) -> Do {
    let old = Start {
        tried: Some("41".into()),
        ..start("old", &["--window", "primary"])
    };
    after(crashed, old)
}

fn say(course: &mut Course, id: Id, word: Value, now: Instant) -> Vec<Do> {
    course.said(id, word.as_object().unwrap(), now)
}

/// Program 1 has the window and has asked for 2, which has drawn and is ready.
fn asked(now: Instant) -> (Course, View) {
    let mut course = Course::default();
    assert_eq!(
        course.begin(start("old", &["x"])),
        [Do::Start(start("old", &["x"]))]
    );
    assert_eq!(course.started(1, now), []);
    assert_eq!(
        say(
            &mut course,
            1,
            json!({"window": {"slot": "primary", "follows": 41}}),
            now
        ),
        []
    );
    let replace = json!({"replace": {"program": "new", "arguments": ["--take-over"]}});
    assert_eq!(
        say(&mut course, 1, replace, now),
        [Do::Start(start("new", &["--take-over"]))]
    );
    assert_eq!(course.started(2, now), []);
    let mut view = View::default();
    view.pictures.insert(2, 1);
    assert_eq!(say(&mut course, 2, json!({"ready": true}), now), []);
    (course, view)
}

/// As `asked`, up to where 2 has been given the window.
fn given(now: Instant) -> (Course, View) {
    let (mut course, view) = asked(now);
    let let_go = [Do::Hold, Do::Say(1, json!({"let_go": true}))];
    assert_eq!(course.turn(&view, now), let_go);
    let gone = json!({"gone": {"focus": true}});
    let yours = [Do::Pass(2, json!({"yours": {"focus": true}}))];
    assert_eq!(say(&mut course, 1, gone, now), yours);
    (course, view)
}

fn stays(crashed: Option<&str>) -> Do {
    let word = match crashed {
        Some(crashed) => json!({"stay": true, "crashed": crashed}),
        None => json!({"stay": true}),
    };
    Do::Say(1, word)
}

fn stay(crashed: Option<&str>) -> [Do; 2] {
    [stays(crashed), Do::LetThrough]
}

#[test]
fn one_program_follows_another() {
    let now = Instant::now();
    let (mut course, mut view) = given(now);
    assert_eq!(course.turn(&view, now), []);
    assert_eq!(say(&mut course, 2, json!({"show": true}), now), []);
    assert_eq!(course.turn(&view, now), []);
    // The picture with what the old one said last.
    view.pictures.insert(2, 2);
    assert_eq!(
        course.turn(&view, now),
        [Do::Show(2), Do::Say(1, json!({"end": true}))]
    );
    assert_eq!(course.ended(1, CLOSED, &view, now), []);
    assert_eq!(course.next_turn(), None);
    // It is no news to it that it has the window.
    assert_eq!(say(&mut course, 2, json!({"show": true}), now), []);
    assert_eq!(course.ended(2, CLOSED, &view, now), [Do::End(0)]);
}

#[test]
fn a_new_program_that_crashes_right_away_is_followed_by_the_old_one() {
    let shown = |now| {
        let (mut course, mut view) = given(now);
        course.turn(&view, now);
        view.pictures.insert(2, 2);
        say(&mut course, 2, json!({"show": true}), now);
        assert_eq!(course.turn(&view, now)[0], Do::Show(2));
        course.ended(1, CLOSED, &view, now);
        (course, view)
    };
    let now = Instant::now();
    let (mut course, view) = shown(now);
    assert_eq!(course.ended(2, CRASH, &view, now), [comes_back(CRASHED)]);
    // Later that is a crash like any other.
    let (mut course, view) = shown(now);
    let again = start("new", &["--take-over"]);
    let later = now + TO_SETTLE;
    assert_eq!(
        course.ended(2, CRASH, &view, later),
        [after(CRASHED, again)]
    );
}

#[test]
fn the_last_picture_is_shown_if_no_other_comes() {
    let now = Instant::now();
    let (mut course, view) = given(now);
    course.turn(&view, now);
    say(&mut course, 2, json!({"show": true}), now);
    assert_eq!(course.turn(&view, now), []);
    let then = course.next_turn().unwrap();
    assert_eq!(then, now + LAST_PICTURE);
    assert_eq!(course.turn(&view, then)[0], Do::Show(2));
}

#[test]
fn a_program_that_cant_show_itself_yet_isnt_asked_without_end() {
    let now = Instant::now();
    let (mut course, mut view) = given(now);
    view.pictures.clear();
    say(&mut course, 2, json!({"show": true}), now);
    course.turn(&view, now);
    let later = now + LAST_PICTURE;
    assert_eq!(course.turn(&view, later), []);
    assert_eq!(course.next_turn(), Some(now + TO_SHOW));
    view.pictures.insert(2, 1);
    assert_eq!(course.turn(&view, later)[0], Do::Show(2));
}

#[test]
fn a_drag_or_a_half_typed_word_is_waited_for_but_not_for_ever() {
    let now = Instant::now();
    let (mut course, mut view) = asked(now);
    view.busy = true;
    assert_eq!(course.turn(&view, now), []);
    let late = course.next_turn().unwrap();
    assert_eq!(late, now + Duration::from_secs(1));
    assert_eq!(course.turn(&view, late)[0], Do::Hold);
}

#[test]
fn a_new_program_is_shown_only_once_it_wants_to_be() {
    let now = Instant::now();
    let (mut course, view) = given(now);
    // It has drawn, but without what the old one said last.
    assert_eq!(course.turn(&view, now), []);
    assert_eq!(course.turn(&view, now + UNASKED), []);
    assert_eq!(course.next_turn(), Some(now + TO_SHOW));
    assert_eq!(course.turn(&view, now + TO_SHOW), [Do::Kill(2)]);
    // That it was too slow doesn't count as a crash, even if it says why now.
    assert_eq!(
        say(&mut course, 2, json!({"cant": "x"}), now),
        [Do::Kill(2)]
    );
    assert_eq!(course.ended(2, CRASH, &view, now + TO_SHOW), stay(None));
}

#[test]
fn the_old_program_gets_the_window_back_once_the_new_one_is_dead() {
    let now = Instant::now();
    for (id, word, crashed) in [
        (2, json!({"cant": "no\ndata"}), Some("no data")),
        (1, json!({"withdraw": true}), None),
    ] {
        let (mut course, view) = given(now);
        assert_eq!(say(&mut course, id, word, now), [Do::Kill(2)]);
        assert_eq!(course.turn(&view, now), []);
        assert_eq!(course.next_turn(), Some(now + TO_GONE));
        assert_eq!(course.ended(2, CRASH, &view, now), stay(crashed));
        assert_eq!(course.next_turn(), None);
    }
}

#[test]
fn a_program_that_cant_follow_a_crashed_one_is_followed_itself() {
    let now = Instant::now();
    // The old one crashed while the new one was on its way.
    let (mut course, view) = asked(now);
    assert_eq!(course.ended(1, CRASH, &view, now), []);
    for id in 2..=3 {
        let cant = json!({"cant": "no data"});
        assert_eq!(say(&mut course, id, cant, now), [Do::Kill(id)]);
        // Ending without an error is no success then.
        let todo = course.ended(id, CLOSED, &view, now);
        assert_eq!(todo, [comes_back(Some("no data"))]);
        course.started(id + 1, now);
    }
    say(&mut course, 4, json!({"cant": "no data"}), now);
    assert_eq!(course.ended(4, CLOSED, &view, now), [Do::End(0)]);
}

#[test]
fn before_the_old_program_lets_go_a_failure_changes_nothing() {
    let now = Instant::now();
    let nothing = [stays(None)];
    let (mut course, view) = asked(now);
    assert_eq!(course.ended(2, CRASH, &view, now), [stays(CRASHED)]);
    // And another one can be asked for.
    let replace = json!({"replace": {"program": "new"}});
    assert_eq!(
        say(&mut course, 1, replace, now),
        [Do::Start(start("new", &[]))]
    );
    course.started(3, now);
    let cant = say(&mut course, 3, json!({"cant": "no fonts"}), now);
    assert_eq!(cant, [Do::Kill(3), stays(Some("no fonts"))]);
    assert_eq!(course.ended(3, CRASH, &view, now), []);

    say(&mut course, 1, json!({"replace": {"program": "new"}}), now);
    course.started(4, now);
    let late = course.next_turn().unwrap();
    assert_eq!(late, now + TO_READY);
    assert_eq!(course.turn(&view, late), [Do::Kill(4)]);
    assert_eq!(course.ended(4, CRASH, &view, late), nothing);

    say(&mut course, 1, json!({"replace": {"program": "new"}}), now);
    assert_eq!(course.not_started(), nothing);

    // What it takes back itself is no news to it.
    say(&mut course, 1, json!({"replace": {"program": "new"}}), now);
    course.started(5, now);
    let withdraw = json!({"withdraw": true});
    assert_eq!(say(&mut course, 1, withdraw, now), [Do::Kill(5)]);
}

#[test]
fn a_wish_made_while_the_last_one_ends_comes_after_it() {
    let now = Instant::now();
    let ask = |ask: u32| json!({"replace": {"program": "new"}, "ask": ask});
    let of = |word: &str, ask: u32| Do::Say(1, json!({ word: true, "ask": ask }));
    let crashed = json!({"stay": true, "ask": 8, "crashed": CRASHED});
    for withdraws in [true, false] {
        let mut course = Course::default();
        course.begin(start("old", &[]));
        course.started(1, now);
        say(&mut course, 1, ask(7), now);
        course.started(2, now);
        let view = View::default();
        say(&mut course, 2, json!({"ready": true}), now);
        assert_eq!(course.turn(&view, now), [Do::Hold, of("let_go", 7)]);
        // It hasn't heard that yet.
        let mut ends = Vec::new();
        if withdraws {
            ends.extend(say(&mut course, 1, json!({"withdraw": true}), now));
        }
        ends.extend(say(&mut course, 1, ask(8), now));
        assert_eq!(ends, [Do::Kill(2)]);
        assert_eq!(
            course.ended(2, CRASH, &view, now),
            [of("stay", 7), Do::LetThrough, Do::Start(start("new", &[]))]
        );
        assert_eq!(course.started(3, now), []);
        let todo = course.ended(3, CRASH, &view, now);
        assert_eq!(todo, [Do::Say(1, crashed.clone())]);
        assert_eq!(course.next_turn(), None);
    }
    // Taken back as well, or its window closed, it's never started.
    for word in ["withdraw", "closing"] {
        let (mut course, view) = asked(now);
        course.turn(&view, now);
        say(&mut course, 1, ask(8), now);
        assert_eq!(say(&mut course, 1, json!({ word: true }), now), []);
        assert_eq!(course.ended(2, CRASH, &view, now), stay(None));
    }
}

#[test]
fn a_window_that_is_closing_doesnt_come_back_with_the_connection() {
    let now = Instant::now();
    let mut course = Course::default();
    course.begin(start("old", &[]));
    course.started(1, now);
    say(&mut course, 1, json!({"closing": true}), now);
    assert_eq!(course.lost(now), [Do::Kill(1), Do::End(0)]);
}

#[test]
fn a_new_program_that_dies_with_the_window_in_hand_gives_it_back() {
    let now = Instant::now();
    let (mut course, view) = given(now);
    assert_eq!(course.ended(2, CRASH, &view, now), stay(CRASHED));
    // The old one goes on, and can still crash and be started again.
    let again = after(CRASHED, start("old", &["--window", "primary"]));
    assert_eq!(course.ended(1, CRASH, &view, now), [again]);
}

#[test]
fn an_old_program_whose_window_was_changed_is_started_anew() {
    let now = Instant::now();
    let (mut course, view) = given(now);
    assert_eq!(course.ended(2, CRASH, &view, now), stay(CRASHED));
    // The new one wrote to the window's data before it crashed.
    assert_eq!(say(&mut course, 1, json!({"again": true}), now), []);
    assert_eq!(course.ended(1, CLOSED, &view, now), [comes_back(CRASHED)]);
}

#[test]
fn a_crash_is_still_told_when_the_program_that_was_to_tell_it_is_too_slow() {
    let now = Instant::now();
    let (mut course, view) = given(now);
    assert_eq!(course.ended(1, CLOSED, &view, now), []);
    assert_eq!(course.ended(2, CRASH, &view, now), [comes_back(CRASHED)]);
    course.started(3, now);
    assert_eq!(course.turn(&view, now), []);
    let late = course.next_turn().unwrap();
    assert_eq!(course.turn(&view, late), [Do::Kill(3)]);
    assert_eq!(course.ended(3, CRASH, &view, late), [comes_back(CRASHED)]);
}

/// It takes a crash before its start for that of the service it tried.
#[test]
fn a_program_that_came_back_isnt_told_of_its_own_crash() {
    let now = Instant::now();
    let (mut course, view) = given(now);
    assert_eq!(course.ended(1, CLOSED, &view, now), []);
    assert_eq!(course.ended(2, CRASH, &view, now), [comes_back(CRASHED)]);
    course.started(3, now);
    let mut drawn = View::default();
    drawn.pictures.insert(3, 1);
    course.turn(&drawn, now);
    let unasked = course.next_turn().unwrap();
    assert!(course.turn(&drawn, unasked).contains(&Do::Show(3)));
    assert_eq!(course.ended(3, CRASH, &view, unasked), [comes_back(None)]);
}

#[test]
fn an_old_program_that_doesnt_let_go_is_ended_first() {
    let now = Instant::now();
    let (mut course, view) = asked(now);
    course.turn(&view, now);
    let late = now + TO_GONE;
    assert_eq!(course.next_turn(), Some(late));
    assert_eq!(course.turn(&view, late), [Do::Kill(1)]);
    // Only its end proves that it writes no more.
    assert_eq!(
        course.ended(1, CRASH, &view, late),
        [Do::Pass(2, json!({"yours": {}}))]
    );
}

#[test]
fn when_both_are_gone_the_old_program_is_started_again() {
    let now = Instant::now();
    let (mut course, view) = given(now);
    assert_eq!(course.ended(1, CLOSED, &view, now), []);
    assert_eq!(course.ended(2, CRASH, &view, now), [comes_back(CRASHED)]);
}

#[test]
fn a_crashed_program_is_started_again_but_not_for_ever() {
    let now = Instant::now();
    let view = View::default();
    let mut course = Course::default();
    course.begin(start("old", &["--open", "x"]));
    course.started(1, now);
    let arguments = ["--window", "2", "--debug"];
    let window = json!({"window": {"slot": "2", "arguments": arguments}});
    say(&mut course, 1, window, now);
    let again = || after(CRASHED, start("old", &["--window", "2", "--debug"]));
    assert_eq!(course.ended(1, CRASH, &view, now), [again()]);
    assert_eq!(course.started(2, now), [Do::Say(2, json!({"yours": {}}))]);
    let mut drawn = View::default();
    drawn.pictures.insert(2, 1);
    assert_eq!(course.turn(&drawn, now), []);
    // One that doesn't know this word is shown all the same.
    let unasked = course.next_turn().unwrap();
    assert_eq!(unasked, now + UNASKED);
    assert_eq!(course.turn(&drawn, unasked), [Do::Show(2)]);
    assert_eq!(course.ended(2, CRASH, &view, unasked), [again()]);
    course.started(3, unasked);
    assert_eq!(course.ended(3, CRASH, &view, unasked), [Do::End(139)]);
}

#[test]
fn an_end_that_is_meant_is_the_end() {
    let now = Instant::now();
    let view = View::default();
    for (word, how) in [(json!({"closing": true}), CRASH), (json!({}), CLOSED)] {
        let mut course = Course::default();
        course.begin(start("old", &[]));
        course.started(1, now);
        say(&mut course, 1, word, now);
        assert_eq!(course.ended(1, how, &view, now), [Do::End(how.status)]);
    }
    // A window that never was is no window to keep.
    let mut course = Course::default();
    course.begin(start("old", &[]));
    course.started(1, now);
    let bare = View {
        bare: true,
        ..View::default()
    };
    assert_eq!(course.ended(1, CRASH, &bare, now), [Do::End(139)]);
    // Closed while the next one was on its way.
    let (mut course, view) = asked(now);
    assert_eq!(
        say(&mut course, 1, json!({"closing": true}), now),
        [Do::Kill(2)]
    );
    assert_eq!(course.ended(1, CLOSED, &view, now), [Do::End(0)]);
}

#[test]
fn what_the_compositor_refuses_again_and_again_runs_without_a_keeper() {
    let now = Instant::now();
    let mut course = Course::default();
    course.begin(start("old", &[]));
    let mut last = Vec::new();
    for id in 1..=3 {
        // It may have been started to wait for the window of another.
        let told = if id == 1 {
            Vec::new()
        } else {
            vec![Do::Say(id, json!({"yours": {}}))]
        };
        assert_eq!(course.started(id, now), told);
        last = course.lost(now);
        assert_eq!(last[0], Do::Kill(id));
    }
    assert_eq!(last[1], Do::StepAside(start("old", &[])));
}

/// A small random source, the same every time.
struct Dice(u64);

impl Dice {
    fn roll(&mut self, sides: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % sides
    }
}

/// Everything in every order: whatever happens, one program has the window or is about to,
/// never two write its data, and keys that wait are given to someone.
#[test]
fn whatever_happens_there_is_one_program_for_the_window() {
    for seed in 1..=20_000 {
        let dice = RefCell::new(Dice(0x9e37_79b9_7f4a_7c15_u64.wrapping_mul(seed) | 1));
        let roll = |sides| dice.borrow_mut().roll(sides);
        let mut now = Instant::now();
        let mut course = Course::default();
        let mut world = World::default();
        let begun = course.begin(start("a", &[]));
        world.obey(&mut course, begun, now);
        for _ in 0..40 {
            if world.over {
                break;
            }
            let ids: Vec<Id> = world.running.keys().copied().collect();
            let id = ids[roll(ids.len() as u64) as usize];
            let word = match roll(12) {
                0 => {
                    let how = if roll(6) == 0 && world.running[&id].writes {
                        CLOSED
                    } else {
                        CRASH
                    };
                    world.end(id);
                    let todo = course.ended(id, how, &world.view, now);
                    world.obey(&mut course, todo, now);
                    world.bury(&mut course, now);
                    continue;
                }
                1 => json!({"replace": {"program": "b"}}),
                2..=3 => json!({"ready": true}),
                // Only one that was asked to lets go, and only one that has it shows itself.
                4..=5 if world.running[&id].let_go => {
                    world.running.get_mut(&id).unwrap().writes = false;
                    json!({"gone": {}})
                }
                6..=7 if world.running[&id].writes => json!({"show": true}),
                8 => {
                    *world.view.pictures.entry(id).or_default() += 1;
                    json!({})
                }
                9 => json!({"cant": "x"}),
                10 => json!({"withdraw": true}),
                _ => {
                    now += Duration::from_millis([5, 40, 1600, 6000][roll(4) as usize]);
                    json!({})
                }
            };
            let todo = say(&mut course, id, word, now);
            world.obey(&mut course, todo, now);
            if !world.over {
                let todo = course.turn(&world.view, now);
                world.obey(&mut course, todo, now);
            }
            world.bury(&mut course, now);
            world.check(seed);
        }
        // Left alone, it settles: nobody waits for something that never comes.
        for _ in 0..12 {
            if world.over {
                break;
            }
            let Some(next) = course.next_turn() else {
                break;
            };
            now = now.max(next);
            let todo = course.turn(&world.view, now);
            world.obey(&mut course, todo, now);
            world.bury(&mut course, now);
        }
        assert!(
            world.over || course.next_turn().is_none(),
            "{seed}: {course:?}"
        );
        assert!(
            world.over || !world.held,
            "{seed}: keys wait for nobody: {course:?}"
        );
        world.check(seed);
    }
}

#[derive(Default)]
struct Running {
    /// It may write the window's data.
    writes: bool,
    let_go: bool,
}

#[derive(Default)]
struct World {
    view: View,
    running: BTreeMap<Id, Running>,
    /// Killed, which takes a moment.
    dying: Vec<Id>,
    started: Id,
    held: bool,
    over: bool,
}

impl World {
    fn end(&mut self, id: Id) {
        self.running.remove(&id);
        self.view.pictures.remove(&id);
    }

    fn bury(&mut self, course: &mut Course, now: Instant) {
        while let Some(id) = self.dying.pop() {
            if self.running.contains_key(&id) {
                self.end(id);
                let todo = course.ended(id, CRASH, &self.view, now);
                self.obey(course, todo, now);
            }
        }
    }

    fn obey(&mut self, course: &mut Course, todo: Vec<Do>, now: Instant) {
        for next in todo {
            match next {
                Do::Start(_) => {
                    self.started += 1;
                    let id = self.started;
                    // Only the first has the data from the start; `yours` gives it to others.
                    let writes = self.started == 1;
                    self.running.insert(
                        id,
                        Running {
                            writes,
                            let_go: false,
                        },
                    );
                    let todo = course.started(id, now);
                    self.obey(course, todo, now);
                }
                Do::Say(id, word) | Do::Pass(id, word) => {
                    let gives = word.get("yours").is_some() || word.get("stay").is_some();
                    let mut others = self.running.iter().filter(|(other, _)| **other != id);
                    assert!(
                        !gives || others.all(|(_, other)| !other.writes),
                        "{id} has the window's data while another one may still write them"
                    );
                    let Some(running) = self.running.get_mut(&id) else {
                        continue;
                    };
                    if word.get("let_go").is_some() {
                        running.let_go = true;
                    }
                    if gives {
                        running.writes = true;
                        running.let_go = false;
                    }
                }
                Do::Kill(id) => self.dying.push(id),
                Do::Hold => self.held = true,
                Do::LetThrough => self.held = false,
                Do::Show(id) => {
                    assert!(self.running.contains_key(&id));
                    self.held = false;
                }
                Do::End(_) | Do::StepAside(_) => self.over = true,
            }
        }
    }

    fn check(&self, seed: u64) {
        let writing = self
            .running
            .values()
            .filter(|running| running.writes)
            .count();
        assert!(
            writing <= 1,
            "{seed}: {writing} programs write the same window"
        );
        assert!(
            self.over || !self.running.is_empty(),
            "{seed}: a window without a program"
        );
    }
}
