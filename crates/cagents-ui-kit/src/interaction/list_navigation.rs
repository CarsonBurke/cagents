//! Reveal keyboard selection in a uniformly sized native result list, and
//! build only the rows of such a list that are in and near view.
use super::{Ends, ListStep};
use crate::design;
use cosmic::{
    Element,
    iced::{
        self,
        advanced::widget::{Id, Operation, operation},
    },
    widget,
};
use std::{cell::Cell, rc::Rc};

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum RowKey {
    SpaceBefore(usize),
    Row([u8; 32]),
}

/// A scrolled list of rows of one height, `gap` apart, held `padding` in from
/// its scrollable's edges (and off the scrollbar's rail).
///
/// One height lets the list find a row by its index, so it scrolls to a row
/// without measuring, and builds only the rows in and near view: a list of
/// thousands then costs no more to draw than a list of ten.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct UniformRows {
    pub height: f32,
    pub gap: f32,
    pub padding: f32,
    /// Whether the vertical scrollbar's rail lies inside the trailing
    /// `padding`, as on the list grid ([`design::list::scroll_padding`]),
    /// rather than being added to it. Inside, the rows span the same width
    /// as a field above the list that keeps the same gutter.
    pub rail_in_padding: bool,
}

impl UniformRows {
    /// From the top of one row to the top of the next.
    pub fn pitch(self) -> f32 {
        self.height + self.gap
    }

    /// How tall `rows` rows are, with the gaps between them.
    pub fn span(self, rows: usize) -> f32 {
        let rows = rows as f32;
        rows * self.pitch() - self.gap.min(rows * self.gap)
    }

    /// How tall the scrolled content is: the rows, and the padding around
    /// them.
    pub fn content(self, rows: usize) -> f32 {
        self.span(rows) + 2.0 * self.padding
    }

    /// Where row `index` starts in the scrolled content.
    pub fn top(self, index: usize) -> f32 {
        self.padding + index as f32 * self.pitch()
    }

    /// How many rows Page Up and Page Down go by in a view `view` tall: those
    /// that fit, less the one kept in view from the page before.
    pub fn page(self, view: f32) -> usize {
        let fit = ((view + self.gap) / self.pitch()) as usize;
        fit.saturating_sub(1).max(1)
    }

    /// The row `step` reaches from `current` among `count`, in a view `view`
    /// tall, where the keyboard stops on every row: see [`ListStep::target`].
    pub fn step(
        self,
        step: ListStep,
        current: Option<usize>,
        count: usize,
        view: f32,
        ends: Ends,
    ) -> Option<usize> {
        self.step_over(step, current, count, view, ends, |_| true)
    }

    /// As [`Self::step`], in a list where the keyboard stops only on the rows
    /// `stops` names, such as one with headings among them.
    pub fn step_over(
        self,
        step: ListStep,
        current: Option<usize>,
        count: usize,
        view: f32,
        ends: Ends,
        stops: impl Fn(usize) -> bool,
    ) -> Option<usize> {
        let page = self.page(view);
        step.target(current, count, ends, stops, |from, to| to - from <= page)
    }

    /// The rows worth building for a list of `count` scrolled to `scroll` in
    /// a view `view` tall: those in view, and a view's worth either side, so
    /// the rows a wheel turn or a page step brings in are there before the
    /// offset it reports.
    pub fn built(self, scroll: f32, view: f32, count: usize) -> std::ops::Range<usize> {
        // A list that shrank under a deep offset reports no new one once it
        // fits its view, so the offset is held to what the content allows.
        let scroll = scroll.min((self.content(count) - view).max(0.0));
        let top = scroll - self.padding - view;
        let bottom = scroll - self.padding + 2.0 * view;
        let first = (top / self.pitch()).floor().max(0.0) as usize;
        let end = ((bottom / self.pitch()).ceil().max(0.0) as usize).min(count);
        first.min(end)..end
    }

    /// The scrolled content of a list of `count` rows: the rows
    /// [`Self::built`] names, drawn by `row` from their index, and the room
    /// the others would take, so the list scrolls as far and every built row
    /// sits where it would.
    pub fn column<'a, Message: 'a>(
        self,
        scroll: f32,
        view: f32,
        count: usize,
        row: impl FnMut(usize) -> Element<'a, Message>,
    ) -> Element<'a, Message> {
        self.rows(scroll, view, count, row, true)
    }

    /// Like [`Self::column`], for a [`listbox`] whose rows are its options:
    /// the list box is what assistive technologies read the rows as a list
    /// of, so the column adds no list of its own, and each row says its
    /// place among them all with [`option_of`].
    ///
    /// [`listbox`]: crate::ui_controls::listbox::listbox
    /// [`option_of`]: crate::ui_controls::listbox::option_of
    pub fn options<'a, Message: 'a>(
        self,
        scroll: f32,
        view: f32,
        count: usize,
        row: impl FnMut(usize) -> Element<'a, Message>,
    ) -> Element<'a, Message> {
        self.rows(scroll, view, count, row, false)
    }

    /// Like [`Self::options`], building only rows in `built` and keying each
    /// row's widget state by a caller-supplied stable identity instead of its
    /// list index, so rows whose index shifts keep their widget state and
    /// retained subtrees intact.
    pub fn options_keyed<'a, Key, Message: 'a>(
        self,
        built: std::ops::Range<usize>,
        count: usize,
        mut row: impl FnMut(usize) -> (Key, Element<'a, Message>),
    ) -> Element<'a, Message>
    where
        Key: Copy + Eq + std::hash::Hash + 'static,
    {
        #[derive(Clone, Copy, PartialEq, Eq, Hash)]
        enum Slot<K> {
            Before,
            Row(K),
            After,
        }

        let built = built.start.min(count)..built.end.min(count);
        let room = |rows: usize| -> Element<'a, Message> {
            iced::widget::Space::new().height(self.span(rows)).into()
        };
        let mut rows = Vec::with_capacity(built.len() + 2);
        if built.start > 0 {
            rows.push((Slot::Before, room(built.start)));
        }
        rows.extend(built.clone().map(|index| {
            let (key, element) = row(index);
            (Slot::Row(key), element)
        }));
        if built.end < count {
            rows.push((Slot::After, room(count - built.end)));
        }
        super::keyed_list::vertical_observed(
            rows,
            self.gap,
            self.column_padding(),
            iced::Length::Fill,
            None,
            None,
        )
    }

    fn rows<'a, Message: 'a>(
        self,
        scroll: f32,
        view: f32,
        count: usize,
        mut row: impl FnMut(usize) -> Element<'a, Message>,
        list: bool,
    ) -> Element<'a, Message> {
        let built = self.built(scroll, view, count);
        let room = |rows: usize| -> Element<'a, Message> {
            iced::widget::Space::new().height(self.span(rows)).into()
        };
        // Each row by its index, and the room above and below by the two past
        // the last. By their place in the column instead, a row under the
        // pointer would hand its hover on to another as the window of built
        // rows moves, and the row that came under it never hear of one.
        let mut rows = Vec::with_capacity(built.len() + 2);
        if built.start > 0 {
            rows.push((count, room(built.start)));
        }
        rows.extend(built.clone().map(|index| (index, row(index))));
        if built.end < count {
            rows.push((count + 1, room(count - built.end)));
        }
        if !list {
            return super::keyed_list::vertical_observed(
                rows,
                self.gap,
                self.column_padding(),
                iced::Length::Fill,
                None,
                None,
            );
        }
        let (keys, rows): (Vec<_>, Vec<_>) = rows.into_iter().unzip();
        let positions = keys
            .into_iter()
            .map(|key| (key < count).then_some(key))
            .collect::<Vec<_>>();
        widget::column::with_children(rows)
            .spacing(self.gap)
            .padding(self.column_padding())
            .a11y_virtual_list(count, positions)
            .into()
    }

    /// Like [`Self::column`], with widget state kept by row identity as the
    /// window moves. A few extra indices can stay mounted for native focus
    /// traversal, with gaps wherever no widgets are needed.
    pub fn keyed_column<'a, Message: 'a>(
        self,
        built: std::ops::Range<usize>,
        count: usize,
        retained: impl IntoIterator<Item = usize>,
        mut row: impl FnMut(usize) -> ([u8; 32], Element<'a, Message>),
        on_focus: impl Fn(Option<usize>) + 'a,
    ) -> Element<'a, Message> {
        let mut indices: Vec<_> = built
            .chain(retained)
            .filter(|index| *index < count)
            .collect();
        indices.sort_unstable();
        indices.dedup();

        let mut children = Vec::with_capacity(indices.len() + 2);
        let mut sources = Vec::with_capacity(children.capacity());
        let mut next = 0;
        for index in indices.into_iter().chain([count]) {
            if next < index {
                children.push((
                    RowKey::SpaceBefore(index),
                    iced::widget::Space::new()
                        .height(self.span(index - next))
                        .into(),
                ));
                sources.push(None);
            }
            if index < count {
                let (key, element) = row(index);
                children.push((RowKey::Row(key), element));
                sources.push(Some((index, key)));
            }
            next = index + 1;
        }

        let accessible_rows: super::keyed_list::ListRows = sources.into();
        let focus_rows = Rc::clone(&accessible_rows);
        super::keyed_list::vertical_observed(
            children,
            self.gap,
            self.column_padding(),
            iced::Length::Fill,
            Some(Box::new(move |child| {
                on_focus(child.and_then(|index| focus_rows[index].map(|(position, _)| position)))
            })),
            Some((count, accessible_rows)),
        )
    }

    fn column_padding(self) -> iced::Padding {
        let padding = iced::Padding::new(self.padding);
        if self.rail_in_padding {
            padding
        } else {
            design::with_vertical_rail(padding)
        }
    }

    /// `scrollable`, the list of `count` of these rows, built for where
    /// `list` says, telling `on_scroll` where it is scrolled, and how tall
    /// its view is, only when it needs other rows built: its view changed
    /// height, or it scrolled within half a view of the edge of the rows
    /// built. Hand the report to [`ListScroll::reported`].
    ///
    /// A scrollable's own `on_scroll` reports every offset it passes
    /// through, each a message, an update and a view of the whole window,
    /// while [`Self::built`] builds a view's worth of rows either side of
    /// the view: half a view of travel each way needs nothing new. Where it
    /// is between reports, `list` still knows: see [`ListScroll::current`].
    pub fn report_scroll<'a, Message: 'a>(
        self,
        scrollable: impl Into<Element<'a, Message>>,
        list: &'a ListScroll,
        count: usize,
        on_scroll: impl Fn(f32, f32) -> Message + 'a,
    ) -> Element<'a, Message> {
        self.report_scroll_with(
            scrollable,
            list,
            move |now, known| self.rebuilds(now, known, count),
            on_scroll,
        )
    }

    /// Like [`Self::report_scroll`], with a caller-supplied rebuild predicate
    /// matching a custom row window (for example with [`Self::options_keyed`]).
    pub fn report_scroll_with<'a, Message: 'a>(
        self,
        scrollable: impl Into<Element<'a, Message>>,
        list: &'a ListScroll,
        should_report: impl Fn((f32, f32), (f32, f32)) -> bool + 'a,
        on_scroll: impl Fn(f32, f32) -> Message + 'a,
    ) -> Element<'a, Message> {
        report_scroll_when(scrollable, list.built, &list.seen, should_report, on_scroll)
    }

    /// Whether a list of `count` scrolled to `scroll` in a view `view` tall
    /// is to be built again, as last built for `known` in a view
    /// `known_view` tall: its view changed height, or it came within half a
    /// view of the edge of the rows built, so a fast turn of the wheel could
    /// show the room past them before the view caught up.
    fn rebuilds(
        self,
        (scroll, view): (f32, f32),
        (known, known_view): (f32, f32),
        count: usize,
    ) -> bool {
        if (view - known_view).abs() > 0.5 {
            return true;
        }
        let built = self.built(known, view, count);
        let scroll = scroll.min((self.content(count) - view).max(0.0));
        let top = scroll - self.padding - view / 2.0;
        let bottom = scroll - self.padding + 1.5 * view;
        let first = (top / self.pitch()).floor().max(0.0) as usize;
        let end = ((bottom / self.pitch()).ceil().max(0.0) as usize).min(count);
        first < built.start || end > built.end
    }

    /// The scroll offset that reveals row `index` from `current`, in a view
    /// `view` tall over `count` rows: see [`selection_offset`].
    pub fn reveal(self, index: usize, view: f32, count: usize, current: f32) -> f32 {
        selection_offset(
            self.top(index),
            self.height,
            view,
            self.content(count),
            current,
        )
    }
}

/// Where a list of [`UniformRows`] shown through
/// [`UniformRows::report_scroll`] is scrolled.
///
/// It keeps two things. What the list's rows are built for, its
/// [`offset`](Self::offset) and [`view`](Self::view), changes only with a
/// report, which comes only when other rows are needed. Where the list is
/// as last drawn, its [`current`](Self::current) offset, follows every
/// frame without a message, so a step that scrolls from where the wheel
/// left the list, or a view that puts the list back where it was, starts
/// from there rather than from up to half a view away.
#[derive(Clone, Debug, Default)]
pub struct ListScroll {
    built: (f32, f32),
    seen: Cell<Option<f32>>,
}

impl ListScroll {
    /// The offset the rows are built for.
    pub fn offset(&self) -> f32 {
        self.built.0
    }

    /// How tall the view was last reported, or zero before it was.
    pub fn view(&self) -> f32 {
        self.built.1
    }

    /// How tall the view is, taken to be `first` before it was reported.
    pub fn view_or(&self, first: f32) -> f32 {
        if self.view() > 0.0 {
            self.view()
        } else {
            first
        }
    }

    /// Where the list is scrolled, as last drawn.
    pub fn current(&self) -> f32 {
        self.seen.get().unwrap_or(self.built.0)
    }

    /// The list reported it is at `offset` in a view `view` tall, and needs
    /// its rows built for that.
    pub fn reported(&mut self, offset: f32, view: f32) {
        self.built = (offset, view);
        // The list has drawn since it reported, and set where it is then,
        // which may be further on than the report.
        if self.seen.get().is_none() {
            self.seen.set(Some(offset));
        }
    }

    /// The application scrolls the list to `offset` itself, as to reveal a
    /// selection, building its rows there.
    pub fn scroll_to(&mut self, offset: f32) {
        self.built.0 = offset;
        self.seen.set(Some(offset));
    }

    /// The list shows its top, as a list opened afresh does.
    pub fn reset(&mut self) {
        self.scroll_to(0.0);
    }
}

/// A shared cell that records a scrollable's live vertical offset without
/// publishing a message.
pub trait ScrollYCell {
    fn set_scroll_y(&self, offset: f32);
    /// How tall the scrollable's view is, for a cell that keeps it.
    fn set_view(&self, _height: f32) {}
}

/// The offset, and how tall the view is.
impl ScrollYCell for Cell<(f32, f32)> {
    fn set_scroll_y(&self, offset: f32) {
        self.set((offset, self.get().1));
    }
    fn set_view(&self, height: f32) {
        self.set((self.get().0, height));
    }
}

impl ScrollYCell for Cell<f32> {
    fn set_scroll_y(&self, offset: f32) {
        self.set(offset);
    }
}

impl ScrollYCell for Cell<Option<f32>> {
    fn set_scroll_y(&self, offset: f32) {
        self.set(Some(offset));
    }
}

/// Tracks the outermost scrollable inside `scrollable`, writing its live
/// vertical offset into `seen` whenever it mounts afresh or moves, without
/// publishing any messages.
///
/// Only a copy that is newly mounted or whose own offset changed writes
/// `seen`, so an older undrawn copy sharing the same cell never clobbers the
/// live offset of the shown copy.
pub fn track_scroll_y<'a, Message: 'a>(
    scrollable: impl Into<Element<'a, Message>>,
    seen: &'a (impl ScrollYCell + 'a),
) -> Element<'a, Message> {
    Element::new(TrackScroll {
        content: scrollable.into(),
        seen,
        user_scrolled: None,
        track_initial: true,
    })
}

/// Like [`track_scroll_y`], but records into `seen` only when the scrollable's
/// vertical offset actually moves after mount (never overwriting `seen` with
/// the initial `0.0` on a fresh mount before an asynchronous `scroll_to`
/// restore runs).
pub fn track_scroll_y_changes<'a, Message: 'a>(
    scrollable: impl Into<Element<'a, Message>>,
    seen: &'a (impl ScrollYCell + 'a),
) -> Element<'a, Message> {
    Element::new(TrackScroll {
        content: scrollable.into(),
        seen,
        user_scrolled: None,
        track_initial: false,
    })
}

/// Like [`track_scroll_y_changes`], and also sets `user_scrolled` to `true`
/// when the person changes the scroll offset, as opposed to a programmatic
/// `scroll_to` operation. The content scrolls on a redraw only because they
/// drag a selection past its edge. Around
/// [`keep_in_place`](crate::ui_controls::keep_in_place), which scrolls by
/// itself on a redraw, it would take that for the person's.
pub fn track_scroll_y_changes_with_drag_scroll<'a, Message: 'a>(
    scrollable: impl Into<Element<'a, Message>>,
    seen: &'a (impl ScrollYCell + 'a),
    user_scrolled: &'a Cell<bool>,
) -> Element<'a, Message> {
    Element::new(TrackScroll {
        content: scrollable.into(),
        seen,
        user_scrolled: Some(user_scrolled),
        track_initial: false,
    })
}

/// Wraps a column widget so each layout records every direct child's
/// `(top_offset + y, height)` into `bounds` without publishing a message.
pub fn track_child_y_bounds<'a, Message: 'a>(
    column: impl Into<Element<'a, Message>>,
    top_offset: f32,
    bounds: &'a std::cell::RefCell<Vec<(f32, f32)>>,
) -> Element<'a, Message> {
    Element::new(TrackChildYBounds {
        content: column.into(),
        top_offset,
        bounds,
    })
}

/// Wraps `scrollable` so it updates `seen` on every offset change without
/// publishing a message, and publishes `on_scroll(offset, height)` only when
/// `should_report((offset, height), built)` returns `true`.
///
/// Like a scrollable's own `on_scroll`, the initial report waits for
/// `RedrawRequested` and later checks run only when the offset or viewport
/// height changes. An older undrawn copy sharing `seen` never overwrites a
/// live offset written by the copy that moved.
pub fn report_scroll_when<'a, Message: 'a>(
    scrollable: impl Into<Element<'a, Message>>,
    built: (f32, f32),
    seen: &'a Cell<Option<f32>>,
    should_report: impl Fn((f32, f32), (f32, f32)) -> bool + 'a,
    on_scroll: impl Fn(f32, f32) -> Message + 'a,
) -> Element<'a, Message> {
    Element::new(ScrollReport {
        content: scrollable.into(),
        scroll: built.0,
        view: built.1,
        seen,
        should_report: Box::new(should_report),
        on_scroll: Box::new(on_scroll),
    })
}

/// Keeps a selected row visible without moving rows already in view. The
/// mounted scrollable supplies its actual viewport, content and current offset.
pub fn reveal_list_selection<Message: Send + 'static>(
    id: Id,
    selected: usize,
    row_height: f32,
    spacing: f32,
) -> iced::Task<Message> {
    iced::advanced::widget::operate(RevealSelection {
        id,
        selected,
        row_height,
        spacing,
    })
}

struct RevealSelection {
    id: Id,
    selected: usize,
    row_height: f32,
    spacing: f32,
}
impl<Message> Operation<Message> for RevealSelection {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation<Message>)) {
        visit(self);
    }
    fn scrollable(
        &mut self,
        id: Option<&Id>,
        bounds: iced::Rectangle,
        content: iced::Rectangle,
        translation: iced::Vector,
        state: &mut dyn operation::Scrollable,
    ) {
        if id != Some(&self.id) {
            return;
        }
        let top = self.selected as f32 * (self.row_height + self.spacing);
        state.scroll_to(operation::scrollable::AbsoluteOffset {
            x: None,
            y: Some(selection_offset(
                top,
                self.row_height,
                bounds.height,
                content.height,
                translation.y,
            )),
        });
    }
}

/// The scroll offset that brings the row spanning `top..top + height` into
/// view, leaving rows already in view where they are.
///
/// A row is revealed a fade's depth clear of the edge, not flush against
/// it: while more rows lie beyond, that edge carries the overflow fade, and
/// the row the reader just moved to must not be the one dissolving into it.
/// At either end of the list there is nothing beyond and no fade, so the
/// clamp lets the row sit flush. A viewport too short for the margin on both
/// sides shares what room it has, so a reveal never oscillates.
pub fn selection_offset(top: f32, height: f32, viewport: f32, content: f32, current: f32) -> f32 {
    let margin = super::OVERFLOW_FADE.min(((viewport - height) / 2.0).max(0.0));
    let bottom = top + height;
    let target = if top - margin < current {
        top - margin
    } else if bottom + margin > current + viewport {
        bottom + margin - viewport
    } else {
        current
    };
    target.clamp(0.0, (content - viewport).max(0.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROWS: UniformRows = UniformRows {
        height: 52.0,
        gap: 4.0,
        padding: 8.0,
        rail_in_padding: false,
    };

    #[test]
    fn virtual_lists_expose_the_full_set_and_preserve_the_row_controls() {
        use cosmic::iced::{
            Size,
            advanced::{Layout, layout, widget::Tree},
            mouse,
        };
        use iced_accessibility::accesskit::{Action, NodeId, Role};

        let count = 20_000;
        let offset = ROWS.top(10_000);
        let height = 8.0 * ROWS.pitch();
        let built = ROWS.built(offset, height, count);
        for keyed in [false, true] {
            let row = |index: usize| -> Element<'_, usize> {
                widget::button::text(format!("File {index}"))
                    .on_press(index)
                    .into()
            };
            let (mut element, positions) = if keyed {
                let retained = [0, 50, count - 1];
                (
                    ROWS.keyed_column(
                        built.clone(),
                        count,
                        retained,
                        |index| {
                            let mut key = [0; 32];
                            key[..8].copy_from_slice(&(index as u64).to_le_bytes());
                            (key, row(index))
                        },
                        |_| {},
                    ),
                    [0, 50]
                        .into_iter()
                        .chain(built.clone())
                        .chain([count - 1])
                        .collect::<Vec<_>>(),
                )
            } else {
                (
                    ROWS.column(offset, height, count, row),
                    built.clone().collect::<Vec<_>>(),
                )
            };
            let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
            let mut tree = Tree::new(element.as_widget());
            let layout = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(300.0, f32::INFINITY)),
            );
            let layout = Layout::new(&layout).with_virtual_offset(iced::Vector::new(0.0, offset));
            let accessible = || {
                element
                    .as_widget()
                    .a11y_nodes(layout, &tree, mouse::Cursor::Unavailable)
            };
            let first = accessible();
            let [list] = first.root().as_slice() else {
                panic!("a virtual column exposes one accessible list");
            };
            assert_eq!(list.node().role(), Role::List);
            assert_eq!(list.node().size_of_set(), Some(count));
            assert_eq!(list.node().children().len(), positions.len());
            let node = |id: NodeId| {
                first
                    .children()
                    .iter()
                    .find(|node| NodeId::from(node.id().clone()) == id)
                    .unwrap()
                    .node()
            };
            for (&item, position) in list.node().children().iter().zip(positions) {
                let item = node(item);
                assert_eq!(item.role(), Role::ListItem);
                assert_eq!(item.position_in_set(), Some(position));
                assert_eq!(item.size_of_set(), Some(count));
                let [button] = item.children() else {
                    panic!("expected the row button");
                };
                let button = node(*button);
                assert_eq!(button.role(), Role::Button);
                assert!(button.supports_action(Action::Click));
                assert_eq!(item.bounds(), button.bounds());
            }
            let next = accessible();
            assert_eq!(next.root(), first.root());
            assert_eq!(next.children(), first.children());
        }
    }

    #[test]
    fn keyed_list_items_keep_their_accessible_ids_when_reload_shifts_rows() {
        use cosmic::iced::{
            Size,
            advanced::{Layout, layout, widget::Tree},
            mouse,
        };
        use iced_accessibility::accesskit::{NodeId, Role};

        let column = |files: &[(u8, &'static str)], built| {
            ROWS.keyed_column(
                built,
                files.len(),
                [],
                |index| {
                    let (key, name) = files[index];
                    (
                        [key; 32],
                        widget::button::text(name).name(name).on_press(name).into(),
                    )
                },
                |_| {},
            )
        };
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let snapshot = |element: &mut Element<'_, &'static str>, tree: &mut Tree| {
            let node = element.as_widget_mut().layout(
                tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(300.0, f32::INFINITY)),
            );
            element
                .as_widget()
                .a11y_nodes(Layout::new(&node), tree, mouse::Cursor::Unavailable)
        };
        let rows = |snapshot: iced_accessibility::A11yTree| {
            let node = |id| {
                snapshot
                    .children()
                    .iter()
                    .find(|node| NodeId::from(node.id().clone()) == id)
                    .unwrap()
                    .node()
            };
            snapshot.root()[0]
                .node()
                .children()
                .iter()
                .map(|&id| {
                    let item = node(id);
                    assert_eq!(item.role(), Role::ListItem);
                    let [button] = item.children() else {
                        panic!("expected the row button");
                    };
                    (
                        node(*button).label().unwrap().to_owned(),
                        (id, *button, item.position_in_set().unwrap()),
                    )
                })
                .collect::<std::collections::HashMap<_, _>>()
        };

        let files = [(1, "a"), (2, "b"), (3, "c"), (3, "d"), (4, "e")];
        let mut before = column(&files, 1..4);
        let mut tree = Tree::new(before.as_widget());
        let before = rows(snapshot(&mut before, &mut tree));
        assert_ne!(before["c"].0, before["d"].0, "equal keys need distinct IDs");

        let mut reloaded = files.to_vec();
        reloaded.insert(1, (5, "aa"));
        let mut after = column(&reloaded, 1..5);
        tree.diff(after.as_widget_mut());
        let after = rows(snapshot(&mut after, &mut tree));

        for (name, position) in [("b", 1), ("c", 2), ("d", 3)] {
            let (item, button, old_position) = before[name];
            assert_eq!(old_position, position);
            assert_eq!(
                after[name],
                (item, button, position + 1),
                "the accessible button and ListItem must move together for {name}"
            );
        }
        assert!(
            before.values().all(|(id, _, _)| *id != after["aa"].0),
            "the inserted row needs its own accessible identity"
        );
    }

    #[test]
    fn only_the_rows_in_and_near_view_are_built_and_the_rest_keep_their_room() {
        let view = 10.0 * ROWS.pitch();
        assert_eq!(ROWS.built(0.0, view, 200), 0..20);
        assert_eq!(ROWS.built(0.0, view, 6), 0..6);
        let built = ROWS.built(50.0 * ROWS.pitch(), view, 200);
        assert!(built.start <= 40 && built.end >= 60, "{built:?}");
        assert!(built.len() <= 32, "{built:?}");
        assert_eq!(ROWS.built(190.0 * ROWS.pitch(), view, 200).end, 200);
        // A list that shrank to fit its view under a deep offset, which the
        // scrollable no longer reports past, still builds every row.
        assert_eq!(ROWS.built(150.0 * ROWS.pitch(), view, 6), 0..6);
        // Spacers either side, a gap apart, sum to the whole list.
        let spaced = ROWS.span(built.start)
            + ROWS.gap
            + ROWS.span(built.len())
            + ROWS.gap
            + ROWS.span(200 - built.end);
        assert_eq!(spaced, ROWS.span(200));
        assert_eq!(ROWS.span(0), 0.0);
        assert_eq!(ROWS.content(1), 52.0 + 16.0);
    }

    #[test]
    fn a_page_is_a_view_of_rows_less_one() {
        // Four rows of 52 and the three gaps between them are 220 tall.
        assert_eq!(ROWS.page(220.0), 3);
        assert_eq!(ROWS.page(219.0), 2);
        assert_eq!(ROWS.page(10.0), 1);
        let step = |step, from| ROWS.step(step, Some(from), 20, 220.0, Ends::Wrap);
        assert_eq!(step(ListStep::PageDown, 5), Some(8));
        assert_eq!(step(ListStep::PageUp, 5), Some(2));
        assert_eq!(step(ListStep::PageDown, 19), Some(19));
        assert_eq!(step(ListStep::Next, 19), Some(0));
    }

    /// As a scroll builds other rows, each keeps its own state: the row that
    /// came under the pointer hears it enter once the pointer moves, rather
    /// than having the hover of the row that was there.
    #[test]
    fn the_row_scrolled_under_the_pointer_hears_it_enter() {
        use cosmic::iced::{
            Event, Point, Rectangle, Size,
            advanced::{Layout, Shell, clipboard, layout, widget::Tree},
            mouse,
        };
        let view = 8.0 * ROWS.pitch();
        let count = 1_000;
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let list = |scroll| {
            ROWS.options(scroll, view, count, |index| {
                widget::mouse_area(
                    iced::widget::Space::new()
                        .width(iced::Length::Fill)
                        .height(ROWS.height),
                )
                .on_enter(index)
                .into()
            })
        };
        let mut tree = Tree::new(list(0.0).as_widget());
        // The pointer stays where it is in the view, but for a pixel, as the
        // list moves beneath it: `row` is the one there.
        let mut point = |scroll: f32, row: usize, by: f32| {
            let mut element = list(scroll);
            tree.diff(element.as_widget_mut());
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(300.0, f32::INFINITY)),
            );
            let position = Point::new(100.0 + by, ROWS.top(row) + 20.0);
            let mut entered: Vec<usize> = Vec::new();
            element.as_widget_mut().update(
                &mut tree,
                &Event::Mouse(mouse::Event::CursorMoved { position }),
                Layout::new(&node),
                mouse::Cursor::Available(position),
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut entered),
                &Rectangle::with_size(node.size()),
            );
            // A mouse area says twice that the pointer came in.
            entered.dedup();
            entered
        };
        assert_eq!(point(ROWS.top(100), 104, 0.0), [104]);
        assert_eq!(point(ROWS.top(103), 107, 1.0), [107]);
        assert!(point(ROWS.top(103), 107, 2.0).is_empty(), "it is there");
    }

    #[test]
    fn a_row_is_revealed_by_its_index() {
        // Row 9 starts at 8 + 9 * 56 = 512 and is revealed clear of the
        // fade below a 300 px view.
        let offset = ROWS.reveal(9, 300.0, 200, 0.0);
        assert_eq!(offset, 512.0 + 52.0 + super::super::OVERFLOW_FADE - 300.0);
        assert_eq!(ROWS.reveal(9, 300.0, 200, offset), offset);
        assert_eq!(ROWS.reveal(0, 300.0, 200, offset), 0.0);
    }
    #[test]
    fn a_short_viewport_shares_the_margin_and_settles() {
        // 40 px of room around a 30 px row: 5 px a side, and a second reveal
        // of the same row stays put.
        let first = selection_offset(200.0, 30.0, 40.0, 1000.0, 0.0);
        assert_eq!(first, 195.0);
        assert_eq!(selection_offset(200.0, 30.0, 40.0, 1000.0, first), first);
    }

    #[test]
    fn reveal_preserves_visible_rows_and_uses_actual_viewport() {
        // Rows 84..124 and 66..106 are clear of both fades already.
        assert_eq!(selection_offset(84.0, 40.0, 160.0, 1000.0, 0.0), 0.0);
        assert_eq!(selection_offset(66.0, 40.0, 160.0, 1000.0, 42.0), 42.0);
        // Below the viewport: it ends a fade's depth above the bottom edge.
        assert_eq!(selection_offset(168.0, 40.0, 160.0, 1000.0, 0.0), 72.0);
        // Above it: it starts a fade's depth below the top edge.
        assert_eq!(selection_offset(300.0, 40.0, 160.0, 1000.0, 400.0), 276.0);
        // The first row and the last sit flush: no fade lies beyond them.
        assert_eq!(selection_offset(0.0, 40.0, 160.0, 1000.0, 200.0), 0.0);
        assert_eq!(selection_offset(960.0, 40.0, 160.0, 1000.0, 0.0), 840.0);
        assert_eq!(selection_offset(84.0, 40.0, 160.0, 100.0, 200.0), 0.0);
    }

    /// A list scrolled through tells its view where it is only as it needs
    /// other rows built, half a view of travel at a time, not at every
    /// offset the wheel passes through; and its view changing height says
    /// so at once.
    #[test]
    fn a_scrolled_list_reports_only_when_it_needs_other_rows() {
        let view = 8.0 * ROWS.pitch();
        let count = 1_000;
        assert!(!ROWS.rebuilds((0.0, view), (0.0, view), count));
        assert!(!ROWS.rebuilds((view / 2.0 - 1.0, view), (0.0, view), count));
        assert!(ROWS.rebuilds((view / 2.0 + ROWS.pitch(), view), (0.0, view), count));
        assert!(ROWS.rebuilds((0.0, view - 40.0), (0.0, view), count));
        // Back up toward the top from deep in the list, likewise.
        let deep = 400.0 * ROWS.pitch();
        assert!(!ROWS.rebuilds((deep - view / 2.0 + 1.0, view), (deep, view), count));
        assert!(ROWS.rebuilds((deep - view, view), (deep, view), count));
        // At the end, past which it can't scroll, nothing more is needed.
        let end = ROWS.content(count) - view;
        assert!(!ROWS.rebuilds((end + 500.0, view), (end, view), count));

        // Driven by the wheel, pixel by pixel, as a touchpad scrolls.
        use cosmic::iced::{
            Event, Point, Rectangle, Size,
            advanced::{Layout, Shell, clipboard, layout, widget::Tree},
            mouse,
        };
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let bounds = Rectangle::new(Point::ORIGIN, Size::new(300.0, view));
        let mut state = ListScroll::default();
        let mut reports = 0;
        fn list(list: &ListScroll, view: f32, count: usize) -> Element<'_, (f32, f32)> {
            ROWS.report_scroll(
                widget::scrollable(ROWS.column(list.offset(), view, count, |index| {
                    widget::container(widget::text(format!("Row {index}")))
                        .height(ROWS.height)
                        .into()
                }))
                .width(iced::Length::Fill)
                .height(view),
                list,
                count,
                |offset, view| (offset, view),
            )
        }
        // Each frame builds the list from what the application holds, and
        // sends it `event`.
        let mut tree = Tree::new(list(&state, view, count).as_widget());
        let mut frame = |state: &ListScroll, event: &Event| {
            let mut element = list(state, view, count);
            tree.diff(element.as_widget_mut());
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, bounds.size()),
            );
            let mut published = Vec::new();
            element.as_widget_mut().update(
                &mut tree,
                event,
                Layout::new(&node),
                mouse::Cursor::Available(bounds.center()),
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut published),
                &bounds,
            );
            published
        };
        // First drawn, it tells its view how tall it is, once.
        let redraw = Event::Window(cosmic::iced::window::Event::RedrawRequested(
            cosmic::iced::time::Instant::now(),
        ));
        for expected in [1, 0] {
            let published = frame(&state, &redraw);
            assert_eq!(published.len(), expected, "{published:?}");
            for (offset, height) in published {
                assert_eq!((offset, height), (0.0, view));
                state.reported(offset, height);
            }
        }
        let wheel = Event::Mouse(mouse::Event::WheelScrolled {
            delta: mouse::ScrollDelta::Pixels { x: 0.0, y: -1.0 },
        });
        for step in 1..=(20.0 * view) as usize {
            for (offset, height) in frame(&state, &wheel) {
                reports += 1;
                state.reported(offset, height);
            }
            // Between reports the application still knows where it is.
            assert_eq!(state.current(), step as f32);
        }
        let scroll = state.offset();
        assert!(scroll > 19.0 * view, "it scrolled: {scroll}");
        // One each half view at most.
        assert!(reports <= 40, "{reports} reports over 20 views");
        assert!(reports >= 20, "{reports} reports kept the rows built");
    }

    /// A list shown twice over one [`ListScroll`], as a dialog drawn on a
    /// surface of its own is while the window keeps an undrawn copy of it,
    /// knows where the copy the wheel moved is: the other, still seeing the
    /// window's redraws, doesn't put back where it stayed.
    #[test]
    fn a_kept_copy_of_a_list_leaves_where_the_shown_one_is() {
        use cosmic::iced::{
            Event, Point, Rectangle, Size,
            advanced::{Layout, Shell, clipboard, layout, widget::Tree},
            mouse,
        };
        let view = 8.0 * ROWS.pitch();
        let count = 1_000;
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let bounds = Rectangle::new(Point::ORIGIN, Size::new(300.0, view));
        fn list(list: &ListScroll, view: f32, count: usize) -> Element<'_, (f32, f32)> {
            ROWS.report_scroll(
                widget::scrollable(ROWS.column(list.offset(), view, count, |index| {
                    widget::container(widget::text(format!("Row {index}")))
                        .height(ROWS.height)
                        .into()
                }))
                .width(iced::Length::Fill)
                .height(view),
                list,
                count,
                |offset, view| (offset, view),
            )
        }
        let mut state = ListScroll::default();
        let mut shown = Tree::new(list(&state, view, count).as_widget());
        let mut kept = Tree::new(list(&state, view, count).as_widget());
        let frame = |state: &ListScroll, tree: &mut Tree, event: &Event| {
            let mut element = list(state, view, count);
            tree.diff(element.as_widget_mut());
            let node = element.as_widget_mut().layout(
                tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, bounds.size()),
            );
            let mut published = Vec::new();
            element.as_widget_mut().update(
                tree,
                event,
                Layout::new(&node),
                mouse::Cursor::Available(bounds.center()),
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut published),
                &bounds,
            );
            published
        };
        let redraw = Event::Window(cosmic::iced::window::Event::RedrawRequested(
            cosmic::iced::time::Instant::now(),
        ));
        for tree in [&mut shown, &mut kept] {
            for (offset, height) in frame(&state, tree, &redraw) {
                state.reported(offset, height);
            }
        }
        let wheel = Event::Mouse(mouse::Event::WheelScrolled {
            delta: mouse::ScrollDelta::Pixels { x: 0.0, y: -1.0 },
        });
        for _ in 0..10 {
            for (offset, height) in frame(&state, &mut shown, &wheel) {
                state.reported(offset, height);
            }
        }
        assert_eq!(state.current(), 10.0);
        // The window redraws, as a terminal's output beside it asks.
        let _ = frame(&state, &mut kept, &redraw);
        assert_eq!(state.current(), 10.0, "the kept copy put back its own");
        // A list mounted afresh, as the window's copy is once the surface
        // closes, says where it is, though it hasn't moved.
        state.scroll_to(200.0);
        let mut fresh = Tree::new(list(&state, view, count).as_widget());
        let _ = frame(&state, &mut fresh, &redraw);
        assert_eq!(state.current(), 0.0, "a fresh list kept an older place");
    }

    #[test]
    fn track_scroll_y_records_offset_without_messages_and_ignores_kept_copy() {
        use cosmic::iced::{
            Event, Point, Rectangle, Size,
            advanced::{Layout, Shell, clipboard, layout, widget::Tree},
            mouse,
        };
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let bounds = Rectangle::new(Point::ORIGIN, Size::new(240.0, 120.0));
        fn make(seen: &Cell<Option<f32>>) -> Element<'_, ()> {
            track_scroll_y(
                widget::scrollable(widget::Space::new().width(240.0).height(1200.0))
                    .width(iced::Length::Fill)
                    .height(120.0),
                seen,
            )
        }
        let seen = Cell::new(None);
        let mut shown = Tree::new(make(&seen).as_widget());
        let mut kept = Tree::new(make(&seen).as_widget());
        let frame = |tree: &mut Tree, event: &Event| {
            let mut element = make(&seen);
            tree.diff(element.as_widget_mut());
            let node = element.as_widget_mut().layout(
                tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, bounds.size()),
            );
            let mut published = Vec::new();
            element.as_widget_mut().update(
                tree,
                event,
                Layout::new(&node),
                mouse::Cursor::Available(bounds.center()),
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut published),
                &bounds,
            );
            published
        };
        let redraw = Event::Window(cosmic::iced::window::Event::RedrawRequested(
            cosmic::iced::time::Instant::now(),
        ));
        assert!(frame(&mut shown, &redraw).is_empty());
        assert!(frame(&mut kept, &redraw).is_empty());
        assert_eq!(seen.get(), Some(0.0));

        let wheel = Event::Mouse(mouse::Event::WheelScrolled {
            delta: mouse::ScrollDelta::Pixels { x: 0.0, y: -12.0 },
        });
        for step in 1..=10 {
            assert!(
                frame(&mut shown, &wheel).is_empty(),
                "track_scroll_y must never emit messages"
            );
            assert_eq!(seen.get(), Some(step as f32 * 12.0));
        }

        // An older undrawn copy seeing the window's redraw must not clobber
        // the shown copy's live offset (#8003).
        assert!(frame(&mut kept, &redraw).is_empty());
        assert_eq!(seen.get(), Some(120.0));

        // A newly mounted copy reports its own starting offset.
        let mut fresh = Tree::new(make(&seen).as_widget());
        assert!(frame(&mut fresh, &redraw).is_empty());
        assert_eq!(seen.get(), Some(0.0));

        // Also verify Cell<f32> works identically.
        let plain = Cell::new(0.0f32);
        let mut element: Element<'_, ()> = track_scroll_y(
            widget::scrollable(widget::Space::new().width(240.0).height(1200.0))
                .width(iced::Length::Fill)
                .height(120.0),
            &plain,
        );
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, bounds.size()),
        );
        let mut published = Vec::new();
        element.as_widget_mut().update(
            &mut tree,
            &wheel,
            Layout::new(&node),
            mouse::Cursor::Available(bounds.center()),
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut published),
            &bounds,
        );
        assert!(published.is_empty());
        assert_eq!(plain.get(), 12.0);
    }

    #[test]
    fn track_scroll_y_changes_keeps_initial_none_until_scroll_moves() {
        use cosmic::iced::{
            Event, Point, Rectangle, Size,
            advanced::{Layout, Shell, clipboard, layout, widget::Tree},
            mouse,
        };
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let bounds = Rectangle::new(Point::ORIGIN, Size::new(240.0, 120.0));
        fn make(seen: &Cell<Option<f32>>) -> Element<'_, ()> {
            track_scroll_y_changes(
                widget::scrollable(widget::Space::new().width(240.0).height(1200.0))
                    .width(iced::Length::Fill)
                    .height(120.0),
                seen,
            )
        }
        let seen = Cell::new(None);
        let mut shown = Tree::new(make(&seen).as_widget());
        let mut kept = Tree::new(make(&seen).as_widget());
        let frame = |tree: &mut Tree, event: &Event| {
            let mut element = make(&seen);
            tree.diff(element.as_widget_mut());
            let node = element.as_widget_mut().layout(
                tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, bounds.size()),
            );
            let mut published = Vec::new();
            element.as_widget_mut().update(
                tree,
                event,
                Layout::new(&node),
                mouse::Cursor::Available(bounds.center()),
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut published),
                &bounds,
            );
            assert!(published.is_empty());
        };
        let redraw = Event::Window(cosmic::iced::window::Event::RedrawRequested(
            cosmic::iced::time::Instant::now(),
        ));
        // Initial mount redraw at 0.0 must not clobber `seen` before an async restore runs.
        frame(&mut shown, &redraw);
        frame(&mut kept, &redraw);
        assert_eq!(seen.get(), None);

        // Moving via wheel records the new offset; scrolling back to 0.0 records Some(0.0).
        let wheel_down = Event::Mouse(mouse::Event::WheelScrolled {
            delta: mouse::ScrollDelta::Pixels { x: 0.0, y: -24.0 },
        });
        let wheel_up = Event::Mouse(mouse::Event::WheelScrolled {
            delta: mouse::ScrollDelta::Pixels { x: 0.0, y: 24.0 },
        });
        frame(&mut shown, &wheel_down);
        assert_eq!(seen.get(), Some(24.0));
        frame(&mut kept, &redraw);
        assert_eq!(seen.get(), Some(24.0));
        frame(&mut shown, &wheel_up);
        assert_eq!(seen.get(), Some(0.0));

        // Even if the very first event on a fresh tree is a wheel scroll (no prior redraw),
        // the offset movement is still captured immediately.
        seen.set(None);
        let mut immediate = Tree::new(make(&seen).as_widget());
        frame(&mut immediate, &wheel_down);
        assert_eq!(seen.get(), Some(24.0));
    }
}

/// See [`report_scroll_when`] and [`UniformRows::report_scroll`].
struct ScrollReport<'a, Message> {
    content: Element<'a, Message>,
    scroll: f32,
    view: f32,
    /// Where the list is, as last drawn: see [`ListScroll::current`].
    seen: &'a Cell<Option<f32>>,
    should_report: Box<dyn Fn((f32, f32), (f32, f32)) -> bool + 'a>,
    on_scroll: Box<dyn Fn(f32, f32) -> Message + 'a>,
}

/// Where the first scrollable it meets is scrolled, and how tall its view.
#[derive(Default)]
struct FirstScrollable(Option<(f32, f32)>);

impl Operation for FirstScrollable {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
        if self.0.is_none() {
            visit(self);
        }
    }
    fn scrollable(
        &mut self,
        _id: Option<&Id>,
        bounds: iced::Rectangle,
        _content: iced::Rectangle,
        translation: iced::Vector,
        _state: &mut dyn operation::Scrollable,
    ) {
        self.0.get_or_insert((translation.y, bounds.height));
    }
}

/// Where the scrollable was last seen scrolled, and how tall its view: as
/// with a scrollable's own `on_scroll`, a list says where it is as it is
/// first drawn, and after that only as that changes.
struct Seen {
    /// Where it was and how tall its view as it last said so, or as first
    /// drawn.
    reported: Option<(f32, f32)>,
    /// Where it was at its last event, whether drawn or not.
    last_offset: Option<f32>,
}

impl<Message> iced::advanced::Widget<Message, cosmic::Theme, cosmic::Renderer>
    for ScrollReport<'_, Message>
{
    fn tag(&self) -> iced::advanced::widget::tree::Tag {
        iced::advanced::widget::tree::Tag::of::<Seen>()
    }
    fn state(&self) -> iced::advanced::widget::tree::State {
        iced::advanced::widget::tree::State::new(Seen {
            reported: None,
            last_offset: None,
        })
    }
    fn children(&self) -> Vec<iced::advanced::widget::Tree> {
        vec![iced::advanced::widget::Tree::new(&self.content)]
    }
    fn diff(&mut self, tree: &mut iced::advanced::widget::Tree) {
        tree.diff_children(std::slice::from_mut(&mut self.content));
    }
    fn size(&self) -> iced::Size<iced::Length> {
        self.content.as_widget().size()
    }
    fn size_hint(&self) -> iced::Size<iced::Length> {
        self.content.as_widget().size_hint()
    }
    fn layout(
        &mut self,
        tree: &mut iced::advanced::widget::Tree,
        renderer: &cosmic::Renderer,
        limits: &iced::advanced::layout::Limits,
    ) -> iced::advanced::layout::Node {
        self.content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits)
    }
    fn operate(
        &mut self,
        tree: &mut iced::advanced::widget::Tree,
        layout: iced::advanced::Layout<'_>,
        renderer: &cosmic::Renderer,
        operation: &mut dyn Operation,
    ) {
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
    }
    fn update(
        &mut self,
        tree: &mut iced::advanced::widget::Tree,
        event: &iced::Event,
        layout: iced::advanced::Layout<'_>,
        cursor: iced::mouse::Cursor,
        renderer: &cosmic::Renderer,
        clipboard: &mut dyn iced::advanced::Clipboard,
        shell: &mut iced::advanced::Shell<'_, Message>,
        viewport: &iced::Rectangle,
    ) {
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
        // The offset moves in the scrollable's own update, or by an
        // operation such as revealing the selection, which the next event
        // after it finds.
        let mut found = FirstScrollable::default();
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, &mut found);
        let Some(now) = found.0 else {
            return;
        };
        // Wherever it is mounted or moves to, the application knows without
        // a message. Only that says so: a copy of the list kept undrawn
        // while another is shown, such as the window's copy of a dialog
        // drawn on a surface of its own, still sees the window's events, and
        // would otherwise put back where it stayed. The kept copy is always
        // the older: the one shown afresh is mounted after it.
        let last = tree.state.downcast_mut::<Seen>().last_offset.replace(now.0);
        if last.is_none_or(|last| last != now.0) {
            self.seen.set(Some(now.0));
        }
        // Shown, it says where it is once, as it is first drawn, should
        // that differ from what its rows were built for, such as a view
        // height not known before; then only a change says anything.
        let seen = &mut tree.state.downcast_mut::<Seen>().reported;
        match *seen {
            None if !matches!(
                event,
                iced::Event::Window(iced::window::Event::RedrawRequested(_))
            ) =>
            {
                return;
            }
            Some(seen) if seen == now => return,
            _ => *seen = Some(now),
        }
        if (self.should_report)(now, (self.scroll, self.view)) {
            // Told once: until the view is built again, it is what the
            // view knows.
            (self.scroll, self.view) = now;
            shell.publish((self.on_scroll)(now.0, now.1));
        }
    }
    fn mouse_interaction(
        &self,
        tree: &iced::advanced::widget::Tree,
        layout: iced::advanced::Layout<'_>,
        cursor: iced::mouse::Cursor,
        viewport: &iced::Rectangle,
        renderer: &cosmic::Renderer,
    ) -> iced::mouse::Interaction {
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
    }
    fn draw(
        &self,
        tree: &iced::advanced::widget::Tree,
        renderer: &mut cosmic::Renderer,
        theme: &cosmic::Theme,
        style: &iced::advanced::renderer::Style,
        layout: iced::advanced::Layout<'_>,
        cursor: iced::mouse::Cursor,
        viewport: &iced::Rectangle,
    ) {
        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
    }
    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut iced::advanced::widget::Tree,
        layout: iced::advanced::Layout<'b>,
        renderer: &cosmic::Renderer,
        viewport: &iced::Rectangle,
        translation: iced::Vector,
    ) -> Option<iced::advanced::overlay::Element<'b, Message, cosmic::Theme, cosmic::Renderer>>
    {
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }
    fn a11y_nodes(
        &self,
        layout: iced::advanced::Layout<'_>,
        tree: &iced::advanced::widget::Tree,
        cursor: iced::mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        self.content
            .as_widget()
            .a11y_nodes(layout, &tree.children[0], cursor)
    }
    fn drag_destinations(
        &self,
        tree: &iced::advanced::widget::Tree,
        layout: iced::advanced::Layout<'_>,
        renderer: &cosmic::Renderer,
        destinations: &mut iced::advanced::clipboard::DndDestinationRectangles,
    ) {
        self.content.as_widget().drag_destinations(
            &tree.children[0],
            layout,
            renderer,
            destinations,
        );
    }
}

/// See [`track_scroll_y`] and [`track_scroll_y_changes`].
struct TrackScroll<'a, Message> {
    content: Element<'a, Message>,
    seen: &'a dyn ScrollYCell,
    user_scrolled: Option<&'a Cell<bool>>,
    track_initial: bool,
}

#[derive(Default)]
struct TrackScrollState {
    last_offset: Option<f32>,
}

impl<Message> iced::advanced::Widget<Message, cosmic::Theme, cosmic::Renderer>
    for TrackScroll<'_, Message>
{
    fn tag(&self) -> iced::advanced::widget::tree::Tag {
        iced::advanced::widget::tree::Tag::of::<TrackScrollState>()
    }
    fn state(&self) -> iced::advanced::widget::tree::State {
        iced::advanced::widget::tree::State::new(TrackScrollState::default())
    }
    fn children(&self) -> Vec<iced::advanced::widget::Tree> {
        vec![iced::advanced::widget::Tree::new(&self.content)]
    }
    fn diff(&mut self, tree: &mut iced::advanced::widget::Tree) {
        tree.diff_children(std::slice::from_mut(&mut self.content));
    }
    fn size(&self) -> iced::Size<iced::Length> {
        self.content.as_widget().size()
    }
    fn size_hint(&self) -> iced::Size<iced::Length> {
        self.content.as_widget().size_hint()
    }
    fn layout(
        &mut self,
        tree: &mut iced::advanced::widget::Tree,
        renderer: &cosmic::Renderer,
        limits: &iced::advanced::layout::Limits,
    ) -> iced::advanced::layout::Node {
        self.content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits)
    }
    fn operate(
        &mut self,
        tree: &mut iced::advanced::widget::Tree,
        layout: iced::advanced::Layout<'_>,
        renderer: &cosmic::Renderer,
        operation: &mut dyn Operation,
    ) {
        let mut before = FirstScrollable::default();
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, &mut before);
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
        let mut after = FirstScrollable::default();
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, &mut after);
        if let (Some((before_y, _)), Some((after_y, _))) = (before.0, after.0)
            && before_y != after_y
        {
            let state = tree.state.downcast_mut::<TrackScrollState>();
            state.last_offset = Some(after_y);
            self.seen.set_scroll_y(after_y);
        }
    }
    fn update(
        &mut self,
        tree: &mut iced::advanced::widget::Tree,
        event: &iced::Event,
        layout: iced::advanced::Layout<'_>,
        cursor: iced::mouse::Cursor,
        renderer: &cosmic::Renderer,
        clipboard: &mut dyn iced::advanced::Clipboard,
        shell: &mut iced::advanced::Shell<'_, Message>,
        viewport: &iced::Rectangle,
    ) {
        let state = tree.state.downcast_mut::<TrackScrollState>();
        let before_offset = if (!self.track_initial && state.last_offset.is_none())
            || self.user_scrolled.is_some()
        {
            let mut before = FirstScrollable::default();
            self.content.as_widget_mut().operate(
                &mut tree.children[0],
                layout,
                renderer,
                &mut before,
            );
            let offset = before.0.map(|(offset, _)| offset);
            if !self.track_initial && state.last_offset.is_none() {
                state.last_offset = offset;
            }
            offset
        } else {
            None
        };
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
        let mut found = FirstScrollable::default();
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, &mut found);
        let Some((offset, view)) = found.0 else {
            return;
        };
        self.seen.set_view(view);
        let last = tree
            .state
            .downcast_mut::<TrackScrollState>()
            .last_offset
            .replace(offset);
        let should_write = if self.track_initial {
            last.is_none_or(|last| last != offset)
        } else {
            last.is_some_and(|last| last != offset)
        };
        if should_write {
            self.seen.set_scroll_y(offset);
        }
        if let Some(user_scrolled) = self.user_scrolled
            && before_offset.is_some_and(|before| before != offset)
            && matches!(
                event,
                iced::Event::Mouse(_)
                    | iced::Event::Keyboard(_)
                    | iced::Event::Touch(_)
                    | iced::Event::Window(iced::window::Event::RedrawRequested(_))
            )
        {
            user_scrolled.set(true);
        }
    }
    fn mouse_interaction(
        &self,
        tree: &iced::advanced::widget::Tree,
        layout: iced::advanced::Layout<'_>,
        cursor: iced::mouse::Cursor,
        viewport: &iced::Rectangle,
        renderer: &cosmic::Renderer,
    ) -> iced::mouse::Interaction {
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
    }
    fn draw(
        &self,
        tree: &iced::advanced::widget::Tree,
        renderer: &mut cosmic::Renderer,
        theme: &cosmic::Theme,
        style: &iced::advanced::renderer::Style,
        layout: iced::advanced::Layout<'_>,
        cursor: iced::mouse::Cursor,
        viewport: &iced::Rectangle,
    ) {
        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
    }
    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut iced::advanced::widget::Tree,
        layout: iced::advanced::Layout<'b>,
        renderer: &cosmic::Renderer,
        viewport: &iced::Rectangle,
        translation: iced::Vector,
    ) -> Option<iced::advanced::overlay::Element<'b, Message, cosmic::Theme, cosmic::Renderer>>
    {
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }
    fn a11y_nodes(
        &self,
        layout: iced::advanced::Layout<'_>,
        tree: &iced::advanced::widget::Tree,
        cursor: iced::mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        self.content
            .as_widget()
            .a11y_nodes(layout, &tree.children[0], cursor)
    }
    fn drag_destinations(
        &self,
        tree: &iced::advanced::widget::Tree,
        layout: iced::advanced::Layout<'_>,
        renderer: &cosmic::Renderer,
        destinations: &mut iced::advanced::clipboard::DndDestinationRectangles,
    ) {
        self.content.as_widget().drag_destinations(
            &tree.children[0],
            layout,
            renderer,
            destinations,
        );
    }
}

struct TrackChildYBounds<'a, Message> {
    content: Element<'a, Message>,
    top_offset: f32,
    bounds: &'a std::cell::RefCell<Vec<(f32, f32)>>,
}

impl<Message> iced::advanced::Widget<Message, cosmic::Theme, cosmic::Renderer>
    for TrackChildYBounds<'_, Message>
{
    fn children(&self) -> Vec<iced::advanced::widget::Tree> {
        vec![iced::advanced::widget::Tree::new(&self.content)]
    }
    fn diff(&mut self, tree: &mut iced::advanced::widget::Tree) {
        tree.diff_children(std::slice::from_mut(&mut self.content));
    }
    fn size(&self) -> iced::Size<iced::Length> {
        self.content.as_widget().size()
    }
    fn size_hint(&self) -> iced::Size<iced::Length> {
        self.content.as_widget().size_hint()
    }
    fn layout(
        &mut self,
        tree: &mut iced::advanced::widget::Tree,
        renderer: &cosmic::Renderer,
        limits: &iced::advanced::layout::Limits,
    ) -> iced::advanced::layout::Node {
        let node = self
            .content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits);
        if let Ok(mut bounds) = self.bounds.try_borrow_mut() {
            bounds.clear();
            bounds.extend(
                node.children()
                    .iter()
                    .map(|child| (self.top_offset + child.bounds().y, child.bounds().height)),
            );
        }
        node
    }
    fn operate(
        &mut self,
        tree: &mut iced::advanced::widget::Tree,
        layout: iced::advanced::Layout<'_>,
        renderer: &cosmic::Renderer,
        operation: &mut dyn Operation,
    ) {
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
    }
    fn update(
        &mut self,
        tree: &mut iced::advanced::widget::Tree,
        event: &iced::Event,
        layout: iced::advanced::Layout<'_>,
        cursor: iced::mouse::Cursor,
        renderer: &cosmic::Renderer,
        clipboard: &mut dyn iced::advanced::Clipboard,
        shell: &mut iced::advanced::Shell<'_, Message>,
        viewport: &iced::Rectangle,
    ) {
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
    }
    fn mouse_interaction(
        &self,
        tree: &iced::advanced::widget::Tree,
        layout: iced::advanced::Layout<'_>,
        cursor: iced::mouse::Cursor,
        viewport: &iced::Rectangle,
        renderer: &cosmic::Renderer,
    ) -> iced::mouse::Interaction {
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
    }
    fn draw(
        &self,
        tree: &iced::advanced::widget::Tree,
        renderer: &mut cosmic::Renderer,
        theme: &cosmic::Theme,
        style: &iced::advanced::renderer::Style,
        layout: iced::advanced::Layout<'_>,
        cursor: iced::mouse::Cursor,
        viewport: &iced::Rectangle,
    ) {
        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
    }
    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut iced::advanced::widget::Tree,
        layout: iced::advanced::Layout<'b>,
        renderer: &cosmic::Renderer,
        viewport: &iced::Rectangle,
        translation: iced::Vector,
    ) -> Option<iced::advanced::overlay::Element<'b, Message, cosmic::Theme, cosmic::Renderer>>
    {
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }
    fn a11y_nodes(
        &self,
        layout: iced::advanced::Layout<'_>,
        tree: &iced::advanced::widget::Tree,
        cursor: iced::mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        self.content
            .as_widget()
            .a11y_nodes(layout, &tree.children[0], cursor)
    }
    fn drag_destinations(
        &self,
        tree: &iced::advanced::widget::Tree,
        layout: iced::advanced::Layout<'_>,
        renderer: &cosmic::Renderer,
        destinations: &mut iced::advanced::clipboard::DndDestinationRectangles,
    ) {
        self.content.as_widget().drag_destinations(
            &tree.children[0],
            layout,
            renderer,
            destinations,
        );
    }
}
