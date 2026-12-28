//! Find over a comparison, asked for as the pane's own strip does.
use super::super::diff_selection::tests::Pane;
use super::super::tests::settle_find_tasks;
use super::*;
use crate::diff_view::build_diff;

const BEFORE: &str = "fn main() {\n    let old = 1;\n    print(old);\n}\n";
const AFTER: &str = "fn main() {\n    let new = 2;\n    print(new);\n}\n";

fn send(pane: &mut Pane, action: RepositoryAction) {
    let task = pane.runtime.update(action);
    settle_find_tasks(&mut pane.runtime, task);
}

fn find(pane: &mut Pane, query: &str) {
    let card = pane.card;
    send(pane, RepositoryAction::OpenFind { card });
    let query = query.to_owned();
    send(pane, RepositoryAction::FindQueryChanged { card, query });
}

fn step(pane: &mut Pane, forward: bool) {
    let card = pane.card;
    send(
        pane,
        if forward {
            RepositoryAction::FindNext { card }
        } else {
            RepositoryAction::FindPrevious { card }
        },
    );
}

/// Shows the comparison of `before` and `after` in place of the one there is,
/// and searches it.
fn replace(pane: &mut Pane, before: &str, after: &str) {
    pane.runtime.set_diff_state(
        DiffBasis::IndexToWorktree,
        DiffState::ready(super::super::tests::staged_text_diff(build_diff(
            before, after,
        ))),
    );
    let task = pane.runtime.sync_diff_find(pane.card);
    settle_find_tasks(&mut pane.runtime, task);
}

/// The match Find is on and how many there are.
fn position(pane: &Pane) -> (usize, usize) {
    let find = &pane.runtime.diff_find;
    (find.current(), find.total())
}

/// Eighty lines changed near both ends, so that the middle is folded.
fn folded() -> (String, String) {
    let before: String = (0..80).map(|line| format!("line {line}\n")).collect();
    let after = before
        .replace("line 2\n", "new 2\n")
        .replace("line 70\n", "new 70\n");
    (before, after)
}

/// Removed and added lines are both searched, a line both sides share counts
/// once, and either layout gives the same number.
#[test]
fn both_layouts_count_the_same_matches() {
    for split in [false, true] {
        let mut pane = Pane::new(BEFORE, AFTER);
        if split {
            pane = pane.split();
        }
        find(&mut pane, "print");
        assert_eq!(position(&pane), (0, 2));
        find(&mut pane, "main");
        assert_eq!(position(&pane), (0, 1));
        if split {
            // The shared line is marked wherever it is drawn.
            for side in [OLD, NEW] {
                let marks = pane.runtime.diff_marks(side, 0).unwrap();
                assert_eq!((marks.ranges, marks.current), (&[3..7][..], Some(0)));
            }
        }
        find(&mut pane, "nowhere");
        assert_eq!(position(&pane), (0, 0));
    }
}

/// A line whose whitespace change is hidden is searched as it is now, so its
/// old text, where the bytes are others, isn't marked.
#[test]
fn a_hidden_whitespace_change_is_marked_in_the_new_text_alone() {
    let mut pane = Pane::new("a\n", "b\n").split();
    pane.runtime.set_diff_state(
        DiffBasis::IndexToWorktree,
        DiffState::ready(super::super::tests::staged_text_diff(
            super::super::tests::unspaced_diff(
                "\u{e9}t\u{e9} now\nsame now\nold\n",
                "\t\u{e9}t\u{e9}  now\nsame now\nnew\n",
            ),
        )),
    );
    find(&mut pane, "now");
    assert_eq!(position(&pane), (0, 2));
    let marks = |side, row| {
        pane.runtime
            .diff_marks(side, row)
            .map(|marks| marks.ranges.to_vec())
    };
    assert_eq!(marks(OLD, 0), None);
    let ranges = marks(NEW, 0).unwrap();
    let text = pane.runtime.line(NEW, 0).unwrap();
    assert_eq!(&text[ranges[0].clone()], "now");
    assert_eq!(marks(OLD, 1), marks(NEW, 1));
}

/// Steps wrap at either end, and closing Find leaves the match selected with
/// the keyboard on the text.
#[test]
fn steps_wrap_and_closing_leaves_the_match_selected() {
    let mut pane = Pane::new(BEFORE, AFTER);
    find(&mut pane, "let");
    step(&mut pane, false);
    assert_eq!(position(&pane), (1, 2));
    step(&mut pane, true);
    step(&mut pane, true);
    assert_eq!(position(&pane), (1, 2));
    assert_eq!(
        pane.runtime.content_focus_target(pane.card),
        Some(find_focus_id(pane.card))
    );
    let card = pane.card;
    send(&mut pane, RepositoryAction::CloseFind { card });
    assert_eq!(
        pane.runtime.selection().unwrap(),
        Selection {
            side: UNIFIED,
            anchor: At { row: 3, byte: 4 },
            head: At { row: 3, byte: 7 },
        }
    );
    assert!(pane.runtime.diff_marks(UNIFIED, 3).is_none());
    assert_eq!(
        pane.runtime.content_focus_target(card),
        Some(diff_focus_id(card))
    );
}

/// A fold says how many matches it hides, and gives up just enough of itself
/// to show the one Find lands on.
#[test]
fn a_match_in_a_fold_opens_enough_of_it() {
    let (before, after) = folded();
    for split in [false, true] {
        let mut pane = Pane::new(&before, &after);
        if split {
            pane = pane.split();
        }
        let hidden = |pane: &Pane| {
            let runtime = &pane.runtime;
            let folded = runtime.diff_layout().unwrap().folded(runtime.diff_mode);
            (0..folded.len())
                .filter_map(|display| match folded.row(display) {
                    DisplayRow::Fold { fold, rows } => {
                        Some((runtime.matches_in_fold(fold, &rows), rows))
                    }
                    DisplayRow::Code(_) => None,
                })
                .collect::<Vec<_>>()
        };
        find(&mut pane, "line 3");
        // Line 3 itself, beside the change, and 30 to 39 in the fold.
        assert_eq!(position(&pane), (0, 11));
        assert_eq!(hidden(&pane)[0].0, 10);
        step(&mut pane, true);
        assert_eq!(position(&pane), (1, 11));
        let selection = pane.runtime.selection().unwrap();
        let after_step = hidden(&pane);
        assert!(!after_step.is_empty(), "the rest stays folded");
        assert!(
            after_step
                .iter()
                .all(|(_, rows)| !rows.contains(&selection.head.row))
        );
        let (top, height) = pane.runtime.extent(selection.head.row);
        let shown = pane.runtime.live_diff_viewport();
        assert!(top >= shown.offset && top + height <= shown.offset + shown.height);
    }
}

/// A new search starts where the reader is, and typing on stays on a match
/// that still matches.
#[test]
fn a_search_starts_at_the_selection() {
    let mut pane = Pane::new(BEFORE, AFTER);
    let (from, to) = (pane.at(UNIFIED, 3, 4.0), pane.at(UNIFIED, 3, 7.1));
    pane.drag(from, to);
    let card = pane.card;
    send(&mut pane, RepositoryAction::OpenFind { card });
    assert_eq!(pane.runtime.find_query(), Some("let"));
    assert_eq!(position(&pane), (1, 2));
    find(&mut pane, "let n");
    assert_eq!(position(&pane), (0, 1));
    find(&mut pane, "let ");
    assert_eq!(position(&pane), (1, 2));
}

/// A search of a long comparison or by an expression runs on a worker, and
/// says so until it is done. An answer that a newer query overtook is dropped.
#[test]
fn a_slow_search_reports_itself_and_yields_to_the_next() {
    let before = "alpha beta\n".repeat(8000);
    let mut pane = Pane::new(&before, &format!("{before}gamma\n"));
    let card = pane.card;
    drop(pane.runtime.update(RepositoryAction::OpenFind { card }));
    let mut query = |query: &str| {
        let query = query.to_owned();
        pane.runtime
            .update(RepositoryAction::FindQueryChanged { card, query })
    };
    let first = query("alpha");
    let second = query("gamma");
    assert!(pane.runtime.diff_find.searching());
    settle_find_tasks(&mut pane.runtime, first);
    assert_eq!(position(&pane), (0, 0));
    settle_find_tasks(&mut pane.runtime, second);
    assert!(!pane.runtime.diff_find.searching());
    assert_eq!(position(&pane), (0, 1));
}

/// An expression that can't be read says what is wrong.
#[test]
fn a_broken_expression_is_named() {
    let mut pane = Pane::new(BEFORE, AFTER);
    let card = pane.card;
    find(&mut pane, "(");
    assert_eq!(pane.runtime.diff_find.error(), None);
    send(
        &mut pane,
        RepositoryAction::FindOptionsChanged {
            card,
            option: crate::ui_controls::FindOption::Regex,
            enabled: true,
        },
    );
    assert!(pane.runtime.diff_find.error().is_some());
    assert_eq!(position(&pane).1, 0);
}

/// An agent's edit under an open Find is searched again without moving the
/// reader or what they had selected.
#[test]
fn a_rebuilt_comparison_is_searched_again_in_place() {
    let mut pane = Pane::new(BEFORE, AFTER);
    find(&mut pane, "let");
    step(&mut pane, true);
    let model = build_diff(BEFORE, &format!("{AFTER}let more = 3;\n"));
    pane.runtime.set_diff_state(
        DiffBasis::IndexToWorktree,
        DiffState::ready(super::super::tests::staged_text_diff(model)),
    );
    let selected = pane.runtime.selection();
    let task = pane.runtime.sync_diff_find(pane.card);
    settle_find_tasks(&mut pane.runtime, task);
    assert_eq!(position(&pane), (1, 3));
    assert_eq!(pane.runtime.selection(), selected);
}

/// A match above the one Find is on moves it along by one, not to another
/// line, in either layout.
#[test]
fn a_match_added_above_leaves_find_on_the_same_line() {
    for split in [false, true] {
        let mut pane = Pane::new(BEFORE, AFTER);
        if split {
            pane = pane.split();
        }
        find(&mut pane, "let");
        step(&mut pane, true);
        assert_eq!(position(&pane), (1, 2));
        replace(&mut pane, BEFORE, &format!("let first = 0;\n{AFTER}"));
        assert_eq!(position(&pane), (2, 3));
    }
}

/// Edits above and below it at once leave Find on the same line too.
#[test]
fn edits_on_both_sides_leave_find_on_the_same_line() {
    for split in [false, true] {
        let mut pane = Pane::new("", "let one\nlet two\nlet three\n");
        if split {
            pane = pane.split();
        }
        find(&mut pane, "let");
        step(&mut pane, true);
        assert_eq!(position(&pane), (1, 3));
        replace(
            &mut pane,
            "",
            "let zero\nlet one\nlet two\nlet three\nlet four\n",
        );
        assert_eq!(position(&pane), (2, 5));
    }
}

/// When the line Find was on is gone, as after choosing another comparison of
/// the file, Find is on the first match on screen.
#[test]
fn another_comparison_goes_on_from_what_is_on_screen() {
    let lines = |line: &str| -> String { (0..200).map(|n| format!("{n} {line}\n")).collect() };
    let mut pane = Pane::new("", &lines("needle"));
    find(&mut pane, "needle");
    step(&mut pane, false);
    assert_eq!(position(&pane), (199, 200));
    replace(&mut pane, "", &lines("needle needle"));
    let runtime = &pane.runtime;
    let find = &runtime.diff_find;
    assert_eq!(find.total(), 400);
    let (matched, _) = find.matches.get(find.current()).unwrap();
    let (top, height) = runtime.extent(matched.row);
    let shown = runtime.live_diff_viewport();
    assert!(shown.offset > 0.0);
    assert!(top + height > shown.offset && top < shown.offset + shown.height);
}

/// The match Find is on keeps its own ground though stepping also selects it,
/// in either theme, and has no accent outline.
#[test]
fn the_current_match_stands_out_from_the_others() {
    let mut pane = Pane::new(BEFORE, AFTER);
    find(&mut pane, "print");
    pane.frame();
    for theme in [cosmic::Theme::dark(), cosmic::Theme::light()] {
        let pixels = pane.pixels(&theme);
        let count = |color: iced::Color| {
            let color = color.into_rgba8();
            pixels
                .chunks_exact(4)
                .filter(|pixel| pixel.iter().zip(color).all(|(a, b)| a.abs_diff(b) <= 1))
                .count()
        };
        assert!(count(crate::design::find_match_wash(&theme)) > 100);
        assert!(count(crate::design::find_current_wash(&theme)) > 100);
        // A blended edge can come to the same color by chance.
        assert!(count(crate::design::accent_color(&theme)) < 10);
        assert!(count(crate::design::selection_wash(&theme)) < 10);
    }
}

/// A match far along its line scrolls sideways, and the next one that fits
/// beside its line's beginning brings the beginning back.
#[test]
fn stepping_scrolls_sideways_no_further_than_the_match_needs() {
    let far = format!("{}needle{}\n", "x".repeat(300), "y".repeat(300));
    let near = format!("{far}{}needle\n", " ".repeat(40));
    let mut pane = Pane::new("", &near);
    let mut horizontal = |forward: Option<bool>| {
        match forward {
            Some(forward) => step(&mut pane, forward),
            None => find(&mut pane, "needle"),
        }
        for _ in 0..4 {
            pane.frame();
        }
        pane.runtime.live_diff_horizontal()
    };
    let far = horizontal(None);
    assert!(far > 1000.0, "{far}");
    assert_eq!(horizontal(Some(true)), 0.0);
    let back = horizontal(Some(false));
    assert!((back - far).abs() <= 1.0, "{back} is not {far}");
}

/// A comparison too long to read between two frames is read by the worker
/// that searches it, once for every search of it.
#[test]
fn a_long_comparison_is_read_away_from_the_interface() {
    let after: String = (0..5_000)
        .map(|line| format!("line number {line}\n"))
        .collect();
    let mut pane = Pane::new("", &after);
    let card = pane.card;
    let read = |pane: &Pane| {
        let corpus = &pane.runtime.diff_find.corpus;
        corpus
            .as_ref()
            .is_some_and(|(_, corpus)| corpus.get().is_some())
    };
    send(&mut pane, RepositoryAction::OpenFind { card });
    let query = "number".to_owned();
    let task = pane
        .runtime
        .update(RepositoryAction::FindQueryChanged { card, query });
    assert!(!read(&pane));
    settle_find_tasks(&mut pane.runtime, task);
    assert!(read(&pane));
    assert_eq!(position(&pane), (0, 5_000));
}

/// Whatever else happens while a long comparison that changed is read again,
/// its matches still arrive, and the one Find was on stays the one.
#[test]
fn a_long_comparison_that_changed_is_searched_to_the_end() {
    let text = "line number\n".repeat(8_000);
    let mut pane = Pane::new("", &text);
    find(&mut pane, "number");
    step(&mut pane, true);
    let model = build_diff("", &format!("{text}one more number\n"));
    pane.runtime.set_diff_state(
        DiffBasis::IndexToWorktree,
        DiffState::ready(super::super::tests::staged_text_diff(model)),
    );
    let search = pane.runtime.sync_diff_find(pane.card);
    let meanwhile = pane.runtime.sync_diff_find(pane.card);
    assert!(pane.runtime.diff_find.searching());
    settle_find_tasks(&mut pane.runtime, Task::batch([search, meanwhile]));
    assert_eq!(position(&pane), (1, 8_001));
}

#[test]
#[ignore = "explicit measurement of opening Find on 100,000 lines"]
fn opening_find_on_a_very_large_comparison() {
    let line = "    let total = items.iter().map(|item| item.price * item.count).sum();\n";
    let mut pane = Pane::new("", &line.repeat(100_000));
    let model = Arc::clone(pane.runtime.shared_diff_model().unwrap());
    let started = std::time::Instant::now();
    drop(Corpus::new(&model));
    let copy = started.elapsed();
    let card = pane.card;
    let query = "total".to_owned();
    drop(pane.runtime.update(RepositoryAction::OpenFind { card }));
    let started = std::time::Instant::now();
    let task = pane
        .runtime
        .update(RepositoryAction::FindQueryChanged { card, query });
    let update = started.elapsed();
    settle_find_tasks(&mut pane.runtime, task);
    eprintln!("copy, before on the update thread: {copy:?}; the update now: {update:?}");
    assert_eq!(pane.runtime.diff_find.total(), 100_000);
}

/// Reading a review file by file, the search goes along: its field stays while
/// the next file is read, the file opens where it would have, and the first
/// step goes to the first match rather than past it.
#[test]
fn a_search_goes_along_to_the_next_file_of_a_review() {
    let mut pane = Pane::new(BEFORE, AFTER);
    let card = pane.card;
    let basis = DiffBasis::CommitToParent {
        oid: super::super::tests::fixture_oid(1),
        parent: Some(super::super::tests::fixture_oid(2)),
    };
    let open = |pane: &mut Pane, path: &str, before: &str, after: &str| {
        // Its read is left unanswered, for the comparison below to stand in.
        drop(pane.runtime.update(RepositoryAction::OpenCommittedFile {
            card,
            path: crate::repository::RepoPath::parse(path).unwrap(),
            old_path: None,
            basis: basis.clone(),
        }));
        let strip = find_strip(card, &pane.runtime).is_some();
        let comparison = super::super::tests::staged_text_diff(build_diff(before, after));
        pane.runtime
            .set_diff_state(basis.clone(), DiffState::ready(comparison));
        let task = pane.runtime.sync_diff_find(card);
        settle_find_tasks(&mut pane.runtime, task);
        strip
    };
    assert!(!open(&mut pane, "first.rs", BEFORE, AFTER));
    find(&mut pane, "print");
    step(&mut pane, true);
    assert_eq!(position(&pane), (1, 2));

    let more = format!("{AFTER}// print\n");
    assert!(open(&mut pane, "second.rs", BEFORE, &more));
    assert_eq!(pane.runtime.find_query(), Some("print"));
    assert_eq!(position(&pane), (0, 3));
    assert!(pane.runtime.selection().is_none(), "nothing jumped");
    step(&mut pane, true);
    assert_eq!(position(&pane), (0, 3));
    assert!(pane.runtime.selection().is_some());
    step(&mut pane, true);
    assert_eq!(position(&pane), (1, 3));

    // A file without text to search hides the strip and keeps the search.
    pane.runtime.set_diff_state(
        basis.clone(),
        DiffState::ready(RenderedDiff::Error("binary".into())),
    );
    assert!(pane.runtime.find_is_open() && !pane.runtime.find_is_shown());
    assert!(open(&mut pane, "third.rs", BEFORE, AFTER));
    assert_eq!(position(&pane), (0, 2));

    send(&mut pane, RepositoryAction::CloseFind { card });
    assert!(!open(&mut pane, "fourth.rs", BEFORE, AFTER));
}
