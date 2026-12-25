//! The plan an agent keeps, pinned over its conversation.

use super::*;

/// How wide a plan step's marker is: the check, spinner, pointer or quiet
/// ring before its text, so every step's text starts at one edge.
pub(super) const PLAN_MARKER: f32 = design::LEADING_ICON_SIZE as f32;

/// The hollow ring marking a pending step, sized to match the optical weight
/// of the check glyph inside [`PLAN_MARKER`].
pub(super) const PENDING_RING: f32 = 10.0;
const PENDING_STROKE: f32 = 1.5;

/// A step of a plan reads in at most this many lines; past them it ends in
/// an ellipsis, so one long step does not push the rest out of the card.
pub(super) const PLAN_STEP_LINES: usize = 2;

/// What stands before a plan step's text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PlanMarker {
    /// A finished step, in the success tone.
    Check,
    /// The step in hand while the agent works on it.
    Spinner,
    /// The step in hand while the agent is not at work: its turn ended, or
    /// it waits on the reader.
    Pointer,
    /// A step not yet started: a quiet hollow ring.
    Ring,
}

impl PlanMarker {
    pub(super) fn of(status: chat::PlanState, working: bool) -> Self {
        match status {
            chat::PlanState::Done => Self::Check,
            chat::PlanState::Active if working => Self::Spinner,
            chat::PlanState::Active => Self::Pointer,
            chat::PlanState::Pending => Self::Ring,
        }
    }
}

/// The pinned plan as a card: a heading with the plan glyph and how many of
/// its steps are done, then each step, done ones checked in the success tone
/// and struck through, the one in hand marked by a spinner while `working`
/// and by a pointer otherwise, and pending ones marked by a quiet hollow ring.
pub(super) fn plan_card<'a>(plan: &'a [chat::PlanStep], working: bool) -> Element<'a, Message> {
    let done = plan
        .iter()
        .filter(|entry| entry.status == chat::PlanState::Done)
        .count();
    let tinted = |icon: Icon, tone: fn(&cosmic::Theme) -> iced::Color| -> Element<'a, Message> {
        widget::icon(icon.handle())
            .size(design::LEADING_ICON_SIZE)
            .class(cosmic::theme::Svg::Custom(std::rc::Rc::new(move |theme| {
                cosmic::iced::widget::svg::Style {
                    color: Some(tone(theme)),
                }
            })))
            .into()
    };
    let progress_label = format!(
        "{done} of {} {} done",
        plan.len(),
        if plan.len() == 1 { "step" } else { "steps" }
    );
    let heading = widget::row::with_children(vec![
        tinted(Icon::Plan, design::muted_icon_color),
        design::body("Plan")
            .font(design::transcript_name_font())
            .width(Length::Fill)
            .into(),
        crate::ui_controls::labelled(
            design::caption(format!("{done} of {}", plan.len())),
            progress_label,
        ),
    ])
    .spacing(step::GAP_S)
    .align_y(Alignment::Center);
    let steps = plan.iter().map(|entry| -> Element<'a, Message> {
        let marker: Element<'a, Message> = match PlanMarker::of(entry.status, working) {
            PlanMarker::Check => tinted(Icon::Check, design::success_color),
            PlanMarker::Spinner => {
                crate::ui_controls::activity_spinner(PLAN_MARKER, design::accent_color)
            }
            PlanMarker::Pointer => tinted(Icon::ChevronRight, design::accent_color),
            PlanMarker::Ring => widget::container(widget::Space::new())
                .width(PENDING_RING)
                .height(PENDING_RING)
                .class(cosmic::theme::Container::custom(|theme| {
                    widget::container::Style {
                        border: iced::Border {
                            color: design::faint_color(theme),
                            width: PENDING_STROKE,
                            radius: (PENDING_RING / 2.0).into(),
                        },
                        ..Default::default()
                    }
                }))
                .into(),
        };
        let lines = iced::advanced::text::EllipsizeHeightLimit::Lines(PLAN_STEP_LINES);
        let text: Element<'a, Message> = if entry.status == chat::PlanState::Done {
            let struck: [iced::widget::text::Span<'a, ()>; 1] =
                [iced::widget::span(entry.text.as_str()).strikethrough(true)];
            // What is finished is context for what is left: muted, and
            // struck through so it reads as done without its check.
            widget::container(
                iced::widget::rich_text(struck)
                    .size(design::TEXT_BODY)
                    .line_height(iced::widget::text::LineHeight::Absolute(
                        design::LINE_BODY.into(),
                    ))
                    .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                    .ellipsize(iced::advanced::text::Ellipsize::End(lines))
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .width(Length::Fill),
            )
            // Rich text keeps its whole paragraph's height under a line
            // limit, so the room is limited to the lines it shows.
            .max_height(design::LINE_BODY * PLAN_STEP_LINES as f32)
            .clip(true)
            .width(Length::Fill)
            .into()
        } else {
            design::body(entry.text.as_str())
                .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                .ellipsize(iced::advanced::text::Ellipsize::End(lines))
                .width(Length::Fill)
                .into()
        };
        let text = if entry.text.chars().count() > 48 || entry.text.contains('\n') {
            crate::interaction::tooltip(text, entry.text.as_str())
        } else {
            text
        };
        widget::row::with_children(vec![
            // The marker sits on the step's first line, not its middle.
            widget::container(marker)
                .center_x(PLAN_MARKER)
                .center_y(design::LINE_BODY)
                .into(),
            text,
        ])
        .spacing(step::GAP_S)
        .into()
    });
    widget::container(
        widget::column::with_children(vec![
            heading.into(),
            widget::scrollable(
                widget::column::with_children(steps.collect::<Vec<_>>())
                    .spacing(step::GAP_XS)
                    .padding(design::with_vertical_rail(iced::Padding::ZERO)),
            )
            .direction(iced::widget::scrollable::Direction::Vertical(
                design::scrollbar(),
            ))
            .into(),
        ])
        .spacing(step::GAP_S),
    )
    .padding(iced::Padding::from([step::GAP_S, step::GAP_M]))
    .max_height(PLAN_CEILING)
    .class(design::surface(
        Some(design::raised),
        [design::RADIUS_M; 4],
        true,
    ))
    .width(Length::Fill)
    .into()
}
