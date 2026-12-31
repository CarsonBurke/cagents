//! Rendering a turn's activity as a strip of steps.
//!
//! The surface this replaces gave every transcript item the same weight: a
//! provider-named heading, a row of twelve unconditional icon controls, and a
//! body. A turn that read one file and ran one command therefore occupied more
//! vertical space than the answer it produced, and the tool rows it spent that
//! space on said only `read · Completed` - the verb without the object.
//!
//! A step here is one line - verb, target, and the outcome metadata a reader
//! would act on - that discloses its own detail when asked. Nothing is
//! rendered per step that the reader has not asked for.

use super::coordination::Coordinated;
use super::*;
use crate::chat::{ChangeKind, ToolStatus};
use crate::interaction::Watch;

/// The surface's spacing rhythm.
///
/// Four values, not an ad-hoc number per call site. Everything a reader sees
/// as "related" sits at `GAP_XS`, "part of the same block" at `GAP_S`, "a
/// block of its own" at `GAP_M`, and "a different exchange" at `GAP_L`. That
/// progression is what makes structure legible without drawing a box around
/// every group.
pub(super) const GAP_XS: f32 = space::XS;
pub(super) const GAP_S: f32 = space::S;
pub(super) const GAP_M: f32 = space::M;
pub(super) const GAP_L: f32 = design::GRID_UNIT * 7.0;
/// What an open row leaves beneath its detail: as much as an answer does, so
/// the copy and time that show there stay within the row's own card.
pub(super) const DETAIL_FOOT: f32 = GAP_L;

/// How many of a live group's newest rows show beneath its closed line.
///
/// Enough to see the step running now and the couple that led to it, which
/// is what a reader following the agent looks for; few enough that a long
/// stretch of work still reads as one line and a short tail rather than a
/// wall.
pub(super) const LIVE_PREVIEW_ROWS: usize = 3;

/// One row of an open strip, in the order the strip draws them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StripRow {
    /// Thinking with nothing to read, by its index in the group's pauses.
    Pause(usize),
    /// A step or a thought, by its index in the group's steps.
    Step(usize),
}

/// What a group's strip draws beneath its line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StripBody {
    /// The line alone.
    Closed,
    /// Every row.
    Open,
    /// The newest rows of the work going on now, after a line that counts
    /// the `earlier` rows left out and opens the strip on them.
    Preview { earlier: usize },
}

/// Where a transcript's words start: at the leading glyph of the timeline's
/// rows, which sit inside their own hover fill, so an agent's narration, its
/// lists and code and the glyphs of the work between them share one left
/// edge rather than two a few pixels apart.
pub(super) const TIMELINE_EDGE: f32 = GAP_S;

/// The line above a live group's newest rows that says what it leaves out,
/// and opens the group on it: how many steps, which is what the group's own
/// line counts, or the thinking alone where that is all it leaves out.
fn earlier_rows<'a>(group: &str, steps: usize, open: Action) -> virtualized::Row<'a, Message> {
    use std::hash::{Hash, Hasher};
    let mut key = crate::fingerprint::hasher();
    ("earlier rows", group).hash(&mut key);
    let label = match steps {
        0 => "Earlier thinking".to_owned(),
        1 => "1 earlier step".to_owned(),
        steps => format!("{steps} earlier steps"),
    };
    let name = format!("Show {}", label.to_lowercase());
    virtualized::Row::once(
        key.finish(),
        steps as u64,
        GAP_XS + view::timeline_row(),
        None,
        move || {
            widget::container(disclosure::row(
                label,
                name,
                Icon::More,
                None,
                None,
                None,
                Some(open),
            ))
            .width(Length::Fill)
            .padding(iced::Padding::ZERO.top(GAP_XS))
            .into()
        },
    )
}

/// The keyboard's stop on the line of the group keyed `key`.
pub(super) fn group_line_id(target: Target, key: &str) -> widget::Id {
    card_control_id(target.card, &format!("chat-group-{key}"))
}

/// The keyboard's stop on the line beneath the group keyed `key`'s newest
/// rows that counts the rows it leaves out; see [`earlier_rows`].
pub(super) fn earlier_line_id(target: Target, key: &str) -> widget::Id {
    card_control_id(target.card, &format!("chat-group-earlier-{key}"))
}

/// The keyboard's stop on the line that opens `row`, by which it keeps focus
/// when its item is replaced, as a step's is once it finishes, or the row
/// joins a group. A row that shares its ID with another has none.
pub(super) fn row_line_id(target: Target, row: &RowTarget) -> Option<widget::Id> {
    row.unique.then(|| {
        let child = row.child.as_deref().unwrap_or_default();
        card_control_id(target.card, &format!("chat-row-{child}-{}", row.id))
    })
}

/// `content` set on the timeline's left edge; see [`TIMELINE_EDGE`].
pub(super) fn on_timeline_edge(content: Element<'static, Message>) -> Element<'static, Message> {
    widget::container(content)
        .padding(iced::Padding::from([0.0, TIMELINE_EDGE]))
        .width(Length::Fill)
        .into()
}

/// A subtle 1px hairline horizontal rule spanning its container.
pub(super) fn hairline_divider<'a>() -> Element<'a, Message> {
    widget::container(
        widget::Space::new()
            .width(Length::Fill)
            .height(design::BORDER_WIDTH),
    )
    .width(Length::Fill)
    .height(design::BORDER_WIDTH)
    .class(cosmic::theme::Container::custom(|theme| {
        widget::container::Style {
            background: Some(iced::Background::Color(design::hairline(theme))),
            ..Default::default()
        }
    }))
    .into()
}

/// Consistent subtle background surface for every expanded transcript row
/// (commands, tools, thinking, deliveries, compaction summaries).
///
/// Transparent when closed and framed on `design::raised` with a `hairline`
/// border and `RADIUS_M` when expanded, keeping the widget tree shape
/// unchanged across toggles so keyboard focus on the header button is never
/// reset.
pub(super) fn expanded_row_container<'a>(
    content: impl Into<Element<'a, Message>>,
    open: bool,
) -> Element<'a, Message> {
    widget::container(content)
        .width(Length::Fill)
        .class(cosmic::theme::Container::custom(move |theme| {
            if !open {
                return widget::container::Style::default();
            }
            widget::container::Style {
                background: Some(iced::Background::Color(design::raised(theme))),
                border: iced::Border {
                    color: design::hairline(theme),
                    width: design::BORDER_WIDTH,
                    radius: design::RADIUS_M.into(),
                },
                ..Default::default()
            }
        }))
        .into()
}

/// Whether `content` is a `"Context compacted"` boundary notice rather than
/// an ordinary tool or delivery row.
pub(super) fn is_compaction_notice(content: &ItemContent) -> bool {
    matches!(
        content,
        ItemContent::Delivery {
            kind: chat::DeliveryKind::Notice,
            summary,
            ..
        } if summary.trim() == "Context compacted"
    )
}

/// The rail a turn's steps hang from, and the space between it and them.
///
/// A continuous hairline down the left of the strip is what turns a list of
/// rows into one sequence of work. It is drawn as the container's left edge
/// rather than per row, so it cannot break between rows.
const RAIL_INSET: f32 = space::M;

/// Where a group's thread line hangs: under the centre of its kind icon.
const THREAD_RAIL_OFFSET: f32 =
    GAP_S + design::LEADING_ICON_SIZE as f32 / 2.0 - design::BORDER_WIDTH / 2.0;

/// The glyph that stands for what a step was doing, so a reader scanning the
/// left edge of a strip can tell reading from running from editing without
/// reading any text.
pub(super) fn kind_glyph(content: &ItemContent) -> Icon {
    match content {
        _ if chat::is_stopped_notice(content) => Icon::Ended,
        ItemContent::Text { .. } => Icon::Reasoning,
        ItemContent::Command { action, .. } => match action {
            chat::CommandAction::Read => Icon::TextFile,
            chat::CommandAction::Search => Icon::Search,
            chat::CommandAction::List => Icon::Folder,
            chat::CommandAction::Run => Icon::Terminal,
        },
        ItemContent::Changes { .. } => Icon::Changes,
        ItemContent::WebSearch { .. } => Icon::Browser,
        ItemContent::Tool { .. } => Icon::Utilities,
        ItemContent::Image { .. } => Icon::Image,
        ItemContent::Delivery {
            kind: chat::DeliveryKind::Notice,
            ..
        } => Icon::Attention,
        ItemContent::Delivery { .. } => Icon::Chat,
    }
}

/// The glyph for a step, where a shell command that only read, searched or
/// listed takes the glyph of what it did rather than the terminal's.
fn step_glyph(item: &chat::Item, reading: Option<&chat::command_reading::Reading>) -> Icon {
    use chat::command_reading::Kind;
    match reading.map(|reading| &reading.kind) {
        Some(Kind::Read(_)) => Icon::TextFile,
        Some(Kind::Search { .. }) => Icon::Search,
        Some(Kind::List(_)) => Icon::Folder,
        Some(Kind::Run) | None => kind_glyph(&item.content),
    }
}

/// Monospaced content inside its own surface.
///
/// Uses the shared transcript selection because the transcript's whole purpose is
/// handing output to the reader: a command's output that cannot be selected
/// forces them to use a copy button for a single word.
///
/// `caption` names what the block is - the language, or `Output` - in a header
/// that shares the block's top corners, so the label belongs to the code
/// rather than floating above it. `copy` puts a copy control on that same
/// header, which is where a reader looks for it and the only way to take a
/// command's output without dragging a selection through a scrolling box.
pub(super) fn code_surface(
    text: &str,
    caption: Option<&str>,
    limit: Option<f32>,
    copy: Option<Action>,
    target: Target,
) -> Element<'static, Message> {
    let body = widget::container(selectable_prose::plain(
        text,
        design::text_body(),
        iced::Font::MONOSPACE,
        target,
    ))
    .width(Length::Fill)
    .padding([GAP_S as u16, GAP_M as u16]);
    let body: Element<'_, Message> = match limit {
        Some(height) => widget::container(
            widget::scrollable(body)
                .direction(iced::widget::scrollable::Direction::Vertical(
                    design::scrollbar(),
                ))
                .height(Length::Shrink),
        )
        .max_height(height)
        .into(),
        None => body.into(),
    };
    code_frame(
        body,
        caption.map(str::to_owned),
        copy,
        super::text_copy::CopyState::Ready,
    )
}

/// `body` in its surface, under a header with its `caption` and, with `copy`,
/// a Copy showing `state`: what its last copy said.
pub(super) fn code_frame<'a>(
    body: Element<'a, Message>,
    caption: Option<String>,
    copy: Option<Action>,
    state: super::text_copy::CopyState,
) -> Element<'a, Message> {
    code_frame_with(body, caption, copy, state, None)
}

/// How wide a code frame's header keeps clear for a control beside its
/// Copy, such as Copy as sent.
const ALSO_WIDTH: f32 = 112.0;

/// Whether a command was turned away before it ran, so that its output is what
/// the provider said of it rather than anything the command printed. One that
/// failed by running usually left an exit status, but some agents report a
/// failure without one, so output set in columns is taken to be printed.
fn never_ran(content: &ItemContent) -> bool {
    match content {
        ItemContent::Command {
            status: ToolStatus::Denied,
            exit_code: None,
            ..
        } => true,
        ItemContent::Command {
            status: ToolStatus::Failed,
            exit_code: None,
            output,
            ..
        } => !output.contains('\t') && !output.contains("  "),
        _ => false,
    }
}

/// [`code_frame`] with `also` shown beside its Copy while it is hovered,
/// and kept shown while it says what it did.
///
/// Renders one unified rounded `sunken` frame with an integrated top header
/// strip (caption on the left, copy controls cleanly on the right) separated
/// from the monospaced body by a subtle hairline — avoiding floating labels
/// above double-bordered boxes.
fn code_frame_with<'a>(
    body: Element<'a, Message>,
    caption: Option<String>,
    copy: Option<Action>,
    state: super::text_copy::CopyState,
    also: Option<(Element<'a, Message>, bool)>,
) -> Element<'a, Message> {
    let telling = state.is_telling() || also.as_ref().is_some_and(|(_, telling)| *telling);
    let also = also.map(|(also, _)| also);
    let Some(caption) = caption else {
        return widget::container(body)
            .padding(design::BORDER_WIDTH)
            .class(design::surface(
                Some(design::sunken),
                [design::RADIUS_S; 4],
                true,
            ))
            .width(Length::Fill)
            .into();
    };
    let said = if copy.is_some() { state.said() } else { None };
    let caption_widget = crate::ui_controls::FadeText::caption(caption)
        .edge(super::edit_card::PATH_FADE_EDGE)
        .font(design::heading_font())
        .class(cosmic::theme::Text::Custom(design::timeline_text));
    let header_content: Element<'a, Message> = match said {
        Some(said) => crate::ui_controls::trailing_apart(
            caption_widget.width(Length::Fill),
            said,
            GAP_S,
            48.0,
        ),
        None => caption_widget.width(Length::Fill).into(),
    };
    let header_bar = widget::container(header_content)
        .padding(
            iced::Padding::from([0.0, GAP_M])
                .right(GAP_S + 24.0 + GAP_XS + if also.is_some() { ALSO_WIDTH } else { 0.0 }),
        )
        .width(Length::Fill)
        .height(28)
        .align_y(Alignment::Center);
    let framed = widget::container(
        widget::column::with_children(vec![
            header_bar.into(),
            hairline_divider(),
            // Keep body content and overflow fades inside the frame's 1px
            // left/right/bottom hairline borders.
            widget::container(body)
                .padding(iced::Padding {
                    top: 0.0,
                    right: design::BORDER_WIDTH,
                    bottom: design::BORDER_WIDTH,
                    left: design::BORDER_WIDTH,
                })
                .width(Length::Fill)
                .into(),
        ])
        .width(Length::Fill),
    )
    .class(design::surface(
        Some(design::sunken),
        [design::RADIUS_S; 4],
        true,
    ))
    .width(Length::Fill);
    match copy {
        Some(copy) => super::hover::over_pinned(
            framed,
            widget::container(
                widget::row::with_children(also.into_iter().chain([small_icon(
                    state.icon(),
                    state.label("Copy this block"),
                    copy,
                )]))
                .spacing(GAP_XS)
                .align_y(Alignment::Center),
            )
            .padding(iced::Padding::from([2.0, GAP_S]))
            .width(Length::Fill)
            .height(Length::Fill)
            .align_x(Alignment::End)
            .align_y(Alignment::Start),
            telling,
        ),
        None => framed.into(),
    }
}

/// What the note beneath an input or output shown as an excerpt says,
/// depending on whether its Copy reads the whole of it.
pub(super) fn excerpt_note(part: &CopyPart, copies_whole: bool) -> &'static str {
    match (part, copies_whole) {
        (CopyPart::Input, _) => {
            "Only the start and end of this input are shown. Copy includes only what is shown."
        }
        (_, true) => "Only the start and end of this output are shown. Copy includes all of it.",
        (_, false) => {
            "Only the start and end of this output are shown. Copy includes only what is shown."
        }
    }
}

/// Claude's call that starts planning, which Claude Code allows unasked.
const ENTER_PLAN_MODE: &str = "EnterPlanMode";
/// What entering plan mode means for the person, in place of the model's
/// instructions its call returns.
pub(super) const ENTERED_PLAN_MODE: &str =
    "Claude explores and designs without changing files, then asks you to review its plan.";

/// Whether `content` is the call that entered plan mode.
fn entered_plan_mode(content: &ItemContent) -> bool {
    matches!(content, ItemContent::Tool { name, .. } if name == ENTER_PLAN_MODE)
        && content.status() == Some(ToolStatus::Succeeded)
}

/// What of a command's or a tool call's own text its opened detail draws. A
/// selection takes exactly this, and Find goes to a match only in this, so
/// neither lands in text the person can't see.
pub(super) struct DrawnCall {
    pub(super) input: bool,
    pub(super) output: DrawnOutput,
}

/// What an opened detail shows for what its call returned.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum DrawnOutput {
    /// The output itself.
    Text,
    /// That there was none.
    Nothing,
    /// Only a way to copy it: the provider's map of its agents' states.
    AgentStates,
    /// Nothing, as the detail already says it another way.
    Elsewhere,
}

/// Longest single-line shell command shown verbatim in a step's row header
/// without needing a duplicate `Command` box when expanded.
const HEADER_COMMAND_LIMIT: usize = 48;

pub(super) fn drawn_call(
    content: &ItemContent,
    cached: &CachedItem,
    conversation_directory: &std::path::Path,
) -> DrawnCall {
    let returned = |output: &str| {
        if output.is_empty() {
            DrawnOutput::Nothing
        } else {
            DrawnOutput::Text
        }
    };
    let elsewhere = DrawnCall {
        input: false,
        output: DrawnOutput::Elsewhere,
    };
    match content {
        // A command not yet known, as while the model writes it, has nothing
        // to show in its box. When the row header already names the exact
        // target or short single-line command verbatim in the conversation's
        // own folder, skip the redundant Command box so Output takes focus.
        ItemContent::Command {
            label,
            command,
            working_directory,
            action,
            output,
            ..
        } => {
            let trimmed = command.trim();
            let same_directory =
                turn::command_directory(working_directory, conversation_directory).is_none();
            let has_output = returned(output) == DrawnOutput::Text;
            let resolved_dir: std::borrow::Cow<'_, std::path::Path> =
                if working_directory.is_empty() {
                    std::borrow::Cow::Borrowed(conversation_directory)
                } else {
                    let raw = std::path::Path::new(working_directory);
                    if raw.is_absolute() {
                        std::borrow::Cow::Borrowed(raw)
                    } else {
                        std::borrow::Cow::Owned(conversation_directory.join(raw))
                    }
                };
            let repeats_header = !trimmed.is_empty()
                && cached.coordination.is_none()
                && !trimmed.contains('\n')
                && match action {
                    chat::CommandAction::Read => {
                        let target = turn::step_label(content);
                        let target = target.trim();
                        let unlabeled = label.trim().is_empty();
                        let dir_visible = same_directory
                            || !unlabeled
                            || std::path::Path::new(trimmed).is_absolute();
                        let fits_header =
                            !unlabeled || trimmed.chars().count() <= HEADER_COMMAND_LIMIT;
                        dir_visible
                            && fits_header
                            && (trimmed == target
                                || turn::full_path(trimmed, &resolved_dir).is_some_and(
                                    |cmd_path| {
                                        turn::full_path(target, &resolved_dir) == Some(cmd_path)
                                    },
                                ))
                    }
                    chat::CommandAction::Search => {
                        let target = turn::step_label(content);
                        let target = target.trim();
                        // When a built-in search targets a subfolder and has
                        // output, raw_detail surfaces that folder on the Output
                        // header instead of repeating the pattern in a second box.
                        let dir_visible = same_directory || has_output;
                        dir_visible
                            && trimmed.chars().count() <= HEADER_COMMAND_LIMIT
                            && trimmed == target
                    }
                    chat::CommandAction::List => {
                        let target = turn::step_label(content);
                        let target = target.trim();
                        let unlabeled = label.trim().is_empty();
                        let dir_visible = same_directory || has_output;
                        let fits_header = (!unlabeled && !target.contains(['*', '?']))
                            || trimmed.chars().count() <= HEADER_COMMAND_LIMIT;
                        dir_visible
                            && fits_header
                            && (trimmed == target
                                || turn::full_path(trimmed, &resolved_dir).is_some_and(
                                    |cmd_path| {
                                        turn::full_path(target, &resolved_dir) == Some(cmd_path)
                                    },
                                ))
                    }
                    chat::CommandAction::Run => {
                        let reading = cached
                            .reading
                            .as_deref()
                            .map(std::borrow::Cow::Borrowed)
                            .unwrap_or_else(|| {
                                std::borrow::Cow::Owned(chat::command_reading::read(trimmed))
                            });
                        same_directory
                            && trimmed.chars().count() <= HEADER_COMMAND_LIMIT
                            && matches!(reading.kind, chat::command_reading::Kind::Run)
                            && reading.directory.is_none()
                            && reading.shown.trim() == trimmed
                    }
                };
            DrawnCall {
                input: !trimmed.is_empty() && !repeats_header,
                output: returned(output),
            }
        }
        // Entering plan mode is said by the row; its result is the model's
        // instructions for planning, which say nothing the person needs
        // beyond what plan mode is.
        ItemContent::Tool { .. } if entered_plan_mode(content) => elsewhere,
        ItemContent::Tool {
            name,
            input,
            output,
            ..
        } => {
            // A plan's detail is the plan and how it was answered; its call
            // carries the same plan as JSON, and its result, until answered,
            // only Claude's words for a failure.
            let plan = cached
                .coordination
                .as_deref()
                .and_then(Coordinated::only)
                .and_then(|step| match &step.reading.kind {
                    chat::coordination::Kind::Plan(plan) => Some(plan),
                    _ => None,
                });
            if let Some(plan) = plan {
                let failed = plan.answer.is_none()
                    && content.status() != Some(ToolStatus::Succeeded)
                    && !output.is_empty();
                return DrawnCall {
                    output: if failed {
                        DrawnOutput::Text
                    } else {
                        DrawnOutput::Elsewhere
                    },
                    ..elsewhere
                };
            }
            // A question's record already says what it asked; a status alone,
            // as a skipped one may have, leaves that to the input.
            let repeated = super::tool_title::asks_the_reader(name)
                && super::tool_title::output_repeats_questions(input, output);
            // The agents' own rows say how each one is, so the provider's map
            // of their states isn't drawn.
            let agent_states = cached
                .coordination
                .as_deref()
                .is_some_and(Coordinated::output_is_agent_states);
            DrawnCall {
                input: !chat::readable::is_empty(input) && !repeated,
                output: if agent_states {
                    DrawnOutput::AgentStates
                } else {
                    returned(output)
                },
            }
        }
        _ => elsewhere,
    }
}

impl Runtime {
    /// Group indices refer to the selected transcript, including child streams.
    pub(super) fn step_items(&self) -> &[Arc<chat::Item>] {
        self.selected_subagent
            .as_ref()
            .and_then(|id| self.snapshot.subagents.iter().find(|agent| &agent.id == id))
            .map_or(self.snapshot.items.as_slice(), |agent| {
                agent.items.as_slice()
            })
    }

    fn tool_code_surface(
        &self,
        item: &chat::Item,
        cached: &CachedItem,
        part: CopyPart,
        caption: &str,
        limit: Option<f32>,
    ) -> Element<'static, Message> {
        let block = match part {
            CopyPart::Input => cached.tool_input.as_ref(),
            _ => cached.tool_output.as_ref(),
        };
        let Some(block) = block else {
            return design::caption("No content.").into();
        };
        let target = self.target;
        // A long output's row holds only its start and end; Copy reads the
        // whole of it.
        let copy = match (&part, self.excerpted_output_source(item)) {
            (CopyPart::Output, Some(source)) => {
                Action::CopyStep(target, self.row_target(item), CopyPart::Output, source)
            }
            _ => Action::Copy(target, self.row_target(item), part.clone()),
        };
        // What a command or a tool printed is followed from its end. A patch,
        // an input, and what a read or a search returned are read from the
        // top, whether or not the step is still running.
        let follows = matches!(part, CopyPart::Output)
            && !matches!(
                item.content,
                ItemContent::Command {
                    action: chat::CommandAction::Read
                        | chat::CommandAction::Search
                        | chat::CommandAction::List,
                    ..
                }
            );
        let logical = selectable_prose::Logical::new(
            selection::logical_identity(
                &item.id,
                &match part {
                    CopyPart::Input => vec![4],
                    CopyPart::Change(index) => vec![6, index as u32],
                    _ => vec![5],
                },
            ),
            0,
        )
        .of(&item.id);
        // Where the detail reads a call's input or result as lines, the JSON
        // stays a click away, exact.
        let raw = match (&part, &item.content) {
            (CopyPart::Input, ItemContent::Tool { input: raw, .. }) => Some((
                raw,
                CopyPart::Sent,
                "Copy the input exactly as the agent sent it",
            )),
            (CopyPart::Output, ItemContent::Tool { output: raw, .. }) => Some((
                raw,
                CopyPart::Received,
                "Copy the result exactly as the tool returned it",
            )),
            _ => None,
        }
        .filter(|(raw, ..)| *block.text != ***raw);
        // What a call was given wraps, and so does a result read as lines and
        // what is said of a command that never ran; what a call printed and a
        // patch keep their columns and scroll sideways.
        let asks = matches!(&item.content, ItemContent::Tool { name, .. }
            if super::tool_title::asks_the_reader(name));
        let view =
            if matches!(part, CopyPart::Input) || raw.is_some() || asks || never_ran(&item.content)
            {
                tool_text::ToolText::view_wrapped_with_reader
            } else {
                tool_text::ToolText::view_logical_with_reader
            };
        let raw = raw.map(|(_, part, description)| self.copy_json(item, part, description));
        code_frame_with(
            view(
                block,
                self.syntax_theme,
                limit.map(|height| (height, follows)),
                target,
                self.find.as_deref(),
                logical,
                self.scroll_memory.clone(),
                self.selected_subagent.clone(),
            ),
            Some(caption.to_owned()),
            Some(copy),
            self.row_copy_state(item, Some(&part)),
            raw,
        )
    }

    /// The control that copies a call's input or result as the provider sent
    /// it, and whether it is telling how the copy went.
    fn copy_json(
        &self,
        item: &chat::Item,
        part: CopyPart,
        description: &'static str,
    ) -> (Element<'static, Message>, bool) {
        let state = self.row_copy_state(item, Some(&part));
        let row = self.row_target(item);
        (
            crate::ui_controls::owned(
                (row.clone(), part.clone()),
                crate::ui_controls::button::quiet("Copy JSON")
                    .instead(
                        "Copied",
                        matches!(state, super::text_copy::CopyState::Copied),
                    )
                    .instead(
                        "Copy again",
                        matches!(state, super::text_copy::CopyState::Refused(_)),
                    )
                    .description(description)
                    .on_press(action(Action::Copy(self.target, row, part))),
            ),
            state.is_telling(),
        )
    }

    /// A collapsed strip's line. A lone step that worked with other agents
    /// names them as its open row does, by what this conversation calls them,
    /// which grouping, formed only when the transcript's structure changes,
    /// cannot know.
    #[cfg(test)]
    pub(super) fn strip_summary(&self, turn: &turn::Turn) -> String {
        self.strip_headline(turn).plain()
    }

    /// Whether `item` is omitted from `TurnPart::Steps` because it is already
    /// drawn elsewhere: either as a canonical `TurnPart::Edits` diff card or
    /// as a failure notice.
    pub(super) fn omitted_from_strip(&self, item: &chat::Item) -> bool {
        if turn::is_carded_edit(item) {
            return true;
        }
        match self.selected_subagent.as_deref() {
            Some(child) => self.failure_ui.child_item(child, &item.id).is_some(),
            None => self.failure_ui.item(&item.id).is_some(),
        }
    }

    /// The steps of `turn` drawn in `TurnPart::Steps`, excluding succeeded file
    /// edits (drawn in `TurnPart::Edits`) and items drawn as failure notices.
    pub(super) fn strip_steps(&self, turn: &turn::Turn) -> Vec<turn::Placed> {
        let items = self.step_items();
        turn.steps
            .iter()
            .copied()
            .filter(|placed| {
                items
                    .get(placed.index)
                    .is_some_and(|item| !self.omitted_from_strip(item))
            })
            .collect()
    }

    /// The work steps of `turn` (excluding thinking, carded edits, and failure
    /// notices).
    pub(super) fn strip_work(&self, turn: &turn::Turn) -> Vec<turn::Placed> {
        let items = self.step_items();
        turn.work()
            .copied()
            .filter(|placed| {
                items
                    .get(placed.index)
                    .is_some_and(|item| !self.omitted_from_strip(item))
            })
            .collect()
    }

    /// A collapsed strip's line as it is drawn. A lone step on one file
    /// names it as its open row does, so the two never disagree.
    fn strip_headline(&self, turn: &turn::Turn) -> disclosure::Headline {
        let work = self.strip_work(turn);
        let [only] = work.as_slice() else {
            // If carded edits were excluded from the strip, summarize only the
            // remaining steps inside the strip so the header never claims an
            // edit that is already drawn as its own diff card beneath it.
            let has_carded = work.len() != turn.work().count();
            let summary = if has_carded {
                turn.summarize_work(
                    &work,
                    self.step_items(),
                    &super::Presentations(self.presentation_cache()),
                )
            } else {
                turn.summary.clone()
            };
            return disclosure::Headline::Text(summary);
        };
        let Some(item) = self.step_items().get(only.index) else {
            return disclosure::Headline::Text(turn.summary.clone());
        };
        let cached = self.presentation_cache().get(self.cache_key(item));
        if let Some(coordinated) = cached.and_then(|cached| cached.coordination.as_deref()) {
            let line = coordinated.summary_naming(&|id| self.listed_agent_name(id));
            return disclosure::Headline::Text(format!(
                "{}{}",
                turn::headline(line),
                turn.state_suffix()
            ));
        }
        // A shell command names what it did as its row does.
        if let Some(said) = cached
            .and_then(|cached| cached.reading_of(item))
            .map(|reading| self.command_said(item, reading))
        {
            return if said.path {
                disclosure::Headline::Path {
                    verb: said.verb.to_owned(),
                    path: format!("{}{}", said.label, turn.state_suffix()),
                    full_path: said.full_path,
                }
            } else {
                disclosure::Headline::Text(format!(
                    "{}{}",
                    turn::headline(said.line()),
                    turn.state_suffix()
                ))
            };
        }
        let title = cached.and_then(|cached| cached.title_of(item));
        match self.named_file(item, title) {
            Some((verb, path, full_path)) => disclosure::Headline::Path {
                verb: verb.to_owned(),
                path: format!("{path}{}", turn.state_suffix()),
                full_path,
            },
            None => {
                let summary = if work.len() != turn.work().count() {
                    turn.summarize_work(
                        &work,
                        self.step_items(),
                        &super::Presentations(self.presentation_cache()),
                    )
                } else {
                    turn.summary.clone()
                };
                disclosure::Headline::Text(summary)
            }
        }
    }

    /// Whether a group's strip is open: the reader's choice, or else the
    /// setting.
    pub(super) fn group_open(&self, turn: &turn::Turn) -> bool {
        self.opened
            .get(&turn.key)
            .copied()
            .unwrap_or(self.tool_groups_expanded)
    }

    /// The rows an open strip of `turn` draws, in order: its steps, less
    /// those drawn elsewhere, with its pauses where they fell among them.
    pub(super) fn strip_rows(&self, turn: &turn::Turn) -> Vec<StripRow> {
        let items = self.step_items();
        let mut rows = Vec::with_capacity(turn.steps.len() + turn.pauses.len());
        let mut pauses = turn.pauses.iter().enumerate().peekable();
        for (at, placed) in turn.steps.iter().enumerate() {
            while let Some((pause, _)) = pauses.next_if(|(_, pause)| pause.after <= at) {
                rows.push(StripRow::Pause(pause));
            }
            if items
                .get(placed.index)
                .is_some_and(|item| !self.omitted_from_strip(item))
            {
                rows.push(StripRow::Step(at));
            }
        }
        rows.extend(pauses.map(|(pause, _)| StripRow::Pause(pause)));
        rows
    }

    /// What `turn`'s strip draws beneath its line.
    ///
    /// The reader's choice, or else the setting, opens or closes it. The
    /// group the agent is at work on now, while the reader has made no
    /// choice about it, shows its newest rows beneath its line: a reader
    /// following the agent sees the step running now and what led to it
    /// without opening anything, as they did before thoughts joined the
    /// steps. Once the reader opens one of those rows, the preview keeps
    /// the rows it showed them, with newer ones beneath, and keeps them once
    /// the work ends, until the reader opens or closes the group. Otherwise,
    /// once the agent moves on, by speaking or finishing, the group is its
    /// line again.
    pub(super) fn strip_body(&self, turn: &turn::Turn) -> StripBody {
        if self.strip_stands_for_step(turn) {
            return StripBody::Closed;
        }
        if self.group_open(turn) {
            return StripBody::Open;
        }
        if self.opened.contains_key(&turn.key) {
            return StripBody::Closed;
        }
        if let Some(first) = self.kept_previews.get(&turn.key) {
            return StripBody::Preview {
                earlier: self.kept_earlier(turn, first),
            };
        }
        if !turn.live || turn.messages {
            return StripBody::Closed;
        }
        let rows = self.strip_rows(turn);
        StripBody::Preview {
            earlier: self.preview_earlier(turn, &rows, |item| self.row_expanded(item)),
        }
    }

    /// How many of `turn`'s `rows` its live preview leaves out, counted by
    /// the line above the rows it shows: all but the newest, or fewer where
    /// a row `open` says is open is older.
    pub(super) fn preview_earlier(
        &self,
        turn: &turn::Turn,
        rows: &[StripRow],
        open: impl Fn(&chat::Item) -> bool,
    ) -> usize {
        let newest = rows.len().saturating_sub(LIVE_PREVIEW_ROWS);
        // A row the reader opened stays as newer rows arrive beneath it,
        // rather than slipping out of the preview while they read it.
        let read = rows[..newest].iter().position(|row| match *row {
            StripRow::Step(at) => turn
                .steps
                .get(at)
                .and_then(|placed| self.step_items().get(placed.index))
                .is_some_and(|item| open(item)),
            StripRow::Pause(_) => false,
        });
        // One row left out is drawn rather than counted: the line saying so
        // would take its room and tell less.
        match read.unwrap_or(newest) {
            0 | 1 => 0,
            earlier => earlier,
        }
    }

    /// The item that names `row` of `turn`: its step's, or its pause's first
    /// thought's.
    pub(super) fn strip_row_item(turn: &turn::Turn, row: StripRow) -> Option<usize> {
        match row {
            StripRow::Step(at) => turn.steps.get(at).map(|placed| placed.index),
            StripRow::Pause(pause) => turn.pauses.get(pause).map(|pause| pause.index),
        }
    }

    /// How many of `turn`'s rows a kept preview leaves out: those before
    /// the row of item `first`, where it starts. Kept by the row rather
    /// than by a count, so rows that leave the strip or a page takes, above
    /// it, don't move it. Where that row has left the strip, it starts at
    /// the next row after it; where a page took it, so went every row
    /// before it.
    fn kept_earlier(&self, turn: &turn::Turn, first: &str) -> usize {
        let items = self.step_items();
        let rows = self.strip_rows(turn);
        let item_of = |row: &StripRow| Self::strip_row_item(turn, *row);
        if let Some(at) = rows.iter().position(|row| {
            item_of(row)
                .and_then(|index| items.get(index))
                .is_some_and(|item| item.id == first)
        }) {
            return at;
        }
        let Some(gone) = items.iter().position(|item| item.id == first) else {
            return 0;
        };
        rows.iter()
            .position(|row| item_of(row).is_some_and(|index| index > gone))
            .unwrap_or(rows.len())
    }

    /// Carries the reader opening or closing a row of a flat turn (at most one
    /// work step, drawn directly on the timeline without a group strip) to the
    /// group: when a second work step joins it, the strip the steps share opens
    /// over the row the reader was reading, and closing the last expanded row
    /// clears that carried open choice.
    pub(super) fn follow_lone_step(&mut self, id: &str, open: bool) {
        let found = self.turns.iter().find_map(|turn| {
            if turn.messages || self.strip_work(turn).len() > 1 {
                return None;
            }
            let visible = self.strip_steps(turn);
            let contains = visible.iter().any(|placed| {
                self.snapshot
                    .items
                    .get(placed.index)
                    .is_some_and(|item| item.id == id)
            });
            if !contains {
                return None;
            }
            let any_expanded = visible.iter().any(|placed| {
                self.snapshot
                    .items
                    .get(placed.index)
                    .is_some_and(|item| self.row_expanded(item))
            });
            Some((turn.key.clone(), any_expanded))
        });
        let Some((key, any_expanded)) = found else {
            return;
        };
        self.find_disclosure.manual_turn(&key);
        if open || any_expanded {
            self.opened.edit().insert(key, true);
        } else {
            self.opened.edit().remove(&key);
        }
    }

    /// The step a group is drawn as, when it is drawn as its only step's
    /// row. While the agent thinks after that step with its row closed, the
    /// group is its closed strip instead, of the row's height and at its
    /// place, whose time counts on as the agent works; opening it opens the
    /// row, as the strip stands for that step.
    pub(super) fn lone_step(&self, turn: &turn::Turn) -> Option<turn::Placed> {
        // Messages one command sent together are a run of them all the same.
        if turn.messages {
            return None;
        }
        let visible = self.strip_steps(turn);
        let [only] = visible.as_slice() else {
            return None;
        };
        if only.slot == turn::Slot::Thinking {
            return None;
        }
        let open = || {
            self.step_items()
                .get(only.index)
                .is_some_and(|item| self.row_expanded(item))
        };
        (!turn.thinking || open()).then_some(*only)
    }

    /// Whether `TurnPart::Steps` renders its visible steps and thoughts
    /// directly on the timeline without a collapsible outer group strip.
    ///
    /// Never wrap zero or one work step in a group strip: zero work steps
    /// would have an empty header, and one work step would repeat its own icon
    /// and headline above itself. The only single-work-step exception is
    /// [`Self::strip_stands_for_step`], where a closed strip stands in for a
    /// collapsed lone work step while hidden thinking counts on after it.
    pub(super) fn flat_steps(&self, turn: &turn::Turn) -> bool {
        if turn.messages || self.strip_stands_for_step(turn) {
            return false;
        }
        self.strip_work(turn).len() <= 1 && !self.strip_steps(turn).is_empty()
    }

    /// The thinking with nothing to read shown inside a flat `TurnPart::Steps`
    /// layout, in chronological position among its steps. Thinking before the
    /// first step (`after == 0`) is left out, as a closed strip leaves it.
    pub(super) fn flat_pauses<'t>(
        &self,
        turn: &'t turn::Turn,
    ) -> impl Iterator<Item = &'t turn::Pause> + 't {
        let flat = self.flat_steps(turn);
        turn.pauses
            .iter()
            .filter(move |pause| flat && pause.after > 0)
    }

    /// Whether a group's strip stands for its only step, as it does while
    /// the agent thinks after that step with the step's row closed.
    pub(super) fn strip_stands_for_step(&self, turn: &turn::Turn) -> bool {
        !turn.messages
            && !self.strip_work(turn).is_empty()
            && self.strip_steps(turn).len() == 1
            && self.lone_step(turn).is_none()
    }

    /// Whether a group's steps are on screen: flat single-work-step and
    /// thought-only turns always are, and multi-step or message-run groups are
    /// when their strip is open, or, for the live group, the newest of them
    /// while it previews them.
    pub(super) fn steps_shown(&self, turn: &turn::Turn) -> bool {
        self.flat_steps(turn) || self.strip_body(turn) != StripBody::Closed
    }

    /// One group's activity: a summary line and how long the work took,
    /// disclosing the individual steps.
    ///
    /// It is open or closed as [`Self::strip_body`] says: the reader's
    /// choice or the setting, and for the work going on now, its newest
    /// rows. A row the reader opened there keeps those rows in view once
    /// that work ends, rather than springing shut on what they were reading.
    ///
    /// `steps` draws the given rows of the strip, and is only asked for the
    /// rows the strip shows: all of them when it is open, and the newest of
    /// them while it previews the work going on now.
    pub(super) fn step_strip<'a>(
        &self,
        turn: &turn::Turn,
        steps: impl FnOnce(&[StripRow]) -> Vec<virtualized::Row<'a, Message>>,
    ) -> Element<'a, Message> {
        let target = self.target;
        let key = turn.key.as_str();
        let body = self.strip_body(turn);
        // The line reads as open while rows show beneath it, and closes them.
        let open = body != StripBody::Closed;
        let elapsed = if turn.running {
            turn.started_at()
                .map(|start_ms| disclosure::Elapsed::live(start_ms, self.shared_source_clock()))
        } else {
            turn.duration_label(0).map(disclosure::Elapsed::Static)
        };
        let toggle = Action::ToggleTurn(target, key.to_owned());
        // Messages fold into a row drawn as each of theirs is, which keeps
        // how they stand in view as their words fade.
        let header = match turn
            .messages
            .then(|| self.message_run_row(turn, open, toggle.clone()))
            .flatten()
        {
            Some(header) => header,
            None => {
                let text = self.strip_headline(turn);
                let name = text.plain();
                let work = self.strip_work(turn);
                let mut kinds = work.iter().filter_map(|step| {
                    self.step_items().get(step.index).map(|item| {
                        let cached = self.presentation_cache().get(self.cache_key(item));
                        cached
                            .and_then(|cached| cached.coordination.as_deref())
                            .and_then(Coordinated::glyph)
                            .unwrap_or_else(|| {
                                step_glyph(item, cached.and_then(|cached| cached.reading_of(item)))
                            })
                    })
                });
                let first = kinds.next().unwrap_or(Icon::Utilities);
                let kind = if kinds.all(|kind| kind == first) {
                    first
                } else {
                    Icon::Utilities
                };
                disclosure::row(
                    text,
                    name,
                    kind,
                    self.strip_status(turn),
                    elapsed,
                    Some(open),
                    Some(toggle),
                )
            }
        };
        // Keep the header at the same tree path through repeated keyboard
        // toggles. Only the body is appended when the group opens.
        let mut content = vec![header];
        let mut earlier_line = None;
        let rows = match body {
            StripBody::Closed => None,
            StripBody::Open => Some(steps(&self.strip_rows(turn))),
            StripBody::Preview { earlier } => {
                let all = self.strip_rows(turn);
                let shown = all.get(earlier..).unwrap_or_default();
                let mut rows = Vec::with_capacity(shown.len() + 1);
                if let Some(left) = all.get(..earlier).filter(|left| !left.is_empty()) {
                    let steps = left
                        .iter()
                        .filter(|row| match **row {
                            StripRow::Step(at) => turn
                                .steps
                                .get(at)
                                .is_some_and(|placed| placed.slot != turn::Slot::Thinking),
                            StripRow::Pause(_) => false,
                        })
                        .count();
                    let open = Action::OpenTurn(target, key.to_owned());
                    rows.push(earlier_rows(key, steps, open));
                    earlier_line = Some(earlier_line_id(target, key));
                }
                rows.extend(steps(shown));
                Some(rows)
            }
        };
        if let Some(rows) = rows {
            content.push(
                // One hairline beside the rows rather than a border on each of
                // them, so the sequence reads as continuous. `Border` carries a
                // single width for all four edges, so a left-only edge has to be
                // its own sliver.
                // The rail hangs from the kind icon so its nested steps read
                // as one thread below the group's summary.
                widget::row::with_children(vec![
                    widget::container(iced::widget::Space::new().height(Length::Fill))
                        .width(design::BORDER_WIDTH)
                        .height(Length::Fill)
                        .class(cosmic::theme::Container::custom(|theme| {
                            cosmic::widget::container::Style {
                                background: Some(iced::Background::Color(design::hairline(theme))),
                                ..Default::default()
                            }
                        }))
                        .into(),
                    virtualized::column(rows, Default::default()),
                ])
                .spacing(RAIL_INSET)
                .padding(iced::Padding::ZERO.left(THREAD_RAIL_OFFSET))
                .width(Length::Fill)
                .into(),
            );
        }
        // Each nested row brings the air above it, so the strip has none of
        // its own: its rows are as far apart as any two rows of the
        // timeline, and so are its last row and the row after the strip.
        let strip = widget::column::with_children(content).width(Length::Fill);
        // A control of the preview goes without the reader's asking: its
        // oldest row as a newer one arrives, and all of them as the group
        // folds when the agent moves on. The line counting the rows left out
        // also goes once the group opens on every row. A reader whose
        // keyboard was on one keeps their place where it went, on that line
        // while there is one and on the group's line otherwise, rather than
        // losing focus with it and starting again from the window's top. A
        // pointer press hands nothing on. The wrapper stays whatever the
        // strip shows, so the header keeps its tree path.
        let watch = match body {
            StripBody::Preview { .. } => Watch::Leaving,
            // The line gives way to its step's row; see [`Self::flat_view`].
            StripBody::Closed if self.strip_stands_for_step(turn) => Watch::Leaving,
            // A step at work is rebuilt as it finishes.
            StripBody::Open if turn.live => Watch::Rebuilt,
            StripBody::Closed | StripBody::Open => Watch::Off,
        };
        crate::interaction::region_focus_fallback(
            strip,
            watch,
            earlier_line.unwrap_or_else(|| group_line_id(target, key)),
        )
    }

    /// The rows of a group drawn flat on the timeline, without a strip; see
    /// [`Self::flat_steps`]. `line` is the row of its work step.
    ///
    /// While the agent is at work on it, a second step can put the strip in
    /// their place, and so can thinking after the only one. The strip and
    /// this are the same wrapper in the same place, so a reader whose
    /// keyboard was on the step stays on it in the strip, or on the strip's
    /// line while that stands for the step, and is back on the step when it
    /// no longer does.
    pub(super) fn flat_view(
        &self,
        turn: &turn::Turn,
        rows: Vec<Element<'static, Message>>,
        line: Option<widget::Id>,
    ) -> Element<'static, Message> {
        // A column even for one row, which so keeps its place in the widget
        // tree as others join it.
        let body = widget::column::with_children(rows)
            .spacing(GAP_XS)
            .width(Length::Fill);
        let watch = if turn.live {
            Watch::Leaving
        } else {
            Watch::Off
        };
        crate::interaction::region_focus_fallback(
            body,
            watch,
            line.unwrap_or_else(|| group_line_id(self.target, &turn.key)),
        )
    }

    /// One step: a summary line that discloses its own detail.
    pub(super) fn step_view(
        &self,
        item: &chat::Item,
        cached: &CachedItem,
        settings: markdown::Settings,
    ) -> Element<'static, Message> {
        self.step_row(item, cached, settings, self.step_mark(item))
    }

    /// A group's only work step, drawn directly on the timeline. A strip over
    /// one work step would repeat that row's title and icon above it, so the
    /// row stands flat, and carries the activity indicator the strip would have
    /// while that step itself is running.
    pub(super) fn lone_step_view(
        &self,
        turn: &turn::Turn,
        item: &chat::Item,
        cached: &CachedItem,
        settings: markdown::Settings,
    ) -> Element<'static, Message> {
        // Once the step itself has finished, trailing thinking or a running
        // card must not overwrite its settled outcome with a working mark.
        let status = if item.content.status() == Some(ToolStatus::Running) {
            self.strip_status(turn)
        } else {
            item.content.status().map(|status| {
                cached
                    .coordination
                    .as_deref()
                    .map_or(status, |coordinated| coordinated.status(status))
                    .into()
            })
        };
        self.step_row(item, cached, settings, status)
    }

    /// What the marker of a stopped turn says: who or what stopped it, and
    /// only that the person did where they did it here.
    pub(super) fn stopped_turn_caption(
        &self,
        item: &chat::Item,
    ) -> Option<std::borrow::Cow<'static, str>> {
        use chat::StopCause;
        let ItemContent::Delivery { summary, .. } = &item.content else {
            return None;
        };
        if !chat::is_stopped_notice(&item.content) {
            return None;
        }
        // Compaction can start a new turn before it has a transcript row.
        let earlier = self.selected_subagent.is_none() && self.provider_compacting();
        Some(match (summary.as_str(), earlier) {
            (chat::STOPPED_BY_UPDATE_NOTICE, false) => chat::STOPPED_BY_UPDATE_NOTICE.into(),
            (chat::STOPPED_BY_UPDATE_NOTICE, true) => {
                "cagents stopped an earlier turn to update".into()
            }
            (chat::CUT_OFF_NOTICE, false) => chat::CUT_OFF_NOTICE.into(),
            (chat::CUT_OFF_NOTICE, true) => "An earlier turn was cut off".into(),
            // The reply just above it, whatever has started since.
            (chat::CUT_SHORT_NOTICE, _) => chat::CUT_SHORT_NOTICE.into(),
            _ => match (chat::stop_cause(&item.content), earlier) {
                (Some(StopCause::Person), false) => chat::STOPPED_NOTICE.into(),
                (Some(StopCause::Person), true) => "You stopped an earlier turn".into(),
                (Some(StopCause::Agent { name }), false) => {
                    format!("{name} stopped this turn").into()
                }
                (Some(StopCause::Agent { name }), true) => {
                    format!("{name} stopped an earlier turn").into()
                }
                (Some(StopCause::Cagents), false) => chat::STOPPED_BY_CAGENTS_NOTICE.into(),
                (Some(StopCause::Cagents), true) => "cagents stopped an earlier turn".into(),
                (None, false) => chat::STOPPED_UNATTRIBUTED_NOTICE.into(),
                (None, true) => "An earlier turn was stopped".into(),
            },
        })
    }

    /// Renders a `"Context compacted"` notice as a structural horizontal-rule
    /// boundary divider rather than as another tool row. If the provider
    /// attached a compaction summary body, clicking the centred label discloses
    /// it in the standard expanded-row surface.
    pub(super) fn compaction_divider_view(
        &self,
        item: &chat::Item,
        cached: &CachedItem,
        settings: markdown::Settings,
    ) -> Element<'static, Message> {
        let has_body = matches!(
            &item.content,
            ItemContent::Delivery { body, .. } if !body.trim().is_empty()
        );
        let open = has_body && self.row_expanded(item);
        let label = design::description("Context compacted")
            .width(Length::Shrink)
            .wrapping(iced::widget::text::Wrapping::None)
            .class(cosmic::theme::Text::Custom(design::timeline_text));
        let center: Element<'static, Message> = if has_body {
            let face = widget::row::with_children(vec![
                label.into(),
                crate::ui_controls::passive_icon(
                    if open {
                        Icon::ChevronDown
                    } else {
                        Icon::ChevronRight
                    },
                    design::COMPACT_ICON_SIZE,
                ),
            ])
            .spacing(GAP_XS)
            .align_y(Alignment::Center);
            let control = crate::interaction::a11y_target(
                widget::button::custom(face)
                    .name(if open {
                        "Hide compaction summary: Context compacted"
                    } else {
                        "Show compaction summary: Context compacted"
                    })
                    .class(crate::ui_controls::control_style(false, None))
                    .padding([GAP_XS as u16, GAP_S as u16])
                    .on_press(action(Action::Toggle(self.target, self.row_target(item)))),
            );
            crate::ui_controls::owned((self.row_target(item), None::<CopyPart>), control)
        } else {
            widget::container(label)
                .padding([GAP_XS as u16, GAP_XS as u16])
                .into()
        };
        let divider_bar = widget::container(
            widget::row::with_children(vec![hairline_divider(), center, hairline_divider()])
                .spacing(GAP_M)
                .align_y(Alignment::Center)
                .width(Length::Fill),
        )
        .padding([GAP_XS as u16, TIMELINE_EDGE as u16])
        .width(Length::Fill);
        let mut rows: Vec<Element<'static, Message>> = vec![divider_bar.into()];
        if open {
            rows.push(expanded_row_container(
                widget::container(super::view::message_actions(
                    literal_content::notice_body(
                        self,
                        item,
                        cached,
                        settings,
                        Some(Self::OUTPUT_HEIGHT),
                    ),
                    self.message_copy(item),
                    Alignment::Start,
                    self.row_copy_note_shown(item),
                ))
                .padding(iced::Padding::from([GAP_S, GAP_M]).bottom(DETAIL_FOOT))
                .width(Length::Fill),
                true,
            ));
        }
        widget::column::with_children(rows)
            .spacing(GAP_S)
            .width(Length::Fill)
            .into()
    }

    /// Renders an `ItemContent::Changes` item using the ONE canonical
    /// `edit_card::File::view` diff card component (replacing the deleted
    /// plain-code-block `"Patch"` renderer everywhere in the transcript).
    pub(super) fn changes_cards_view(
        &self,
        item: &chat::Item,
        cached: &CachedItem,
    ) -> Element<'static, Message> {
        let ItemContent::Changes { changes, status } = &item.content else {
            return widget::Space::new().into();
        };
        if changes.is_empty() {
            return design::caption(if *status == ToolStatus::Running {
                "The edit is still being written."
            } else {
                "No file changes were reported."
            })
            .into();
        }
        let target = self.target;
        let directory = self.working_directory();
        let source = match &self.selected_subagent {
            Some(id) => chat::FileChangeSource::Subagent { id: id.clone() },
            None => chat::FileChangeSource::Conversation,
        };
        fn change_diff(item: &chat::Item, index: usize) -> &str {
            match &item.content {
                ItemContent::Changes { changes, .. } => {
                    changes.get(index).map_or("", |change| change.diff.as_str())
                }
                _ => "",
            }
        }
        let owner = self
            .step_items()
            .iter()
            .find(|candidate| candidate.id == item.id);
        let cards: Vec<Element<'static, Message>> = changes
            .iter()
            .enumerate()
            .map(|(index, change)| {
                let preview = match owner {
                    Some(owner) if index < cached.edits.len() => {
                        super::edit_card::Slot::preview(&cached.edits, index, owner, change_diff)
                            .map(std::borrow::Cow::Borrowed)
                    }
                    _ => cached
                        .edits
                        .get(index)
                        .and_then(|slot| slot.get())
                        .map(std::borrow::Cow::Borrowed)
                        .or_else(|| {
                            (change.diff.len() <= super::edit_card::INLINE_BYTES).then(|| {
                                std::borrow::Cow::Owned(super::edit_card::Preview::read(
                                    &change.diff,
                                ))
                            })
                        }),
                };
                let pending = preview.is_none();
                let kind = match &change.kind {
                    ChangeKind::Added => super::edit_card::Change::Added,
                    ChangeKind::Deleted => super::edit_card::Change::Deleted,
                    ChangeKind::Updated => super::edit_card::Change::Edited,
                    ChangeKind::Renamed { from } => super::edit_card::Change::Renamed(
                        turn::shown_path(from, directory).into_owned(),
                    ),
                };
                let styled = match owner {
                    Some(_) if index < cached.edits.len() && kind.shows_lines() => {
                        super::edit_card::Slot::styled(
                            &cached.edits,
                            index,
                            &change.path,
                            self.syntax_theme,
                        )
                    }
                    _ => None,
                };
                let (counts, mut lines, hidden) = match preview {
                    // A deleted file's card is its heading alone.
                    Some(preview) if !kind.shows_lines() => (preview.counts, Vec::new(), 0),
                    Some(preview) => (
                        preview.counts,
                        preview
                            .lines
                            .iter()
                            .enumerate()
                            .map(|(line, shown)| {
                                super::edit_card::CardLine::new(
                                    shown.clone(),
                                    styled.as_ref(),
                                    line,
                                )
                            })
                            .collect(),
                        preview.hidden(),
                    ),
                    None => (None, Vec::new(), 0),
                };
                super::edit_card::dedent(&mut lines);
                let file = super::edit_card::File {
                    path: turn::shown_path(&change.path, directory).into_owned(),
                    full_path: turn::full_path(&change.path, directory),
                    change: kind,
                    counts,
                    lines,
                    hidden,
                    pending,
                    patch_too_large: change.patch_too_large,
                };
                let control = format!("step-edit-card.{}.{index}", item.id);
                let id = card_control_id(target.card, &control);
                let key = chat::FileChangeKey {
                    source: source.clone(),
                    path: change.path.clone(),
                };
                file.view(
                    Some(action(Action::OpenEdit(
                        target,
                        key,
                        item.id.clone(),
                        control,
                    ))),
                    id,
                )
            })
            .collect();
        widget::column::with_children(cards)
            .spacing(GAP_S)
            .width(Length::Fill)
            .into()
    }

    fn step_row(
        &self,
        item: &chat::Item,
        cached: &CachedItem,
        settings: markdown::Settings,
        status: Option<disclosure::Status>,
    ) -> Element<'static, Message> {
        if is_compaction_notice(&item.content) {
            return self.compaction_divider_view(item, cached, settings);
        }
        // Where the turn was stopped: a marker with nothing to disclose and
        // no time of its own.
        if let Some(label) = self.stopped_turn_caption(item) {
            return disclosure::row(
                label.to_string(),
                label.into_owned(),
                Icon::Ended,
                None,
                None,
                None,
                None,
            );
        }
        let open = self.row_expanded(item);
        let mut rows = vec![self.step_button(item, cached, open, status)];
        if open {
            rows.push(hairline_divider());
            rows.push(
                widget::container(super::view::message_actions(
                    self.step_detail(item, cached, settings),
                    self.message_copy(item),
                    Alignment::Start,
                    self.row_copy_note_shown(item),
                ))
                .padding(iced::Padding::from([GAP_S, GAP_M]).bottom(DETAIL_FOOT))
                .width(Length::Fill)
                .into(),
            );
        }
        expanded_row_container(
            widget::column::with_children(rows).width(Length::Fill),
            open,
        )
    }

    /// The header occupies the whole row; copy and time-stamp controls remain
    /// available with the expanded detail instead of shifting its chevron.
    #[cfg(test)]
    pub(super) fn step_header(
        &self,
        item: &chat::Item,
        cached: &CachedItem,
        open: bool,
    ) -> Element<'static, Message> {
        self.step_button(item, cached, open, self.step_mark(item))
    }

    /// The verb, displayed path, and full absolute path of a step on one file,
    /// the file named the way the agent working in its directory names it, by
    /// the part that tells it apart. A command names the directory it ran in;
    /// anything else ran in the conversation's.
    fn named_file(
        &self,
        item: &chat::Item,
        title: Option<&tool_title::Title>,
    ) -> Option<(&'static str, String, Option<String>)> {
        chat::step_title::named_file_full(
            &item.content,
            title,
            self.session.launch.recipe.working_directory.as_path(),
            crate::ui_controls::home_folder(),
        )
    }

    /// How a shell command's row tells what it did, with the paths it
    /// names placed as the conversation's other rows place them: from the
    /// directory it moved to, the one it ran in, or the conversation's.
    pub(super) fn command_said(
        &self,
        item: &chat::Item,
        reading: &chat::command_reading::Reading,
    ) -> turn::Said {
        chat::step_title::said_command(
            &item.content,
            reading,
            self.session.launch.recipe.working_directory.as_path(),
            crate::ui_controls::home_folder(),
        )
    }

    /// Copy button shown on an expanded command card's header when its
    /// `Command` box is omitted because the header already shows the command,
    /// search pattern, or file path verbatim.
    fn header_copy(
        &self,
        item: &chat::Item,
        cached: &CachedItem,
        open: bool,
    ) -> disclosure::HeaderAction {
        let ItemContent::Command {
            command,
            action: command_action,
            ..
        } = &item.content
        else {
            return disclosure::HeaderAction::None;
        };
        let trimmed = command.trim();
        if !open
            || trimmed.is_empty()
            || drawn_call(
                &item.content,
                cached,
                &self.session.launch.recipe.working_directory,
            )
            .input
        {
            return disclosure::HeaderAction::Reserved;
        }
        let ready = match command_action {
            chat::CommandAction::Run => "Copy command",
            chat::CommandAction::Search => "Copy pattern",
            chat::CommandAction::Read => "Copy path",
            chat::CommandAction::List if trimmed.contains(['*', '?']) => "Copy pattern",
            chat::CommandAction::List => "Copy path",
        };
        let state = self.row_copy_state(item, Some(&CopyPart::Input));
        let row = self.row_target(item);
        // Step headers already carry a trailing status checkmark or red exit
        // badge, so replace the copy icon with a single compact `"Copied"`
        // button while confirming rather than putting a second checkmark next
        // to the row's status. Keep the same owned -> tooltip -> button spine
        // as `small_icon` so keyboard focus survives Ready -> Copied -> Ready.
        let (control, said, slot_width) = match &state {
            super::text_copy::CopyState::Copied => {
                let copy = Action::Copy(self.target, row.clone(), CopyPart::Input);
                let caption = widget::container(
                    design::caption("Copied")
                        .class(cosmic::theme::Text::Custom(design::timeline_text))
                        .wrapping(iced::widget::text::Wrapping::None),
                )
                .class(design::transparent())
                .align_y(Alignment::Center)
                .height(Length::Fill);
                let button = widget::button::custom(caption)
                    .name("Copied")
                    .class(crate::ui_controls::control_style(false, None))
                    .height(design::COMPACT_CONTROL_SIZE)
                    .padding([0, space::XS as u16])
                    .on_press(action(copy));
                (
                    crate::ui_controls::owned(
                        (row, CopyPart::Input),
                        crate::interaction::tipless_tooltip(button),
                    ),
                    None,
                    disclosure::header_copied_slot(),
                )
            }
            _ => {
                let copy = Action::Copy(self.target, row, CopyPart::Input);
                (
                    small_icon(state.icon(), state.label(ready), copy),
                    state.said(),
                    disclosure::HEADER_ACTION_SLOT,
                )
            }
        };
        disclosure::HeaderAction::Active {
            control,
            said,
            slot_width,
            pinned: state.is_telling(),
        }
    }

    /// The summary line's toggle, with an overlaid copy button on expanded
    /// command cards whose `Command` box is omitted.
    fn step_button(
        &self,
        item: &chat::Item,
        cached: &CachedItem,
        open: bool,
        status: Option<disclosure::Status>,
    ) -> Element<'static, Message> {
        let target = self.target;
        // A step that worked with another agent says what it did in the
        // conversation's own names rather than reprinting its command.
        let coordinated = cached.coordination.as_deref();
        let reading = cached.reading_of(item);
        let said = reading
            .filter(|_| coordinated.is_none())
            .map(|reading| self.command_said(item, reading));
        let (verb, label, path, full_path) = match (coordinated, said) {
            (Some(coordinated), _) => {
                let (verb, label) = coordinated.line(&|id| self.listed_agent_name(id));
                (verb, label, false, None)
            }
            (None, Some(said)) => (said.verb.to_owned(), said.label, said.path, said.full_path),
            (None, None) => match self.named_file(item, cached.title_of(item)) {
                Some((verb, path, full_path)) => (verb.to_owned(), path, true, full_path),
                None => {
                    let (verb, label) = turn::step_title(&item.content, cached.title_of(item));
                    (verb.to_owned(), label.into_owned(), false, None)
                }
            },
        };
        let glyph = coordinated
            .and_then(Coordinated::glyph)
            .unwrap_or_else(|| step_glyph(item, reading));
        // A step still running without the transcript's one activity
        // indicator is marked as under way all the same, by a still dot.
        let status = status.or_else(|| {
            (item.content.status() == Some(ToolStatus::Running))
                .then_some(disclosure::Status::Working)
        });
        let mut said = label;
        let outcome = if let ItemContent::Command {
            exit_code: Some(code),
            ..
        } = item.content
            && code != 0
        {
            Some(disclosure::Outcome {
                text: format!("exit {code}"),
                error: matches!(
                    item.content.status(),
                    Some(ToolStatus::Failed | ToolStatus::Denied)
                ),
            })
        } else {
            if status.is_none()
                && let Some(word) = item.content.status().and_then(unsettled_word)
            {
                // Where the row marks how it stands, its words do not say it
                // again; only a row left without a mark does.
                said.push_str(&format!(" · {word}"));
            }
            None
        };
        let label = if verb.is_empty() {
            said.clone()
        } else {
            format!("{verb} {said}")
        };
        let elapsed = disclosure::item_elapsed(item, &self.shared_source_clock);
        let mut name = label.clone();
        if let Some(description) = turn::command_description(&item.content) {
            name.push_str(&format!(" · {description}"));
        }
        let headline = if path {
            disclosure::Headline::Path {
                verb,
                path: said,
                full_path,
            }
        } else {
            disclosure::Headline::Text(turn::headline(label))
        };
        disclosure::row_with_outcome(
            headline,
            name,
            glyph,
            status,
            outcome,
            elapsed,
            Some(open),
            Some(Action::Toggle(target, self.row_target(item))),
            self.header_copy(item, cached, open),
        )
    }

    /// How a step's row stands: held until the person answers what it asks,
    /// or as its own status says.
    pub(super) fn step_mark(&self, item: &chat::Item) -> Option<disclosure::Status> {
        // A subagent's steps are in a transcript of their own, and what it
        // asks is matched to none of them.
        let wait = if self.selected_subagent.is_none() {
            self.step_wait(item)
        } else {
            None
        };
        wait.map(disclosure::Status::Waiting)
            .or_else(|| self.step_status(item).map(Into::into))
    }

    /// What a step's row draws for its status. A step inside a strip leaves
    /// the activity indicator to the strip above it; in a subagent's own
    /// transcript, where steps stand alone, only the newest row carries it.
    /// A running step that does not keeps its kind glyph, while its verb and
    /// counting time still say it is running.
    pub(super) fn step_status(&self, item: &chat::Item) -> Option<ToolStatus> {
        let newest = self.selected_subagent.is_some()
            && self
                .step_items()
                .last()
                .is_some_and(|last| last.id == item.id);
        item.content
            .status()
            .filter(|status| *status != ToolStatus::Running || newest)
    }

    /// Says, beneath an input or output shown as an excerpt, that only its
    /// start and end are shown and what Copy takes, so the line marking the
    /// gap is not mistaken for something the step printed.
    fn excerpt_note(&self, item: &chat::Item, part: CopyPart) -> Option<Element<'static, Message>> {
        let shown = match (&part, &item.content) {
            (CopyPart::Input, ItemContent::Tool { input, .. }) => input,
            (
                CopyPart::Output,
                ItemContent::Command { output, .. } | ItemContent::Tool { output, .. },
            ) => output,
            _ => return None,
        };
        let copies_whole =
            matches!(part, CopyPart::Output) && self.excerpted_output_source(item).is_some();
        (copies_whole || chat::is_excerpt(shown)).then(|| {
            design::caption(excerpt_note(&part, copies_whole))
                .class(cosmic::theme::Text::Custom(design::muted_text))
                .into()
        })
    }

    /// The bounded height a step's raw output is allowed to occupy before it
    /// scrolls inside its own surface, so one long build log cannot bury the
    /// steps that follow it.
    const OUTPUT_HEIGHT: f32 = 320.0;

    pub(super) fn step_detail(
        &self,
        item: &chat::Item,
        cached: &CachedItem,
        settings: markdown::Settings,
    ) -> Element<'static, Message> {
        let mut rows: Vec<Element<'static, Message>> = Vec::new();
        // What a coordinating step collected reads as messages, ahead of the
        // command and output they were printed in. A card draws its steps'
        // details itself, under their rows.
        if let Some(coordinated) = cached
            .coordination
            .as_deref()
            .filter(|coordinated| !coordinated.is_card())
        {
            for step in coordinated.steps() {
                rows.extend(self.arrived(item, cached, step, "From", settings));
            }
        }
        rows.extend(self.raw_detail(item, cached, settings));
        // Commands, output and tool inputs keep their own copy controls;
        // the expanded step adds whole-message actions beneath this detail.
        widget::column::with_children(rows)
            .spacing(space::S)
            .width(Length::Fill)
            .into()
    }

    /// Cheap emptiness predicate matching [`Self::raw_detail`] for command and
    /// tool items so folded call sections do not build view elements just to
    /// test whether they are non-empty.
    pub(super) fn has_raw_detail(&self, item: &chat::Item, cached: &CachedItem) -> bool {
        match &item.content {
            ItemContent::Command { .. } => true,
            ItemContent::Tool { .. } => {
                let drawn = drawn_call(
                    &item.content,
                    cached,
                    &self.session.launch.recipe.working_directory,
                );
                drawn.input
                    || matches!(drawn.output, DrawnOutput::Text | DrawnOutput::Nothing)
                    || entered_plan_mode(&item.content)
            }
            _ => false,
        }
    }

    /// What a step ran and what came back, as its provider recorded them:
    /// the command or the tool's input, and its output. A coordination card
    /// keeps these folded beneath what its steps said, which they repeat.
    pub(super) fn raw_detail(
        &self,
        item: &chat::Item,
        cached: &CachedItem,
        settings: markdown::Settings,
    ) -> Vec<Element<'static, Message>> {
        let mut rows: Vec<Element<'static, Message>> = Vec::new();
        let drawn = drawn_call(
            &item.content,
            cached,
            &self.session.launch.recipe.working_directory,
        );
        match &item.content {
            // A notice's body is a log line or a raw result, drawn verbatim.
            ItemContent::Delivery {
                kind: chat::DeliveryKind::Notice,
                ..
            } => rows.push(literal_content::notice_body(
                self,
                item,
                cached,
                settings,
                Some(Self::OUTPUT_HEIGHT),
            )),
            ItemContent::Text { .. } | ItemContent::Delivery { .. } => {
                rows.push(prose::view_on(
                    cached,
                    settings,
                    self.target,
                    self.find.as_deref(),
                    design::raised,
                ));
            }
            ItemContent::Command {
                working_directory,
                label,
                command,
                status,
                action,
                ..
            } => {
                // The provider's own account of what the command is for: the
                // closed row names the command, so this is where it is read.
                if let Some(description) = turn::command_description(&item.content) {
                    rows.push(
                        design::body(description.to_owned())
                            .class(cosmic::theme::Text::Custom(design::timeline_text))
                            .into(),
                    );
                }
                if drawn.input {
                    rows.push(self.tool_code_surface(
                        item,
                        cached,
                        CopyPart::Input,
                        &turn::command_caption(
                            working_directory,
                            &self.session.launch.recipe.working_directory,
                        ),
                        Some(Self::OUTPUT_HEIGHT),
                    ));
                }
                // Nothing has run while the model is still writing the call.
                let unwritten = *status == ToolStatus::Running
                    && command.trim().is_empty()
                    && label.trim().is_empty();
                let printed = drawn.output == DrawnOutput::Text;
                if unwritten && !printed {
                    rows.push(
                        design::caption(match action {
                            chat::CommandAction::Run => "Waiting for the command.",
                            chat::CommandAction::Read => "Waiting for the file to read.",
                            chat::CommandAction::Search | chat::CommandAction::List => {
                                "Waiting for the pattern."
                            }
                        })
                        .into(),
                    );
                } else if !printed {
                    rows.push(design::caption(no_output(item.content.status())).into());
                } else {
                    let output_dir = (!drawn.input).then(|| {
                        turn::command_directory(
                            working_directory,
                            &self.session.launch.recipe.working_directory,
                        )
                    });
                    let caption = match output_dir.flatten() {
                        Some(dir) => format!("Output · {dir}"),
                        None => "Output".to_owned(),
                    };
                    rows.push(self.tool_code_surface(
                        item,
                        cached,
                        CopyPart::Output,
                        &caption,
                        Some(Self::OUTPUT_HEIGHT),
                    ));
                    rows.extend(self.excerpt_note(item, CopyPart::Output));
                }
            }
            ItemContent::Changes { .. } => {
                rows.push(self.changes_cards_view(item, cached));
            }
            ItemContent::WebSearch { .. } => {
                rows.push(literal_content::search_view(self, item, cached, settings))
            }
            ItemContent::Tool { output, .. } => {
                if entered_plan_mode(&item.content) {
                    rows.push(design::body(ENTERED_PLAN_MODE).into());
                }
                if drawn.input {
                    rows.push(self.tool_code_surface(
                        item,
                        cached,
                        CopyPart::Input,
                        "Input",
                        Some(Self::OUTPUT_HEIGHT),
                    ));
                    rows.extend(self.excerpt_note(item, CopyPart::Input));
                }
                match drawn.output {
                    DrawnOutput::Text => {
                        rows.push(self.tool_code_surface(
                            item,
                            cached,
                            CopyPart::Output,
                            "Output",
                            Some(Self::OUTPUT_HEIGHT),
                        ));
                        rows.extend(self.excerpt_note(item, CopyPart::Output));
                    }
                    DrawnOutput::Nothing => {
                        rows.push(design::caption(no_output(item.content.status())).into())
                    }
                    // The map can hold a last message no row has, for an
                    // agent whose transcript never arrived, so it stays a
                    // click away.
                    DrawnOutput::AgentStates if !output.is_empty() => rows.push(
                        self.copy_json(
                            item,
                            CopyPart::Received,
                            "Copy the agents' states exactly as the agent sent them",
                        )
                        .0,
                    ),
                    DrawnOutput::AgentStates | DrawnOutput::Elsewhere => {}
                }
            }
            ItemContent::Image { path, .. } => {
                if let Some(handle) = &cached.image {
                    rows.push(
                        iced::widget::image(handle.clone())
                            .width(Length::Fill)
                            .height(240)
                            .content_fit(iced::ContentFit::Contain)
                            .into(),
                    );
                } else if path.starts_with("data:") {
                    rows.push(
                        design::caption("This image is damaged or too large to show.").into(),
                    );
                }
                if let Some(description) =
                    literal_content::image_field(self, item, cached, 0, settings)
                {
                    rows.push(description);
                }
                if let Some(literal_content::Content::Image { url: Some(url), .. }) =
                    self.prepared_literal(item)
                {
                    rows.push(
                        widget::button::link("Open image")
                            .on_press(action(Action::OpenSharedUrl(self.target, url.clone())))
                            .into(),
                    );
                } else {
                    let mut caption = settings;
                    caption.text_size = design::text_caption().into();
                    if let Some(path) = literal_content::image_field(self, item, cached, 1, caption)
                    {
                        rows.push(path);
                    }
                }
            }
        }
        rows
    }
}

/// What stands for the output of a step that has none. One still under way may
/// have some yet.
fn no_output(status: Option<ToolStatus>) -> &'static str {
    match status {
        Some(ToolStatus::Running | ToolStatus::Waiting) => "No output yet.",
        _ => "No output.",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iced::advanced::{
        Layout, Shell, clipboard, layout,
        widget::{Operation, Tree, operation::Focusable},
    };

    #[derive(Default)]
    struct FocusHeader {
        assign: bool,
        focused: Option<bool>,
    }

    impl Operation for FocusHeader {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }

        fn focusable(
            &mut self,
            _: Option<&widget::Id>,
            _: iced::Rectangle,
            state: &mut dyn Focusable,
        ) {
            if self.focused.is_none() {
                if self.assign {
                    state.focus();
                }
                self.focused = Some(state.is_focused());
            }
        }
    }

    /// A native Enter press must keep reaching the same header after both
    /// disclosure transitions, including the group that used to change its
    /// root widget when it opened.
    #[test]
    fn step_and_group_headers_retain_keyboard_focus_through_repeated_toggles() {
        let item = chat::Item {
            id: "keyboard-command".into(),
            role: chat::Role::Assistant,
            content: ItemContent::Command {
                label: "Check the fixture".into(),
                command: "git status --short".into(),
                working_directory: "/project".into(),
                action: chat::CommandAction::Run,
                status: ToolStatus::Succeeded,
                exit_code: Some(0),
                duration_ms: Some(12_000),
                output: "Working tree clean".into(),
            },
            started_at: Some(1_000),
            at: Some(13_000),
        };
        let renderer = crate::app::tests::headless_renderer();
        let viewport = iced::Rectangle::with_size(iced::Size::new(275.0, 1_000.0));
        let settings = design::markdown_settings(&cosmic::theme::active(), design::TEXT_TRANSCRIPT);
        for group in [false, true] {
            let (mut runtime, _handle) =
                super::super::view::prepared_runtime_for_test(std::slice::from_ref(&item));
            let key = runtime.turns[0].key.clone();
            let build = |runtime: &Runtime| {
                if group {
                    runtime.step_strip(&runtime.turns[0], |_| Vec::new())
                } else {
                    runtime.step_view(&item, &runtime.cache[&item.id], settings)
                }
            };
            let mut tree = Tree::new(build(&runtime).as_widget());
            for (index, open) in [false, true, false].into_iter().enumerate() {
                runtime.opened.edit().insert(key.clone(), open);
                if open {
                    runtime.expanded.edit().insert(item.id.clone());
                } else {
                    runtime.expanded.edit().remove(&item.id);
                }
                let mut element = build(&runtime);
                tree.diff(element.as_widget_mut());
                let node = element.as_widget_mut().layout(
                    &mut tree,
                    &renderer,
                    &layout::Limits::new(iced::Size::ZERO, viewport.size()),
                );
                let mut focus = FocusHeader {
                    assign: index == 0,
                    ..Default::default()
                };
                element.as_widget_mut().operate(
                    &mut tree,
                    Layout::new(&node),
                    &renderer,
                    &mut focus,
                );
                assert_eq!(focus.focused, Some(true), "group={group}, open={open}");

                let enter = iced::Event::Keyboard(iced::keyboard::Event::KeyPressed {
                    key: iced::keyboard::Key::Named(iced::keyboard::key::Named::Enter),
                    modified_key: iced::keyboard::Key::Named(iced::keyboard::key::Named::Enter),
                    physical_key: iced::keyboard::key::Physical::Code(
                        iced::keyboard::key::Code::Enter,
                    ),
                    location: iced::keyboard::Location::Standard,
                    modifiers: iced::keyboard::Modifiers::empty(),
                    text: None,
                    repeat: false,
                });
                let mut messages = Vec::new();
                element.as_widget_mut().update(
                    &mut tree,
                    &enter,
                    Layout::new(&node),
                    iced::mouse::Cursor::Unavailable,
                    &renderer,
                    &mut clipboard::Null,
                    &mut Shell::new(&mut messages),
                    &viewport,
                );
                assert_eq!(messages.len(), 1, "one Enter emits one disclosure action");
                match &messages[0] {
                    Message::ChatUi(Action::ToggleTurn(target, id)) if group => {
                        assert_eq!(*target, runtime.target);
                        assert_eq!(id, &key);
                    }
                    Message::ChatUi(Action::Toggle(target, id)) if !group => {
                        assert_eq!(*target, runtime.target);
                        assert_eq!(id.id, item.id);
                    }
                    _ => panic!("the focused header must emit its own disclosure action"),
                }
            }
        }
    }

    fn command(status: ToolStatus, exit_code: Option<i32>) -> ItemContent {
        ItemContent::Command {
            label: String::new(),
            command: "sleep 30".into(),
            working_directory: "/project".into(),
            action: chat::CommandAction::Run,
            status,
            exit_code,
            duration_ms: None,
            output: "Blocked: standalone sleep 30.".into(),
        }
    }

    /// What is said of a command that was turned away is a sentence and wraps;
    /// what one that ran printed keeps its columns.
    #[test]
    fn only_a_command_that_never_ran_reads_as_a_sentence() {
        assert!(never_ran(&command(ToolStatus::Failed, None)));
        assert!(never_ran(&command(ToolStatus::Denied, None)));
        assert!(!never_ran(&command(ToolStatus::Failed, Some(1))));
        assert!(!never_ran(&command(ToolStatus::Succeeded, None)));
        assert!(!never_ran(&command(ToolStatus::Running, None)));
        // An agent that reports no exit status may have run it.
        for printed in ["PID   COMMAND\n1     init", "a.rs\t12"] {
            let mut printing = command(ToolStatus::Failed, None);
            if let ItemContent::Command { output, .. } = &mut printing {
                *output = printed.into();
            }
            assert!(!never_ran(&printing), "{printed:?}");
        }
    }

    /// A step still running hasn't ended with nothing to show.
    #[test]
    fn only_a_finished_step_says_it_had_no_output() {
        let settings = design::markdown_settings(&cosmic::theme::active(), design::TEXT_TRANSCRIPT);
        for (status, says) in [
            (ToolStatus::Running, "No output yet."),
            (ToolStatus::Succeeded, "No output."),
        ] {
            let mut silent = command(status, None);
            if let ItemContent::Command { output, .. } = &mut silent {
                output.clear();
            }
            let tool = ItemContent::Tool {
                name: "fetch".into(),
                input: String::new(),
                output: String::new(),
                status,
            };
            for content in [silent, tool] {
                let item = chat::Item {
                    id: "silent".into(),
                    role: chat::Role::Assistant,
                    content,
                    started_at: None,
                    at: None,
                };
                let (runtime, _handle) =
                    super::super::view::prepared_runtime_for_test(std::slice::from_ref(&item));
                let mut detail = runtime.step_detail(&item, &runtime.cache[&item.id], settings);
                let said =
                    super::super::test_support::texts(&mut detail, iced::Size::new(600.0, 400.0));
                assert!(said.iter().any(|text| text == says), "{said:?}");
            }
        }
    }

    /// The agents' states a call came back with are not drawn, but an agent
    /// whose transcript never arrived has its last message only there, so
    /// they stay a click away.
    #[test]
    fn the_agents_states_behind_a_call_can_be_copied() {
        let states = r#"{"thread-a":{"status":{"type":"completed"},"message":"Docs checked"}}"#;
        let settings = design::markdown_settings(&cosmic::theme::active(), design::TEXT_TRANSCRIPT);
        for (output, offered) in [(states, true), ("", false)] {
            let item = chat::Item {
                id: "wait".into(),
                role: chat::Role::Assistant,
                content: ItemContent::Tool {
                    name: "wait".into(),
                    input: String::new(),
                    output: output.into(),
                    status: ToolStatus::Succeeded,
                },
                started_at: None,
                at: None,
            };
            let (mut runtime, _handle) =
                super::super::view::prepared_runtime_for_test(std::slice::from_ref(&item));
            let readings = chat::coordination::recognize(&item, crate::agent::Provider::Codex);
            runtime.cache.edit().get_mut(&item.id).unwrap().coordination =
                Some(Coordinated::of(readings).into());
            let rows = runtime.raw_detail(&item, &runtime.cache[&item.id], settings);
            let mut detail: Element<'_, Message> = widget::column::with_children(rows).into();
            let said =
                super::super::test_support::texts(&mut detail, iced::Size::new(600.0, 400.0));
            assert_eq!(
                said.iter().any(|text| text == "Copy JSON"),
                offered,
                "{said:?}"
            );
            assert!(
                !said.iter().any(|text| text.contains("thread-a")),
                "{said:?}"
            );
        }
    }

    #[test]
    fn file_step_rows_carry_full_path_tooltip_and_non_file_steps_do_not() {
        use std::time::{Duration, Instant};

        let read_item = chat::Item {
            id: "read-file".into(),
            role: chat::Role::Assistant,
            content: ItemContent::Command {
                label: "/project/src/app.rs".into(),
                command: "/project/src/app.rs".into(),
                working_directory: "/project".into(),
                action: chat::CommandAction::Read,
                status: ToolStatus::Succeeded,
                exit_code: None,
                duration_ms: Some(1_000),
                output: "fn main() {}\n".into(),
            },
            started_at: Some(1_000),
            at: Some(2_000),
        };
        let run_item = chat::Item {
            id: "run-tests".into(),
            role: chat::Role::Assistant,
            content: ItemContent::Command {
                label: "Run tests".into(),
                command: "cargo test --lib".into(),
                working_directory: "/project".into(),
                action: chat::CommandAction::Run,
                status: ToolStatus::Succeeded,
                exit_code: Some(0),
                duration_ms: Some(2_000),
                output: "ok".into(),
            },
            started_at: Some(2_000),
            at: Some(4_000),
        };

        let renderer = crate::app::tests::headless_renderer();
        let viewport = iced::Rectangle::with_size(iced::Size::new(500.0, 200.0));
        let hover_opens_tooltip = |element: &mut Element<'static, Message>| -> bool {
            let mut tree = Tree::new(element.as_widget());
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(iced::Size::ZERO, viewport.size()),
            );
            let bounds = node.bounds();
            let cursor = iced::mouse::Cursor::Available(iced::Point::new(
                bounds.center_x(),
                bounds.center_y(),
            ));
            let t0 = Instant::now();
            for at in [t0, t0 + Duration::from_millis(500)] {
                let mut messages = Vec::new();
                element.as_widget_mut().update(
                    &mut tree,
                    &iced::Event::Window(iced::window::Event::RedrawRequested(at)),
                    Layout::new(&node),
                    cursor,
                    &renderer,
                    &mut clipboard::Null,
                    &mut Shell::new(&mut messages),
                    &viewport,
                );
            }
            element
                .as_widget_mut()
                .overlay(
                    &mut tree,
                    Layout::new(&node),
                    &renderer,
                    &viewport,
                    iced::Vector::ZERO,
                )
                .is_some()
        };

        let (runtime, _handle) =
            super::super::view::prepared_runtime_for_test(std::slice::from_ref(&read_item));
        assert_eq!(
            runtime.named_file(&read_item, None),
            Some((
                "Read",
                "src/app.rs".into(),
                Some("/project/src/app.rs".into()),
            ))
        );
        assert_eq!(
            runtime.strip_headline(&runtime.turns[0]).tooltip(),
            Some("/project/src/app.rs")
        );
        let mut header = runtime.step_header(&read_item, &runtime.cache[&read_item.id], false);
        assert!(
            hover_opens_tooltip(&mut header),
            "shortened file step row must open its full-path tooltip on hover"
        );
        let unshortened = super::super::disclosure::Headline::Path {
            verb: "Read".into(),
            path: "/etc/hosts".into(),
            full_path: Some("/etc/hosts".into()),
        };
        assert_eq!(
            unshortened.tooltip(),
            None,
            "a path tooltip repeating the path shown says nothing"
        );

        let (run_runtime, _run_handle) =
            super::super::view::prepared_runtime_for_test(std::slice::from_ref(&run_item));
        assert_eq!(run_runtime.named_file(&run_item, None), None);
        assert_eq!(
            run_runtime.strip_headline(&run_runtime.turns[0]).tooltip(),
            None
        );
        let mut run_header =
            run_runtime.step_header(&run_item, &run_runtime.cache[&run_item.id], false);
        assert!(
            !hover_opens_tooltip(&mut run_header),
            "step without a file path must not open a path tooltip"
        );
    }

    #[test]
    fn expanded_builtin_read_omits_redundant_command_box_while_shell_read_keeps_it() {
        let builtin_read = chat::Item {
            id: "builtin-read".into(),
            role: chat::Role::Assistant,
            content: ItemContent::Command {
                label: "/project/src/app.rs".into(),
                command: "/project/src/app.rs".into(),
                working_directory: "/project".into(),
                action: chat::CommandAction::Read,
                status: ToolStatus::Succeeded,
                exit_code: None,
                duration_ms: Some(1_000),
                output: "fn main() {}\n".into(),
            },
            started_at: Some(1_000),
            at: Some(2_000),
        };
        let shell_read = chat::Item {
            id: "shell-read".into(),
            role: chat::Role::Assistant,
            content: ItemContent::Command {
                label: "src/app.rs".into(),
                command: "sed -n '1,40p' src/app.rs".into(),
                working_directory: "/project".into(),
                action: chat::CommandAction::Read,
                status: ToolStatus::Succeeded,
                exit_code: Some(0),
                duration_ms: Some(1_000),
                output: "fn main() {}\n".into(),
            },
            started_at: Some(2_000),
            at: Some(3_000),
        };
        let settings = design::markdown_settings(&cosmic::theme::active(), design::TEXT_TRANSCRIPT);
        let renderer = crate::app::tests::headless_renderer();
        let collect = |rows: Vec<Element<'static, Message>>| -> Vec<String> {
            let mut detail: Element<'_, Message> = widget::column::with_children(rows).into();
            let (mut tree, node) = super::super::test_support::laid_out(
                &mut detail,
                &renderer,
                iced::Size::new(600.0, 400.0),
            );
            super::super::test_support::operated(
                &mut detail,
                &mut tree,
                &node,
                &renderer,
                super::super::test_support::TextsAndProse::default(),
            )
            .0
        };

        let (mut runtime, _handle) = super::super::view::prepared_runtime_for_test(&[
            builtin_read.clone(),
            shell_read.clone(),
        ]);
        for item in [&builtin_read, &shell_read] {
            let previous = runtime.cache.edit().remove(&item.id);
            let opened = CachedItem::updated(
                &item.content,
                runtime.syntax_theme,
                previous,
                true,
                false,
                None,
            );
            runtime.cache.edit().insert(item.id.clone(), opened);
        }

        let root = std::path::Path::new("/project");
        let builtin_cached = &runtime.cache[&builtin_read.id];
        let builtin_drawn = drawn_call(&builtin_read.content, builtin_cached, root);
        assert!(!builtin_drawn.input);
        assert!(builtin_drawn.output == DrawnOutput::Text);
        let builtin_texts = collect(runtime.raw_detail(&builtin_read, builtin_cached, settings));
        assert!(
            !builtin_texts.iter().any(|text| text == "Command"),
            "built-in Read must not render a redundant Command box: {builtin_texts:?}"
        );
        assert!(
            !builtin_texts
                .iter()
                .any(|text| text.contains("/project/src/app.rs")),
            "built-in Read must not repeat the absolute path in its body: {builtin_texts:?}"
        );
        assert!(
            builtin_texts.iter().any(|text| text == "Output")
                && builtin_texts.iter().any(|text| text.contains("fn main()")),
            "built-in Read still renders its Output box: {builtin_texts:?}"
        );

        let shell_cached = &runtime.cache[&shell_read.id];
        let shell_drawn = drawn_call(&shell_read.content, shell_cached, root);
        assert!(shell_drawn.input);
        assert!(shell_drawn.output == DrawnOutput::Text);
        let shell_texts = collect(runtime.raw_detail(&shell_read, shell_cached, settings));
        assert!(
            shell_texts.iter().any(|text| text == "Command")
                && shell_texts
                    .iter()
                    .any(|text| text.contains("sed -n '1,40p' src/app.rs")),
            "shell Read command must keep its Command box: {shell_texts:?}"
        );
        assert!(
            shell_texts.iter().any(|text| text == "Output")
                && shell_texts.iter().any(|text| text.contains("fn main()")),
            "shell Read command must keep its Output box: {shell_texts:?}"
        );
    }

    #[test]
    fn expanded_command_omits_box_when_header_already_shows_it_verbatim() {
        let settings = design::markdown_settings(&cosmic::theme::active(), design::TEXT_TRANSCRIPT);
        let make = |id: &str,
                    action: chat::CommandAction,
                    label: &str,
                    command: &str,
                    working_directory: &str,
                    status: ToolStatus,
                    exit_code: Option<i32>| chat::Item {
            id: id.into(),
            role: chat::Role::Assistant,
            content: ItemContent::Command {
                label: label.into(),
                command: command.into(),
                working_directory: working_directory.into(),
                action,
                status,
                exit_code,
                duration_ms: Some(2_000),
                output: "14 passed".into(),
            },
            started_at: Some(1_000),
            at: Some(3_000),
        };
        let short_run = make(
            "short-run",
            chat::CommandAction::Run,
            "Run the auth tests",
            "cargo test auth::",
            "/project",
            ToolStatus::Succeeded,
            Some(0),
        );
        let long_run = make(
            "long-run",
            chat::CommandAction::Run,
            "",
            "cargo test --workspace --all-targets -- --nocapture auth::refresh::race",
            "/project",
            ToolStatus::Succeeded,
            Some(0),
        );
        let multiline_run = make(
            "multiline-run",
            chat::CommandAction::Run,
            "Check status",
            "git status\ngit diff --stat",
            "/project",
            ToolStatus::Succeeded,
            Some(0),
        );
        let other_dir_run = make(
            "other-dir",
            chat::CommandAction::Run,
            "",
            "cargo test",
            "/project/crates/ui",
            ToolStatus::Succeeded,
            Some(0),
        );
        let builtin_search = make(
            "builtin-search",
            chat::CommandAction::Search,
            "retry_policy",
            "retry_policy",
            "/project",
            ToolStatus::Succeeded,
            None,
        );
        let subdir_search = make(
            "subdir-search",
            chat::CommandAction::Search,
            "retry_policy",
            "retry_policy",
            "/project/src/auth",
            ToolStatus::Succeeded,
            None,
        );
        let long_search = make(
            "long-search",
            chat::CommandAction::Search,
            "retry_policy_with_a_very_long_regex_pattern_that_exceeds_header_width",
            "retry_policy_with_a_very_long_regex_pattern_that_exceeds_header_width",
            "/project",
            ToolStatus::Succeeded,
            None,
        );
        let omp_read = make(
            "omp-read",
            chat::CommandAction::Read,
            "",
            "/project/src/auth.rs",
            "/project",
            ToolStatus::Succeeded,
            None,
        );
        let inherited_dir_read = make(
            "inherited-dir-read",
            chat::CommandAction::Read,
            "src/auth.rs",
            "/project/src/auth.rs",
            "",
            ToolStatus::Succeeded,
            None,
        );
        let failed_run = make(
            "failed-run",
            chat::CommandAction::Run,
            "Run cargo test auth::",
            "cargo test auth::",
            "/project",
            ToolStatus::Failed,
            Some(101),
        );
        let mut empty_failed_run = make(
            "empty-failed-run",
            chat::CommandAction::Run,
            "",
            "false",
            "/project",
            ToolStatus::Failed,
            Some(1),
        );
        if let ItemContent::Command { output, .. } = &mut empty_failed_run.content {
            output.clear();
        }
        let stopped_run = make(
            "stopped-run",
            chat::CommandAction::Run,
            "",
            "cargo test",
            "/project",
            ToolStatus::Stopped,
            Some(130),
        );
        let items = [
            short_run.clone(),
            long_run.clone(),
            multiline_run.clone(),
            other_dir_run.clone(),
            builtin_search.clone(),
            subdir_search.clone(),
            long_search.clone(),
            omp_read.clone(),
            inherited_dir_read.clone(),
            failed_run.clone(),
            empty_failed_run.clone(),
            stopped_run.clone(),
        ];
        let (mut runtime, _handle) = super::super::view::prepared_runtime_for_test(&items);
        runtime.session.launch.recipe.working_directory = std::path::PathBuf::from("/project");
        for item in &items {
            let previous = runtime.cache.edit().remove(&item.id);
            let opened = CachedItem::updated(
                &item.content,
                runtime.syntax_theme,
                previous,
                true,
                false,
                None,
            );
            runtime.cache.edit().insert(item.id.clone(), opened);
        }
        let root = std::path::Path::new("/project");
        assert!(!drawn_call(&short_run.content, &runtime.cache["short-run"], root).input);
        assert!(drawn_call(&long_run.content, &runtime.cache["long-run"], root).input);
        assert!(
            drawn_call(
                &multiline_run.content,
                &runtime.cache["multiline-run"],
                root
            )
            .input
        );
        assert!(drawn_call(&other_dir_run.content, &runtime.cache["other-dir"], root).input);
        assert!(
            !drawn_call(
                &builtin_search.content,
                &runtime.cache["builtin-search"],
                root
            )
            .input
        );
        assert!(
            !drawn_call(
                &subdir_search.content,
                &runtime.cache["subdir-search"],
                root
            )
            .input
        );
        assert!(drawn_call(&long_search.content, &runtime.cache["long-search"], root).input);
        assert!(!drawn_call(&omp_read.content, &runtime.cache["omp-read"], root).input);
        assert!(
            !drawn_call(
                &inherited_dir_read.content,
                &runtime.cache["inherited-dir-read"],
                root
            )
            .input
        );

        // Empty-output failed command pins exit 1 in the header and shows plain
        // "No output." below without repeating the exit code.
        let mut empty_detail: Element<'_, Message> =
            widget::column::with_children(runtime.raw_detail(
                &empty_failed_run,
                &runtime.cache["empty-failed-run"],
                settings,
            ))
            .into();
        let empty_texts =
            super::super::test_support::texts(&mut empty_detail, iced::Size::new(500.0, 200.0));
        assert!(
            empty_texts.iter().any(|text| text == "No output.")
                && !empty_texts.iter().any(|text| text.contains("exit 1")),
            "empty failed command must not repeat exit code below header: {empty_texts:?}"
        );

        // Stopped command with non-zero exit still pins exit 130 in its header.
        let mut stopped_header =
            runtime.step_header(&stopped_run, &runtime.cache["stopped-run"], false);
        let stopped_texts =
            super::super::test_support::texts(&mut stopped_header, iced::Size::new(220.0, 80.0));
        assert!(
            stopped_texts.iter().any(|text| text == "exit 130"),
            "stopped row header must keep exit code pinned: {stopped_texts:?}"
        );

        // A built-in subfolder search omits the duplicate pattern box and puts
        // its folder on the Output header instead.
        let mut search_detail: Element<'_, Message> = widget::column::with_children(
            runtime.raw_detail(&subdir_search, &runtime.cache["subdir-search"], settings),
        )
        .into();
        let search_texts =
            super::super::test_support::texts(&mut search_detail, iced::Size::new(500.0, 300.0));
        assert!(
            search_texts.iter().any(|text| text == "Output · src/auth"),
            "subfolder search must carry its directory on the Output header: {search_texts:?}"
        );

        // Failed short command keeps exit code visible in its row header (even
        // narrow) without repeating it on the Output header or in a duplicate
        // Command box or echo description.
        let mut header = runtime.step_header(&failed_run, &runtime.cache["failed-run"], false);
        let header_texts =
            super::super::test_support::texts(&mut header, iced::Size::new(220.0, 80.0));
        assert!(
            header_texts.iter().any(|text| text == "exit 101"),
            "failed row header must keep exit code pinned in narrow widths: {header_texts:?}"
        );
        let mut detail: Element<'_, Message> = widget::column::with_children(runtime.raw_detail(
            &failed_run,
            &runtime.cache["failed-run"],
            settings,
        ))
        .into();
        let detail_texts =
            super::super::test_support::texts(&mut detail, iced::Size::new(500.0, 300.0));
        assert!(
            detail_texts.iter().any(|text| text == "Output"),
            "expanded failed command must keep a clean Output header: {detail_texts:?}"
        );
        assert!(
            !detail_texts.iter().any(|text| text == "Command"
                || text == "Run cargo test auth::"
                || text == "Output · exit 101"),
            "expanded failed short command must omit redundant Command box, description, and repeated exit code: {detail_texts:?}"
        );
    }

    /// Every expanded command card with a non-empty command can still copy
    /// what it ran (its command, search pattern, or file path): cards that
    /// omit their redundant Command box offer the same hover/focus copy button
    /// with `"Copied"` feedback on the expanded header, without overlapping
    /// trailing status pills or collapsing the card when clicked.
    #[test]
    fn every_expanded_command_card_can_copy_what_it_ran() {
        let settings = design::markdown_settings(&cosmic::theme::active(), design::TEXT_TRANSCRIPT);
        let renderer = crate::app::tests::headless_renderer();
        let viewport = iced::Rectangle::with_size(iced::Size::new(540.0, 500.0));
        let make = |id: &str,
                    action: chat::CommandAction,
                    label: &str,
                    command: &str,
                    working_directory: &str,
                    status: ToolStatus,
                    exit_code: Option<i32>| chat::Item {
            id: id.into(),
            role: chat::Role::Assistant,
            content: ItemContent::Command {
                label: label.into(),
                command: command.into(),
                working_directory: working_directory.into(),
                action,
                status,
                exit_code,
                duration_ms: Some(1_000),
                output: "output line".into(),
            },
            started_at: Some(1_000),
            at: Some(2_000),
        };
        let cases: Vec<(chat::Item, &'static str, bool)> = vec![
            (
                make(
                    "short-run",
                    chat::CommandAction::Run,
                    "Run auth tests",
                    "cargo test auth::",
                    "/project",
                    ToolStatus::Succeeded,
                    Some(0),
                ),
                "Copy command",
                true,
            ),
            (
                make(
                    "failed-short-run",
                    chat::CommandAction::Run,
                    "",
                    "cargo test auth::",
                    "/project",
                    ToolStatus::Failed,
                    Some(101),
                ),
                "Copy command",
                true,
            ),
            (
                make(
                    "long-run",
                    chat::CommandAction::Run,
                    "",
                    "cargo test --workspace --all-targets -- --nocapture auth::refresh::race",
                    "/project",
                    ToolStatus::Succeeded,
                    Some(0),
                ),
                "Copy this block",
                false,
            ),
            (
                make(
                    "multiline-run",
                    chat::CommandAction::Run,
                    "",
                    "git status\ngit diff --stat",
                    "/project",
                    ToolStatus::Succeeded,
                    Some(0),
                ),
                "Copy this block",
                false,
            ),
            (
                make(
                    "other-dir-run",
                    chat::CommandAction::Run,
                    "",
                    "cargo test",
                    "/project/crates/ui",
                    ToolStatus::Succeeded,
                    Some(0),
                ),
                "Copy this block",
                false,
            ),
            (
                make(
                    "builtin-search",
                    chat::CommandAction::Search,
                    "backoff_delay",
                    "backoff_delay",
                    "/project",
                    ToolStatus::Succeeded,
                    None,
                ),
                "Copy pattern",
                true,
            ),
            (
                make(
                    "subdir-search",
                    chat::CommandAction::Search,
                    "retry_policy",
                    "retry_policy",
                    "/project/src/auth",
                    ToolStatus::Succeeded,
                    None,
                ),
                "Copy pattern",
                true,
            ),
            (
                make(
                    "long-search",
                    chat::CommandAction::Search,
                    "retry_policy_with_a_very_long_regex_pattern_that_exceeds_header_width",
                    "retry_policy_with_a_very_long_regex_pattern_that_exceeds_header_width",
                    "/project",
                    ToolStatus::Succeeded,
                    None,
                ),
                "Copy this block",
                false,
            ),
            (
                make(
                    "builtin-read",
                    chat::CommandAction::Read,
                    "/project/src/app.rs",
                    "/project/src/app.rs",
                    "/project",
                    ToolStatus::Succeeded,
                    None,
                ),
                "Copy path",
                true,
            ),
            (
                make(
                    "shell-read",
                    chat::CommandAction::Read,
                    "src/app.rs",
                    "sed -n '1,40p' src/app.rs",
                    "/project",
                    ToolStatus::Succeeded,
                    Some(0),
                ),
                "Copy this block",
                false,
            ),
            (
                make(
                    "glob-list",
                    chat::CommandAction::List,
                    "**/*.rs",
                    "**/*.rs",
                    "/project",
                    ToolStatus::Succeeded,
                    None,
                ),
                "Copy pattern",
                true,
            ),
            (
                make(
                    "dir-list",
                    chat::CommandAction::List,
                    "src/auth",
                    "src/auth",
                    "/project",
                    ToolStatus::Succeeded,
                    None,
                ),
                "Copy path",
                true,
            ),
        ];
        let items: Vec<chat::Item> = cases.iter().map(|(item, _, _)| item.clone()).collect();
        let (mut runtime, _handle) = super::super::view::prepared_runtime_for_test(&items);
        runtime.session.launch.recipe.working_directory = std::path::PathBuf::from("/project");
        for item in &items {
            let previous = runtime.cache.edit().remove(&item.id);
            let opened = CachedItem::updated(
                &item.content,
                runtime.syntax_theme,
                previous,
                true,
                false,
                None,
            );
            runtime.cache.edit().insert(item.id.clone(), opened);
        }

        for (index, (_, expected_label, expects_header_copy)) in cases.iter().enumerate() {
            let item = runtime.snapshot.items[index].clone();
            let expected_command = match &item.content {
                ItemContent::Command { command, .. } => command.as_str(),
                _ => unreachable!(),
            };
            // Collapsed cards never put a copy button on the header.
            runtime.expanded.edit().remove(&item.id);
            let mut collapsed = runtime.step_header(&item, &runtime.cache[&item.id], false);
            let (collapsed_tree, collapsed_node) =
                super::super::test_support::laid_out(&mut collapsed, &renderer, viewport.size());
            let collapsed_a11y = collapsed.as_widget().a11y_nodes(
                Layout::new(&collapsed_node),
                &collapsed_tree,
                iced::mouse::Cursor::Unavailable,
            );
            assert!(
                super::super::test_support::button_bounds(&collapsed_a11y, expected_label)
                    .is_none(),
                "{}: collapsed header must not expose {expected_label}",
                item.id
            );

            // Expanded card must expose an input copy button whose click copies
            // the exact command/pattern/path without collapsing the card.
            runtime.expanded.edit().insert(item.id.clone());
            let mut header = runtime.step_header(&item, &runtime.cache[&item.id], true);
            let (header_tree, header_node) =
                super::super::test_support::laid_out(&mut header, &renderer, viewport.size());
            let header_a11y = header.as_widget().a11y_nodes(
                Layout::new(&header_node),
                &header_tree,
                iced::mouse::Cursor::Unavailable,
            );
            let header_copy_bounds =
                super::super::test_support::button_bounds(&header_a11y, expected_label);
            assert_eq!(
                header_copy_bounds.is_some(),
                *expects_header_copy,
                "{}: header copy button presence mismatch (expected {expects_header_copy})",
                item.id
            );

            let mut row = runtime.step_view(&item, &runtime.cache[&item.id], settings);
            let (mut tree, node) =
                super::super::test_support::laid_out(&mut row, &renderer, viewport.size());
            let a11y = row.as_widget().a11y_nodes(
                Layout::new(&node),
                &tree,
                iced::mouse::Cursor::Unavailable,
            );
            let copy_bounds = super::super::test_support::button_bounds(&a11y, expected_label)
                .unwrap_or_else(|| {
                    panic!("{}: expanded card must expose '{expected_label}'", item.id)
                });
            let copy_cursor =
                iced::mouse::Cursor::Available(super::super::test_support::centre(copy_bounds));
            let mut messages = Vec::new();
            super::super::test_support::click(
                &mut row,
                &mut tree,
                Layout::new(&node),
                &renderer,
                copy_cursor,
                &viewport,
                &mut messages,
            );
            assert_eq!(
                messages.len(),
                1,
                "{}: clicking '{expected_label}' must emit only Copy, not Toggle: {messages:?}",
                item.id
            );
            let Message::ChatUi(Action::Copy(target, row_target, part)) = &messages[0] else {
                panic!("{}: expected Action::Copy, got {:?}", item.id, messages[0]);
            };
            assert_eq!(*target, runtime.target);
            assert_eq!(*part, CopyPart::Input);
            assert_eq!(
                runtime
                    .inline_copy_text(row_target, part.clone())
                    .as_deref(),
                Some(expected_command),
                "{}: CopyPart::Input must copy exact command/pattern/path",
                item.id
            );
        }

        // On a failed short command, the header copy button sits strictly to
        // the left of the pinned `exit 101` pill, clicking outside the copy
        // button still toggles the card, and Copied feedback updates the
        // button label and shows `"Copied"` on the header.
        let failed = runtime.snapshot.items[1].clone();
        runtime.expanded.edit().insert(failed.id.clone());
        let mut header = runtime.step_header(&failed, &runtime.cache[&failed.id], true);
        let (mut tree, node) =
            super::super::test_support::laid_out(&mut header, &renderer, viewport.size());
        let a11y = header.as_widget().a11y_nodes(
            Layout::new(&node),
            &tree,
            iced::mouse::Cursor::Unavailable,
        );
        let copy_bounds = super::super::test_support::button_bounds(&a11y, "Copy command")
            .expect("failed short command exposes header Copy command");
        let placed = super::super::test_support::operated(
            &mut header,
            &mut tree,
            &node,
            &renderer,
            super::super::test_support::PlacedTexts::default(),
        )
        .0;
        let exit_bounds = placed
            .iter()
            .find_map(|(text, bounds)| (text == "exit 101").then_some(*bounds))
            .expect("failed short command keeps exit 101 pinned");
        assert!(
            (copy_bounds.x1 as f32) <= exit_bounds.x,
            "header copy button ({copy_bounds:?}) must sit strictly left of exit 101 ({exit_bounds:?})"
        );
        // Clicking the headline (left of copy button) still collapses the row.
        let mut toggle_messages = Vec::new();
        super::super::test_support::click(
            &mut header,
            &mut tree,
            Layout::new(&node),
            &renderer,
            iced::mouse::Cursor::Available(iced::Point::new(40.0, node.bounds().center_y())),
            &viewport,
            &mut toggle_messages,
        );
        assert!(
            matches!(
                toggle_messages.as_slice(),
                [Message::ChatUi(Action::Toggle(..))]
            ),
            "clicking header outside copy button must still toggle: {toggle_messages:?}"
        );

        // Focus the Copy button on `header` (focusable index 1, after the row
        // toggle at index 0), then transition Ready -> Copied -> Ready on the
        // SAME widget tree and verify keyboard focus stays on the Copy control
        // throughout, `"Copied"` sits cleanly between the headline and
        // `exit 101`, and no duplicate `"Copied"` text appears.
        struct FocusNth {
            target: usize,
            seen: usize,
            assign: bool,
            focused: Option<bool>,
        }
        impl Operation for FocusNth {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn focusable(
                &mut self,
                _: Option<&widget::Id>,
                _: iced::Rectangle,
                state: &mut dyn Focusable,
            ) {
                if self.seen == self.target {
                    if self.assign {
                        state.focus();
                    }
                    self.focused = Some(state.is_focused());
                }
                self.seen += 1;
            }
        }
        let mut focus_copy = FocusNth {
            target: 1,
            seen: 0,
            assign: true,
            focused: None,
        };
        header
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut focus_copy);
        assert_eq!(focus_copy.focused, Some(true));

        let _ = runtime.tell_copy(
            super::text_copy::CopyKey::Row(runtime.row_target(&failed), CopyPart::Input),
            None,
        );
        let mut copied_header = runtime.step_header(&failed, &runtime.cache[&failed.id], true);
        tree.diff(copied_header.as_widget_mut());
        let copied_node = copied_header.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, viewport.size()),
        );
        let mut check_copied_focus = FocusNth {
            target: 1,
            seen: 0,
            assign: false,
            focused: None,
        };
        copied_header.as_widget_mut().operate(
            &mut tree,
            Layout::new(&copied_node),
            &renderer,
            &mut check_copied_focus,
        );
        assert_eq!(
            check_copied_focus.focused,
            Some(true),
            "Copy control must keep keyboard focus across Ready -> Copied"
        );
        let copied_a11y = copied_header.as_widget().a11y_nodes(
            Layout::new(&copied_node),
            &tree,
            iced::mouse::Cursor::Unavailable,
        );
        let copied_btn_bounds = super::super::test_support::button_bounds(&copied_a11y, "Copied")
            .expect("header copy button must relabel to Copied after copying");
        let copied_placed = super::super::test_support::operated(
            &mut copied_header,
            &mut tree,
            &copied_node,
            &renderer,
            super::super::test_support::PlacedTexts::default(),
        )
        .0;
        let copied_exit_bounds = copied_placed
            .iter()
            .find_map(|(text, bounds)| (text == "exit 101").then_some(*bounds))
            .expect("failed short command keeps exit 101 pinned while Copied");
        assert!(
            (copied_btn_bounds.x1 as f32) <= copied_exit_bounds.x,
            "Copied button ({copied_btn_bounds:?}) must sit strictly left of exit 101 ({copied_exit_bounds:?})"
        );
        assert_eq!(
            copied_placed
                .iter()
                .filter(|(text, _)| text == "Copied")
                .count(),
            1,
            "expanded header must show a single compact Copied label: {copied_placed:?}"
        );
        // Clearing Copied returns to Ready on the same tree while keeping focus.
        runtime.copy_feedback = None;
        let mut ready_again = runtime.step_header(&failed, &runtime.cache[&failed.id], true);
        tree.diff(ready_again.as_widget_mut());
        let ready_node = ready_again.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, viewport.size()),
        );
        let mut check_ready_focus = FocusNth {
            target: 1,
            seen: 0,
            assign: false,
            focused: None,
        };
        ready_again.as_widget_mut().operate(
            &mut tree,
            Layout::new(&ready_node),
            &renderer,
            &mut check_ready_focus,
        );
        assert_eq!(
            check_ready_focus.focused,
            Some(true),
            "Copy control must keep keyboard focus across Copied -> Ready"
        );

        // On an expanded built-in Read card, hovering the headline opens its
        // full-path tooltip, sliding onto Copy path fades out the path tooltip
        // over HOVER_DURATION and opens Copy path after dwell, and clicking
        // Copy path does not resurrect the path tooltip.
        use std::time::{Duration, Instant};
        let read_item = runtime.snapshot.items[8].clone();
        runtime.expanded.edit().insert(read_item.id.clone());
        let mut read_header = runtime.step_header(&read_item, &runtime.cache[&read_item.id], true);
        let (mut read_tree, read_node) =
            super::super::test_support::laid_out(&mut read_header, &renderer, viewport.size());
        let read_a11y = read_header.as_widget().a11y_nodes(
            Layout::new(&read_node),
            &read_tree,
            iced::mouse::Cursor::Unavailable,
        );
        let read_copy_bounds = super::super::test_support::button_bounds(&read_a11y, "Copy path")
            .expect("expanded built-in Read exposes Copy path");
        let text_cursor =
            iced::mouse::Cursor::Available(iced::Point::new(48.0, read_node.bounds().center_y()));
        let copy_cursor =
            iced::mouse::Cursor::Available(super::super::test_support::centre(read_copy_bounds));
        let t0 = Instant::now();
        let redraw = |header: &mut Element<'static, Message>,
                      tree: &mut Tree,
                      cursor: iced::mouse::Cursor,
                      at: Instant| {
            let mut msgs = Vec::new();
            header.as_widget_mut().update(
                tree,
                &iced::Event::Window(iced::window::Event::RedrawRequested(at)),
                Layout::new(&read_node),
                cursor,
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut msgs),
                &viewport,
            );
        };
        let has_overlay = |header: &mut Element<'static, Message>, tree: &mut Tree| {
            header
                .as_widget_mut()
                .overlay(
                    tree,
                    Layout::new(&read_node),
                    &renderer,
                    &viewport,
                    iced::Vector::ZERO,
                )
                .is_some()
        };
        // Hover over "Read src/app.rs" -> full-path tooltip opens.
        redraw(&mut read_header, &mut read_tree, text_cursor, t0);
        redraw(
            &mut read_header,
            &mut read_tree,
            text_cursor,
            t0 + Duration::from_millis(600),
        );
        assert!(
            has_overlay(&mut read_header, &mut read_tree),
            "hovering expanded Read headline must open its full-path tooltip"
        );
        // Slide onto Copy path -> path tooltip fades out over HOVER_DURATION
        // (120ms), closing completely before Copy path's 300ms dwell completes.
        let t1 = t0 + Duration::from_millis(700);
        redraw(&mut read_header, &mut read_tree, copy_cursor, t1);
        redraw(
            &mut read_header,
            &mut read_tree,
            copy_cursor,
            t1 + Duration::from_millis(150),
        );
        assert!(
            !has_overlay(&mut read_header, &mut read_tree),
            "sliding onto Copy path must close the full-path tooltip before Copy dwell completes"
        );
        // Dwell over Copy path -> Copy path tooltip opens.
        redraw(
            &mut read_header,
            &mut read_tree,
            copy_cursor,
            t1 + Duration::from_millis(400),
        );
        assert!(
            has_overlay(&mut read_header, &mut read_tree),
            "dwelling on Copy path must open Copy path tooltip"
        );
        // Click Copy path -> neither tooltip remains open or resurrects.
        let mut click_msgs = Vec::new();
        super::super::test_support::click(
            &mut read_header,
            &mut read_tree,
            Layout::new(&read_node),
            &renderer,
            copy_cursor,
            &viewport,
            &mut click_msgs,
        );
        assert_eq!(click_msgs.len(), 1);
        redraw(
            &mut read_header,
            &mut read_tree,
            copy_cursor,
            t1 + Duration::from_millis(800),
        );
        assert!(
            !has_overlay(&mut read_header, &mut read_tree),
            "clicking Copy path must not leave or resurrect the Read path tooltip"
        );
    }
}
