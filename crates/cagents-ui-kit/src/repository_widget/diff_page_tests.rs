//! What a diff keeps of the rows it has mounted as it scrolls, unfolds and is
//! laid out again.
use super::tests::{staged_text_diff, working_diff_runtime};
use super::view::{
    DIFF_PAGES_BUILT, DiffMount, ReviewCardPins, ReviewCards, TEST_CLOCK_MINUTE,
    TEST_FENCE_GENERATION,
};
use super::*;
use crate::text_selection::SHAPED;
use cosmic::iced::advanced::widget::{Operation, Tree, operation};
use cosmic::iced::advanced::{Layout, layout};
use cosmic::iced::{Rectangle, Size};

const SIZE: Size = Size::new(900.0, 600.0);
const MODES: [DiffMode; 2] = [DiffMode::Inline, DiffMode::Split];

/// The widget state a pane keeps from one view to the next.
struct Pane {
    tree: Tree,
    renderer: cosmic::Renderer,
}

impl Pane {
    fn new(element: &Element<'_, RepositoryAction>) -> Self {
        Self {
            tree: Tree::new(element.as_widget()),
            renderer: crate::ui_controls::accessibility_probe::headless_renderer(),
        }
    }

    /// Lays `element` out, with how many lines of code that shaped.
    fn lay_out(&mut self, element: &mut Element<'_, RepositoryAction>) -> (layout::Node, usize) {
        let before = SHAPED.get();
        let node = self.lay_out_in(SIZE, element);
        (node, SHAPED.get() - before)
    }

    fn lay_out_in(
        &mut self,
        size: Size,
        element: &mut Element<'_, RepositoryAction>,
    ) -> layout::Node {
        element.as_widget_mut().layout(
            &mut self.tree,
            &self.renderer,
            &layout::Limits::new(Size::ZERO, size),
        )
    }

    /// How many times laying `element` out in `size` built its rows.
    fn builds(&mut self, size: Size, element: &mut Element<'_, RepositoryAction>) -> usize {
        let before = DIFF_PAGES_BUILT.get();
        self.lay_out_in(size, element);
        DIFF_PAGES_BUILT.get() - before
    }
}

/// `count` numbered lines, with `changed` in place of those it names.
fn lines(count: usize, changed: impl Fn(usize) -> bool) -> String {
    (0..count)
        .map(|line| {
            let word = if changed(line) { "changed" } else { "line" };
            format!("{word} {line}\n")
        })
        .collect()
}

fn diff(runtime: &RepositoryRuntime, card: CardId) -> Element<'_, RepositoryAction> {
    let model = runtime.diff_model().expect("a text comparison");
    diff_model_view(card, runtime, model, "HEAD", "Index")
}

fn scroll(seen: &Cell<Option<DiffScrollSeen>>, offset: f32) {
    seen.set(Some(DiffScrollSeen {
        offset,
        height: SIZE.height,
        horizontal: 0.0,
    }));
}

#[test]
fn scrolling_a_diff_shapes_only_the_lines_that_come_into_view() {
    let (before, after) = (lines(400, |_| false), lines(400, |_| true));
    for mode in MODES {
        let card = CardId::new();
        let (mut runtime, _) = working_diff_runtime(card, &before, &after);
        runtime.diff_mode = mode;
        let sides = if mode == DiffMode::Split { 2 } else { 1 };
        scroll(&runtime.diff_scroll_seen, 0.0);
        let mut element = diff(&runtime, card);
        let mut pane = Pane::new(&element);
        let (_, first) = pane.lay_out(&mut element);
        assert!(first > 40, "{mode:?} mounts a page: {first}");

        let line = runtime.diff_typography().line_height;
        // On past the first rows, then back to them.
        for (offset, arriving) in [(25.0, 25), (15.0, 9)] {
            scroll(&runtime.diff_scroll_seen, offset * line);
            let (_, shaped) = pane.lay_out(&mut element);
            assert!(
                (1..=(arriving + 1) * sides).contains(&shaped),
                "{mode:?} shaped {shaped} at row {offset}"
            );
        }
    }
}

#[test]
fn scrolling_the_comparison_with_disk_shapes_only_the_lines_that_come_into_view() {
    let (before, after) = (lines(400, |_| false), lines(400, |_| true));
    let card = CardId::new();
    let (mut runtime, identity) = working_diff_runtime(card, &before, &after);
    let comparison = DiskComparison {
        identity,
        revision: 0,
        disk_hash: blake3::hash(before.as_bytes()),
        state: DiffState::ready(staged_text_diff(crate::diff_view::build_diff(
            &before, &after,
        ))),
        viewport: ListViewport::default(),
        horizontal: 0.0,
        scroll_id: widget::Id::unique(),
        scroll_seen: Cell::new(None),
    };
    for mode in MODES {
        runtime.diff_mode = mode;
        let sides = if mode == DiffMode::Split { 2 } else { 1 };
        scroll(&comparison.scroll_seen, 0.0);
        let mut element = disk_comparison_view(card, &runtime, &comparison);
        let mut pane = Pane::new(&element);
        let (_, first) = pane.lay_out(&mut element);
        assert!(first > 40, "{mode:?} mounts a page: {first}");
        scroll(&comparison.scroll_seen, 25.0 * DIFF_ROW_HEIGHT);
        let (_, shaped) = pane.lay_out(&mut element);
        assert!(
            (1..=26 * sides).contains(&shaped),
            "{mode:?} shaped {shaped}"
        );
    }
}

#[test]
fn unfolding_lines_shapes_only_those_lines() {
    let changed = |line: usize| line == 49 || line == 149;
    let (before, after) = (lines(200, |_| false), lines(200, changed));
    for mode in MODES {
        let card = CardId::new();
        let (mut runtime, _) = working_diff_runtime(card, &before, &after);
        runtime.diff_mode = mode;
        scroll(&runtime.diff_scroll_seen, 0.0);
        let mut element = diff(&runtime, card);
        let mut pane = Pane::new(&element);
        pane.lay_out(&mut element);
        drop(element);

        // These rows go above everything that was on screen.
        drop(runtime.expand_diff_fold(0, FoldExpansion::Down));
        let mut element = diff(&runtime, card);
        pane.tree.diff(element.as_widget_mut());
        let (_, shaped) = pane.lay_out(&mut element);
        let sides = if mode == DiffMode::Split { 2 } else { 1 };
        assert!(
            (1..=diff_layout::FOLD_STEP * sides).contains(&shaped),
            "{mode:?} shaped {shaped}"
        );
    }
}

/// Every control in tab order: its identity, its place in the diff and
/// whether the keyboard is on it.
#[derive(Default)]
struct Controls(Vec<(widget::Id, Rectangle, bool)>);

impl Operation for Controls {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
        visit(self);
    }

    fn focusable(
        &mut self,
        id: Option<&widget::Id>,
        bounds: Rectangle,
        state: &mut dyn operation::Focusable,
    ) {
        if let Some(id) = id {
            self.0.push((id.clone(), bounds, state.is_focused()));
        }
    }
}

#[test]
fn focus_stays_on_its_control_as_rows_mount_above_it() {
    let changed = |line: usize| line % 40 == 20;
    let (before, after) = (lines(1600, |_| false), lines(1600, changed));
    let card = CardId::new();
    let (runtime, _) = working_diff_runtime(card, &before, &after);
    let line = runtime.diff_typography().line_height;
    let controls =
        |pane: &mut Pane, element: &mut Element<'_, RepositoryAction>, node: &layout::Node| {
            let mut controls = Controls::default();
            element.as_widget_mut().operate(
                &mut pane.tree,
                Layout::new(node),
                &pane.renderer,
                &mut controls,
            );
            controls.0
        };
    scroll(&runtime.diff_scroll_seen, 0.0);
    let mut element = diff(&runtime, card);
    let mut pane = Pane::new(&element);
    let (node, _) = pane.lay_out(&mut element);
    let (id, place, _) = controls(&mut pane, &mut element, &node)
        .into_iter()
        .find(|(_, place, _)| place.y > 20.0 * line)
        .expect("a fold's control lower on the page");
    element.as_widget_mut().operate(
        &mut pane.tree,
        Layout::new(&node),
        &pane.renderer,
        &mut operation::focusable::focus::<()>(id.clone()),
    );

    // Its row stays mounted, with fewer rows above it.
    scroll(&runtime.diff_scroll_seen, 25.0 * line);
    let (node, _) = pane.lay_out(&mut element);
    let focused: Vec<_> = controls(&mut pane, &mut element, &node)
        .into_iter()
        .filter(|(.., focused)| *focused)
        .map(|(id, place, _)| (id, place.y))
        .collect();
    assert_eq!(focused, [(id, place.y)]);
}

/// Lays `element`, which reads its scroll position from `seen`, out through
/// everything that can change under one view.
fn assert_built_only_for_a_change(
    mut element: Element<'_, RepositoryAction>,
    seen: &Cell<Option<DiffScrollSeen>>,
    line: f32,
) {
    let at = |offset, horizontal| {
        seen.set(Some(DiffScrollSeen {
            offset,
            height: SIZE.height,
            horizontal,
        }));
    };
    at(0.0, 0.0);
    let mut pane = Pane::new(&element);
    assert_eq!(pane.builds(SIZE, &mut element), 1);
    assert_eq!(pane.builds(SIZE, &mut element), 0, "laid out again");
    at(0.1 * line, 0.0);
    assert_eq!(pane.builds(SIZE, &mut element), 0, "within a line");
    at(30.0 * line, 0.0);
    assert_eq!(pane.builds(SIZE, &mut element), 1, "other lines");
    at(30.0 * line, 40.0);
    assert_eq!(pane.builds(SIZE, &mut element), 1, "sideways");
    let shorter = Size::new(SIZE.width, SIZE.height - 100.0);
    assert_eq!(pane.builds(shorter, &mut element), 1, "shorter");
    let narrower = Size::new(SIZE.width - 100.0, shorter.height);
    assert_eq!(pane.builds(narrower, &mut element), 1, "narrower");
    assert_eq!(pane.builds(narrower, &mut element), 0, "laid out again");
}

#[test]
fn a_diff_is_built_again_only_when_something_it_shows_changes() {
    // Long enough to scroll sideways.
    let long = |text: String| text.replace(' ', &" word".repeat(80));
    let before = long(lines(400, |_| false));
    let after = long(lines(400, |_| true));
    for mode in MODES {
        let card = CardId::new();
        let (mut runtime, identity) = working_diff_runtime(card, &before, &after);
        runtime.diff_mode = mode;
        assert_built_only_for_a_change(
            diff(&runtime, card),
            &runtime.diff_scroll_seen,
            runtime.diff_typography().line_height,
        );

        let comparison = DiskComparison {
            identity,
            revision: 0,
            disk_hash: blake3::hash(before.as_bytes()),
            state: DiffState::ready(staged_text_diff(crate::diff_view::build_diff(
                &before, &after,
            ))),
            viewport: ListViewport::default(),
            horizontal: 0.0,
            scroll_id: widget::Id::unique(),
            scroll_seen: Cell::new(None),
        };
        assert_built_only_for_a_change(
            disk_comparison_view(card, &runtime, &comparison),
            &comparison.scroll_seen,
            DIFF_ROW_HEIGHT,
        );
    }
}

/// Each thing a page reads tells two pages apart, including those a test
/// can't change under a view because the whole process shares them.
#[test]
fn a_page_differs_when_any_one_thing_it_reads_does() {
    let page = DiffMount {
        theme: cosmic::Theme::dark(),
        font: Font::DEFAULT,
        code_width: 100.0,
        horizontal: 0.0,
        viewport_height: 600.0,
        visible: VisibleRows {
            start: 0,
            end: 40,
            top_space: 0.0,
            bottom_space: 900.0,
        },
        cards: None,
    };
    assert_eq!(page, page.clone());
    let cards = ReviewCards {
        revision: (1, 2),
        fences: 3,
        clock_minute: 4,
    };
    let discussed = DiffMount {
        cards: Some(cards),
        ..page.clone()
    };
    assert_eq!(
        discussed,
        discussed.clone(),
        "unchanged discussions keep their built page"
    );
    for changed_cards in [
        ReviewCards {
            revision: (1, 3),
            ..cards
        },
        ReviewCards { fences: 4, ..cards },
        ReviewCards {
            clock_minute: 5,
            ..cards
        },
    ] {
        assert_ne!(
            DiffMount {
                cards: Some(changed_cards),
                ..page.clone()
            },
            discussed
        );
    }
    for changed in [
        DiffMount {
            theme: cosmic::Theme::light(),
            ..page.clone()
        },
        DiffMount {
            font: Font::MONOSPACE,
            ..page.clone()
        },
        DiffMount {
            code_width: 101.0,
            ..page.clone()
        },
        DiffMount {
            horizontal: 1.0,
            ..page.clone()
        },
        DiffMount {
            viewport_height: 601.0,
            ..page.clone()
        },
        DiffMount {
            visible: VisibleRows {
                end: 41,
                ..page.visible
            },
            ..page.clone()
        },
        discussed,
    ] {
        assert_ne!(changed, page);
    }
}

struct ReactiveReview {
    basis: DiffBasis,
    revision: Cell<(u64, u64)>,
}

impl DiffReviewHost for ReactiveReview {
    type Action = ();

    fn waits_to_open(&self) -> bool {
        false
    }
    fn shown_part(&self, _: &Path, _: &DiffBasis) -> Option<DiffShownPart> {
        None
    }
    fn show_whole_action(&self, _: RepoPath, _: bool) {}
    fn select_file_action(&self, _: RepoPath) {}
    fn has_discussion_authority(&self) -> bool {
        true
    }
    fn read_only_comment_refusal(&self) -> &'static str {
        "Read-only"
    }
    fn is_current(&self, basis: &DiffBasis) -> bool {
        *basis == self.basis
    }
    fn has_annotation(&self, _: &str, _: Option<u32>, new: Option<u32>, _: bool) -> bool {
        new == Some(1)
    }
    fn has_leading_annotation(&self, _: &str, _: [usize; 2]) -> bool {
        false
    }
    fn leading_annotation<'a>(&'a self, _: &'a str, _: [usize; 2]) -> Element<'a, ()> {
        iced::widget::Space::new().into()
    }
    fn annotation<'a>(
        &'a self,
        _: &'a str,
        _: Option<u32>,
        _: Option<u32>,
        _: bool,
    ) -> Element<'a, ()> {
        iced::widget::Space::new().height(24.0).into()
    }
    fn line_comment_fence(&self) -> ReviewLineFence {
        ReviewLineFence {
            generation: 1,
            authority_revision: 1,
        }
    }
    fn discussions_within(
        &self,
        _: &str,
        _: std::ops::RangeInclusive<u32>,
        _: std::ops::RangeInclusive<u32>,
    ) -> usize {
        0
    }
    fn annotation_revision(&self) -> (u64, u64) {
        self.revision.get()
    }
}

#[test]
fn a_diff_with_visible_review_comments_keeps_its_page_until_cards_change() {
    let _pins = ReviewCardPins::set(100, 1);
    let card = CardId::new();
    let (before, after) = (lines(40, |_| false), lines(40, |_| true));
    let (runtime, _) = working_diff_runtime(card, &before, &after);
    let review = ReactiveReview {
        basis: runtime.diff_basis.clone(),
        revision: Cell::new((1, 1)),
    };
    scroll(&runtime.diff_scroll_seen, 0.0);
    let model = runtime.diff_model().expect("a text comparison");
    let mut element: Element<'_, DiffViewAction<()>> =
        diff_model_view_with_review(card, &runtime, model, "HEAD", "Index", Some(&review));
    let mut tree = Tree::new(element.as_widget());
    let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let mut builds = || {
        let before = DIFF_PAGES_BUILT.get();
        element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, SIZE),
        );
        DIFF_PAGES_BUILT.get() - before
    };

    assert_eq!(builds(), 1, "first layout builds the page");
    assert_eq!(builds(), 0, "repeated unchanged layout reuses the page");
    scroll(
        &runtime.diff_scroll_seen,
        0.1 * runtime.diff_typography().line_height,
    );
    assert_eq!(builds(), 0, "sub-line scroll reuses the page");

    review.revision.set((1, 2));
    assert_eq!(builds(), 1, "composer or thread change rebuilds the page");
    assert_eq!(builds(), 0, "reuses again once settled");

    TEST_FENCE_GENERATION.set(Some(2));
    assert_eq!(
        builds(),
        1,
        "newly highlighted code fence rebuilds the page"
    );
    assert_eq!(builds(), 0);

    TEST_CLOCK_MINUTE.set(Some(101));
    assert_eq!(builds(), 1, "minute tick rebuilds relative timestamps");
    assert_eq!(builds(), 0);
}
