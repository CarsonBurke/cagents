//! The plan an agent keeps, which its inspector's Plan section lists.
//!
//! A plan says where the whole job stands, not what is happening now, so it
//! is consulted beside the conversation rather than laid over it. What is
//! left leads, the step in hand first, and what is finished folds behind its
//! count. While the inspector is closed, its toggle says how far along the
//! plan is; see [`PlanSign`].

use super::*;
use crate::app::pane_inspector::PlanSign;

/// The hollow ring marking a pending step, sized to match the optical weight
/// of the check glyph beside it.
pub(super) const PENDING_RING: f32 = 10.0;
const PENDING_STROKE: f32 = 1.5;

/// A step of a plan reads in at most this many lines; past them its last
/// fades out, so one long step does not push the rest out of sight.
const PLAN_STEP_LINES: usize = 2;

/// The control ID of the row a plan's finished steps fold behind.
pub(super) const PLAN_FINISHED_CONTROL: &str = "chat-plan-finished";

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

    fn view<'a>(self) -> Element<'a, Message> {
        let tinted =
            |icon: Icon, tone: fn(&cosmic::Theme) -> iced::Color| -> Element<'a, Message> {
                widget::icon(icon.handle())
                    .size(design::LEADING_ICON_SIZE)
                    .class(cosmic::theme::Svg::Custom(std::rc::Rc::new(move |theme| {
                        cosmic::iced::widget::svg::Style {
                            color: Some(tone(theme)),
                        }
                    })))
                    .into()
            };
        match self {
            Self::Check => tinted(Icon::Check, design::success_color),
            Self::Spinner => crate::ui_controls::activity_spinner(
                f32::from(design::LEADING_ICON_SIZE),
                design::accent_color,
            ),
            Self::Pointer => tinted(Icon::ChevronRight, design::accent_color),
            Self::Ring => widget::container(widget::Space::new())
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
        }
    }
}

/// One step on the inspector's list grid: its marker in the icon column, on
/// the first line of its text. A step of one line is as tall as a dense row.
pub(super) fn plan_step_row(step: &chat::PlanStep, working: bool) -> Element<'_, Message> {
    let text = crate::ui_controls::fade_text(step.text.as_str())
        .lines(PLAN_STEP_LINES)
        .width(Length::Fill);
    let text: Element<'_, Message> = if step.status == chat::PlanState::Done {
        // What is finished is context for what is left: muted, and struck
        // through so it reads as done without its check.
        text.struck()
            .class(cosmic::theme::Text::Custom(design::muted_text))
            .into()
    } else {
        text.into()
    };
    let text = if step.text.chars().count() > 48 || step.text.contains('\n') {
        crate::interaction::tooltip(text, step.text.as_str())
    } else {
        text
    };
    let line = design::line_body();
    widget::container(
        widget::row::with_children(vec![
            widget::container(PlanMarker::of(step.status, working).view())
                .center_x(design::list::ICON)
                .center_y(line)
                .into(),
            text,
        ])
        .spacing(design::list::GAP),
    )
    .padding([
        ((design::DENSE_ROW_HEIGHT - line) / 2.0).max(0.0),
        design::list::INSET,
    ])
    .width(Length::Fill)
    .into()
}

impl Runtime {
    /// Whether the conversation has a plan to show, and if so whether the
    /// agent is at work on its step in hand;
    /// [`chat::Snapshot::pinned_plan`] says for how long it has.
    pub(in crate::app::chat_ui) fn plan_shown(&self) -> Option<bool> {
        self.snapshot.pinned_plan(self.plan_turn)
    }

    /// How many steps of the plan are done, and of how many, while the
    /// inspector has one to list.
    pub(in crate::app) fn plan_listed(&self) -> Option<(usize, usize)> {
        self.plan_shown()?;
        let plan = &self.snapshot.plan;
        let done = plan
            .iter()
            .filter(|step| step.status == chat::PlanState::Done)
            .count();
        Some((done, plan.len()))
    }

    /// What the closed inspector's toggle says of the plan, while steps of
    /// it are left.
    pub(in crate::app) fn plan_sign(&self) -> Option<PlanSign> {
        let (done, of) = self.plan_listed()?;
        let plan = &self.snapshot.plan;
        let step = plan
            .iter()
            .find(|step| step.status == chat::PlanState::Active)
            .or_else(|| {
                plan.iter()
                    .find(|step| step.status == chat::PlanState::Pending)
            })?;
        Some(PlanSign {
            done,
            of,
            step: crate::hidden_text::shown_line(&step.text).into_owned(),
        })
    }

    /// The Plan section's rows: the step in hand and what is left, then one
    /// row that shows or folds the finished ones.
    ///
    /// A step keeps its row's state as others finish and move it, so a plan
    /// that changes often lays out only the step that did.
    pub(in crate::app) fn plan_view(&self) -> Element<'_, Message> {
        let target = self.target;
        let working = self.plan_shown().unwrap_or(false);
        let key = |part: &[u8], index: usize| -> [u8; 32] {
            *blake3::Hasher::new()
                .update(part)
                .update(&index.to_le_bytes())
                .finalize()
                .as_bytes()
        };
        let plan = &self.snapshot.plan;
        let steps = |done: bool| {
            plan.iter()
                .enumerate()
                .filter(move |(_, step)| (step.status == chat::PlanState::Done) == done)
                .map(move |(index, step)| (key(b"step\0", index), plan_step_row(step, working)))
        };
        let mut rows: Vec<_> = steps(false).collect();
        let done = plan.len() - rows.len();
        if done > 0 {
            let shown = self.plan_finished_shown;
            rows.push((
                key(b"finished\0", 0),
                crate::ui_controls::list_row(None, format!("{done} done"))
                    .icon_element(PlanMarker::Check.view())
                    .trailing(agents::end_chevron(if shown {
                        Icon::ChevronDown
                    } else {
                        Icon::ChevronRight
                    }))
                    .name(format!(
                        "{done} finished {}, {}",
                        if done == 1 { "step" } else { "steps" },
                        if shown { "shown" } else { "hidden" }
                    ))
                    .id(card_control_id(target.card, PLAN_FINISHED_CONTROL))
                    .dense()
                    .on_press(action(Action::PlanFinished(target, !shown)))
                    .into(),
            ));
            if shown {
                rows.extend(steps(true));
            }
        }
        widget::container(crate::interaction::keyed_list_rows_with_spacing(rows, 0.0))
            .padding(design::list::scroll_padding(space::XS))
            .width(Length::Fill)
            .into()
    }
}
