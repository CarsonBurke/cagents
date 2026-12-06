//! Scroll whatever scrollable holds a region so the region's start is in
//! view, when its content was replaced and the reader is now past it.
use cosmic::iced::advanced::widget::{Id, Operation, operation};
use cosmic::iced::{Rectangle, Task, Vector};

/// Scrolls the innermost vertically scrolling scrollable around each widget
/// with `target`'s ID so that widget's top edge shows, only when it is above or below the
/// view; a start already in view keeps the reader's place. For a region
/// whose content changes wholesale, such as a list turning to its next
/// page, whose rows would otherwise open at the old offset.
///
/// The target is found by its container's ID. Bounds an operation reports
/// are the layout's own, before any scroll, so the target's offset within
/// a scrollable's content needs no translation however deeply it sits.
pub fn reveal_start<Message: Send + 'static>(target: Id) -> Task<Message> {
    cosmic::iced::advanced::widget::operate(Find {
        target,
        scrollables: Vec::new(),
        ancestors: Vec::new(),
        opened: None,
        offsets: Vec::new(),
    })
}

/// A scrollable seen on the way down: its ID, its viewport, its content
/// and how far it is scrolled.
struct Seen {
    id: Option<Id>,
    bounds: Rectangle,
    content: Rectangle,
    translation: Vector,
}

struct Find {
    target: Id,
    scrollables: Vec<Seen>,
    /// The scrollables the walk is inside, outermost first, by index into
    /// `scrollables`.
    ancestors: Vec<usize>,
    /// The scrollable just reported, whose `traverse` comes next: a
    /// scrollable reports itself, then walks what it holds.
    opened: Option<usize>,
    /// The offset to scroll each scrollable to, by ID.
    offsets: Vec<(Id, f32)>,
}

impl Find {
    /// Scrolls the innermost scrollable around `target` that holds its
    /// start vertically, if that start is out of its view. A pane strip
    /// around a card scrolls only sideways, its content no taller than the
    /// card, so it is passed over; a card that doesn't overflow stops the
    /// search rather than handing it to something further out.
    fn reveal(&mut self, target: Rectangle) {
        let Some(holder) = self
            .ancestors
            .iter()
            .rev()
            .map(|index| &self.scrollables[*index])
            .find(|seen| {
                seen.content.y <= target.y && target.y < seen.content.y + seen.content.height
            })
            .filter(|seen| seen.content.height > seen.bounds.height)
        else {
            return;
        };
        let Some(id) = holder.id.clone() else {
            return;
        };
        if let Some(offset) = start_offset(holder, target)
            && !self.offsets.iter().any(|(seen, _)| *seen == id)
        {
            self.offsets.push((id, offset));
        }
    }
}

/// Where `seen` must scroll to show `target`'s start, if it doesn't now.
fn start_offset(seen: &Seen, target: Rectangle) -> Option<f32> {
    let start = target.y - seen.content.y;
    let top = seen.translation.y;
    let bottom = top + seen.bounds.height;
    (start < top || start >= bottom).then_some(start.max(0.0))
}

impl<T: 'static> Operation<T> for Find {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<T>)) {
        let opened = self.opened.take();
        if let Some(index) = opened {
            self.ancestors.push(index);
        }
        operate(self);
        if opened.is_some() {
            self.ancestors.pop();
        }
    }

    fn container(&mut self, id: Option<&Id>, bounds: Rectangle) {
        self.opened = None;
        if id == Some(&self.target) {
            self.reveal(bounds);
        }
    }

    fn scrollable(
        &mut self,
        id: Option<&Id>,
        bounds: Rectangle,
        content: Rectangle,
        translation: Vector,
        _state: &mut dyn operation::Scrollable,
    ) {
        self.scrollables.push(Seen {
            id: id.cloned(),
            bounds,
            content,
            translation,
        });
        self.opened = Some(self.scrollables.len() - 1);
    }

    fn finish(&self) -> operation::Outcome<T> {
        if self.offsets.is_empty() {
            operation::Outcome::None
        } else {
            operation::Outcome::Chain(Box::new(ScrollTo {
                offsets: self.offsets.clone(),
            }))
        }
    }
}

struct ScrollTo {
    offsets: Vec<(Id, f32)>,
}

impl<T> Operation<T> for ScrollTo {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<T>)) {
        operate(self);
    }

    fn scrollable(
        &mut self,
        id: Option<&Id>,
        _bounds: Rectangle,
        _content: Rectangle,
        _translation: Vector,
        state: &mut dyn operation::Scrollable,
    ) {
        if let Some((_, offset)) = self.offsets.iter().find(|(seen, _)| Some(seen) == id) {
            state.scroll_to(operation::scrollable::AbsoluteOffset {
                x: None,
                y: Some(*offset),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cosmic::iced::advanced::{Layout, layout, widget::Tree};
    use cosmic::iced::{Length, Size};
    use cosmic::{Element, widget};

    const VIEW: f32 = 200.0;

    fn id(name: &'static str) -> Id {
        Id::new(name)
    }

    /// A pane strip, scrolling sideways, holding a card whose sections
    /// scroll as one: a capped list of notices, 10 rows, then the target
    /// region of 30 rows. The strip is shorter than the card's content,
    /// and the notices' content runs on past their viewport over the
    /// region's start; only the card holds the region.
    fn view() -> Element<'static, ()> {
        let row = |index: usize| -> Element<'static, ()> {
            widget::text(format!("Row {index}")).height(30).into()
        };
        let notices = widget::scrollable(widget::column::with_children(
            (0..20).map(row).collect::<Vec<_>>(),
        ))
        .id(id("notices"))
        .height(60);
        let region = widget::container(widget::column::with_children(
            (10..40).map(row).collect::<Vec<_>>(),
        ))
        .id(id("region"));
        let mut rows: Vec<Element<'static, ()>> = vec![notices.into()];
        rows.extend((0..10).map(row));
        rows.push(region.into());
        let card = widget::scrollable(widget::column::with_children(rows))
            .id(id("card"))
            .height(VIEW)
            .width(300);
        widget::scrollable(widget::row::with_children(vec![card.into()]))
            .id(id("strip"))
            .direction(cosmic::iced::widget::scrollable::Direction::Horizontal(
                Default::default(),
            ))
            .width(Length::Fill)
            .into()
    }

    struct Harness {
        element: Element<'static, ()>,
        tree: Tree,
        node: layout::Node,
        renderer: cosmic::Renderer,
    }

    impl Harness {
        fn new() -> Self {
            let mut element = view();
            let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
            let mut tree = Tree::new(&element);
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(400.0, VIEW + 20.0)),
            );
            Self {
                element,
                tree,
                node,
                renderer,
            }
        }

        /// Runs `operation` and each operation it chains, as the runtime does.
        fn run(&mut self, operation: Box<dyn Operation<()>>) {
            let mut current = Some(operation);
            while let Some(mut operation) = current.take() {
                self.element.as_widget_mut().operate(
                    &mut self.tree,
                    Layout::new(&self.node),
                    &self.renderer,
                    operation.as_mut(),
                );
                if let operation::Outcome::Chain(next) = operation.finish() {
                    current = Some(next);
                }
            }
        }

        fn scroll_card_to(&mut self, y: f32) {
            self.run(Box::new(operation::scrollable::scroll_to(
                id("card"),
                operation::scrollable::AbsoluteOffset {
                    x: None,
                    y: Some(y),
                },
            )));
        }

        /// The card's offset, the strip's and the notices'.
        fn offsets(&mut self) -> (f32, f32, f32) {
            struct Offsets(Vec<(Id, f32)>);
            impl Operation<()> for Offsets {
                fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<()>)) {
                    operate(self);
                }
                fn scrollable(
                    &mut self,
                    id: Option<&Id>,
                    _bounds: Rectangle,
                    _content: Rectangle,
                    translation: Vector,
                    _state: &mut dyn operation::Scrollable,
                ) {
                    if let Some(id) = id {
                        self.0.push((id.clone(), translation.y));
                    }
                }
            }
            let mut offsets = Offsets(Vec::new());
            self.element.as_widget_mut().operate(
                &mut self.tree,
                Layout::new(&self.node),
                &self.renderer,
                &mut offsets,
            );
            let of = |name| {
                offsets
                    .0
                    .iter()
                    .find(|(seen, _)| *seen == id(name))
                    .map(|(_, y)| *y)
                    .expect("a scrollable")
            };
            (of("card"), of("strip"), of("notices"))
        }

        fn reveal(&mut self) {
            self.run(Box::new(Find {
                target: id("region"),
                scrollables: Vec::new(),
                ancestors: Vec::new(),
                opened: None,
                offsets: Vec::new(),
            }));
        }
    }

    #[test]
    fn the_card_not_the_strip_or_the_notices_scrolls_back_to_a_region_scrolled_past() {
        let mut harness = Harness::new();
        harness.scroll_card_to(800.0);
        assert_eq!(harness.offsets().0, 800.0);
        harness.reveal();
        assert_eq!(harness.offsets(), (360.0, 0.0, 0.0));
    }

    #[test]
    fn a_region_whose_start_shows_keeps_the_readers_place() {
        let mut harness = Harness::new();
        harness.scroll_card_to(250.0);
        harness.reveal();
        assert_eq!(harness.offsets(), (250.0, 0.0, 0.0));
    }

    fn seen(top: f32) -> Seen {
        Seen {
            id: None,
            bounds: Rectangle::new((0.0, 100.0).into(), (200.0, 300.0).into()),
            content: Rectangle::new((0.0, 100.0).into(), (200.0, 1000.0).into()),
            translation: Vector::new(0.0, top),
        }
    }

    fn at(y: f32) -> Rectangle {
        Rectangle::new((0.0, y).into(), (200.0, 400.0).into())
    }

    #[test]
    fn a_start_scrolled_past_comes_back_to_the_top_of_the_view() {
        // Content offset 250; the reader is at 600, below it.
        assert_eq!(start_offset(&seen(600.0), at(350.0)), Some(250.0));
    }

    #[test]
    fn a_start_in_view_keeps_the_readers_place() {
        assert_eq!(start_offset(&seen(100.0), at(350.0)), None);
        assert_eq!(start_offset(&seen(250.0), at(350.0)), None);
    }

    #[test]
    fn a_start_below_the_view_scrolls_down_to_it() {
        assert_eq!(start_offset(&seen(0.0), at(500.0)), Some(400.0));
    }
}
