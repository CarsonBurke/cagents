//! Preserve wheel zoom and drag state during ordinary redraws, and take the
//! zoom the gallery sets on Fit, a zoom button or navigation. The pinned iced
//! keyed column only reconciles key changes when its child count changes, so
//! it cannot provide this contract. The canvas also reports how large it draws
//! the picture, which only its layout and renderer know, so the toolbar can
//! show the zoom.
use super::*;
use iced::advanced::{
    Clipboard, Layout, Shell, Widget,
    image::Renderer as _,
    layout, renderer,
    widget::{Operation, Tree, tree},
};
use iced::widget::image::viewer;
use iced::{Event, Rectangle, Size, mouse};
use std::{cell::Cell, rc::Rc};

/// How the viewer fits a picture before any zoom.
pub(super) const CONTENT_FIT: iced::ContentFit = iced::ContentFit::Contain;

/// The zoom and pan the viewer keeps across redraws, and the zoom last
/// reported to the toolbar.
#[derive(Default)]
pub(super) struct View {
    /// The completed zoom and pan, without any image pixels.
    pub(super) state: Cell<viewer::State>,
    /// How large the picture is drawn, in percent of its own size; `None`
    /// until the canvas has measured it.
    pub(super) percent: Cell<Option<u32>>,
    /// The picture's fitted size and the viewer's bounds, as the canvas last
    /// laid them out; `None` until then.
    pub(super) measure: Cell<Option<(Size, Size)>>,
}

impl View {
    /// Whether the picture is drawn fitted to the viewer. A fitted picture
    /// can't pan, so its scale alone decides, within the drift of zooming in
    /// and back out.
    pub(super) fn fitted(&self) -> bool {
        (self.state.get().scale() - 1.0).abs() < 1e-3
    }
}

pub(super) type Geometry = Rc<View>;

/// The viewer `content` drawing `handle`, keeping its zoom and pan in
/// `geometry` and taking the one there again whenever `revision` changes.
/// A changed drawn size is reported to `host`'s gallery.
pub(super) fn resettable<'a>(
    revision: u64,
    geometry: Geometry,
    host: ViewerHost,
    handle: iced::widget::image::Handle,
    content: Element<'a, Message>,
) -> Element<'a, Message> {
    Element::new(Canvas {
        revision,
        geometry,
        host,
        handle,
        content,
    })
}
struct Canvas<'a> {
    revision: u64,
    geometry: Geometry,
    host: ViewerHost,
    handle: iced::widget::image::Handle,
    content: Element<'a, Message>,
}
struct Revision(u64, Geometry);

impl Canvas<'_> {
    /// How large `state` draws the picture in `bounds`, in percent of its
    /// own size.
    fn percent(
        &self,
        renderer: &cosmic::Renderer,
        state: &viewer::State,
        bounds: Size,
    ) -> Option<u32> {
        let natural = renderer.measure_image(&self.handle)?;
        if natural.width == 0 {
            return None;
        }
        let drawn = viewer::scaled_image_size(renderer, &self.handle, state, bounds, CONTENT_FIT);
        Some((drawn.width / natural.width as f32 * 100.0).round() as u32)
    }
}
impl Widget<Message, cosmic::Theme, cosmic::Renderer> for Canvas<'_> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<Revision>()
    }
    fn state(&self) -> tree::State {
        tree::State::new(Revision(self.revision, self.geometry.clone()))
    }
    fn children(&self) -> Vec<Tree> {
        let mut viewer = Tree::new(self.content.as_widget());
        *viewer.state.downcast_mut::<viewer::State>() = self.geometry.state.get();
        vec![viewer]
    }
    fn diff(&mut self, tree: &mut Tree) {
        let revision = tree.state.downcast_mut::<Revision>();
        // A new revision means the gallery set the zoom: take it.
        if !Rc::ptr_eq(&revision.1, &self.geometry) || revision.0 != self.revision {
            *revision = Revision(self.revision, self.geometry.clone());
            tree.children = self.children();
        } else {
            tree.children[0].diff(self.content.as_widget_mut());
        }
    }
    fn size(&self) -> Size<Length> {
        self.content.as_widget().size()
    }
    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &cosmic::Renderer,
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
        renderer: &cosmic::Renderer,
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
        renderer: &cosmic::Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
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
        let geometry = *tree.children[0].state.downcast_ref::<viewer::State>();
        // A gesture owns its grab only while a native canvas is drawn.
        // Remember the completed zoom/pan, without keeping any image pixels.
        if geometry.is_cursor_grabbed() {
            return;
        }
        self.geometry.state.set(geometry);
        // Only a wheel turn, a resize or a drawn frame can change how large
        // the picture is drawn; a key or a pointer move never does. The
        // toolbar hears of each change once.
        if matches!(
            event,
            Event::Window(_) | Event::Mouse(mouse::Event::WheelScrolled { .. })
        ) {
            let bounds = layout.bounds().size();
            let fitted = viewer::scaled_image_size(
                renderer,
                &self.handle,
                &viewer::State::default(),
                bounds,
                CONTENT_FIT,
            );
            self.geometry.measure.set(Some((fitted, bounds)));
            let percent = self.percent(renderer, &geometry, bounds);
            if percent.is_some() && percent != self.geometry.percent.get() {
                shell.publish(action(Action::ImageZoomed(self.host, percent)));
            }
        }
    }
    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &cosmic::Renderer,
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
        renderer: &mut cosmic::Renderer,
        theme: &cosmic::Theme,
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
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn redraw_keeps_zoom_and_pan_but_fit_and_navigation_reset_them() {
        use iced::advanced::renderer::Headless;
        use iced::widget::image::{Handle, Viewer, viewer};
        let renderer = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(cosmic::Renderer::new(
                iced::Font::default(),
                iced::Pixels(14.0),
                Some("tiny-skia"),
            ))
            .unwrap();
        let handle = Handle::from_rgba(1, 1, vec![0, 0, 0, 255]);
        let geometry = Geometry::default();
        let element = |revision| {
            resettable(
                revision,
                geometry.clone(),
                ViewerHost::Dialog,
                handle.clone(),
                Viewer::new(handle.clone())
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .content_fit(iced::ContentFit::Contain)
                    .into(),
            )
        };
        let mut first = element(0);
        let mut tree = Tree::new(first.as_widget());
        let bounds = Rectangle::new(iced::Point::ORIGIN, Size::new(300.0, 200.0));
        let node = first.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, bounds.size()),
        );
        let cursor = mouse::Cursor::Available(iced::Point::new(50.0, 50.0));
        let mut messages = Vec::new();
        for event in [
            Event::Mouse(mouse::Event::WheelScrolled {
                delta: mouse::ScrollDelta::Lines { x: 0.0, y: 1.0 },
            }),
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
        ] {
            first.as_widget_mut().update(
                &mut tree,
                &event,
                Layout::new(&node),
                cursor,
                &renderer,
                &mut iced::advanced::clipboard::Null,
                &mut Shell::new(&mut messages),
                &bounds,
            );
        }
        let scale = |tree: &Tree| {
            viewer::scaled_image_size(
                &renderer,
                &handle,
                tree.children[0].state.downcast_ref::<viewer::State>(),
                bounds.size(),
                iced::ContentFit::Contain,
            )
        };
        let zoomed = scale(&tree);
        assert!(zoomed.width > 200.0);
        // The wheel tells the toolbar how large the picture is now drawn:
        // the 1 px picture fitted at 200 px, then zoomed in.
        assert!(
            matches!(
                messages.as_slice(),
                [Message::ChatUi(Action::ImageZoomed(ViewerHost::Dialog, Some(percent)))]
                    if *percent > 20_000
            ),
            "{messages:?}"
        );
        assert!(!geometry.fitted());
        let mut redraw = element(0);
        tree.diff(redraw.as_widget_mut());
        assert_eq!(scale(&tree), zoomed);
        assert!(
            tree.children[0]
                .state
                .downcast_ref::<viewer::State>()
                .is_cursor_grabbed()
        );
        let reloaded = Tree::new(element(0).as_widget());
        assert_eq!(scale(&reloaded), zoomed);
        assert!(
            !reloaded.children[0]
                .state
                .downcast_ref::<viewer::State>()
                .is_cursor_grabbed()
        );
        // Fit sets the default zoom, then a new revision has the canvas take it.
        geometry.state.set(viewer::State::default());
        let mut reset = element(1);
        tree.diff(reset.as_widget_mut());
        assert_eq!(scale(&tree), Size::new(200.0, 200.0));
        assert!(
            !tree.children[0]
                .state
                .downcast_ref::<viewer::State>()
                .is_cursor_grabbed()
        );
    }
}
