//! Channel rows as tall as their titles: 32 px where the title fits on one
//! line, and a second line's height more where it does not.
//!
//! A row's height is decided from its title and its width alone. The title is
//! measured in bold, and a status is taken to be there: a row whose agent
//! starts or stops, or whose news is read, is as tall as it was, so the list
//! never moves under the pointer for it.

use std::{cell::Cell, cell::RefCell, rc::Rc};

use cosmic::iced::advanced::{
    Clipboard, Layout, Shell, Widget, layout, overlay, renderer,
    widget::{Id, Operation, Tree, operation, tree},
};
use cosmic::iced::{Event, Length, Rectangle, Size, Vector, mouse};
use cosmic::{Element, Renderer, Theme};

use super::{
    CHILD_ROW_TEXT_SIZE, ChannelId, PROJECT_HEADER_HEIGHT, ROW_GUTTER, ROW_ICON_WIDTH,
    ROW_STATUS_WIDTH, SidebarAction, TITLE_LINE, TitleWeight, WORKTREE_ROW_HEIGHT,
    search_label_font,
};
use crate::ui_controls::MeasuredWidth;

/// What a row keeps of its width beside its title: its insets, the icon and a
/// status as wide as a mark, a spinner or a count of one figure.
pub(super) const BESIDE_TITLE: f32 =
    2.0 * ROW_GUTTER + ROW_ICON_WIDTH + ROW_GUTTER + ROW_GUTTER + ROW_STATUS_WIDTH;

/// How tall a row whose title takes two lines is. The first sits where a
/// one-line row's title does, beside the icon and the status.
pub(super) const TWO_LINE_ROW_HEIGHT: f32 = WORKTREE_ROW_HEIGHT + TITLE_LINE;

/// Shared by the rows of one list and the scroll around them.
pub(super) type RowLog = Rc<Log>;

/// What the rows tell the [`steady`] scroll around them.
#[derive(Default)]
pub(super) struct Log {
    /// The first row drawn below the pinned header.
    first: Cell<Option<ChannelId>>,
    /// The rows laid out, in order, with how much taller each became.
    grown: RefCell<Vec<(ChannelId, f32)>>,
}

/// `content`, the row of `channel`, as tall as `title` needs.
pub(super) fn row(
    content: Element<'static, SidebarAction>,
    channel: ChannelId,
    title: &str,
    log: &RowLog,
) -> Element<'static, SidebarAction> {
    Element::new(TitleRow {
        content,
        channel,
        title: title.to_owned(),
        log: log.clone(),
    })
}

struct TitleRow<'a> {
    content: Element<'a, SidebarAction>,
    channel: ChannelId,
    title: String,
    log: RowLog,
}

#[derive(Default)]
struct RowState {
    width: MeasuredWidth,
    /// The row's height as last laid out, and whose it was: the list's rows
    /// take over each other's state as it is reordered.
    height: Option<(ChannelId, f32)>,
}

impl Widget<SidebarAction, Theme, Renderer> for TitleRow<'_> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<RowState>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(RowState::default())
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }

    fn diff(&mut self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_mut(&mut self.content));
    }

    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Shrink)
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let state = tree.state.downcast_mut::<RowState>();
        let max = limits.max();
        let title = state.width.of(
            &self.title,
            CHILD_ROW_TEXT_SIZE,
            search_label_font(TitleWeight::Unread),
        );
        let height = if title <= max.width - BESIDE_TITLE {
            WORKTREE_ROW_HEIGHT
        } else {
            TWO_LINE_ROW_HEIGHT
        }
        .min(max.height);
        let grown = match state.height.replace((self.channel, height)) {
            Some((channel, before)) if channel == self.channel => height - before,
            _ => 0.0,
        };
        self.log.grown.borrow_mut().push((self.channel, grown));
        self.content.as_widget_mut().layout(
            &mut tree.children[0],
            renderer,
            &layout::Limits::new(
                Size::new(limits.min().width, 0.0),
                Size::new(max.width, height),
            ),
        )
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let bounds = layout.bounds();
        if self.log.first.get().is_none()
            && bounds.y + bounds.height > viewport.y + PROJECT_HEADER_HEIGHT
        {
            self.log.first.set(Some(self.channel));
        }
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

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, SidebarAction>,
        viewport: &Rectangle,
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
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, SidebarAction, Theme, Renderer>> {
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
        layout: Layout<'_>,
        tree: &Tree,
        cursor: mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        self.content
            .as_widget()
            .a11y_nodes(layout, &tree.children[0], cursor)
    }

    fn drag_destinations(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        destinations: &mut cosmic::iced::advanced::clipboard::DndDestinationRectangles,
    ) {
        self.content.as_widget().drag_destinations(
            &tree.children[0],
            layout,
            renderer,
            destinations,
        );
    }
}

/// `scroll`, the list's scrollable whose rows write `log`, moved along when
/// rows above what it shows become taller or shorter, such as while the
/// sidebar is dragged: what it shows stays where it is but for its own rows.
pub(super) fn steady<'a>(
    scroll: Element<'a, SidebarAction>,
    log: RowLog,
) -> Element<'a, SidebarAction> {
    Element::new(Steady {
        content: scroll,
        log,
    })
}

struct Steady<'a> {
    content: Element<'a, SidebarAction>,
    log: RowLog,
}

struct SteadyState {
    /// The log the rows last drawn wrote.
    log: RowLog,
    /// How far the list was scrolled after the last event. A list that
    /// became shorter may no longer reach that far, so it is kept here.
    offset: f32,
    /// How much taller the rows above the view became since.
    grown: f32,
}

impl Steady<'_> {
    /// Moves the scrollable by what the rows above it grew.
    fn follow(&mut self, tree: &mut Tree, layout: Layout<'_>, renderer: &Renderer) -> bool {
        let state = tree.state.downcast_mut::<SteadyState>();
        let grown = std::mem::take(&mut state.grown);
        // At the top there is nothing above the view.
        if grown == 0.0 || state.offset <= 0.0 {
            return false;
        }
        let mut scroll = Scroll::To(state.offset + grown);
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, &mut scroll);
        true
    }

    fn note_offset(&mut self, tree: &mut Tree, layout: Layout<'_>, renderer: &Renderer) {
        let mut scroll = Scroll::Read;
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, &mut scroll);
        if let Scroll::Done(offset) = scroll {
            tree.state.downcast_mut::<SteadyState>().offset = offset;
        }
    }
}

/// Reads how far the outermost scrollable is scrolled, or scrolls it, without
/// visiting what is inside it.
enum Scroll {
    Read,
    To(f32),
    Done(f32),
}

impl Operation for Scroll {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        if !matches!(self, Self::Done(_)) {
            operate(self);
        }
    }

    fn scrollable(
        &mut self,
        _id: Option<&Id>,
        bounds: Rectangle,
        content_bounds: Rectangle,
        translation: Vector,
        state: &mut dyn operation::Scrollable,
    ) {
        let offset = match *self {
            Self::Read => translation.y,
            Self::To(offset) => {
                let end = (content_bounds.height - bounds.height).max(0.0);
                let offset = offset.clamp(0.0, end);
                state.scroll_to(operation::scrollable::AbsoluteOffset {
                    x: None,
                    y: Some(offset),
                });
                offset
            }
            Self::Done(_) => return,
        };
        *self = Self::Done(offset);
    }
}

impl Widget<SidebarAction, Theme, Renderer> for Steady<'_> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<SteadyState>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(SteadyState {
            log: self.log.clone(),
            offset: 0.0,
            grown: 0.0,
        })
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }

    fn diff(&mut self, tree: &mut Tree) {
        // The rows about to be laid out are followed from the ones on screen.
        let state = tree.state.downcast_mut::<SteadyState>();
        self.log.first.set(state.log.first.get());
        state.log = self.log.clone();
        tree.diff_children(std::slice::from_mut(&mut self.content));
    }

    fn size(&self) -> Size<Length> {
        self.content.as_widget().size()
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.log.grown.borrow_mut().clear();
        let node = self
            .content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits);
        let rows = self.log.grown.borrow();
        if let Some(first) = self.log.first.get()
            && let Some(above) = rows.iter().position(|(channel, _)| *channel == first)
        {
            tree.state.downcast_mut::<SteadyState>().grown +=
                rows[..above].iter().map(|(_, grown)| grown).sum::<f32>();
        }
        node
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        self.log.first.set(None);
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

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        // An operation that scrolls to a row has the last word.
        self.follow(tree, layout, renderer);
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
        self.note_offset(tree, layout, renderer);
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, SidebarAction>,
        viewport: &Rectangle,
    ) {
        if self.follow(tree, layout, renderer) {
            shell.request_redraw();
        }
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
        self.note_offset(tree, layout, renderer);
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, SidebarAction, Theme, Renderer>> {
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
        layout: Layout<'_>,
        tree: &Tree,
        cursor: mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        self.content
            .as_widget()
            .a11y_nodes(layout, &tree.children[0], cursor)
    }

    fn drag_destinations(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        destinations: &mut cosmic::iced::advanced::clipboard::DndDestinationRectangles,
    ) {
        self.content.as_widget().drag_destinations(
            &tree.children[0],
            layout,
            renderer,
            destinations,
        );
    }
}
