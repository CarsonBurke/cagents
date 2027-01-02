//! Tooltips shown on surfaces of their own.
//!
//! A tooltip is drawn in the window, over the rest of it, but a native child
//! surface, such as a browser page, draws over everything the window draws.
//! A tip opening over a page was hidden under it, so the chrome above pages
//! kept its tips above itself, over the chrome higher up. Inside a
//! [`tip_host`], a tooltip isn't drawn in the window: the host tells its
//! owner where the tip opens and what it says, and the owner shows it on a
//! surface of its own, over the window and its pages, with [`tip_surface`].
//!
//! The tooltip keeps its own clock, its focus and its press rules, whichever
//! way it is shown: only where it is drawn differs.

use super::*;

thread_local! {
    /// How many [`tip_host`]s the widget being visited is inside.
    static HOSTS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// The tip the innermost host's update finds open.
    static CLAIM: RefCell<Option<Claim>> = const { RefCell::new(None) };
}

/// What a host's update learns from the tooltips inside it.
struct Claim {
    /// The tip the host last told of, if any.
    shown: Option<SurfaceTip>,
    found: Found,
}

enum Found {
    /// No tip is open.
    Nothing,
    /// The tip told of is still open, where it was.
    Shown,
    /// Another tip is open, or the one told of moved.
    Other(SurfaceTip),
}

/// Which side of its control a [`SurfaceTip`] opens on. Where there is no
/// room there, it opens on the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TipSide {
    Below,
    Above,
    /// The control's leading side, level with where the pointer rested.
    Leading,
}

/// A tooltip for a surface of its own to show: see [`tip_host`].
#[derive(Debug, Clone, PartialEq)]
pub struct SurfaceTip {
    /// What it opens beside, in the window's coordinates: its control, or
    /// for [`TipSide::Leading`] a line across it where the pointer rested.
    pub anchor: Rectangle,
    pub side: TipSide,
    pub body: TipBody<'static>,
    /// The size its surface lays out at.
    pub size: Size,
}

impl SurfaceTip {
    /// Whether a [`TipSide::Below`] tip opens above its control, as it does
    /// drawn in a window of size `window`, which has no room for it below. A
    /// surface only minds the screen's edge, and would open out of the window.
    pub fn opens_above(&self, window: Size) -> bool {
        self.side == TipSide::Below
            && self.anchor.y + self.anchor.height + TIP_GAP + self.size.height > window.height
    }

    /// Where its surface goes beside, in the window's coordinates: its
    /// anchor, grown by the gap a tip keeps from its control on the sides it
    /// can open on, and kept within a window of size `window`.
    pub fn placed_beside(&self, window: Size) -> Rectangle {
        let (left, right, top, bottom) = match self.side {
            TipSide::Below | TipSide::Above => (
                self.anchor.x,
                self.anchor.x + self.anchor.width,
                self.anchor.y - TIP_GAP,
                self.anchor.y + self.anchor.height + TIP_GAP,
            ),
            TipSide::Leading => (
                self.anchor.x - TIP_GAP,
                self.anchor.x + self.anchor.width + TIP_GAP,
                self.anchor.y,
                self.anchor.y + self.anchor.height,
            ),
        };
        let (left, top) = (left.max(0.0), top.max(0.0));
        let (right, bottom) = (
            right.min(window.width).max(left),
            bottom.min(window.height).max(top),
        );
        Rectangle::new(Point::new(left, top), Size::new(right - left, bottom - top))
    }
}

/// `content`, whose tooltips are shown on surfaces of their own while
/// `hosting`: `on_tip` is told when one opens, with where and what it is,
/// whenever that changes, and when it goes. It is also told once, when the
/// host is first updated, or starts hosting again, that none is open, so a
/// tip a host the view no longer builds had told of doesn't outlive it.
///
/// While not `hosting`, its tooltips are drawn in the window, and its owner
/// is told nothing; a host is kept either way, so that `content`'s state
/// outlasts the change.
///
/// A tip a [`tooltip_above`] keeps above its control, away from a native
/// child surface beneath, opens below it here, since its surface is above
/// those.
pub fn tip_host<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    hosting: bool,
    on_tip: impl Fn(Option<SurfaceTip>) -> Message + 'a,
) -> Element<'a, Message> {
    Element::new(TipHost {
        content: content.into(),
        hosting,
        on_tip: Box::new(on_tip),
    })
}

/// Whether the widget being visited is inside a [`tip_host`], so its tips
/// are shown on surfaces rather than drawn in the window.
pub(super) fn hosted() -> bool {
    HOSTS.get() > 0
}

/// Tells the innermost host's update that the tip `body` is open on side
/// `side` of `anchor`; `size` measures it, when the host hasn't been told
/// of it. The first tip open wins.
pub(super) fn claim(
    anchor: Rectangle,
    side: TipSide,
    body: &TipBody<'_>,
    size: impl FnOnce() -> Size,
) {
    let told = CLAIM.with_borrow_mut(|claim| {
        let claim = claim.as_mut()?;
        if !matches!(claim.found, Found::Nothing) {
            return None;
        }
        let shown = claim.shown.as_ref().is_some_and(|shown| {
            shown.anchor == anchor && shown.side == side && PartialEq::eq(body, &shown.body)
        });
        if shown {
            claim.found = Found::Shown;
        }
        Some(shown)
    });
    if told != Some(false) {
        return;
    }
    // Measured outside the borrow: laying the tip out visits its widgets.
    let tip = SurfaceTip {
        anchor,
        side,
        body: body.clone().into_owned(),
        size: size(),
    };
    CLAIM.with_borrow_mut(|claim| {
        if let Some(claim) = claim.as_mut() {
            claim.found = Found::Other(tip);
        }
    });
}

/// Marks the visit of a host's content, restoring the enclosing host's
/// state when it ends.
struct Hosting;

impl Hosting {
    fn enter() -> Self {
        HOSTS.set(HOSTS.get() + 1);
        Self
    }
}

impl Drop for Hosting {
    fn drop(&mut self) {
        HOSTS.set(HOSTS.get() - 1);
    }
}

struct TipHost<'a, Message> {
    content: Element<'a, Message>,
    hosting: bool,
    on_tip: Box<dyn Fn(Option<SurfaceTip>) -> Message + 'a>,
}

/// What a host last told its owner: `None` until its first update while
/// hosting.
#[derive(Default)]
struct HostState(Option<Option<SurfaceTip>>);

impl<Message> Widget<Message, Theme, Renderer> for TipHost<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<HostState>()
    }
    fn state(&self) -> tree::State {
        tree::State::new(HostState::default())
    }
    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }
    fn diff(&mut self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_mut(&mut self.content));
    }
    fn size(&self) -> Size<Length> {
        self.content.as_widget().size()
    }
    fn size_hint(&self) -> Size<Length> {
        self.content.as_widget().size_hint()
    }
    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits)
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
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        let told = tree.state.downcast_mut::<HostState>().0.take();
        if !self.hosting {
            // Left `None`, so hosting again tells afresh.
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
            return;
        }
        let first = told.is_none();
        let enclosing = CLAIM.replace(Some(Claim {
            shown: told.flatten(),
            found: Found::Nothing,
        }));
        {
            let _hosting = Hosting::enter();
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
        let Claim { shown, found } = CLAIM
            .replace(enclosing)
            .expect("the host's claim outlives its content's update");
        let (now, changed) = match found {
            Found::Shown => (shown, first),
            Found::Nothing => {
                let changed = first || shown.is_some();
                (None, changed)
            }
            Found::Other(tip) => (Some(tip), true),
        };
        if changed {
            shell.publish((self.on_tip)(now.clone()));
        }
        tree.state.downcast_mut::<HostState>().0 = Some(now);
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
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, Theme, Renderer>> {
        let _hosting = self.hosting.then(Hosting::enter);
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

/// The view of the surface that shows `tip`, which the interface scale
/// `scale` enlarges: the tip as it is drawn in the window, faded in as it
/// is there once the surface draws. The surface takes the size it lays out
/// at.
pub fn tip_surface<'a, Message: 'static>(tip: &SurfaceTip, scale: f32) -> Element<'a, Message> {
    static AUTOSIZE: std::sync::LazyLock<Id> =
        std::sync::LazyLock::new(|| Id::new("cagents-tip-surface"));
    let content = tip_content(&tip.body);
    crate::ui_controls::whole_pixel_surface(
        Element::new(FadingTip { content }),
        scale,
        AUTOSIZE.clone(),
    )
}

/// A tip's content on its surface, fading in from the surface's first
/// frame.
struct FadingTip<'a, Message> {
    content: Element<'a, Message>,
}

/// When the surface first drew, and the latest frame.
#[derive(Default)]
struct Fading {
    since: Option<Instant>,
    now: Option<Instant>,
}

impl Fading {
    fn progress(&self) -> f32 {
        match (self.since, self.now) {
            (Some(since), Some(now)) => {
                let shown = now.saturating_duration_since(since);
                (shown.as_secs_f32() / HOVER_DURATION.as_secs_f32()).min(1.0)
            }
            // A surface whose frames never reached its update still shows.
            _ => 1.0,
        }
    }
}

impl<Message> Widget<Message, Theme, Renderer> for FadingTip<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<Fading>()
    }
    fn state(&self) -> tree::State {
        tree::State::new(Fading::default())
    }
    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }
    fn diff(&mut self, tree: &mut Tree) {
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
        self.content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits)
    }
    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        _layout: Layout<'_>,
        _cursor: mouse::Cursor,
        _renderer: &Renderer,
        _clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        _viewport: &Rectangle,
    ) {
        if let Event::Window(window::Event::RedrawRequested(now)) = event {
            let fading = tree.state.downcast_mut::<Fading>();
            fading.since.get_or_insert(*now);
            fading.now = Some(*now);
            if fading.progress() < 1.0 {
                shell.request_redraw();
            }
        }
    }
    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _viewport: &Rectangle,
    ) {
        draw_tip(
            &self.content,
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            tree.state.downcast_ref::<Fading>().progress(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cosmic::iced::advanced::clipboard;

    const SCREEN: Size = Size::new(600.0, 400.0);
    const CONTROL: Rectangle = Rectangle {
        x: 120.0,
        y: 30.0,
        width: 32.0,
        height: 32.0,
    };

    /// A "Back" tooltip kept above a control at [`CONTROL`], in a host.
    fn hosted_back(hosting: bool) -> Element<'static, Option<SurfaceTip>> {
        tip_host(
            widget::container(tooltip_above(
                cosmic::iced::widget::Space::new()
                    .width(CONTROL.width)
                    .height(CONTROL.height),
                "Back",
            ))
            .padding(cosmic::iced::Padding {
                left: CONTROL.x,
                top: CONTROL.y,
                ..cosmic::iced::Padding::ZERO
            }),
            hosting,
            |tip| tip,
        )
    }

    /// Updates `element` with `event`, the pointer at `pointer`: what its
    /// host told, and whether a tip is drawn in the window.
    fn step(
        element: &mut Element<'static, Option<SurfaceTip>>,
        tree: &mut Tree,
        event: Event,
        pointer: Point,
    ) -> (Vec<Option<SurfaceTip>>, bool) {
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let node = element.as_widget_mut().layout(
            tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, SCREEN),
        );
        let viewport = Rectangle::with_size(SCREEN);
        let mut told = Vec::new();
        element.as_widget_mut().update(
            tree,
            &event,
            Layout::new(&node),
            mouse::Cursor::Available(pointer),
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut told),
            &viewport,
        );
        let drawn = element
            .as_widget_mut()
            .overlay(tree, Layout::new(&node), &renderer, &viewport, Vector::ZERO)
            .is_some();
        (told, drawn)
    }

    fn over() -> Point {
        Point::new(CONTROL.center_x(), CONTROL.center_y())
    }

    fn moved(position: Point) -> Event {
        Event::Mouse(mouse::Event::CursorMoved { position })
    }

    fn redraw(at: Instant) -> Event {
        Event::Window(window::Event::RedrawRequested(at))
    }

    /// A host's tooltip isn't drawn in the window: the host tells of it when
    /// it opens, beside its control in the window's coordinates and below
    /// it even when kept above it in the window, and when it goes, and
    /// stays quiet while it stays open where it was.
    #[test]
    fn a_hosted_tip_is_told_of_rather_than_drawn() {
        let mut element = hosted_back(true);
        let mut tree = Tree::new(&element);
        let away = Point::new(500.0, 300.0);
        let start = Instant::now();
        let mut step = |event, pointer| {
            let (told, drawn) = step(&mut element, &mut tree, event, pointer);
            assert!(!drawn, "a hosted tip is drawn in the window");
            told
        };
        // Told once, at first, that no tip is open.
        assert_eq!(step(moved(over()), over()), vec![None]);
        let opened = step(redraw(start + TOOLTIP_DELAY * 2), over());
        let [Some(tip)] = opened.as_slice() else {
            panic!("the tip's opening was told as {opened:?}");
        };
        assert_eq!(tip.anchor, CONTROL);
        assert_eq!(tip.side, TipSide::Below);
        assert_eq!(tip.body, TipBody::from("Back"));
        assert!(tip.size.width > 0.0 && tip.size.height > 0.0);
        assert!(step(redraw(start + TOOLTIP_DELAY * 4), over()).is_empty());
        assert_eq!(step(moved(away), away), vec![None]);
    }

    /// A host that isn't hosting draws its tooltips in the window and tells
    /// of none; hosting again, it tells of the tip open in it.
    #[test]
    fn a_host_not_hosting_draws_its_tips_in_the_window() {
        let mut element = hosted_back(false);
        let mut tree = Tree::new(&element);
        let start = Instant::now();
        assert_eq!(
            step(&mut element, &mut tree, moved(over()), over()),
            (vec![], false)
        );
        assert_eq!(
            step(
                &mut element,
                &mut tree,
                redraw(start + TOOLTIP_DELAY * 2),
                over()
            ),
            (vec![], true)
        );
        let mut element = hosted_back(true);
        element.as_widget_mut().diff(&mut tree);
        let (told, drawn) = step(
            &mut element,
            &mut tree,
            redraw(start + TOOLTIP_DELAY * 3),
            over(),
        );
        assert!(!drawn, "a hosted tip is drawn in the window");
        assert!(
            matches!(told.as_slice(), [Some(tip)] if tip.anchor == CONTROL),
            "hosting again told {told:?}"
        );
    }

    /// A tip below its control goes above it where the window ends before the
    /// tip would.
    #[test]
    fn a_tip_with_no_room_below_opens_above() {
        let window = Size::new(600.0, 400.0);
        let at = |side, y| SurfaceTip {
            anchor: Rectangle::new(Point::new(0.0, y), Size::new(30.0, 20.0)),
            side,
            body: TipBody::from("Usage"),
            size: Size::new(40.0, 20.0),
        };
        let lowest = 400.0 - 20.0 - TIP_GAP - 20.0;
        assert!(!at(TipSide::Below, lowest).opens_above(window));
        assert!(at(TipSide::Below, lowest + 1.0).opens_above(window));
        assert!(!at(TipSide::Leading, 380.0).opens_above(window));
    }

    /// Kept beside its control, a tip's surface opens off its gap, within
    /// the window.
    #[test]
    fn a_tip_is_placed_off_its_gap_within_the_window() {
        let tip = |side, anchor| SurfaceTip {
            anchor,
            side,
            body: TipBody::from("Back"),
            size: Size::new(40.0, 20.0),
        };
        let window = Size::new(600.0, 400.0);
        let control = Rectangle::new(Point::new(0.0, 380.0), Size::new(30.0, 20.0));
        assert_eq!(
            tip(TipSide::Below, control).placed_beside(window),
            Rectangle::new(
                Point::new(0.0, 380.0 - TIP_GAP),
                Size::new(30.0, 20.0 + TIP_GAP)
            ),
        );
        let line = Rectangle::new(Point::new(0.0, 200.0), Size::new(30.0, 0.0));
        assert_eq!(
            tip(TipSide::Leading, line).placed_beside(window),
            Rectangle::new(Point::new(0.0, 200.0), Size::new(30.0 + TIP_GAP, 0.0)),
        );
    }
}
