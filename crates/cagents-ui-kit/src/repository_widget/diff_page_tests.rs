//! What a diff keeps of the rows it has mounted as it scrolls and unfolds.
use super::tests::{staged_text_diff, working_diff_runtime};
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
        let node = element.as_widget_mut().layout(
            &mut self.tree,
            &self.renderer,
            &layout::Limits::new(Size::ZERO, SIZE),
        );
        (node, SHAPED.get() - before)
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
    diff_model_view(card, runtime, model, "HEAD", "Index", None)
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
