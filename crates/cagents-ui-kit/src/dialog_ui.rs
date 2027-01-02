//! Generic dialog rendering. Callers own surface identities and confirmation policy.

use cosmic::{
    Element,
    iced::{self, Length, Padding},
    widget,
};

use crate::design::{self, space};

/// A single flat surface for a dialog. Opaque content consumes
/// clicks in its padding before they can reach the dismissible backdrop.
///
/// Like every surface here it is solid in a frosted theme too: the window
/// behind a dialog isn't blurred, so it would read through the dialog's text.
pub fn surface<'a, M: 'a>(content: impl Into<Element<'a, M>>, max_width: f32) -> Element<'a, M> {
    crate::interaction::opaque(
        widget::container(content)
            .class(cosmic::theme::Container::Dialog(true))
            .padding(space::L)
            .width(Length::Fill)
            .max_width(max_width),
    )
}

/// The corners of [`cosmic::theme::Container::Dialog`] at the theme's roundest.
const DIALOG_RADIUS: f32 = 16.0;

/// What scrolls a dialog's content or a list in it. The content lies against
/// its sides, and it leaves the focus ring of a control there whole.
fn scroller<'a, M: 'a>(
    content: Element<'a, M>,
    scrollbar: iced::widget::scrollable::Scrollbar,
) -> iced::widget::Scrollable<'a, M, cosmic::Theme, cosmic::Renderer> {
    widget::scrollable(content)
        .direction(iced::widget::scrollable::Direction::Vertical(scrollbar))
        .overhang(crate::ui_controls::FOCUS_RING_REACH)
        .width(Length::Fill)
}

/// The side padding of a dialog whose body scrolls.
const SIDES: Padding = Padding {
    top: 0.0,
    bottom: 0.0,
    ..around_scrolling(space::L)
};

/// The padding of a surface around [`scrolling_with_actions`] that holds its
/// content `inset` from every side. What scrolls runs to the surface's trailing
/// border, where its scrollbar lies, and each part keeps the rest of that
/// side's inset itself.
pub const fn around_scrolling(inset: f32) -> Padding {
    Padding {
        top: inset,
        bottom: inset,
        left: inset,
        right: design::BORDER_WIDTH,
    }
}

/// A part of a surface padded by [`around_scrolling`] with the same `inset`,
/// which holds it off the trailing side too. The parts end in line, as far
/// from that side as from the leading one, and the scrollbar's rail lies in
/// what is left free.
///
/// It keeps the dialog's text color: cosmic's default container would set
/// the window background's instead, dimming everything inside.
fn held_off<'a, M: 'a>(
    content: impl Into<Element<'a, M>>,
    inset: f32,
    padding: Padding,
) -> widget::Container<'a, M, cosmic::Theme> {
    debug_assert!(inset - design::BORDER_WIDTH >= design::SCROLLBAR_GUTTER);
    widget::container(content)
        .padding(Padding {
            right: inset - design::BORDER_WIDTH,
            ..padding
        })
        .class(design::transparent())
}

/// A list inside a dialog's body that scrolls on its own once it is taller
/// than `max_height`, fading into the dialog at its edges. Its scrollbar runs
/// along the body's trailing edge. Like the body around it, it keeps the
/// dialog's text color.
pub fn scrolled_region<'a, M: 'a>(
    content: impl Into<Element<'a, M>>,
    max_height: f32,
) -> Element<'a, M> {
    widget::container(crate::interaction::overflow_fade_y(
        crate::interaction::reveal_focus(scroller(
            widget::container(content)
                .padding(design::with_vertical_rail(Padding::ZERO))
                .class(design::transparent())
                .into(),
            design::scrollbar(),
        )),
        design::dialog_base,
    ))
    .width(Length::Fill)
    .max_height(max_height)
    .class(cosmic::theme::Container::custom(|_| Default::default()))
    .into()
}

/// A [`surface`] whose whole body scrolls when the window is too short for
/// it. `height` is the dialog's own: `Shrink` to fit its content, or `Fill`
/// to take `max_height` whatever it holds.
///
/// The viewport runs to the dialog's border, so content leaves through the
/// dialog's edge and fades into it, rather than being cut off a padding's
/// width short of it: the vertical padding scrolls with the content. The fade
/// is as wide as the content, which the sides' insets hold clear of the rounded
/// corners, and the scrollbar lies along the trailing border.
pub fn scrolling_surface<'a, M: 'a>(
    content: impl Into<Element<'a, M>>,
    max_width: f32,
    max_height: f32,
    height: Length,
) -> Element<'a, M> {
    let edge = space::L - design::BORDER_WIDTH;
    crate::interaction::opaque(
        widget::container(crate::interaction::overflow_fade_y_short(
            scroller(
                held_off(
                    content,
                    space::L,
                    Padding {
                        top: edge,
                        bottom: edge,
                        ..Padding::ZERO
                    },
                )
                .into(),
                design::scrollbar_in_frame(DIALOG_RADIUS),
            )
            .height(height),
            design::dialog_base,
            space::L - design::BORDER_WIDTH,
        ))
        .class(cosmic::theme::Container::Dialog(true))
        .padding(Padding {
            top: design::BORDER_WIDTH,
            bottom: design::BORDER_WIDTH,
            ..SIDES
        })
        .width(Length::Fill)
        .height(height)
        .max_width(max_width)
        .max_height(max_height),
    )
}

/// A [`scrolling_surface`] whose closing `actions` stay below the body,
/// always in reach: when the window is too short for the whole dialog, only
/// the body gives up height and scrolls. The dialog fits its content up to
/// `max_height`.
///
/// The viewport runs from the dialog's top border down to the actions, so
/// content fades into the gap above them; the gap and the top padding scroll
/// with the content.
pub fn scrolling_surface_with_actions<'a, M: 'a>(
    content: impl Into<Element<'a, M>>,
    actions: impl Into<Element<'a, M>>,
    max_width: f32,
    max_height: f32,
) -> Element<'a, M> {
    surface_with_actions(None, content, actions, max_width, max_height, None)
}

/// A [`scrolling_surface_with_actions`] whose `head` stays above what
/// scrolls, for a question about more than fits: what is being answered is in
/// view for as long as the answers are.
pub fn headed_scrolling_surface_with_actions<'a, M: 'a>(
    head: impl Into<Element<'a, M>>,
    content: impl Into<Element<'a, M>>,
    actions: impl Into<Element<'a, M>>,
    max_width: f32,
    max_height: f32,
) -> Element<'a, M> {
    surface_with_actions(
        Some(head.into()),
        content,
        actions,
        max_width,
        max_height,
        None,
    )
}

/// A [`scrolling_surface_with_actions`], beneath `head` if it has one, whose
/// surface carries `id`.
fn surface_with_actions<'a, M: 'a>(
    head: Option<Element<'a, M>>,
    content: impl Into<Element<'a, M>>,
    actions: impl Into<Element<'a, M>>,
    max_width: f32,
    max_height: f32,
    id: Option<widget::Id>,
) -> Element<'a, M> {
    let top = space::L - design::BORDER_WIDTH;
    let (above, scrollbar) = if head.is_some() {
        (space::M, design::scrollbar())
    } else {
        (top, design::scrollbar_in_frame(DIALOG_RADIUS))
    };
    let body = crate::interaction::footed(
        fading_scroll(
            content,
            space::L,
            Padding {
                top: above,
                bottom: space::M,
                ..Padding::ZERO
            },
            design::dialog_base,
            Length::Shrink,
            scrollbar,
        ),
        held_off(actions, space::L, Padding::ZERO).width(Length::Fill),
    );
    let surface = widget::container(match head {
        Some(head) => widget::column::with_children(vec![
            held_off(
                head,
                space::L,
                Padding {
                    top,
                    ..Padding::ZERO
                },
            )
            .width(Length::Fill)
            .into(),
            body,
        ])
        .into(),
        None => body,
    })
    .class(cosmic::theme::Container::Dialog(true))
    .padding(Padding {
        top: design::BORDER_WIDTH,
        bottom: space::L,
        ..SIDES
    })
    .width(Length::Fill)
    .max_width(max_width)
    .max_height(max_height);
    crate::interaction::opaque(match id {
        Some(id) => surface.id(id),
        None => surface,
    })
}

/// `content` above the `actions` that close it, which stay whole and in
/// reach: when the space is too short for both, only the content gives up
/// height and scrolls, fading at its edges into `fill`, the surface behind
/// it. `padding` is above and below the content and scrolls with it. The pair
/// is as tall as its parts, so short content leaves no gap above the actions.
/// It belongs in a surface padded by [`around_scrolling`] with the same
/// `inset`.
pub fn scrolling_with_actions<'a, M: 'a>(
    content: impl Into<Element<'a, M>>,
    actions: impl Into<Element<'a, M>>,
    inset: f32,
    padding: Padding,
    fill: fn(&cosmic::Theme) -> iced::Color,
) -> Element<'a, M> {
    crate::interaction::footed(
        fading_scroll(
            content,
            inset,
            padding,
            fill,
            Length::Shrink,
            design::scrollbar(),
        ),
        held_off(actions, inset, Padding::ZERO).width(Length::Fill),
    )
}

/// [`scrolling_with_actions`] that takes the whole height, with the actions
/// at the bottom of it: for a window whose content changes, where they would
/// otherwise move with it.
pub fn scrolling_with_actions_at_bottom<'a, M: 'a>(
    content: impl Into<Element<'a, M>>,
    actions: impl Into<Element<'a, M>>,
    inset: f32,
    padding: Padding,
    fill: fn(&cosmic::Theme) -> iced::Color,
) -> Element<'a, M> {
    // A column measures what fills it last, so the actions have their height
    // before the content is given the rest.
    widget::column::with_children(vec![
        fading_scroll(
            content,
            inset,
            padding,
            fill,
            Length::Fill,
            design::scrollbar(),
        ),
        held_off(actions, inset, Padding::ZERO)
            .width(Length::Fill)
            .into(),
    ])
    .width(Length::Fill)
    .height(Length::Fill)
    .into()
}

fn fading_scroll<'a, M: 'a>(
    content: impl Into<Element<'a, M>>,
    inset: f32,
    padding: Padding,
    fill: fn(&cosmic::Theme) -> iced::Color,
    height: Length,
    scrollbar: iced::widget::scrollable::Scrollbar,
) -> Element<'a, M> {
    crate::interaction::overflow_fade_y_short(
        // Tab to a field below the fold brings it into view.
        crate::interaction::reveal_focus(
            scroller(held_off(content, inset, padding).into(), scrollbar).height(height),
        ),
        fill,
        inset - design::BORDER_WIDTH,
    )
}

/// How tall a dialog with closing actions grows before its body scrolls,
/// in a window with room for it.
pub const MAX_HEIGHT: f32 = 640.0;

/// A confirmation identified by `id`: its `content` above the `actions` that
/// answer it, which stay whole and in reach however long the content is
/// (see [`scrolling_surface_with_actions`]). Tab, Shift+Tab and the arrows
/// cycle through its controls without leaving it. Escape and the backdrop
/// dismiss it as every dialog does. Its caller supplies the initial focus policy.
pub fn confirmation_surface<'a, M: 'a>(
    id: widget::Id,
    content: impl Into<Element<'a, M>>,
    actions: impl Into<Element<'a, M>>,
    max_width: f32,
) -> Element<'a, M> {
    tall_confirmation_surface(id, content, actions, max_width, MAX_HEIGHT)
}

/// A [`confirmation_surface`] that grows to `max_height`, rather than
/// [`MAX_HEIGHT`], before its body scrolls: for a question whose content,
/// such as a list of what it affects, is long as a rule.
pub fn tall_confirmation_surface<'a, M: 'a>(
    id: widget::Id,
    content: impl Into<Element<'a, M>>,
    actions: impl Into<Element<'a, M>>,
    max_width: f32,
    max_height: f32,
) -> Element<'a, M> {
    crate::interaction::focus_scope(surface_with_actions(
        None,
        content,
        actions,
        max_width,
        max_height,
        Some(id),
    ))
}

/// A question asked in place: `content`, its answers among it, marked as
/// carrying `id`. Unlike a [`confirmation_surface`] it doesn't hold the
/// keyboard, so Tab can leave it for what it is about; its opener focuses
/// according to its policy, and Escape answers it with its dismissal. A double
/// click on an answer doesn't press what comes back in its place.
pub fn inline_question<'a, M: 'a>(
    id: widget::Id,
    content: impl Into<Element<'a, M>>,
) -> Element<'a, M> {
    crate::interaction::closes_whole(id.clone(), widget::container(content).id(id))
}

/// The closing row every confirmation shares: right-aligned, the dismissal
/// before the committing action, a sibling-control gap apart.
pub fn confirmation_actions<'a, M: 'a>(
    dismiss: impl Into<Element<'a, M>>,
    confirm: impl Into<Element<'a, M>>,
) -> Element<'a, M> {
    confirmation_actions_beside(None, dismiss, confirm)
}

/// [`confirmation_actions`] with `aside`, such as "Don't ask again", at the
/// row's other end.
pub fn confirmation_actions_beside<'a, M: 'a>(
    aside: Option<Element<'a, M>>,
    dismiss: impl Into<Element<'a, M>>,
    confirm: impl Into<Element<'a, M>>,
) -> Element<'a, M> {
    closing_actions(aside, [dismiss.into(), confirm.into()])
}

/// The closing row of any dialog, a question or not: its `answers`
/// right-aligned a sibling-control gap apart, the one that goes forward last.
/// `aside` is at the row's other end: across the dialog from the answers,
/// where a press meant for one of them can't land on it. It takes the width
/// they leave, so a narrow window wraps it rather than squeezing them.
pub fn closing_actions<'a, M: 'a>(
    aside: Option<Element<'a, M>>,
    answers: impl IntoIterator<Item = Element<'a, M>>,
) -> Element<'a, M> {
    let aside = aside.unwrap_or_else(|| iced::widget::Space::new().into());
    let mut row = vec![
        widget::container(aside)
            .width(Length::Fill)
            .class(cosmic::theme::Container::custom(|_| Default::default()))
            .into(),
    ];
    row.extend(answers);
    widget::row::with_children(row)
        .align_y(iced::Alignment::Center)
        .spacing(space::S)
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui_controls::{accessibility_probe::headless_renderer, field};
    use cosmic::iced::{
        Color, Rectangle, Size,
        advanced::{
            Layout, Renderer as _, layout, mouse,
            renderer::{Headless, Style},
            widget::{
                Id, Tree,
                operation::{focusable, scrollable},
            },
        },
    };

    /// The scrollbar's rail takes nothing from the content, which would end
    /// short of the actions and nearer one side of the dialog than the other.
    #[test]
    fn what_scrolls_lines_up_with_what_stands_still() {
        const WIDTH: f32 = 400.0;
        let wide = |name: &'static str| -> Element<'static, ()> {
            crate::ui_controls::button::secondary(name)
                .on_press(())
                .width(Length::Fill)
                .into()
        };
        let sides = |dialog: Element<'static, ()>, names: &[&str]| {
            let controls = crate::ui_controls::accessibility_probe::control_bounds(dialog, WIDTH);
            for name in names {
                let (_, bounds) = controls
                    .iter()
                    .find(|(shown, _)| shown == name)
                    .unwrap_or_else(|| panic!("{name} in {controls:?}"));
                assert_eq!(
                    (bounds.x, bounds.x + bounds.width),
                    (space::L, WIDTH - space::L),
                    "{name}"
                );
            }
        };
        sides(
            headed_scrolling_surface_with_actions(
                wide("Head"),
                wide("Body"),
                wide("Answer"),
                WIDTH,
                MAX_HEIGHT,
            ),
            &["Head", "Body", "Answer"],
        );
        sides(
            scrolling_surface(wide("Body"), WIDTH, MAX_HEIGHT, Length::Shrink),
            &["Body"],
        );
    }

    /// A checkbox lies against the side of a dialog, and of a list in it, where
    /// a view that scrolls cuts off whatever reaches outside.
    #[test]
    fn a_focused_checkbox_keeps_its_whole_ring_in_a_list_that_scrolls() {
        const WINDOW: Size<u32> = Size::new(160, 140);
        const INSET: f32 = 20.0;
        let (list, first) = (Id::new("list"), Id::new("first"));
        let rows = widget::column::with_children(vec![
            field::checkbox(false)
                .label("First")
                .id(first.clone())
                .on_toggle(|_| ())
                .into(),
            widget::Space::new().height(Length::Fixed(200.0)).into(),
        ]);
        let mut dialog: Element<'_, ()> = widget::container(
            widget::container(
                scroller(
                    held_off(rows, INSET, Padding::ZERO).into(),
                    design::scrollbar(),
                )
                .id(list.clone()),
            )
            .max_height(80.0),
        )
        .padding(INSET)
        .class(cosmic::theme::Container::custom(|_| Default::default()))
        .into();

        let window = Size::new(WINDOW.width as f32, WINDOW.height as f32);
        let mut renderer = headless_renderer();
        let mut tree = Tree::new(dialog.as_widget());
        let node = dialog.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, window),
        );
        // The first column and the first row of the window the ring or the
        // tile paints, short of the label.
        let mut painted = |scrolled: f32| {
            let widget = dialog.as_widget_mut();
            let layout = Layout::new(&node);
            widget.operate(
                &mut tree,
                layout,
                &renderer,
                &mut focusable::focus::<()>(first.clone()),
            );
            widget.operate(
                &mut tree,
                layout,
                &renderer,
                &mut scrollable::scroll_to::<()>(
                    list.clone(),
                    scrollable::AbsoluteOffset {
                        x: None,
                        y: Some(scrolled),
                    },
                ),
            );
            renderer.reset(Rectangle::with_size(window));
            widget.draw(
                &tree,
                &mut renderer,
                &cosmic::Theme::dark(),
                &Style::default(),
                layout,
                mouse::Cursor::Unavailable,
                &Rectangle::with_size(window),
            );
            let pixels = renderer.screenshot(WINDOW, 1.0, Color::BLACK);
            let lit = |x: u32, y: u32| {
                let at = 4 * (y * WINDOW.width + x) as usize;
                pixels[at..at + 3] != [0, 0, 0]
            };
            let columns = 0..INSET as u32 + 20;
            let row = (0..WINDOW.height).find(|y| columns.clone().any(|x| lit(x, *y)));
            let column = columns
                .clone()
                .find(|x| (0..WINDOW.height).any(|y| lit(*x, y)));
            (column, row)
        };

        // The tile is one pixel down in its line, and its ring two outside it.
        assert_eq!(painted(0.0), (Some(18), Some(19)));
        // What is scrolled away stays cut off, though the sides stay whole.
        assert_eq!(painted(6.0), (Some(18), Some(20)));
    }
}
