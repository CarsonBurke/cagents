//! The mark that leads an answer in a list of them, where the whole row is
//! what gets pressed.

use cosmic::Element;

use super::{Choice, checkbox, choice_radio, decorative};

/// The mark of one answer: a radio button's ring where only one can be
/// chosen, a checkbox's tile where `several` can. Both take the same square,
/// `chosen` or not, so a list of answers keeps one left edge and shows before
/// anything is chosen how many it takes.
///
/// The row is the control. It carries the answer's name and state, so the
/// mark is no target, no Tab stop and nothing assistive technology hears.
pub fn option_mark<'a, Message: Clone + 'a>(chosen: bool, several: bool) -> Element<'a, Message> {
    decorative(if several {
        checkbox::mark(chosen)
    } else {
        choice_radio::mark(if chosen { Choice::Chosen } else { Choice::Off })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui_controls::accessibility_probe::headless_renderer;
    use cosmic::iced::{
        Size,
        advanced::{Layout, layout, mouse, widget::Tree},
    };

    #[test]
    fn every_mark_takes_the_same_square_and_says_nothing_of_its_own() {
        let renderer = headless_renderer();
        for (chosen, several) in [(false, false), (true, false), (false, true), (true, true)] {
            let mut mark: Element<'_, ()> = option_mark(chosen, several);
            let mut tree = Tree::new(mark.as_widget());
            let limits = layout::Limits::new(Size::ZERO, Size::new(200.0, 100.0));
            let node = mark.as_widget_mut().layout(&mut tree, &renderer, &limits);
            assert_eq!(
                node.size(),
                Size::new(16.0, 16.0),
                "chosen: {chosen}, several: {several}"
            );
            let heard =
                mark.as_widget()
                    .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
            assert!(heard.root().is_empty() && heard.children().is_empty());
        }
    }
}
