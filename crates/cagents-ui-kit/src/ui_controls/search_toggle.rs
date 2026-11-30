//! A pane's filter that rests as a search button and opens in place into a
//! search field.
//!
//! A toolbar keeps its room for its title and controls until the user wants
//! to filter. The button names the Find chord; pressing it, or the chord,
//! opens a [`field::search`] where the button was, ending where it ended, and
//! gives it the keyboard. While the field holds text it stays open, so a
//! filter hiding rows never hides itself; left empty, it folds back into the
//! button. Escape clears it and returns the keyboard to the button.

use std::borrow::Cow;

use cosmic::{
    Element,
    iced::{Alignment, Length},
    widget,
};

use super::{Icon, field, icon_button};

/// The widest an open filter grows: room for a few words, without taking
/// the toolbar.
pub const WIDTH: f32 = 280.0;

/// What the user did to a [`SearchToggle`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// The button, Find, or a click into the field: open it and focus it.
    Open,
    Input(String),
    /// The keyboard or a click left the field.
    Left,
    /// The field's clear control.
    Clear,
    /// Escape in the field.
    Close,
}

/// The widget ids of a filter's button and field, which the keyboard moves
/// between.
#[derive(Debug, Clone, Copy)]
pub struct Ids {
    pub button: &'static str,
    pub field: &'static str,
}

/// A filter's query and whether its field is open.
#[derive(Debug, Default)]
pub struct SearchToggle {
    query: String,
    open: bool,
}

impl SearchToggle {
    pub fn query(&self) -> &str {
        &self.query
    }

    /// Whether the field shows rather than the button: while it is open or
    /// holds text.
    pub fn shown(&self) -> bool {
        self.open || !self.query.is_empty()
    }

    /// Folds an empty field whose view went away, and with it the blur that
    /// would have folded it.
    pub fn fold(&mut self) {
        self.open = false;
    }

    /// Applies `event`, returning the control the keyboard moves to.
    pub fn update(&mut self, event: Event, ids: Ids) -> Option<widget::Id> {
        match event {
            Event::Open => {
                self.open = true;
                Some(widget::Id::new(ids.field))
            }
            Event::Input(query) => {
                self.query = query;
                None
            }
            Event::Left => {
                // Text keeps the field shown; without it, nothing does.
                self.open = false;
                if self.query.trim().is_empty() {
                    self.query.clear();
                }
                None
            }
            Event::Clear => {
                // The field stays open and focused, ready for new text,
                // rather than folding away under the pointer.
                self.query.clear();
                self.open = true;
                Some(widget::Id::new(ids.field))
            }
            Event::Close => {
                let shown = self.shown();
                self.query.clear();
                self.open = false;
                shown.then(|| widget::Id::new(ids.button))
            }
        }
    }

    /// The button, or the open field, ending at the right of a `Fill` slot,
    /// so it is the toolbar's one flexible element and opening it moves
    /// nothing else. `label` names the button and is the field's
    /// placeholder; the button sends nothing while `enabled` is false.
    pub fn view<'a, Message: Clone + 'static>(
        &'a self,
        ids: Ids,
        label: impl Into<Cow<'a, str>>,
        enabled: bool,
        shortcuts: &'a crate::settings::KeyboardShortcuts,
        on: impl Fn(Event) -> Message + 'a,
    ) -> Element<'a, Message> {
        let label = label.into();
        let content: Element<'a, Message> = if self.shown() {
            let close = on(Event::Close);
            let mut input = field::search(label, &self.query)
                .id(widget::Id::new(ids.field))
                .on_focus(on(Event::Open))
                .on_unfocus(on(Event::Left))
                .width(Length::Fill);
            if !self.query.is_empty() {
                input = input.trailing_icon(field::clear(on(Event::Clear)));
            }
            let input = input.on_input(move |query| on(Event::Input(query)));
            widget::container(crate::interaction::focused_escape(input, move || {
                close.clone()
            }))
            .max_width(WIDTH)
            .into()
        } else {
            icon_button(Icon::Search, label)
                .shortcut(
                    crate::workspace_widget::GlobalShortcut::FindInPane,
                    shortcuts,
                )
                .id(widget::Id::new(ids.button))
                .on_press_maybe(enabled.then(|| on(Event::Open)))
                .into()
        };
        widget::container(content)
            .align_x(Alignment::End)
            .width(Length::Fill)
            .into()
    }
}

/// The bounds of each focusable control in `element`, laid out `width`
/// wide, whose id is one of `names`.
#[cfg(test)]
pub(crate) fn focusable_bounds<Message>(
    mut element: Element<'_, Message>,
    width: f32,
    names: &[&'static str],
) -> std::collections::HashMap<String, cosmic::iced::Rectangle> {
    use cosmic::iced::advanced::widget::{Id, Operation, Tree, operation::Focusable};
    use cosmic::iced::advanced::{Layout, layout};
    struct Controls<'a> {
        names: &'a [&'static str],
        found: std::collections::HashMap<String, cosmic::iced::Rectangle>,
    }
    impl Operation for Controls<'_> {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
            operate(self);
        }
        fn focusable(
            &mut self,
            id: Option<&Id>,
            bounds: cosmic::iced::Rectangle,
            _: &mut dyn Focusable,
        ) {
            for name in self.names {
                if id == Some(&Id::new(*name)) {
                    self.found.insert((*name).to_owned(), bounds);
                }
            }
        }
    }
    let renderer = super::accessibility_probe::headless_renderer();
    let mut tree = Tree::new(element.as_widget());
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(
            cosmic::iced::Size::ZERO,
            cosmic::iced::Size::new(width, 2000.0),
        ),
    );
    let mut controls = Controls {
        names,
        found: std::collections::HashMap::new(),
    };
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut controls);
    controls.found
}

#[cfg(test)]
mod tests {
    use super::*;

    const IDS: Ids = Ids {
        button: "test.filter.toggle",
        field: "test.filter",
    };

    fn focuses(target: Option<widget::Id>, name: &'static str) -> bool {
        target == Some(widget::Id::new(name))
    }

    #[test]
    fn it_opens_into_a_focused_field_and_folds_back_only_when_empty() {
        let mut filter = SearchToggle::default();
        assert!(!filter.shown());
        assert!(focuses(filter.update(Event::Open, IDS), IDS.field));
        assert!(filter.shown());
        // Left empty, or holding only spaces, it folds into its button.
        filter.update(Event::Input("  ".into()), IDS);
        assert_eq!(filter.update(Event::Left, IDS), None);
        assert!(!filter.shown());
        assert_eq!(filter.query(), "");

        // Text keeps it open after the keyboard leaves.
        filter.update(Event::Open, IDS);
        filter.update(Event::Input("login".into()), IDS);
        filter.update(Event::Left, IDS);
        assert!(filter.shown());
        // Its view going away folds only an empty field.
        filter.fold();
        assert!(filter.shown());

        // Clearing keeps it open and focused, ready for new text.
        assert!(focuses(filter.update(Event::Clear, IDS), IDS.field));
        assert!(filter.shown());
        assert_eq!(filter.query(), "");

        // Escape clears and folds it, back on its button; a second Escape
        // moves nothing.
        filter.update(Event::Input("board".into()), IDS);
        assert!(focuses(filter.update(Event::Close, IDS), IDS.button));
        assert!(!filter.shown());
        assert_eq!(filter.query(), "");
        assert_eq!(filter.update(Event::Close, IDS), None);
    }
}
