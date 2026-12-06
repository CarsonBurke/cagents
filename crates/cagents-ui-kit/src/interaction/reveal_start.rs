//! Scroll whatever scrollable holds a region so the region's start is in
//! view, when its content was replaced and the reader is now past it.
use cosmic::iced::advanced::widget::{Id, Operation, operation};
use cosmic::iced::{Rectangle, Task, Vector};

/// Scrolls the innermost scrollable around each widget with `target`'s ID
/// so that widget's top edge shows, only when it is above or below the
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
        targets: Vec::new(),
    })
}

/// A scrollable seen on the way down: its ID, its viewport, its content
/// and how far it is scrolled.
#[derive(Clone)]
struct Seen {
    id: Option<Id>,
    bounds: Rectangle,
    content: Rectangle,
    translation: Vector,
}

struct Find {
    target: Id,
    scrollables: Vec<Seen>,
    targets: Vec<Rectangle>,
}

impl Find {
    /// The offset to scroll each scrollable to, by ID: for each target,
    /// the innermost scrollable whose content holds its start, if that
    /// start is out of its view.
    fn offsets(&self) -> Vec<(Id, f32)> {
        let mut offsets: Vec<(Id, f32)> = Vec::new();
        for target in &self.targets {
            let Some(holder) = self
                .scrollables
                .iter()
                .filter(|seen| {
                    seen.content.y <= target.y
                        && target.y < seen.content.y + seen.content.height.max(1.0)
                        && seen.content.x <= target.x
                        && target.x < seen.content.x + seen.content.width.max(1.0)
                })
                .min_by(|a, b| a.content.height.total_cmp(&b.content.height))
            else {
                continue;
            };
            let Some(id) = holder.id.clone() else {
                continue;
            };
            if let Some(offset) = start_offset(holder, *target)
                && !offsets.iter().any(|(seen, _)| *seen == id)
            {
                offsets.push((id, offset));
            }
        }
        offsets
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
        operate(self);
    }

    fn container(&mut self, id: Option<&Id>, bounds: Rectangle) {
        if id == Some(&self.target) {
            self.targets.push(bounds);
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
    }

    fn finish(&self) -> operation::Outcome<T> {
        let offsets = self.offsets();
        if offsets.is_empty() {
            operation::Outcome::None
        } else {
            operation::Outcome::Chain(Box::new(ScrollTo { offsets }))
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
