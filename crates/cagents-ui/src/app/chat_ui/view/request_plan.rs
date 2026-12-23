//! The plan an agent keeps, pinned over its conversation.

use super::*;

/// How wide a plan step's marker is: the check, spinner or pointer before
/// its text, and the empty room a pending step keeps so every step's text
/// starts at one edge.
pub(super) const PLAN_MARKER: f32 = design::LEADING_ICON_SIZE as f32;

/// A step of a plan reads in at most this many lines; past them it ends in
/// an ellipsis, so one long step does not push the rest out of the card.
pub(super) const PLAN_STEP_LINES: usize = 2;

/// Whether `snapshot`'s plan, last changed in `snapshot.plan_turn` (falling
/// back to `fallback_plan_turn` for older daemons, as `turn_generation` counts
/// turns), is pinned over the conversation, and if so whether the agent is at
/// work on its step in hand.
///
/// The plan is pinned through the turn that last changed it. Only that turn
/// is at work on its step in hand: a later one may be about anything else
/// until it changes the plan again. A finished plan is put away once a later
/// turn starts; an unfinished one stays while the next turn runs, which may
/// take it up again, and is put away once a turn has ended without touching
/// it.
pub(in crate::app::chat_ui) fn pinned_plan(
    snapshot: &chat::Snapshot,
    fallback_plan_turn: u64,
) -> Option<bool> {
    let plan = snapshot.plan.as_slice();
    if plan.is_empty() {
        return None;
    }
    let plan_turn = snapshot.plan_turn.unwrap_or(fallback_plan_turn);
    let current = plan_turn == snapshot.turn_generation;
    let finished = plan.iter().all(|step| step.status == chat::PlanState::Done);
    let resumable = !finished
        && snapshot.turn_accepted()
        && snapshot.turn_generation.checked_sub(plan_turn) == Some(1);
    (current || resumable).then(|| current && works_on_plan(snapshot))
}

/// Whether the agent is at work on its plan's step in hand. A turn that
/// ended, or one waiting on the reader, leaves the step pointed at instead:
/// a spinner there would say work goes on that doesn't.
/// A turn kept open only by background commands is not at work on it either.
pub(super) fn works_on_plan(snapshot: &chat::Snapshot) -> bool {
    snapshot.busy
        && !snapshot.waiting
        && snapshot.requests.is_empty()
        && snapshot.detail != chat::WAITING_ON_BACKGROUND_WORK
}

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
    /// A step not yet started, which keeps the marker's room empty.
    None,
}

impl PlanMarker {
    pub(super) fn of(status: chat::PlanState, working: bool) -> Self {
        match status {
            chat::PlanState::Done => Self::Check,
            chat::PlanState::Active if working => Self::Spinner,
            chat::PlanState::Active => Self::Pointer,
            chat::PlanState::Pending => Self::None,
        }
    }
}

/// The pinned plan as a card: a heading with the plan glyph and how many of
/// its steps are done, then each step, done ones checked in the success tone
/// and struck through, the one in hand marked by a spinner while `working`
/// and by a pointer otherwise, and pending ones plain.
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
            PlanMarker::None => widget::Space::new().into(),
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
                .width(PLAN_MARKER)
                .height(design::LINE_BODY)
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
