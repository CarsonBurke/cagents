//! Reveal keyboard selection in a uniformly sized native result list, and
//! build only the rows of such a list that are in and near view.
use crate::design;
use cosmic::{
    Element,
    iced::{
        self,
        advanced::widget::{Id, Operation, operation},
    },
    widget,
};
use std::rc::Rc;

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
        let mut rows = Vec::with_capacity(built.len() + 2);
        if built.start > 0 {
            rows.push(room(built.start));
        }
        rows.extend(built.clone().map(&mut row));
        if built.end < count {
            rows.push(room(count - built.end));
        }
        let column = widget::column::with_children(rows)
            .spacing(self.gap)
            .padding(self.column_padding());
        if !list {
            return column.into();
        }
        let positions = (built.start > 0)
            .then_some(None)
            .into_iter()
            .chain(built.clone().map(Some))
            .chain((built.end < count).then_some(None))
            .collect::<Vec<_>>();
        column.a11y_virtual_list(count, positions).into()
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
}
