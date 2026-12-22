//! Draws the comments and their field, at the foot of the page.

use cosmic::{
    Element,
    iced::{
        Alignment, Length,
        keyboard::{Key, key::Named},
        widget::{text::Wrapping, text_editor::Binding},
    },
    widget,
};

use super::{About, Action, Page, Shown, Standing, State, place_label};
use crate::{
    design::{self, space},
    interaction::{RichTip, tooltip},
    ui_controls::{self, Calendar, Icon, icon_button},
};

/// How wide a comment reads well.
const WIDTH: f32 = 724.0;
/// The room comments take from the page before they scroll.
const COMMENTS_HEIGHT: f32 = 220.0;
const FIELD_HEIGHT: f32 = 160.0;

/// Where the comments of a page are drawn.
#[derive(Clone)]
pub struct Context {
    /// The field, which the application gives the keyboard.
    pub field: widget::Id,
    /// Whether the arrows go on through a list from here.
    pub walks: bool,
    pub modal_open: bool,
}

impl State {
    /// The comments kept with `about` and the field for another.
    pub fn view<'a>(&'a self, about: &About, context: Context) -> Element<'a, Action> {
        let page = self.pages.get(&about.key);
        let mut parts = widget::column::with_capacity(4).spacing(space::S);
        if let Some(page) = page {
            parts = parts
                .push_maybe(page.comments(context.modal_open))
                .push_maybe(page.unread(context.modal_open));
        }
        let field = self.field(page, &context);
        parts = parts.push(field);
        if let Some(refusal) = page.and_then(|page| page.refusal) {
            parts = parts.push(warning(refusal));
        }
        widget::container(widget::container(parts).max_width(WIDTH))
            .padding([space::S, space::M])
            .width(Length::Fill)
            .into()
    }

    fn field<'a>(&'a self, page: Option<&'a Page>, context: &Context) -> Element<'a, Action> {
        let content = page
            .and_then(|page| page.text.as_ref())
            .unwrap_or(&self.empty);
        let rewording = page.is_some_and(|page| page.rewording.is_some());
        let walks = context.walks;
        let mut editor = ui_controls::field::editor("Comment", content)
            .id(context.field.clone())
            .placeholder("Comment")
            .height(Length::Shrink)
            .max_height(FIELD_HEIGHT)
            .wrapping(Wrapping::WordOrGlyph)
            .key_binding(move |press| {
                let plain = press.modifiers.is_empty();
                match press.key {
                    Key::Named(Named::Enter) if plain => Some(Binding::Custom(Action::Keep)),
                    Key::Named(Named::ArrowDown) if plain && walks => {
                        Some(Binding::Custom(Action::Step(1)))
                    }
                    Key::Named(Named::ArrowUp) if plain && walks => {
                        Some(Binding::Custom(Action::Step(-1)))
                    }
                    Key::Named(Named::Escape) => Some(Binding::Sequence(vec![
                        Binding::Unfocus,
                        Binding::Custom(Action::Leave),
                    ])),
                    _ => Binding::from_key_press(press),
                }
            });
        if !context.modal_open {
            editor = editor.on_action(Action::Edit);
        }
        let mut row = widget::row::with_capacity(3)
            .push(widget::container(editor).width(Length::Fill))
            .spacing(space::S)
            .align_y(Alignment::End);
        if rewording {
            row = row.push(
                ui_controls::button::quiet("Cancel")
                    .on_press_maybe((!context.modal_open).then_some(Action::StopRewording)),
            );
        }
        if !content.text().trim().is_empty() {
            let mut tip = RichTip::new("Kept with this pull request in cagents")
                .shortcut("Enter")
                .note("Nothing is posted on GitHub.");
            if walks {
                tip = tip.note("Down also goes on to the next.");
            }
            row = row.push(tooltip(
                ui_controls::button::primary(if rewording { "Save" } else { "Comment" })
                    .on_press_maybe((!context.modal_open).then_some(Action::Keep)),
                tip,
            ));
        }
        row.into()
    }
}

impl Page {
    fn comments(&self, modal_open: bool) -> Option<Element<'_, Action>> {
        let shown = self.shown();
        if shown.is_empty() {
            return None;
        }
        let now = Calendar::now();
        let rows = shown
            .into_iter()
            .map(|shown| self.comment(shown, &now, modal_open));
        // Held at its end, where the newest is.
        let comments = widget::scrollable(
            widget::container(widget::column::with_children(rows.collect()).spacing(space::XS))
                .padding(design::with_vertical_rail(0.0.into())),
        )
        .anchor_bottom()
        .class(cosmic::style::iced::Scrollable::Minimal)
        .width(Length::Fill)
        .height(Length::Shrink);
        Some(
            widget::container(comments)
                .max_height(COMMENTS_HEIGHT)
                .into(),
        )
    }

    fn comment<'a>(
        &self,
        shown: Shown<'a>,
        now: &Calendar,
        modal_open: bool,
    ) -> Element<'a, Action> {
        let id = shown.id;
        let mut said = widget::column::with_capacity(3).spacing(space::XXS);
        if let Some(place) = shown
            .kept
            .and_then(|comment| comment.place.as_ref())
            .and_then(place_label)
        {
            said = said.push(design::caption(place).wrapping(Wrapping::WordOrGlyph));
        }
        said = said.push(design::transcript(shown.text).wrapping(Wrapping::WordOrGlyph));
        if let Standing::Failed(error) = shown.standing {
            said = said.push(
                widget::row::with_children(vec![
                    warning(format!(
                        "Not {} yet. {}",
                        if shown.removing { "deleted" } else { "saved" },
                        design::failure_cause(error)
                    )),
                    ui_controls::button::quiet("Try again")
                        .compact()
                        .on_press_maybe((!modal_open).then_some(Action::Again))
                        .into(),
                ])
                .spacing(space::S)
                .align_y(Alignment::Center),
            );
        }
        let aside: Option<Element<'a, Action>> = match (shown.standing, shown.kept) {
            (Standing::Kept, Some(comment)) if !comment.waits() => {
                Some(design::caption("Given to an agent").into())
            }
            (Standing::Kept, Some(comment)) => ui_controls::timestamp_ms(comment.at_unix_ms)
                .map(|at| ui_controls::time_caption(now, at)),
            _ => None,
        };
        let changes = !modal_open && shown.standing != Standing::Keeping;
        let rewording = self.rewording.is_some_and(|rewording| rewording.id == id);
        widget::container(
            widget::row::with_capacity(4)
                .push(widget::container(said).width(Length::Fill))
                .push_maybe(aside)
                .push(
                    widget::row::with_children(vec![
                        icon_button(Icon::Edit, "Edit")
                            .selected(rewording)
                            .on_press_maybe((changes && !rewording).then_some(Action::Reword(id)))
                            .into(),
                        icon_button(Icon::Delete, "Delete")
                            .on_press_maybe(changes.then_some(Action::Remove(id)))
                            .into(),
                    ])
                    .spacing(space::XXS),
                )
                .spacing(space::S)
                .align_y(Alignment::Center),
        )
        .padding([space::XS, space::XS, space::XS, space::M])
        .width(Length::Fill)
        .class(design::surface(
            Some(design::raised),
            [design::RADIUS_M; 4],
            false,
        ))
        .into()
    }

    /// Says that the comments couldn't be read, unless one of them already
    /// says that the daemon can't be reached.
    fn unread(&self, modal_open: bool) -> Option<Element<'_, Action>> {
        let error = self.unread.as_deref()?;
        if self.writes.iter().any(|write| write.error.is_some()) {
            return None;
        }
        Some(
            widget::row::with_children(vec![
                warning(design::failure_parts(error).0.to_owned()),
                ui_controls::button::quiet("Try again")
                    .compact()
                    .on_press_maybe((!modal_open).then_some(Action::Again))
                    .into(),
            ])
            .spacing(space::S)
            .align_y(Alignment::Center)
            .into(),
        )
    }
}

fn warning<'a>(text: impl Into<std::borrow::Cow<'a, str>> + 'a) -> Element<'a, Action> {
    design::caption(text)
        .class(cosmic::theme::Text::Custom(design::warning_text))
        .wrapping(Wrapping::WordOrGlyph)
        .width(Length::Fill)
        .into()
}
