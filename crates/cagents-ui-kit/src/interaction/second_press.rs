//! Keeps the second press of a double click from what replaces a closing
//! question.
//!
//! An answer closes its question as the first press of a double click is
//! released, and what the question covered or stood in place of is drawn where
//! it was. The second press would land there: on the row or button that came
//! up under the pointer, which nobody aimed at.
//!
//! So the window, and each surface drawn over it, remembers its last press and
//! the question it landed in. A press that goes on from it, by the same rule
//! that makes two presses a double click, reaches nothing once that question
//! has gone. Any other press does, however soon it comes, and so does every
//! key.

use std::cell::{Cell, RefCell};

use cosmic::iced::advanced::{
    Clipboard, Layout, Shell, Widget, layout,
    mouse::{self, click},
    overlay, renderer,
    widget::{Id, Operation, Tree, tree},
};
use cosmic::iced::{Event, Length, Rectangle, Size, Vector, time::Instant};
use cosmic::{Element, Renderer, Theme};
use iced_accessibility::A11yTree;

/// `content`, a question or dialog known as `id`, whose closing takes a double
/// click's second press with it. Another question in its place needs another
/// `id`: a press on this one doesn't answer that.
pub fn closes_whole<'a, Message: 'a>(
    id: Id,
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    Element::new(Asked {
        question: Question(id),
        content: content.into(),
    })
}

/// The last press, and the question it landed in.
struct Press {
    click: mouse::Click,
    question: Option<Id>,
}

thread_local! {
    static LAST: RefCell<Option<Press>> = const { RefCell::new(None) };
    /// Whether a press already judged is being passed on.
    static UNDER_WAY: Cell<bool> = const { Cell::new(false) };
}

/// Held while a judged press is passed on, so that the questions it meets note
/// it rather than judge it again.
pub(super) struct UnderWay(());

impl Drop for UnderWay {
    fn drop(&mut self) {
        UNDER_WAY.set(false);
    }
}

pub(super) enum Verdict {
    /// The press goes on from one in a question that has since closed.
    Stray,
    /// The event may be passed on, holding the guard meanwhile if it is a
    /// press.
    Pass(Option<UnderWay>),
}

/// Judges `event` where it enters a surface, or a dialog drawn over one.
/// `asks` tells whether a question is still there.
pub(super) fn judge(
    event: &Event,
    cursor: mouse::Cursor,
    bounds: Rectangle,
    asks: impl FnOnce(&Id) -> bool,
) -> Verdict {
    if UNDER_WAY.get() {
        return Verdict::Pass(None);
    }
    let Some(at) = super::press_position(event, cursor).filter(|at| bounds.contains(*at)) else {
        return Verdict::Pass(None);
    };
    let button = match event {
        Event::Mouse(mouse::Event::ButtonPressed(button)) => *button,
        _ => mouse::Button::Left,
    };
    let last = LAST.take();
    let click = mouse::Click::new_at(at, button, last.as_ref().map(|last| last.click), now());
    // Kept while the presses go on, so a third is no more meant than a second.
    let closed = last
        .and_then(|last| last.question)
        .filter(|question| click.kind() != click::Kind::Single && !asks(question));
    let stray = closed.is_some();
    LAST.set(Some(Press {
        click,
        question: closed,
    }));
    if stray {
        return Verdict::Stray;
    }
    UNDER_WAY.set(true);
    Verdict::Pass(Some(UnderWay(())))
}

/// Whether `question` is in `content`.
pub(super) fn asks<Message>(
    content: &mut Element<'_, Message>,
    tree: &mut Tree,
    layout: Layout<'_>,
    renderer: &Renderer,
    question: &Id,
) -> bool {
    struct Find<'a> {
        question: &'a Id,
        found: bool,
    }
    impl Operation for Find<'_> {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
            operate(self);
        }
        fn custom(&mut self, _id: Option<&Id>, _bounds: Rectangle, state: &mut dyn std::any::Any) {
            self.found |= state
                .downcast_ref::<Question>()
                .is_some_and(|asked| asked.0 == *self.question);
        }
    }
    let mut find = Find {
        question,
        found: false,
    };
    content
        .as_widget_mut()
        .operate(tree, layout, renderer, &mut find);
    find.found
}

#[cfg(not(any(test, feature = "test-support")))]
fn now() -> Instant {
    Instant::now()
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static NOW: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// A clock that only a test's presses move, so that a slow machine doesn't
/// make two of a double click's into separate ones.
#[cfg(any(test, feature = "test-support"))]
fn now() -> Instant {
    let now = NOW.get().map_or_else(Instant::now, |last| {
        last + std::time::Duration::from_millis(1)
    });
    NOW.set(Some(now));
    now
}

/// Lets the time in which a press goes on from the last one pass.
///
/// Presses in one place otherwise go on from each other, even one test's from
/// another's on the same thread.
#[cfg(any(test, feature = "test-support"))]
pub fn outwait_double_click() {
    NOW.set(
        NOW.get()
            .map(|last| last + std::time::Duration::from_millis(400)),
    );
}

/// What a question says of itself to [`asks`].
struct Question(Id);

/// Like the container it stands around, it adds nothing to the widget tree: a
/// question that becomes its outcome in place keeps the state of the controls
/// they share, the keyboard among it.
struct Asked<'a, Message> {
    question: Question,
    content: Element<'a, Message>,
}

impl<Message> Widget<Message, Theme, Renderer> for Asked<'_, Message> {
    fn tag(&self) -> tree::Tag {
        self.content.as_widget().tag()
    }
    fn state(&self) -> tree::State {
        self.content.as_widget().state()
    }
    fn children(&self) -> Vec<Tree> {
        self.content.as_widget().children()
    }
    fn diff(&mut self, tree: &mut Tree) {
        self.content.as_widget_mut().diff(tree);
    }
    fn id(&self) -> Option<Id> {
        self.content.as_widget().id()
    }
    fn set_id(&mut self, id: Id) {
        self.content.as_widget_mut().set_id(id);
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
        self.content.as_widget_mut().layout(tree, renderer, limits)
    }
    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        operation.custom(None, layout.bounds(), &mut self.question);
        self.content
            .as_widget_mut()
            .operate(tree, layout, renderer, operation);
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
        // Drawn over the window rather than in it, a dialog hears a press
        // before the window does, and judges it itself.
        let _under_way = if shell.is_event_captured() {
            None
        } else {
            let verdict = judge(event, cursor, layout.bounds(), |question| {
                self.question.0 == *question
                    || asks(&mut self.content, tree, layout, renderer, question)
            });
            match verdict {
                Verdict::Stray => {
                    shell.capture_event();
                    return;
                }
                Verdict::Pass(under_way) => under_way,
            }
        };
        // A question inside this one notes the press after it.
        if UNDER_WAY.get()
            && !shell.is_event_captured()
            && super::press_position(event, cursor).is_some_and(|at| layout.bounds().contains(at))
        {
            LAST.with_borrow_mut(|last| {
                if let Some(last) = last {
                    last.question = Some(self.question.0.clone());
                }
            });
        }
        self.content.as_widget_mut().update(
            tree, event, layout, cursor, renderer, clipboard, shell, viewport,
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
        self.content
            .as_widget()
            .mouse_interaction(tree, layout, cursor, viewport, renderer)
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
        self.content
            .as_widget()
            .draw(tree, renderer, theme, style, layout, cursor, viewport);
    }
    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, Theme, Renderer>> {
        self.content
            .as_widget_mut()
            .overlay(tree, layout, renderer, viewport, translation)
    }
    fn a11y_nodes(&self, layout: Layout<'_>, tree: &Tree, cursor: mouse::Cursor) -> A11yTree {
        self.content.as_widget().a11y_nodes(layout, tree, cursor)
    }
    fn drag_destinations(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        destinations: &mut cosmic::iced::advanced::clipboard::DndDestinationRectangles,
    ) {
        self.content
            .as_widget()
            .drag_destinations(tree, layout, renderer, destinations);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cosmic::iced::Point;
    use cosmic::iced::advanced::clipboard;
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};

    const AT: Point = Point::new(20.0, 16.0);

    type View = Element<'static, &'static str>;

    fn button(name: &'static str) -> View {
        cosmic::widget::button::text(name).on_press(name).into()
    }

    fn question(name: &'static str) -> View {
        closes_whole(Id::new(name), button(name))
    }

    /// What a click at `at` in `view` publishes.
    fn click(view: View, at: Point) -> Vec<&'static str> {
        let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut ui =
            UserInterface::build(view, Size::new(400.0, 40.0), Cache::new(), &mut renderer);
        let mut published = Vec::new();
        let _ = ui.update(
            &[
                Event::Mouse(mouse::Event::CursorMoved { position: at }),
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            ],
            mouse::Cursor::Available(at),
            &mut renderer,
            &mut clipboard::Null,
            &mut published,
        );
        published
    }

    fn window(content: View) -> View {
        crate::interaction::window_input(content, true)
    }

    #[test]
    fn a_double_click_on_an_answer_reaches_nothing_that_takes_its_place() {
        outwait_double_click();
        assert_eq!(click(window(question("answer")), AT), ["answer"]);
        // Neither the second press nor a third, a pixel off.
        assert!(click(window(button("row")), AT).is_empty());
        let near = Point::new(AT.x + 1.0, AT.y);
        assert!(click(window(button("row")), near).is_empty());
        outwait_double_click();
        assert_eq!(click(window(button("row")), AT), ["row"]);
        // Only a question holds a press back.
        assert_eq!(click(window(button("row")), AT), ["row"]);
    }

    #[test]
    fn a_press_elsewhere_works_however_soon_it_comes() {
        outwait_double_click();
        assert_eq!(click(window(question("answer")), AT), ["answer"]);
        // Still on the row, which is only as wide as its label.
        let elsewhere = Point::new(AT.x + 20.0, AT.y);
        assert_eq!(click(window(button("row")), elsewhere), ["row"]);
        // One that closed nothing goes on in the question as before.
        assert_eq!(click(window(question("answer")), AT), ["answer"]);
        assert_eq!(click(window(question("answer")), AT), ["answer"]);
        outwait_double_click();
    }

    #[test]
    fn a_double_click_does_not_answer_the_question_that_comes_next() {
        let surfaces: [fn(View) -> View; 2] = [window, |dialog| dialog];
        for surface in surfaces {
            outwait_double_click();
            assert_eq!(click(surface(question("first")), AT), ["first"]);
            assert!(click(surface(question("next")), AT).is_empty());
            outwait_double_click();
            assert_eq!(click(surface(question("next")), AT), ["next"]);
        }
        outwait_double_click();
    }

    /// Its controls then keep their state, the keyboard among it, when what
    /// they asked becomes its outcome in place.
    #[test]
    fn a_question_adds_nothing_to_the_widget_tree() {
        fn same(asked: &Tree, plain: &Tree) -> bool {
            asked.tag == plain.tag
                && asked.id.is_some() == plain.id.is_some()
                && asked.children.len() == plain.children.len()
                && asked
                    .children
                    .iter()
                    .zip(&plain.children)
                    .all(|(asked, plain)| same(asked, plain))
        }
        let contents: [fn() -> View; 3] = [
            || button("answer"),
            || cosmic::widget::column::with_children(vec![button("answer")]).into(),
            || cosmic::widget::Space::new().into(),
        ];
        for content in contents {
            let asked = closes_whole(Id::new("asked"), content());
            assert!(same(&Tree::new(&asked), &Tree::new(content())));
        }
    }

    /// A dialog without a surface of its own is drawn over the window, which
    /// hears nothing of a press in it.
    #[test]
    fn a_dialog_over_the_window_closes_whole_too() {
        outwait_double_click();
        assert_eq!(click(question("answer"), AT), ["answer"]);
        assert!(click(window(button("row")), AT).is_empty());
        outwait_double_click();
    }
}
