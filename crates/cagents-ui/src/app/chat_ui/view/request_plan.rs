//! Request decision cards, prompt answering banners, and pinned plan views.

use super::*;

/// A question the provider is waiting on, drawn as the decision the
/// reader is making.
///
/// The question comes first and is set at prose width. The material it
/// refers to - a command, a path, a permission set, a payload - is set as
/// the literal text it is rather than crammed into a caption beside it.
/// The answers are real controls in a deliberate order at the foot of it,
/// which is where a reader looks for the thing they have to do.
///
/// What this replaces was a flat column in which the provider's prose, a
/// blob of JSON, a stray text field and the decisions themselves all had
/// the same weight, so the one thing the reader had to do was the hardest
/// thing on it to find.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::app::chat_ui) enum RequestSurface {
    Transcript,
    /// Shown above the subagent bar while a subagent's transcript is open, so
    /// the card makes clear that the request belongs to the main conversation.
    TranscriptOverSubagent,
    Permissions,
}

/// `noting` while the reader writes the note a refusal can carry.
#[allow(clippy::too_many_arguments)]
pub(in crate::app::chat_ui) fn request_view<'a>(
    target: Target,
    answer_context: &AnswerContext,
    request: &'a chat::Request,
    answers: &'a Answers,
    noting: bool,
    plan: Option<PlanView<'a>>,
    available: bool,
    surface: RequestSurface,
    prompt_answering: Option<crate::prompt_answering_ui::PromptNote>,
) -> Element<'a, Message> {
    // A plan is Markdown to read, not a question with material beside it.
    let (question, context) = if request.kind == chat::RequestKind::Plan {
        ("", "")
    } else {
        question_and_context(&request.description)
    };
    // Announce pending requests where they arrive, even if the controls are
    // temporarily disabled. Opening the permissions view shows them again.
    let live = match surface {
        RequestSurface::Transcript | RequestSurface::TranscriptOverSubagent => Live::Polite,
        RequestSurface::Permissions => Live::Off,
    };
    let mut rows: Vec<Element<'a, Message>> = Vec::new();
    if surface == RequestSurface::TranscriptOverSubagent {
        rows.push(
            design::caption("Main conversation")
                .class(cosmic::theme::Text::Custom(design::muted_text))
                .into(),
        );
    }
    rows.push(
        widget::row::with_children(vec![
            // The same mark the status line and the sidebar show while the
            // agent waits on this request, so they agree about what is
            // holding the conversation up.
            crate::sidebar::attention_mark(
                crate::sidebar::AttentionState::of_activity(request.wait())
                    .expect("a request is a wait"),
                design::ROW_ICON_SIZE,
            ),
            design::heading(request.title.as_str())
                .live(live)
                .width(Length::Fill)
                .into(),
        ])
        .spacing(step::GAP_S)
        .align_y(Alignment::Center)
        .into(),
    );
    if request.kind == chat::RequestKind::Plan {
        rows.push(plan_view(target, request, plan.as_ref()));
    }
    if !question.is_empty() {
        rows.push(
            widget::container(body(question))
                .max_width(design::READABLE_MEASURE)
                .into(),
        );
    }
    if !context.is_empty() {
        // The same monospaced block a command's output is read in, for
        // the same reason: a path, an argv or a diff read as the thing
        // they are only when they are set as text rather than as prose.
        rows.push(step::code_surface(
            context,
            None,
            Some(REQUEST_CONTEXT_CEILING),
            None,
            target,
        ));
    }
    // The box for a refusal's note shows only once the reader asks for it, so
    // an approval stays as short as its question.
    for field in request
        .fields
        .iter()
        .filter(|field| noting || field.id != chat::DENIAL_NOTE)
    {
        rows.push(match &plan {
            _ if field.id == chat::DENIAL_NOTE => {
                denial_note_view(target, answer_context, request, field, answers, available)
            }
            Some(plan) if request.kind == chat::RequestKind::Plan => feedback_view(
                target,
                answer_context,
                request,
                field,
                plan,
                answers,
                available,
            ),
            _ => field_view(target, answer_context, request, field, answers, available),
        });
    }
    for (label, uri) in artifacts::links(request) {
        rows.push(crate::interaction::tooltip(
            widget::button::link(format!(
                "Open artifact: {}",
                Runtime::short_description(&label, 80)
            ))
            .on_press(action(Action::OpenDocument(target, uri.clone()))),
            uri,
        ));
    }
    rows.push(answers_view(
        target,
        answer_context,
        request,
        answers,
        noting,
        available,
        surface,
    ));
    if let Some(note) = prompt_answering {
        rows.push(prompt_answering_view(target, note));
    }
    widget::container(
        widget::column::with_children(rows)
            .spacing(step::GAP_M)
            .width(Length::Fill),
    )
    .class(design::surface(
        Some(design::raised),
        [design::RADIUS_M; 4],
        true,
    ))
    .padding(step::GAP_M)
    .width(Length::Fill)
    .into()
}

/// Whether the automation that answers this session's prompts will answer
/// this one, with the session's own switch for it. Shown only while one is
/// on. A failed change of the switch says why beneath it, since the person
/// pressed it here.
pub(super) fn prompt_answering_view<'a>(
    target: Target,
    note: crate::prompt_answering_ui::PromptNote,
) -> Element<'a, Message> {
    use crate::prompt_answering_ui::PromptReview;
    let name = &note.name;
    if note.review == PromptReview::PersonOnly {
        return design::caption(format!(
            "{name} does not approve requests outside the sandbox"
        ))
        .class(cosmic::theme::Text::Custom(design::muted_text))
        .into();
    }
    let (note_text, switch, enabled) = match note.review {
        PromptReview::Deciding => (
            format!("{name} is deciding this; you can answer first"),
            "Turn off for this session",
            false,
        ),
        PromptReview::Queued => (
            format!("{name} will decide this; you can answer first"),
            "Turn off for this session",
            false,
        ),
        PromptReview::Retrying => (
            format!("{name} couldn't decide this yet and will try again; you can answer first"),
            "Turn off for this session",
            false,
        ),
        PromptReview::Left => (
            format!("{name} left this for you"),
            "Turn off for this session",
            false,
        ),
        PromptReview::Off => (
            format!("{name} is off for this session"),
            "Turn on for this session",
            true,
        ),
        PromptReview::PersonOnly => unreachable!("handled above"),
    };
    let row = widget::row::with_children(vec![
        design::caption(note_text)
            .class(cosmic::theme::Text::Custom(design::muted_text))
            .into(),
        widget::button::link(switch)
            .on_press(action(Action::PromptAnswering(target, enabled)))
            .into(),
    ])
    .spacing(step::GAP_S)
    .align_y(Alignment::Center)
    .wrap();
    match note.error {
        Some(error) => {
            widget::column::with_children(vec![row.into(), design::failure_caption(&error)])
                .spacing(step::GAP_XS)
                .into()
        }
        None => row.into(),
    }
}

/// What a pending plan's request draws beside the request itself.
pub(in crate::app::chat_ui) struct PlanView<'a> {
    /// The plan's Markdown, parsed when it arrived.
    pub(in crate::app::chat_ui) items: &'a [cosmic::widget::markdown::Item],
    /// The plan's fences, highlighted when it was parsed.
    pub(in crate::app::chat_ui) fences: &'a crate::code_fence::Fences,
    /// What the reader is writing should change.
    pub(in crate::app::chat_ui) feedback: &'a text_editor::Content,
    /// How tall the plan may grow before it scrolls.
    pub(in crate::app::chat_ui) ceiling: f32,
    /// Whether Enter alone sends, as it does from the composer.
    pub(in crate::app::chat_ui) enter_sends: bool,
}

/// The plan a request asks the reader to approve, set as its Markdown, in a
/// scroll of its own, so the answers below it stay in reach however long it
/// runs.
pub(super) fn plan_view<'a>(
    target: Target,
    request: &'a chat::Request,
    plan: Option<&PlanView<'a>>,
) -> Element<'a, Message> {
    let ceiling = plan.map_or_else(|| plan_ceilings(f32::INFINITY).1, |plan| plan.ceiling);
    let plan: Element<'a, Message> = match plan.map(|plan| (plan.items, plan.fences)) {
        Some((items, fences)) => {
            let theme = cosmic::theme::active();
            crate::code_fence::view(
                items,
                design::markdown_settings(&theme, design::TEXT_BODY),
                fences,
            )
            .map(move |uri| action(Action::OpenSharedUrl(target, uri.as_str().into())))
        }
        None => body(request.description.trim()),
    };
    widget::container(
        widget::scrollable(
            widget::container(plan)
                .max_width(design::READABLE_MEASURE)
                .padding([step::GAP_S as u16, step::GAP_M as u16]),
        )
        .direction(iced::widget::scrollable::Direction::Vertical(
            design::scrollbar(),
        ))
        .height(Length::Shrink),
    )
    .class(design::surface(
        Some(design::base),
        [design::RADIUS_S; 4],
        true,
    ))
    .max_height(ceiling)
    .width(Length::Fill)
    .into()
}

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
