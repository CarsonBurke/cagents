//! The card of a request the agent waits on, drawn as the decision the reader
//! is making.
//!
//! What is asked comes first, and the answers are real controls at the foot,
//! which is where a reader looks for the thing they have to do. An approval
//! and a plan keep that foot in view: what they are about scrolls above it,
//! under a line that says how much is still below, and anything the card
//! can't show is said beside the answers rather than in the part that
//! scrolls.

use super::*;
use crate::app::chat_ui::request_card::{
    Card, Drawn, Face, FileEvent, FileView, OpenChoices, leading_button, refusal, set_out,
};
use crate::app::chat_ui::request_keys::CardFocus;
use crate::chat::subject::{Answered, says_more, spelled_out};
use crate::text_selection::document::CLEARS_SELECTION;
use crate::ui_controls::keyboard_scroll::scroll_with_controls;

/// The column that holds the names of a request's details, so that their
/// values line up beside them.
const DETAIL_LABEL: f32 = 96.0;

/// Minimum width reserved for an unshown-change warning beside its button
/// before the button moves beneath it.
const UNSHOWN_MIN_LABEL_WIDTH: f32 = 160.0;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::app::chat_ui) enum RequestSurface {
    Transcript,
    /// Shown above the subagent bar while a subagent's transcript is open, so
    /// the card makes clear that the request belongs to the main conversation.
    TranscriptOverSubagent,
}

/// The keys a card says it takes, which are only ever the ones that work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app::chat_ui) enum CardKeys<'a> {
    /// None that the card can speak for.
    None,
    /// Shift+Tab in the composer moves the keyboard to this card.
    FromComposer,
    /// The keyboard is on this of its controls.
    On(&'a CardFocus),
}

/// A pending request and what its card needs to draw it.
pub(in crate::app::chat_ui) struct RequestCard<'a> {
    pub(in crate::app::chat_ui) target: Target,
    pub(in crate::app::chat_ui) context: AnswerContext,
    pub(in crate::app::chat_ui) request: &'a chat::Request,
    pub(in crate::app::chat_ui) answers: &'a Answers,
    /// What was read of the request when it arrived. Without it the request
    /// is drawn as its description.
    pub(in crate::app::chat_ui) card: Option<&'a Card>,
    /// Whether the reader is writing the note a refusal can carry.
    pub(in crate::app::chat_ui) noting: bool,
    /// Whether the composer holds what should change about this plan.
    pub(in crate::app::chat_ui) revising: bool,
    pub(in crate::app::chat_ui) available: bool,
    /// Whether stopping the turn is currently available (matching the
    /// composer's Stop control).
    pub(in crate::app::chat_ui) stop_available: bool,
    /// Why Stop cannot be pressed right now when `!stop_available && !stopping`.
    pub(in crate::app::chat_ui) stop_disabled_reason: Option<Cow<'static, str>>,
    /// Whether the conversation's turn is currently running and can be stopped
    /// from an unanswerable request card.
    pub(in crate::app::chat_ui) stoppable: bool,
    /// Whether a stop for this turn is already under way.
    pub(in crate::app::chat_ui) stopping: bool,
    /// Whether the cards just moved, and a press may not be meant for them.
    pub(in crate::app::chat_ui) settling: bool,
    pub(in crate::app::chat_ui) surface: RequestSurface,
    pub(in crate::app::chat_ui) keys: CardKeys<'a>,
    /// The other answers this card shows.
    pub(in crate::app::chat_ui) open: Option<OpenChoices>,
    /// Since when the step it asks about waits, where that is known.
    pub(in crate::app::chat_ui) since: Option<disclosure::Elapsed>,
    pub(in crate::app::chat_ui) prompt_answering: Option<crate::prompt_answering_ui::PromptNote>,
    /// The conversation's directory, which paths are shown relative to.
    pub(in crate::app::chat_ui) directory: &'a std::path::Path,
    /// Where the files are that a patch copied from the card changes.
    pub(in crate::app::chat_ui) files: patch_view::Place,
    pub(in crate::app::chat_ui) width: f32,
    /// How tall the card may grow before what it asks about scrolls.
    pub(in crate::app::chat_ui) ceiling: f32,
    pub(in crate::app::chat_ui) theme: crate::settings::SyntaxTheme,
}

/// What Shift+Tab does, from where a message is written.
const KEYS_FROM_COMPOSER: &str = "to answer with keys";

/// Longest dynamic approval label printed verbatim inside the key-hint bar
/// before falling back to its leading verb (`"Always allow"`, `"Always deny"`),
/// preventing 2–3 lines of dead bottom padding on cards with long dynamic
/// options.
const SHORT_HINT_LABEL: usize = 24;

/// Narrow-pane threshold below which approval detail rows stack their label
/// above their value instead of reserving a fixed horizontal label column.
const DETAIL_STACK_WIDTH: f32 = 360.0;

/// What Enter does on a control that isn't an answer, which it must not seem
/// to give, and on a link.
const PRESSES: &str = "press";
const OPENS_LINK: &str = "open the link";

/// What Escape does while other answers are shown.
const CLOSES_CHOICES: &str = "hide the other answers";

/// What Escape does while a note is written.
const CLOSES_NOTE: &str = "close the note";

/// What Escape does on a question.
const LEAVES_QUESTION: &str = "back to the message box";

impl<'a> RequestCard<'a> {
    /// A card in the conversation that can be answered.
    pub(in crate::app::chat_ui) fn new(
        target: Target,
        context: AnswerContext,
        request: &'a chat::Request,
        answers: &'a Answers,
    ) -> Self {
        Self {
            target,
            context,
            request,
            answers,
            card: None,
            noting: false,
            revising: false,
            available: true,
            stop_available: true,
            stop_disabled_reason: None,
            stoppable: false,
            stopping: false,
            settling: false,
            surface: RequestSurface::Transcript,
            keys: CardKeys::None,
            open: None,
            since: None,
            prompt_answering: None,
            directory: std::path::Path::new(""),
            files: patch_view::Place::default(),
            width: 600.0,
            ceiling: request_ceiling(f32::INFINITY),
            theme: crate::settings::SyntaxTheme::default(),
        }
    }

    pub(in crate::app::chat_ui) fn view(self) -> Element<'a, Message> {
        let content = match self.card {
            Some(card) if card.keeps_answers_in_view() => {
                let mut top = self.heading();
                if card.plan.as_ref().is_some_and(|plan| plan.as_written) {
                    top.push(
                        design::caption(
                            "Shown as Claude wrote it, because some of it wouldn’t show otherwise.",
                        )
                        .width(Length::Fill)
                        .into(),
                    );
                }
                let body = match (&card.plan, &card.subject) {
                    (Some(plan), _) => self.plan(plan),
                    (None, Some(_)) => self.asked(card),
                    (None, None) => self.question_fields(),
                };
                let stack = |rows| {
                    widget::column::with_children(rows)
                        .spacing(step::GAP_M)
                        .width(Length::Fill)
                };
                if self.request.kind == chat::RequestKind::Approval {
                    // Measure the heading first: it can wrap too. Keep
                    // non-scrollable notices/notes visible under `body`, and
                    // reserve room for that upper region against the scrollable
                    // answers so neither can crush the other to zero height.
                    let pre = self.pre_answers();
                    let upper = if pre.is_empty() {
                        body
                    } else {
                        let pre_foot = widget::container(stack(pre))
                            .padding(iced::Padding::ZERO.top(step::GAP_M));
                        crate::interaction::footed(body, pre_foot)
                    };
                    let answers_foot = widget::container(stack(self.answers()))
                        .padding(iced::Padding::ZERO.top(step::GAP_M));
                    let room = 6.0 * design::line_body() + 2.0 * FOCUS_RING_ROOM;
                    top.push(crate::interaction::footed_reserving(
                        upper,
                        answers_foot,
                        room,
                    ));
                    stack(top).into()
                } else {
                    let foot = widget::container(stack(self.foot()))
                        .padding(iced::Padding::ZERO.top(step::GAP_M));
                    top.push(body);
                    crate::interaction::footed(stack(top), foot)
                }
            }
            _ => {
                let mut rows = self.heading();
                rows.extend(self.described());
                rows.extend(self.foot());
                widget::column::with_children(rows)
                    .spacing(step::GAP_M)
                    .width(Length::Fill)
                    .into()
            }
        };
        let card = widget::container(content)
            .class(design::surface(
                Some(design::raised),
                [design::RADIUS_M; 4],
                true,
            ))
            .padding(step::GAP_M)
            .width(Length::Fill);
        let card = match self.card {
            // A press begun on a card that was replaced must not end on the
            // one that took its place.
            Some(kept) => {
                let card = if kept.keeps_answers_in_view() {
                    card.max_height(self.ceiling)
                } else {
                    card
                };
                let mut key = [0; 32];
                key[..8].copy_from_slice(&kept.serial.to_le_bytes());
                crate::interaction::keyed_list_rows(vec![(key, card.into())])
            }
            None => card.into(),
        };
        if self.asks_with_keys() {
            return self.question_with_keys(card);
        }
        let Some(kept) = self.card_with_keys() else {
            return card;
        };
        let card = self.reports_keyboard(kept, card);
        if self.open.is_none() && (!self.available || refusal(self.request).is_none()) {
            return card;
        }
        // Escape with the keyboard on one of the card's controls refuses,
        // once that control has no use for the key. Text selected in the card
        // is no control. The hints under the answers say so, which a screen
        // reader on a control doesn't come to.
        let card = crate::interaction::describe_controls(
            card,
            self.escape_does(&CardFocus::Control)
                .map(|does| format!("Escape: {does}")),
        );
        let (target, serial) = (self.target, kept.serial);
        crate::interaction::control_unclaimed_key(card, move |event| {
            escape(event, || Action::RefuseRequest(target, serial))
        })
    }

    /// The card, where keys answer it: in the conversation, and unless it is
    /// a question, which is a form of its own.
    fn card_with_keys(&self) -> Option<&'a Card> {
        self.card
            .filter(|_| self.request.kind != chat::RequestKind::Question)
    }

    /// Whether this is a question in the conversation, whose fields the
    /// keyboard comes to from the message box and goes back from.
    fn asks_with_keys(&self) -> bool {
        self.card.is_some() && self.request.kind == chat::RequestKind::Question
    }

    /// `card`, a question, where Escape on any of its controls goes back to
    /// the message box. What was chosen or typed stays.
    fn question_with_keys(&self, card: Element<'a, Message>) -> Element<'a, Message> {
        let Some(serial) = self.card.map(|card| card.serial) else {
            return card;
        };
        let target = self.target;
        let known = matches!(self.keys, CardKeys::On(_));
        let reported = crate::interaction::focus_reported(card, move |focused| {
            (focused.is_some() != known).then(|| {
                action(Action::RequestKeyboard(
                    target,
                    serial,
                    focused.map(|_| CardFocus::Control),
                ))
            })
        });
        crate::interaction::focused_key(reported, move |event| {
            escape(event, || Action::RefuseRequest(target, serial))
        })
    }

    fn heading(&self) -> Vec<Element<'a, Message>> {
        let raw_title = self
            .card
            .and_then(|card| card.subject.as_ref())
            .map(|subject| subject.heading.as_str())
            .filter(|heading| !heading.is_empty())
            .or(self.card.map(|card| card.title.as_str()))
            .unwrap_or(&self.request.title);
        // Codex's question prompt sends a fixed plural title even for a single
        // question; match Claude's singular/plural phrasing.
        let title = if raw_title == "Codex questions" && self.request.fields.len() == 1 {
            "Codex question"
        } else {
            raw_title
        };
        let mut rows: Vec<Element<'a, Message>> = Vec::new();
        if self.surface == RequestSurface::TranscriptOverSubagent {
            rows.push(
                design::caption("Main chat")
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
                    crate::sidebar::AttentionState::of_activity(self.request.wait())
                        .expect("a request is a wait"),
                    design::ROW_ICON_SIZE,
                ),
                // Announced where it arrives, even while its controls are
                // disabled.
                design::heading(title)
                    .live(Live::Polite)
                    .width(Length::Fill)
                    .into(),
            ])
            .push_maybe(self.since.clone().map(disclosure::Elapsed::view))
            .spacing(step::GAP_S)
            .align_y(Alignment::Center)
            .into(),
        );
        rows
    }

    /// The request as its description says it: the question set at prose
    /// width, and the material it refers to as the literal text it is.
    fn described(&self) -> Vec<Element<'a, Message>> {
        let (question, context) = question_and_context(
            self.card
                .map_or(&self.request.description, |card| &card.description),
        );
        let mut rows = Vec::new();
        let redundant_waiting = self.request.kind == chat::RequestKind::Question
            && !self.request.fields.is_empty()
            && chat::QUESTION_WAITING.contains(&question)
            && question != chat::CODEX_OPTIONAL_QUESTION;
        if !question.is_empty() && !redundant_waiting {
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
                self.target,
            ));
        }
        rows
    }

    /// What an approval would allow, in one scroll.
    fn asked(&self, card: &'a Card) -> Element<'a, Message> {
        let mut rows: Vec<Element<'a, Message>> = Vec::new();
        let subject = card.subject.as_ref();
        if let Some(subject) = subject {
            if !subject.reason.is_empty() {
                rows.push(prose(&subject.reason));
            }
            if !subject.literal.is_empty() {
                rows.push(step::code_surface(
                    &subject.literal,
                    None,
                    None,
                    None,
                    self.target,
                ));
            }
            rows.extend(subject.notes.iter().map(|note| prose(note)));
        }
        rows.extend(self.changes(card));
        if let Some(subject) = subject {
            let stacked = self.width < DETAIL_STACK_WIDTH;
            rows.extend(subject.details.iter().map(|detail| {
                if stacked {
                    let label = design::caption(detail.label.as_str())
                        .class(cosmic::theme::Text::Custom(design::muted_text));
                    widget::column::with_children(vec![
                        label.into(),
                        copied_body(detail.value.as_str()),
                    ])
                    .spacing(space::XXS)
                    .width(Length::Fill)
                    .into()
                } else {
                    let label = design::caption(detail.label.as_str())
                        .class(cosmic::theme::Text::Custom(design::muted_text))
                        .line_height(iced::widget::text::LineHeight::Absolute(
                            design::line_body().into(),
                        ));
                    widget::row::with_children(vec![
                        label.width(DETAIL_LABEL).into(),
                        copied_body(detail.value.as_str()),
                    ])
                    .spacing(step::GAP_S)
                    .into()
                }
            }));
        }
        let files = card.files().len();
        crate::interaction::more_below_until_read(
            crate::interaction::overflow_fade_y(
                widget::scrollable(
                    widget::column::with_children(rows)
                        .spacing(step::GAP_M)
                        .padding(design::with_vertical_rail(iced::Padding::new(
                            FOCUS_RING_ROOM,
                        )))
                        .width(Length::Fill),
                )
                .direction(iced::widget::scrollable::Direction::Vertical(
                    design::scrollbar(),
                ))
                .height(Length::Shrink),
                design::raised,
            ),
            move |below| {
                if files > 1 {
                    format!("Scroll to see all {files} files.")
                } else {
                    lines_below(below)
                }
            },
            self.end_seen(card),
        )
    }

    /// Each file the request would change, with its patch.
    fn changes(&self, card: &'a Card) -> Vec<Element<'a, Message>> {
        let files = card.files();
        if files.is_empty() {
            return Vec::new();
        }
        let Some(read) = card.read() else {
            return vec![
                design::caption(if files.len() == 1 {
                    "Reading the change…"
                } else {
                    "Reading the changes…"
                })
                .class(cosmic::theme::Text::Custom(design::muted_text))
                .into(),
            ];
        };
        let mut total = (files.len() > 1).then_some((0, 0));
        let mut rows: Vec<Element<'a, Message>> = files
            .iter()
            .zip(read)
            .enumerate()
            .map(|(index, (file, (drawn, view)))| {
                total = total
                    .zip(drawn.counts())
                    .map(|(total, counts)| (total.0 + counts.0, total.1 + counts.1));
                self.file(card.serial, index, file, drawn, view)
            })
            .collect();
        if let Some(counts) = total.and_then(edit_card::counts_label) {
            rows.insert(
                0,
                widget::row::with_children(vec![
                    crate::ui_controls::change_counts(&counts),
                    design::caption(format!("in {} files", files.len()))
                        .class(cosmic::theme::Text::Custom(design::muted_text))
                        .into(),
                ])
                .spacing(step::GAP_XS)
                .into(),
            );
        }
        rows
    }

    fn file(
        &self,
        serial: u64,
        index: usize,
        file: &'a chat::FileChange,
        drawn: &'a Drawn,
        view: &'a FileView,
    ) -> Element<'a, Message> {
        let target = self.target;
        let path = |path: &str| spelled_out(&turn::shown_path(path, self.directory)).into_owned();
        let mut head = vec![
            design::body(path(&file.path))
                .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                .width(Length::Fill)
                .into(),
        ];
        let state = match &file.kind {
            chat::ChangeKind::Added => Some("New file"),
            chat::ChangeKind::Deleted => Some("Deleted"),
            chat::ChangeKind::Renamed { .. } => Some("Moved"),
            chat::ChangeKind::Updated => None,
        };
        if let Some(state) = state {
            head.push(
                design::caption(state)
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .into(),
            );
        }
        if let Some(counts) = drawn.counts().and_then(edit_card::counts_label) {
            head.push(crate::ui_controls::change_counts(&counts));
        }
        let mut top = vec![
            widget::row::with_children(head)
                .spacing(step::GAP_S)
                .align_y(Alignment::Center)
                .into(),
        ];
        if let chat::ChangeKind::Renamed { from } = &file.kind {
            top.push(
                design::caption(format!("From {}", path(from)))
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                    .into(),
            );
        }
        if *drawn == Drawn::Unseen {
            top.push(
                design::caption(if file.patch_too_large {
                    "Too large to show here."
                } else {
                    "This change can’t be shown here."
                })
                .into(),
            );
        }
        let mut rows = vec![
            widget::container(widget::column::with_children(top).spacing(step::GAP_XS))
                .padding(iced::Padding::from([step::GAP_XS, step::GAP_S]))
                .width(Length::Fill)
                .into(),
        ];
        let event = move |event| action(Action::RequestFile(target, serial, index, event));
        rows.extend(match drawn {
            Drawn::Rows(_) | Drawn::Text(_) if !view.open => Some(
                widget::container(
                    crate::ui_controls::button::quiet("Show this change")
                        .on_press(event(FileEvent::Open)),
                )
                .padding(iced::Padding::from([step::GAP_XS, step::GAP_S]))
                .into(),
            ),
            Drawn::Rows(model) => model.view(
                &view.patch,
                patch_view::Options {
                    width: self.width
                        - 2.0 * (step::GAP_M + design::BORDER_WIDTH)
                        - design::SCROLLBAR_GUTTER,
                    wrap: true,
                    theme: self.theme,
                    sides: patch_view::Sides::Change,
                    asks: false,
                    place: self.files.clone(),
                },
                move |change| event(FileEvent::Patch(change)),
            ),
            Drawn::Text(text) => Some(step::code_surface(text, None, None, None, target)),
            Drawn::Nothing | Drawn::Unseen => None,
        });
        widget::container(widget::column::with_children(rows).width(Length::Fill))
            .class(design::surface(
                Some(design::base),
                [design::RADIUS_S; 4],
                true,
            ))
            .padding(design::BORDER_WIDTH)
            .clip(true)
            .width(Length::Fill)
            .into()
    }

    /// The plan the reader is asked to approve, set as its Markdown.
    fn plan(&self, plan: &'a crate::app::chat_ui::request_card::Plan) -> Element<'a, Message> {
        let target = self.target;
        let theme = cosmic::theme::active();
        let plan = crate::code_fence::view(
            &plan.items,
            design::markdown_settings(&theme, design::text_body()),
            &plan.fences,
        )
        .map(move |uri| action(Action::OpenSharedUrl(target, uri.as_str().into())));
        crate::interaction::more_below_until_read(
            widget::container(crate::interaction::overflow_fade_y(
                widget::scrollable(
                    widget::container(plan)
                        .max_width(design::READABLE_MEASURE)
                        .padding([step::GAP_S as u16, step::GAP_M as u16]),
                )
                .direction(iced::widget::scrollable::Direction::Vertical(
                    design::scrollbar(),
                ))
                .height(Length::Shrink),
                design::base,
            ))
            .class(design::surface(
                Some(design::base),
                [design::RADIUS_S; 4],
                true,
            ))
            .width(Length::Fill),
            lines_below,
            self.card.and_then(|card| self.end_seen(card)),
        )
    }

    /// Says that the end of `card`'s request is on screen, until that was
    /// heard. Until then no answer that allows it is recommended.
    fn end_seen(&self, card: &Card) -> Option<Message> {
        card.awaits_end()
            .then(|| action(Action::RequestEndSeen(self.target, card.serial)))
    }

    /// A question request's fields in their own scroll area above pinned
    /// Submit/Skip controls so multi-question prompts never push Submit off
    /// the bottom of the card.
    fn question_fields(&self) -> Element<'a, Message> {
        let mut rows = self.described();
        for (index, field) in self.request.fields.iter().enumerate() {
            if field.id != chat::DENIAL_NOTE {
                rows.push(field_view(
                    self.target,
                    &self.context,
                    self.request,
                    index,
                    self.answers,
                    self.available,
                    self.asks_with_keys(),
                ));
            }
        }
        let scroll = crate::interaction::overflow_fade_y(
            widget::scrollable(
                widget::column::with_children(rows)
                    .spacing(step::GAP_M)
                    .padding(design::with_vertical_rail(iced::Padding::new(
                        FOCUS_RING_ROOM,
                    )))
                    .width(Length::Fill),
            )
            .direction(iced::widget::scrollable::Direction::Vertical(
                design::scrollbar(),
            ))
            .height(Length::Shrink),
            design::raised,
        );
        let total = self.request.fields.len();
        let has_choices = self
            .request
            .fields
            .iter()
            .any(|field| !field.choices.is_empty());
        crate::interaction::more_below(scroll, move |_| {
            if total > 1 {
                "Scroll to see all questions.".into()
            } else if has_choices {
                "Scroll to see all options.".into()
            } else {
                "Scroll to see the rest.".into()
            }
        })
    }

    /// Everything that stays in view under what the request is about.
    fn foot(&self) -> Vec<Element<'a, Message>> {
        let mut rows = self.pre_answers();
        rows.extend(self.answers());
        rows
    }

    fn pre_answers(&self) -> Vec<Element<'a, Message>> {
        let mut rows = Vec::new();
        rows.extend(self.card.and_then(|card| self.unshown(card)));
        let fields_scrolled_above = self.card.is_some_and(|card| {
            card.keeps_answers_in_view() && card.plan.is_none() && card.subject.is_none()
        });
        // A plan's changes are written in the composer. The box for a
        // refusal's note shows only once the reader asks for it, so an
        // approval stays as short as its question.
        for (index, field) in self.request.fields.iter().enumerate() {
            if field.id == chat::DENIAL_NOTE {
                if self.noting {
                    rows.push(self.denial_note(field));
                }
            } else if self.request.kind != chat::RequestKind::Plan && !fields_scrolled_above {
                rows.push(field_view(
                    self.target,
                    &self.context,
                    self.request,
                    index,
                    self.answers,
                    self.available,
                    self.asks_with_keys(),
                ));
            }
        }
        for (label, uri) in artifacts::links(self.request) {
            // Read out whole where the drawn label fades, as far as a name.
            let name = format!(
                "Open artifact: {}",
                Runtime::short_description(&label, super::super::coordination::OPEN_NAME_CHARS)
            );
            rows.push(crate::interaction::tooltip(
                crate::ui_controls::button::link(
                    crate::ui_controls::fade_text(format!("Open artifact: {label}"))
                        .limit("Open artifact: ".len() + 80),
                )
                .name(name)
                .on_press(action(Action::OpenDocument(self.target, uri.clone()))),
                uri,
            ));
        }
        rows
    }

    fn answers(&self) -> Vec<Element<'a, Message>> {
        let mut rows = vec![self.answered_by()];
        if let Some(note) = self.prompt_answering.clone() {
            rows.extend(prompt_answering_view(self.target, self.request, note));
        }
        rows
    }

    /// What the card leaves out of the request, and where it can be read.
    fn unshown(&self, card: &'a Card) -> Option<Element<'a, Message>> {
        let subject = card.subject.as_ref()?;
        // What is still being read isn't missing.
        if card.shows_whole() || card.read().is_none() {
            return None;
        }
        let several = card.files().len() > 1;
        let opens = subject.whole.is_some() && subject.unshown.is_empty();
        let says: Cow<'a, str> = if !subject.unshown.is_empty() {
            subject.unshown.as_str().into()
        } else if opens && card.opened {
            "You opened this change in full.".into()
        } else if opens && several {
            "Too large to show here. You haven’t seen all of these changes.".into()
        } else if opens {
            "Too large to show here. You haven’t seen this change.".into()
        } else if several {
            "Some of these changes can’t be shown here. You haven’t seen all of them.".into()
        } else {
            "This change can’t be shown here. You haven’t seen it.".into()
        };
        let tone = if opens && card.opened {
            design::muted_text
        } else {
            design::warning_text
        };
        let says = design::body(says)
            .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
            .class(cosmic::theme::Text::Custom(tone))
            .width(Length::Fill);
        if !opens {
            return Some(says.into());
        }
        Some(
            crate::ui_controls::labeled_controls(
                says,
                [crate::ui_controls::button::secondary(if card.opened {
                    "Open again"
                } else {
                    "Open the change"
                })
                .on_press(action(Action::OpenRequestWhole(self.target, card.serial)))
                .into()],
            )
            .min_label(UNSHOWN_MIN_LABEL_WIDTH)
            .label_gap(step::GAP_S)
            .stacked_gap(space::XS)
            .stacked_align(iced::alignment::Horizontal::Left)
            .stack_if_shorter()
            .into(),
        )
    }

    /// The answer `choice` gives, to exactly the request on this card.
    fn answer(&self, choice: &chat::Choice) -> Message {
        action(Action::Answer(Box::new(AnswerSubmission {
            target: self.target,
            host: self.context.host.clone(),
            session: self.context.session,
            request: self.card.map_or_else(
                || Arc::new(self.request.clone()),
                |card| card.request.clone(),
            ),
            action: choice.id.clone(),
        })))
    }

    fn answerable(&self) -> bool {
        self.available && !self.settling && self.card.is_none_or(|card| card.read().is_some())
    }

    /// The note a refusal carries: why, or what to do instead. Enter refuses
    /// with it and never allows, and does nothing while there is nothing to
    /// send.
    fn denial_note(&self, field: &'a chat::Field) -> Element<'a, Message> {
        let (target, request) = (self.target, self.request);
        let typed = self
            .answers
            .get(&(request.id.clone(), field.id.clone()))
            .map_or("", |note| note.typed.as_str());
        let (request_id, field_id) = (request.id.clone(), field.id.clone());
        let refuse = noted_refusal(request)
            .filter(|_| self.answerable() && denial_noted(request, self.answers))
            .map(|choice| {
                let refuse = self.answer(choice);
                move |_: String| refuse.clone()
            });
        let note: Element<'a, Message> = widget::column::with_children(vec![
            widget::row::with_children(vec![
                design::caption(field.label.as_str())
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .width(Length::Fill)
                    .into(),
                crate::ui_controls::button::quiet("Remove note")
                    .compact()
                    .on_press_maybe(
                        self.available
                            .then(|| action(Action::DenialNote(target, request.id.clone(), false))),
                    )
                    .into(),
            ])
            .spacing(step::GAP_S)
            .align_y(Alignment::Center)
            .into(),
            crate::ui_controls::field::text(field.description.as_str(), typed)
                .id(denial_note_id(target, &request.id))
                .name(field.label.as_str())
                .width(Length::Fill)
                .on_input_maybe(self.available.then_some(move |value| {
                    action(Action::Field(
                        target,
                        request_id.clone(),
                        field_id.clone(),
                        value,
                    ))
                }))
                .on_submit_maybe(refuse)
                .into(),
        ])
        .spacing(step::GAP_XS)
        .width(Length::Fill)
        .into();
        // Escape here puts the note away, rather than refuse with half of it
        // written, and a key still held from what opened it does nothing.
        crate::interaction::focused_key(note, move |event| {
            escape(event, || {
                Action::CloseDenialNote(target, request.id.clone())
            })
            .or_else(|| ignored_enter(event))
        })
    }

    /// The answer the card draws as its main one. That is how it looks and
    /// nothing more: no key gives it unless the reader moved to it.
    fn main_answer(&self) -> Option<&'a chat::Choice> {
        highlighted_answer(
            self.request,
            self.card,
            self.answers,
            self.noting,
            self.revising,
        )
    }

    /// The answers the agent offered: the narrowest yes, the no beside it,
    /// then what covers more. What an answer covers is written out under
    /// them where its own words don't say it.
    fn answered_by(&self) -> Element<'a, Message> {
        let request = self.request;
        if request.actions.is_empty() {
            // A provider can ask something this surface has no answer for -
            // a consent dialog it wants to draw itself. Saying so is the
            // difference between a panel with no controls and a panel whose
            // controls failed to appear; when a turn is running, offer Stop
            // directly instead of telling the reader to hunt for it.
            let note = design::caption("This request can't be answered here.")
                .class(cosmic::theme::Text::Custom(design::muted_text));
            if !self.stoppable && !self.stopping {
                return note.into();
            }
            let can_stop = self.stop_available && !self.stopping && !self.settling;
            let mut stop = crate::ui_controls::button::secondary("Stop turn")
                .instead("Stopping…", self.stopping)
                .on_press_maybe(can_stop.then(|| action(Action::Interrupt(self.target))));
            if !self.stopping && !self.stop_available {
                stop = stop.disabled_reason(
                    self.stop_disabled_reason
                        .clone()
                        .unwrap_or(Cow::Borrowed("This chat isn't ready to stop right now.")),
                );
            }
            return widget::row::with_children(vec![note.width(Length::Fill).into(), stop.into()])
                .spacing(step::GAP_S)
                .align_y(Alignment::Center)
                .into();
        }
        let main = self.main_answer().map(|choice| &choice.id);
        let faces: Vec<_> = set_out(request, self.card)
            .into_iter()
            .map(|face| {
                let shown = |choice| self.shown(choice);
                Face {
                    choice: shown(face.choice),
                    others: face
                        .others
                        .map(|(way, others)| (way, others.into_iter().map(shown).collect())),
                }
            })
            .collect();
        let mut terms: Vec<Element<'a, Message>> = faces
            .iter()
            .filter_map(|face| self.terms(face.choice))
            .collect();
        if self.revising {
            terms.push(
                design::caption("Approving doesn’t send what you wrote; it stays in the box.")
                    .width(Length::Fill)
                    .into(),
            );
        }
        let with_keys = self.card_with_keys();
        let submit = submit_answer(request).map(|choice| choice.id.as_str());
        let requires_answers = requires_all_answers(request);
        let submittable = question_submittable(request, self.answers);
        // Where Shift+Tab goes from the message box.
        let from_composer = (self.keys == CardKeys::FromComposer && with_keys.is_some())
            .then(|| self.main_answer().or_else(|| refusal(request)))
            .flatten()
            .map(|choice| choice.id.as_str());
        let mut width = 0.0;
        let mut open: Option<Element<'a, Message>> = None;
        let mut controls: Vec<Element<'a, Message>> = Vec::with_capacity(faces.len() + 2);
        for Face { choice, others } in faces {
            width += answer_width(&choice.label) + step::GAP_S;
            let is_submit = submit == Some(choice.id.as_str());
            let incomplete = is_submit && !submittable;
            let mut control = if main == Some(&choice.id) {
                crate::ui_controls::button::primary(choice.label.as_str())
            } else {
                crate::ui_controls::button::secondary(choice.label.as_str())
            }
            .wrap()
            .on_press_maybe((self.answerable() && !incomplete).then(|| self.answer(choice)));
            if is_submit && requires_answers && self.answerable() {
                control = control.disabled_reason(incomplete_answer_reason(request));
            }
            if let Some(card) = with_keys {
                control = control.id(card_answer_id(self.target, card.serial, &choice.id));
            }
            let chord = (from_composer == Some(choice.id.as_str()))
                .then(|| crate::shortcut_hints::fixed_chord(crate::shortcut_hints::ANSWER_REQUEST))
                .flatten();
            let split = others.zip(self.card);
            let Some(((answered, others), card)) = split else {
                controls.push(self.with_tip(control, choice, chord));
                continue;
            };
            width += OTHERS_WIDTH;
            let this = OpenChoices {
                serial: card.serial,
                answered,
            };
            let shown = self.open == Some(this);
            if shown {
                open = Some(self.others(card.serial, others));
            }
            let name = match (answered, shown) {
                (Answered::Allowed, false) => "Other ways to allow",
                (Answered::Allowed, true) => "Hide other ways to allow",
                (Answered::Refused, false) => "Other ways to deny",
                (Answered::Refused, true) => "Hide other ways to deny",
            };
            let (control, chevron) = control.with_others(name, shown);
            let chevron = chevron
                .id(others_id(self.target, card.serial, answered))
                .focus_stop(true)
                .on_press_maybe(self.answerable().then(|| {
                    action(Action::RequestChoices(
                        self.target,
                        (!shown).then_some(this),
                    ))
                }));
            controls.push(crate::ui_controls::button::split(
                self.with_tip(control, choice, chord),
                crate::interaction::tooltip(chevron, name),
            ));
        }
        if !self.noting && noted_refusal(request).is_some() {
            width += design::DENSE_ROW_HEIGHT + step::GAP_S;
            // Escape puts a note away with what was written in it.
            let mut opener = crate::ui_controls::icon_button(
                Icon::Comment,
                if denial_noted(request, self.answers) {
                    "Return to your note"
                } else {
                    "Deny with a note"
                },
            )
            .on_press_maybe(
                self.available
                    .then(|| action(Action::DenialNote(self.target, request.id.clone(), true))),
            );
            if let Some(card) = with_keys {
                opener = opener.id(note_opener_id(self.target, card.serial));
            }
            controls.push(opener.into());
        }
        if requires_answers && !submittable && request.fields.len() > 1 {
            let answered = request
                .fields
                .iter()
                .filter(|field| {
                    self.answers
                        .get(&(request.id.clone(), field.id.clone()))
                        .is_some_and(|value| {
                            let sent = value.sent(field);
                            !sent.is_empty() && sent.iter().all(|entry| !entry.trim().is_empty())
                        })
                })
                .count();
            controls.push(
                design::caption(format!("{answered} of {} answered", request.fields.len()))
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .into(),
            );
        }
        let answers: Element<'a, Message> = widget::row::with_children(controls)
            .spacing(step::GAP_S)
            .align_y(Alignment::Center)
            // Answers wrap rather than run off the edge of a narrow pane: an
            // answer a reader cannot see is an answer they do not have.
            .wrap()
            .into();
        // A request with no narrow yes can put even the longest rule on a
        // button of its own. Keep the same scroll around pinned approvals
        // at every width so resizing never drops the keyboard from a button.
        let pinned = request.kind == chat::RequestKind::Approval
            && self.card.is_some_and(Card::keeps_answers_in_view);
        let padding = if pinned {
            design::with_vertical_rail(iced::Padding::new(FOCUS_RING_ROOM))
        } else {
            iced::Padding::ZERO
        };
        // The keys stand beside the answers, once one of those has the
        // keyboard and where there is room, so that nothing moves for them.
        let answers = if with_keys.is_some() {
            widget::row::with_children(vec![
                widget::container(answers).width(Length::Fill).into(),
                self.key_hints(self.inner_width() - padding.x() - width)
                    .unwrap_or_else(|| widget::Space::new().into()),
            ])
            .align_y(Alignment::Center)
            .into()
        } else {
            answers
        };
        let mut rows = vec![answers];
        if !terms.is_empty() {
            rows.push(
                widget::column::with_children(terms)
                    .spacing(step::GAP_XS)
                    .into(),
            );
        }
        if self.asks_with_keys() {
            // Its room is kept before the keyboard reaches the card, so the
            // answers do not jump from under the pointer the moment a click
            // lands on one.
            rows.push(
                widget::container(
                    self.question_hints()
                        .unwrap_or_else(|| widget::Space::new().into()),
                )
                .height(self.question_hints_height())
                .clip(true)
                .into(),
            );
        }
        let rows = widget::column::with_children(rows).spacing(step::GAP_S);
        if with_keys.is_none() {
            return rows.into();
        }
        // Keep the same two children when a chevron opens and closes, so
        // that its button keeps the keyboard and stays where it was pressed.
        let menu_room = if open.is_some() {
            // Two lines of a long alternative, with its padding and focus ring.
            2.0 * (design::line_body() + space::S + FOCUS_RING_ROOM) + step::GAP_S
        } else {
            0.0
        };
        let open = open.unwrap_or_else(|| widget::Space::new().into());
        let answers: Element<'a, Message> = if pinned {
            let controls = rows.padding(padding).width(Length::Fill);
            let scroll = scroll_with_controls(crate::interaction::overflow_fade_y(
                widget::scrollable(controls)
                    .direction(iced::widget::scrollable::Direction::Vertical(
                        design::scrollbar(),
                    ))
                    .height(Length::Shrink),
                design::raised,
            ));
            let controls = widget::container(crate::interaction::more_below(scroll, |_| {
                "Scroll for more answers and terms.".into()
            }))
            .max_height(self.ceiling / 2.0);
            widget::container(crate::interaction::footed_reserving(
                open, controls, menu_room,
            ))
            .max_height(self.ceiling * 2.0 / 3.0)
            .into()
        } else {
            widget::column::with_children(vec![open, rows.into()]).into()
        };
        // Only a plain Enter presses one, and only where the reader can
        // see it. See Runtime::shown_before_answered.
        crate::interaction::focused_key(answers, ignored_enter)
    }

    /// `choice` as the card writes it, with hidden characters written out.
    fn shown(&self, choice: &'a chat::Choice) -> &'a chat::Choice {
        self.card
            .and_then(|card| card.answer(&choice.id))
            .unwrap_or(choice)
    }

    /// What the button of `choice` does that its label doesn't say, in the
    /// words under the buttons. The line of a card's leading yes needs no name
    /// to go by.
    fn terms(&self, choice: &'a chat::Choice) -> Option<Element<'a, Message>> {
        let line = |terms: Cow<'a, str>| {
            design::caption(terms)
                .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                .width(Length::Fill)
        };
        let muted = |terms| {
            line(terms)
                .class(cosmic::theme::Text::Custom(design::muted_text))
                .into()
        };
        let first = leading_button(self.request, self.card);
        let alone = first.is_some_and(|yes| yes.id == choice.id);
        if alone
            && self.request.kind == chat::RequestKind::Plan
            && let Some(mode) = chat::plan_approval_mode(&choice.id)
        {
            // Only Claude's plans name one.
            let mode = chat::permission_mode::label(Provider::Claude, mode);
            return Some(muted(format!("Then: {mode}").into()));
        }
        // Our own refusal buttons say enough. An ACP agent names its own,
        // and can give a one-time refusal a name that says the opposite.
        if first.is_some()
            && choice.description != chat::ACP_REJECT_ONCE_DESCRIPTION
            && refusal(self.request).is_some_and(|no| no.id == choice.id)
        {
            return None;
        }
        if !lists_terms(self.request, choice) {
            return None;
        }
        Some(if alone {
            muted(choice.description.as_str().into())
        } else {
            line(format!("{}: {}", choice.label, choice.description).into()).into()
        })
    }

    /// `control`, the button of `choice`, with a tooltip that says all of what
    /// it does and the key that goes to it. It has the wrapper of one without
    /// either too, so that it keeps the keyboard as those change.
    fn with_tip(
        &self,
        control: crate::ui_controls::button::Button<'a, Message>,
        choice: &'a chat::Choice,
        chord: Option<&'static str>,
    ) -> Element<'a, Message> {
        let says = choice.description.as_str();
        let Some(chord) = chord else {
            return if says.is_empty() {
                crate::interaction::tipless_tooltip(control)
            } else {
                crate::interaction::tooltip(control, says)
            };
        };
        let mut tip = crate::interaction::RichTip::new(choice.label.as_str()).shortcut(chord);
        if !says.is_empty() {
            tip = tip.note(says);
        }
        crate::interaction::tooltip(control, tip)
    }

    /// The answers a chevron shows, each with all that its terms say.
    fn others(&self, serial: u64, others: Vec<&'a chat::Choice>) -> Element<'a, Message> {
        let rows = others.into_iter().map(|choice| {
            let says = (!choice.description.is_empty()).then(|| {
                design::caption(choice.description.as_str())
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                    .width(Length::Fill)
            });
            let label = design::body(choice.label.as_str())
                .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                .width(Length::Fill);
            widget::button::custom(
                widget::column::with_capacity(2)
                    .push(label)
                    .push_maybe(says)
                    .spacing(space::XXS)
                    .width(Length::Fill),
            )
            .class(crate::ui_controls::option_row_style(None))
            .padding([space::S, space::M])
            .width(Length::Fill)
            .id(card_answer_id(self.target, serial, &choice.id))
            .name(choice.label.as_str())
            .description(choice.description.as_str())
            .focus_stop(true)
            .on_press_maybe(self.answerable().then(|| self.answer(choice)))
            .into()
        });
        let list = widget::column::with_children(rows)
            .padding(design::with_vertical_rail(iced::Padding::new(
                FOCUS_RING_ROOM,
            )))
            .width(Length::Fill);
        let list = scroll_with_controls(crate::interaction::overflow_fade_y(
            widget::scrollable(list)
                .direction(iced::widget::scrollable::Direction::Vertical(
                    design::scrollbar(),
                ))
                .height(Length::Shrink),
            design::base,
        ));
        widget::container(
            widget::container(list)
                .class(design::surface(
                    Some(design::base),
                    [design::RADIUS_S; 4],
                    true,
                ))
                .max_height(self.ceiling / 2.0)
                .width(Length::Fill),
        )
        .padding(iced::Padding::ZERO.bottom(step::GAP_S))
        .into()
    }

    /// `content`, all of `card`, which says what on it has the keyboard. Only
    /// one part of a card can: each would take back what another said.
    fn reports_keyboard(&self, card: &Card, content: Element<'a, Message>) -> Element<'a, Message> {
        let (target, serial) = (self.target, card.serial);
        let known = match self.keys {
            CardKeys::On(focus) => Some(focus),
            CardKeys::None | CardKeys::FromComposer => None,
        };
        let request = self.request;
        let note = denial_note_id(target, &request.id);
        crate::interaction::focus_reported(content, move |focused| {
            let focus = focused.filter(|focused| !focused.is_text()).map(|focused| {
                if focused.is_link() {
                    return CardFocus::Link;
                }
                if focused.is(&note) {
                    return CardFocus::Note;
                }
                let answer = request
                    .actions
                    .iter()
                    .find(|choice| focused.is(&card_answer_id(target, serial, &choice.id)));
                match answer {
                    Some(choice) => CardFocus::Answer(choice.id.clone()),
                    None if focused.is_stop() => CardFocus::Control,
                    None if focused.has_selection() => CardFocus::Selection,
                    None => CardFocus::Unpressable,
                }
            });
            (focus.as_ref() != known)
                .then(|| action(Action::RequestKeyboard(target, serial, focus)))
        })
    }

    /// What the card calls the answer `id`.
    fn answer_label(&self, id: &str) -> Option<&'a str> {
        self.card
            .and_then(|card| card.answer(id))
            .or_else(|| self.request.actions.iter().find(|choice| choice.id == id))
            .map(|choice| choice.label.as_str())
    }

    /// What Enter does with the keyboard on `focus`, which may not be the
    /// highlighted answer: that can change by itself, and the keyboard never
    /// follows it. Nothing in a note while there is none to send.
    fn enter_does(&self, focus: &CardFocus) -> Option<&'a str> {
        match focus {
            CardFocus::Answer(id) => Some(self.answer_label(id).unwrap_or(PRESSES)),
            CardFocus::Link => Some(OPENS_LINK),
            CardFocus::Note => noted_refusal(self.request)
                .filter(|_| denial_noted(self.request, self.answers))
                .and_then(|choice| self.answer_label(&choice.id)),
            CardFocus::Control => Some(PRESSES),
            CardFocus::Unpressable | CardFocus::Selection => None,
        }
    }

    /// What Escape does with the keyboard on `focus`: the same from every
    /// control of a card that keys answer. Nothing while a note put away
    /// would be left out of the refusal.
    fn escape_does(&self, focus: &CardFocus) -> Option<&'a str> {
        if *focus == CardFocus::Selection {
            return Some(CLEARS_SELECTION);
        }
        if self.open.is_some() {
            return Some(CLOSES_CHOICES);
        }
        if self.noting {
            return Some(CLOSES_NOTE);
        }
        refusal(self.request)
            .filter(|_| !denial_noted(self.request, self.answers))
            .and_then(|choice| self.answer_label(&choice.id))
    }

    /// The room inside the card, across.
    fn inner_width(&self) -> f32 {
        self.width - 2.0 * (step::GAP_M + design::BORDER_WIDTH)
    }

    /// The keys that answer this card with the keyboard on it, if they fit
    /// beside its answers in `room`.
    fn key_hints(&self, room: f32) -> Option<Element<'a, Message>> {
        let CardKeys::On(focus) = self.keys else {
            return None;
        };
        if !self.available {
            return None;
        }
        let hints: Vec<_> = [
            ("Enter", self.enter_does(focus)),
            ("Escape", self.escape_does(focus)),
        ]
        .into_iter()
        .filter_map(|(key, does)| Some((key, short_hint_label(does?))))
        .collect();
        if hints.is_empty() || crate::interaction::key_hints_width(&hints) > room {
            return None;
        }
        let keys: Vec<_> = hints.iter().map(|(key, _)| [*key]).collect();
        Some(crate::interaction::key_hints(
            keys.iter()
                .zip(&hints)
                .map(|(key, (_, does))| (&key[..], *does)),
        ))
    }

    /// Room for what [`Self::question_hints`] says, wherever the keyboard is: a
    /// line, or more in a card too narrow for it.
    fn question_hints_height(&self) -> f32 {
        let height = |hint| crate::interaction::key_hints_height(&[hint], self.inner_width());
        crate::shortcut_hints::fixed_chord(crate::shortcut_hints::ANSWER_REQUEST)
            .map_or(0.0, |chord| height((chord, KEYS_FROM_COMPOSER)))
            .max(height(("Escape", LEAVES_QUESTION)))
            .max(design::line_caption())
    }

    /// The key that comes to this question or goes back from it.
    fn question_hints(&self) -> Option<Element<'a, Message>> {
        let (key, does) = match self.keys {
            _ if !self.available => return None,
            CardKeys::None => return None,
            CardKeys::FromComposer => (
                crate::shortcut_hints::fixed_chord(crate::shortcut_hints::ANSWER_REQUEST)?,
                KEYS_FROM_COMPOSER,
            ),
            CardKeys::On(_) => ("Escape", LEAVES_QUESTION),
        };
        Some(crate::interaction::key_hints([(&[key][..], does)]))
    }
}

/// About the most room an answer's button takes with its label on one line.
fn answer_width(label: &str) -> f32 {
    design::caption_width_bound(label) * design::text_body() / design::text_caption()
        + 2.0 * space::M
}

/// The room of the chevron beside an answer.
const OTHERS_WIDTH: f32 = design::COMPACT_ICON_SIZE as f32 + 2.0 * space::XS + design::BORDER_WIDTH;

/// Shortens long dynamic approval labels with quoted targets (such as
/// `"Always allow “npm install …”"` or `"Always deny “example.com”"`) to their
/// leading verb inside the key-hint footer so the hint stays on one line
/// without collapsing distinct actions like `"Approve"` vs auto-accept edits.
fn short_hint_label(label: &str) -> &str {
    if label.chars().count() <= SHORT_HINT_LABEL {
        return label;
    }
    for prefix in [chat::ALLOW_AND_REMEMBER, chat::DENY_AND_REMEMBER] {
        if label
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with(' '))
        {
            return prefix;
        }
    }
    label
}

/// What Escape does where `does` says, or nothing while it is held down: the
/// press that is still going was for something else.
fn escape(event: &keyboard::Event, does: impl FnOnce() -> Action) -> Option<Message> {
    match event {
        keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(keyboard::key::Named::Escape),
            modifiers,
            repeat,
            ..
        } if modifiers.is_empty() => Some(action(if *repeat {
            Action::RequestKeyIgnored
        } else {
            does()
        })),
        _ => None,
    }
}

fn is_enter(event: &keyboard::Event) -> bool {
    matches!(
        event,
        keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(keyboard::key::Named::Enter),
            ..
        }
    )
}

/// Takes an Enter that answers nothing: held down, or pressed with others,
/// which means something else wherever it means anything.
fn ignored_enter(event: &keyboard::Event) -> Option<Message> {
    let plain = matches!(
        event,
        keyboard::Event::KeyPressed { modifiers, repeat: false, .. } if modifiers.is_empty()
    );
    (is_enter(event) && !plain).then(|| action(Action::RequestKeyIgnored))
}

/// The answer a card highlights: the refusal while the reader writes its
/// note, or what allows the least, once all of it was there to see.
pub(in crate::app::chat_ui) fn highlighted_answer<'a>(
    request: &'a chat::Request,
    card: Option<&'a Card>,
    answers: &Answers,
    noting: bool,
    revising: bool,
) -> Option<&'a chat::Choice> {
    if noting && denial_noted(request, answers) {
        return noted_refusal(request);
    }
    match request.kind {
        chat::RequestKind::Approval => card.and_then(Card::main_answer),
        // Approving wouldn't send what the reader wrote.
        chat::RequestKind::Plan if revising => None,
        chat::RequestKind::Plan if request.subject.is_some() => card.and_then(Card::main_answer),
        _ => primary_answer(request),
    }
}

impl Runtime {
    /// The requests the conversation waits on, between it and the composer.
    ///
    /// One by itself scrolls only what it asks about. Several scroll
    /// together, since there may be no room for all their answers at once.
    pub(super) fn requests_view<'a>(
        &'a self,
        available: bool,
        stop_available: bool,
        content_width: f32,
        pane_height: f32,
        prompt_answering: Option<&crate::prompt_answering_ui::SessionReview>,
    ) -> Element<'a, Message> {
        let target = self.target;
        let requests = &self.snapshot.requests;
        // Requests belong to the parent even while its child transcript is
        // being inspected.
        let surface = if self.selected_child().is_some() {
            RequestSurface::TranscriptOverSubagent
        } else {
            RequestSurface::Transcript
        };
        let ceiling = request_ceiling(pane_height);
        let width = content_width.min(super::super::layout::READING_COLUMN) - 2.0 * step::GAP_M;
        // Several wait in line for the keyboard, the first one first.
        let next = self
            .waiting_for_keys()
            .filter(|_| available)
            .map(|(card, _)| card.serial);
        let mut decides = false;
        let mut cards: Vec<Element<'a, Message>> = requests
            .iter()
            .map(|request| {
                let card = self.request_cards.get(&request.id);
                decides |= card.is_some_and(Card::keeps_answers_in_view);
                let serial = card.map(|card| card.serial);
                let keys = match serial.and_then(|serial| self.request_keyboard(serial)) {
                    Some(focus) => CardKeys::On(focus),
                    None if serial.is_some() && next == serial => CardKeys::FromComposer,
                    None => CardKeys::None,
                };
                let document = Some(self.working_directory().join(".chat"));
                RequestCard {
                    card,
                    noting: self.denial_notes.contains(&request.id),
                    revising: card.is_some_and(|card| self.revises(card)),
                    available,
                    stop_available,
                    stop_disabled_reason: (!stop_available && !self.stopping())
                        .then(|| self.stop_disabled_reason()),
                    stoppable: self.turn_under_way() && !self.provider_stopped(),
                    stopping: self.stopping(),
                    settling: self.request_cards.settling(),
                    surface,
                    keys,
                    open: self
                        .request_cards
                        .open_choices()
                        .filter(|open| Some(open.serial) == serial),
                    since: self.asked_since(&request.id),
                    prompt_answering: prompt_answering.and_then(|review| review.note(request)),
                    directory: self.working_directory(),
                    files: self.patch_place(),
                    width,
                    ceiling,
                    theme: self.syntax_theme,
                    ..RequestCard::new(target, self.answer_context(), request, &self.answers)
                }
                .view()
                .map(move |message| capture_document_link(message, target, &document))
            })
            .collect();
        if decides && cards.len() == 1 {
            return self.shown_before_answered(cards.remove(0));
        }
        let several = cards.len() > 1;
        let cards = crate::interaction::overflow_fade_y(
            widget::scrollable(
                widget::column::with_children(cards)
                    .spacing(step::GAP_M)
                    .padding(design::with_vertical_rail(iced::Padding::ZERO)),
            )
            .direction(iced::widget::scrollable::Direction::Vertical(
                design::scrollbar(),
            ))
            .height(Length::Shrink),
            design::base,
        );
        // Around what scrolls: a card inside can't tell that the pane is cut
        // off at the window's edge.
        let cards = self.shown_before_answered(cards);
        widget::container(if several {
            crate::interaction::more_below(cards, |_| "Scroll to see everything asked.".into())
        } else {
            cards
        })
        .max_height(if decides { ceiling } else { REQUEST_CEILING })
        .into()
    }

    /// `cards`, where Enter on an answer the reader doesn't see all of shows
    /// it instead of giving it.
    fn shown_before_answered<'a>(&self, cards: Element<'a, Message>) -> Element<'a, Message> {
        let target = self.target;
        let answers = self
            .request_cards
            .in_order()
            .filter(|card| card.request.kind != chat::RequestKind::Question)
            .flat_map(|card| {
                card.request
                    .actions
                    .iter()
                    .map(move |choice| card_answer_id(target, card.serial, &choice.id))
                    .chain([note_opener_id(target, card.serial)])
                    .chain(
                        [Answered::Allowed, Answered::Refused]
                            .map(|answered| others_id(target, card.serial, answered)),
                    )
            })
            .collect();
        crate::interaction::key_out_of_view(cards, answers, move |event| {
            // One that would answer nothing scrolls nothing either.
            (is_enter(event) && ignored_enter(event).is_none())
                .then(|| action(Action::RevealRequestAnswer(target)))
        })
    }
}

/// A sentence of an approval, which is copied by key as its values are.
fn prose(text: &str) -> Element<'_, Message> {
    widget::container(copied_body(text))
        .max_width(design::READABLE_MEASURE)
        .into()
}

/// How much is left of what is being read, for `below` pixels of it.
fn lines_below(below: f32) -> String {
    let lines = (below / design::line_body()).ceil().max(1.0) as usize;
    match lines {
        1 => "One more line. Scroll to read it.".into(),
        2..20 => format!("{lines} more lines. Scroll to read the rest."),
        _ => format!(
            "About {} more lines. Scroll to read the rest.",
            (lines + 5) / 10 * 10
        ),
    }
}

/// Whether an answer's description is written out beneath the answers rather
/// than held in a tooltip: what an approval would allow beyond this request
/// has to be readable before it is given, with a keyboard as with a pointer.
/// One that only repeats the answer's own words is left out.
fn lists_terms(request: &chat::Request, choice: &chat::Choice) -> bool {
    request.kind != chat::RequestKind::Question && says_more(&choice.label, &choice.description)
}

/// Whether the automation that answers this session's prompts will answer
/// `request`, with the session's own switch for it. Shown only while one is
/// on, and not on a request that never goes to it, such as a question. A failed
/// change of the switch says why beneath it, since the person pressed it here.
pub(super) fn prompt_answering_view<'a>(
    target: Target,
    request: &chat::Request,
    note: crate::prompt_answering_ui::PromptNote,
) -> Option<Element<'a, Message>> {
    use crate::prompt_answering_ui::PromptReview;
    use cagents::automations::prompts::{Offered, is_too_large};
    let name = &note.name;
    let never = if note.review == PromptReview::PersonOnly {
        Some(format!(
            "{name} does not approve requests outside the sandbox"
        ))
    } else if is_too_large(request) {
        Some(format!("Too large for {name}"))
    } else {
        None
    };
    if let Some(never) = never {
        return Some(
            design::caption(never)
                .class(cosmic::theme::Text::Custom(design::muted_text))
                .into(),
        );
    }
    Offered::of(request)?;
    let (note_text, switch, enabled) = match note.review {
        PromptReview::Deciding => (
            format!("{name} is deciding this; you can answer first"),
            "Turn off for this chat",
            false,
        ),
        PromptReview::Queued => (
            format!("{name} will decide this; you can answer first"),
            "Turn off for this chat",
            false,
        ),
        PromptReview::Retrying => (
            format!("{name} couldn't decide this yet and will try again; you can answer first"),
            "Turn off for this chat",
            false,
        ),
        PromptReview::Left => (
            format!("{name} left this for you"),
            "Turn off for this chat",
            false,
        ),
        PromptReview::Failed => (
            format!("{name} couldn't decide this, so it's left for you"),
            "Turn off for this chat",
            false,
        ),
        PromptReview::Waited => (
            format!("This was waiting before {name} was turned on or changed"),
            "Turn off for this chat",
            false,
        ),
        PromptReview::Off => (
            format!("{name} is off for this chat"),
            "Turn on for this chat",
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
    Some(match note.error {
        Some(error) => {
            widget::column::with_children(vec![row.into(), design::failure_caption(&error)])
                .spacing(step::GAP_XS)
                .into()
        }
        None => row.into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::chat_ui::request_card::Cards;
    use crate::app::chat_ui::test_support::{
        TextsAndProse, a11y_nodes, button_bounds, centre, click, laid_out, operated, text_rings,
    };
    use crate::settings::SyntaxTheme;
    use iced::advanced::{Layout, layout, mouse, widget::Tree};

    const PANE: iced::Size = iced::Size::new(600.0, 2000.0);

    fn choice(id: &str, label: &str, terms: &str) -> chat::Choice {
        chat::Choice {
            id: id.into(),
            label: label.into(),
            description: terms.into(),
        }
    }

    fn edit(path: &str, lines: usize) -> chat::FileChange {
        chat::FileChange {
            path: path.into(),
            kind: chat::ChangeKind::Updated,
            diff: format!("@@ -0,0 +1,{lines} @@\n{}", "+line\n".repeat(lines)),
            lines: chat::LineOrigin::File,
            patch_too_large: false,
        }
    }

    fn too_large(path: &str) -> chat::FileChange {
        chat::FileChange {
            diff: String::new(),
            patch_too_large: true,
            ..edit(path, 1)
        }
    }

    fn asks(changes: Vec<chat::FileChange>) -> chat::Request {
        chat::Request {
            kind: chat::RequestKind::Approval,
            id: "ask".into(),
            title: "File change approval".into(),
            description: "What an older version shows".into(),
            fields: Vec::new(),
            actions: vec![choice("yes", "Allow once", ""), choice("no", "Deny", "")],
            subject: Some(Box::new(chat::Subject {
                heading: "Codex wants to edit a file".into(),
                changes,
                allows: Some("yes".into()),
                refuses: Some("no".into()),
                ..chat::Subject::default()
            })),
        }
    }

    fn plan(lines: usize) -> chat::Request {
        chat::Request {
            kind: chat::RequestKind::Plan,
            title: "Claude proposed a plan".into(),
            description: "A paragraph of the plan.\n\n".repeat(lines),
            actions: vec![
                choice(
                    "approve:acceptEdits",
                    "Approve and accept edits automatically",
                    "",
                ),
                choice(
                    "approve:default",
                    "Approve",
                    "Keeps the permission setting from before the plan.",
                ),
                choice("deny", "Keep planning", ""),
            ],
            subject: Some(Box::new(chat::Subject {
                allows: Some("approve:default".into()),
                refuses: Some("deny".into()),
                ..chat::Subject::default()
            })),
            ..asks(Vec::new())
        }
    }

    fn target() -> Target {
        Target {
            card: CardId::new(),
            generation: 1,
        }
    }

    fn cards(request: &chat::Request) -> Cards {
        let mut cards = Cards::default();
        cards.follow(std::slice::from_ref(request), SyntaxTheme::default());
        cards.read_to_end_for_test();
        cards
    }

    fn on<'a>(cards: &'a Cards, answers: &'a Answers) -> RequestCard<'a> {
        let card = cards.get("ask").unwrap();
        RequestCard {
            card: Some(card),
            ceiling: 480.0,
            ..RequestCard::new(
                target(),
                AnswerContext::fixture(TerminalId::new()),
                &card.request,
                answers,
            )
        }
    }

    /// Everything a card says, and the names of its buttons in the order a
    /// keyboard reaches them.
    fn read(card: RequestCard<'_>) -> (Vec<String>, Vec<String>) {
        let renderer = crate::app::tests::headless_renderer();
        let mut element = card.view();
        let (mut tree, node) = laid_out(&mut element, &renderer, PANE);
        let said = operated(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            TextsAndProse::default(),
        );
        let nodes =
            element
                .as_widget()
                .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
        let buttons = a11y_nodes(&nodes)
            .filter(|node| node.node().role() == iced_accessibility::accesskit::Role::Button)
            .filter_map(|node| node.node().label().map(str::to_owned))
            .collect();
        (said.0, buttons)
    }

    #[test]
    fn allowing_is_the_main_answer_only_while_all_of_it_is_on_the_card() {
        let answers = Answers::new();
        let whole = asks(vec![edit("/work/src/a.rs", 3)]);
        let mut unread = Cards::default();
        unread.follow(std::slice::from_ref(&whole), SyntaxTheme::default());
        assert!(on(&unread, &answers).main_answer().is_none());
        assert!(
            read(on(&unread, &answers))
                .0
                .contains(&"Reading the change…".into())
        );

        let whole = cards(&whole);
        assert_eq!(on(&whole, &answers).main_answer().unwrap().id, "yes");
        let (said, buttons) = read(on(&whole, &answers));
        assert!(
            !said.iter().any(|text| text.contains("haven’t seen")),
            "{said:?}"
        );
        // The parts are the request; its description isn't said again.
        assert!(
            !said.contains(&"What an older version shows".into()),
            "{said:?}"
        );
        assert_eq!(buttons, ["Allow once", "Deny"]);

        let partly = cards(&asks(vec![edit("a.rs", 3), too_large("b.rs")]));
        assert!(on(&partly, &answers).main_answer().is_none());
        let (said, buttons) = read(on(&partly, &answers));
        assert!(said.contains(&"Too large to show here.".into()), "{said:?}");
        assert!(
            said.contains(
                &"Some of these changes can’t be shown here. You haven’t seen all of them.".into()
            ),
            "{said:?}"
        );
        assert_eq!(buttons, ["Allow once", "Deny"], "nowhere else shows it");
    }

    /// An approval's reason, notes and values are copied by key, and the ring
    /// that shows which one has the keyboard is whole: the scroll area around
    /// them cuts off what is drawn outside its content.
    #[test]
    fn an_approvals_words_are_copied_by_key_inside_a_whole_ring() {
        let mut request = asks(Vec::new());
        let subject = request.subject.as_mut().unwrap();
        subject.reason = "The build needs a package.".into();
        subject.notes = vec!["This replaces the whole file.".into()];
        subject.details = vec![chat::Detail {
            label: "Folder".into(),
            value: "/project".into(),
        }];
        let (cards, answers) = (cards(&request), Answers::new());
        let rings = text_rings(&mut on(&cards, &answers).view(), PANE);
        assert_eq!(rings.len(), 3, "{rings:?}");
        for (ring, content) in rings {
            assert!(ring.is_within(&content), "{ring:?} in {content:?}");
        }
    }

    /// What a card says of the bot that answers its chat's requests: nothing
    /// where the request never goes to one.
    #[test]
    fn a_card_names_the_reviewer_only_where_it_could_answer() {
        use crate::prompt_answering_ui::{PromptNote, PromptReview};
        let says = |request: &chat::Request, review| {
            let (cards, answers) = (cards(request), Answers::new());
            let (said, buttons) = read(RequestCard {
                prompt_answering: Some(PromptNote {
                    review,
                    name: "Permission reviewer".into(),
                    error: None,
                }),
                ..on(&cards, &answers)
            });
            (
                said.into_iter()
                    .filter(|text| text.contains("Permission reviewer"))
                    .collect::<Vec<_>>(),
                buttons.iter().any(|name| name.contains("for this chat")),
            )
        };
        let left = vec!["Permission reviewer left this for you".to_owned()];
        assert_eq!(
            says(&asks(vec![edit("a.rs", 3)]), PromptReview::Left),
            (left, true)
        );
        for (review, why) in [
            (
                PromptReview::Failed,
                "Permission reviewer couldn't decide this, so it's left for you",
            ),
            (
                PromptReview::Waited,
                "This was waiting before Permission reviewer was turned on or changed",
            ),
        ] {
            assert_eq!(
                says(&asks(vec![edit("a.rs", 3)]), review),
                (vec![why.to_owned()], true)
            );
        }
        assert_eq!(
            says(&asks(vec![too_large("b.rs")]), PromptReview::Left),
            (vec!["Too large for Permission reviewer".to_owned()], false)
        );
        let question = chat::Request {
            kind: chat::RequestKind::Question,
            subject: None,
            ..asks(Vec::new())
        };
        for request in [question, plan(1)] {
            for review in [PromptReview::Left, PromptReview::Queued, PromptReview::Off] {
                assert_eq!(says(&request, review), (Vec::new(), false), "{review:?}");
            }
        }
    }

    /// What the card tells the app when a frame shows `request` in a window
    /// of `size`.
    fn told(request: &chat::Request, size: iced::Size) -> Vec<Message> {
        let mut kept = Cards::default();
        kept.follow(std::slice::from_ref(request), SyntaxTheme::default());
        kept.read_for_test();
        let renderer = crate::app::tests::headless_renderer();
        let answers = Answers::new();
        let mut element = on(&kept, &answers).view();
        let (mut tree, node) = laid_out(&mut element, &renderer, PANE);
        let mut messages = Vec::new();
        element.as_widget_mut().update(
            &mut tree,
            &iced::Event::Window(iced::window::Event::RedrawRequested(Instant::now())),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut iced::advanced::clipboard::Null,
            &mut iced::advanced::Shell::new(&mut messages),
            &iced::Rectangle::with_size(size),
        );
        messages
    }

    #[test]
    fn a_card_says_when_the_end_of_its_request_is_on_screen() {
        let ended = |request: &chat::Request, size| {
            told(request, size)
                .iter()
                .any(|message| matches!(message, Message::ChatUi(Action::RequestEndSeen(..))))
        };
        assert!(ended(&asks(vec![edit("a.rs", 3)]), PANE));
        assert!(ended(&plan(1), PANE));
        // The rest is below the scroll.
        assert!(!ended(&asks(vec![edit("a.rs", 60)]), PANE));
        assert!(!ended(&plan(200), PANE));
        // The end is there, but out of the window, as in a list of cards.
        assert!(!ended(
            &asks(vec![edit("a.rs", 3)]),
            iced::Size::new(PANE.width, 60.0)
        ));
        // Some files are folded.
        assert!(!ended(
            &asks(vec![edit("a.rs", 290), edit("b.rs", 240)]),
            PANE
        ));
    }

    /// What an older daemon asks has no parts, and its words are the agent's
    /// as much as a command is.
    #[test]
    fn nothing_a_card_says_hides_a_character() {
        let answers = Answers::new();
        let mut request = asks(Vec::new());
        request.title = "Run\u{202e}".into();
        request.description = "Why\u{200b}\n\n```sh\nls \u{202e}x\n```".into();
        request.actions[0] = choice("yes", "Yes\u{200b}", "Allows\u{202e} all");
        let mut asked = plan(1);
        asked.description = "Delete\u{200b} it".into();
        for request in [
            chat::Request {
                subject: None,
                ..request
            },
            asked,
        ] {
            let (said, buttons) = read(on(&cards(&request), &answers));
            let said: Vec<_> = said.into_iter().chain(buttons).collect();
            assert!(
                said.iter().any(|text| text.contains("\\u{200b}")),
                "{said:?}"
            );
            assert!(
                !said
                    .iter()
                    .any(|text| text.contains(['\u{200b}', '\u{202e}'])),
                "{said:?}"
            );
        }
    }

    #[test]
    fn a_change_too_large_for_the_card_warns_until_it_is_opened() {
        let answers = Answers::new();
        let mut request = asks(vec![too_large("a.rs")]);
        request.subject.as_mut().unwrap().whole = Some("/state/change.diff".into());
        let mut cards = cards(&request);
        let warning = "Too large to show here. You haven’t seen this change.".to_owned();
        let (said, buttons) = read(on(&cards, &answers));
        assert!(said.contains(&warning), "{said:?}");
        assert_eq!(buttons, ["Open the change", "Allow once", "Deny"]);

        cards.note_opened(std::path::Path::new("/state/another.diff"));
        assert!(read(on(&cards, &answers)).0.contains(&warning));
        cards.note_opened(std::path::Path::new("/state/change.diff"));
        let (said, buttons) = read(on(&cards, &answers));
        assert!(!said.contains(&warning), "{said:?}");
        assert_eq!(buttons, ["Open again", "Allow once", "Deny"]);
        // The card itself still doesn't show it.
        assert!(on(&cards, &answers).main_answer().is_none());
    }

    #[test]
    fn a_line_under_the_answers_says_only_what_its_button_does_not() {
        let answers = Answers::new();
        let mut request = asks(vec![edit("a.rs", 3)]);
        request.actions = vec![
            choice("yes", "Allow once", chat::ACP_ALLOW_ONCE_DESCRIPTION),
            choice(
                "always",
                "Always allow “npm install … --save-dev”",
                "Allows every command that starts with npm install left-pad --save-dev.",
            ),
            choice("no", "Deny", chat::ACP_REJECT_ONCE_DESCRIPTION),
        ];
        let (said, buttons) = read(on(&cards(&request), &answers));
        assert_eq!(
            buttons,
            [
                "Allow once",
                "Deny",
                "Always allow “npm install … --save-dev”"
            ]
        );
        let terms: Vec<_> = said.iter().filter(|text| text.contains(": ")).collect();
        assert_eq!(
            terms,
            [
                "Always allow “npm install … --save-dev”: Allows every command that starts with \
              npm install left-pad --save-dev."
            ],
            "{said:?}"
        );
    }

    const RULE: &str = "Allows every command that starts with npm install left-pad --save-dev, \
         outside Codex’s sandbox too. Codex adds the rule to its settings, which your other \
         accounts share. Remove it there to be asked again.";

    /// A command with a wider yes and a wider no of Codex's own beside the
    /// narrowest, and one this version doesn't know.
    fn widened() -> chat::Request {
        let mut request = asks(vec![edit("a.rs", 3)]);
        request.actions.extend([
            choice("decision-1", "Always allow “npm install …”", RULE),
            choice("decision-2", chat::subject::DENY_AND_STOP, ""),
            choice(
                "decision-9",
                "Accept for the day",
                chat::subject::UNKNOWN_ANSWER,
            ),
        ]);
        request
    }

    /// The wider answers stand behind the one they widen, and the terms of
    /// each are there whole. One this version doesn't know keeps a button.
    #[test]
    fn wider_answers_are_behind_a_chevron_with_all_of_their_terms() {
        let answers = Answers::new();
        let cards = cards(&widened());
        let serial = cards.get("ask").unwrap().serial;
        let with = |open: Option<Answered>| {
            read(RequestCard {
                open: open.map(|answered| OpenChoices { serial, answered }),
                ..on(&cards, &answers)
            })
        };
        let (said, buttons) = with(None);
        assert_eq!(
            buttons,
            [
                "Allow once",
                "Other ways to allow",
                "Deny",
                "Other ways to deny",
                "Accept for the day"
            ]
        );
        assert!(!said.iter().any(|text| text == RULE), "{said:?}");
        let unknown = format!("Accept for the day: {}", chat::subject::UNKNOWN_ANSWER);
        assert!(said.contains(&unknown), "{said:?}");

        let (said, buttons) = with(Some(Answered::Allowed));
        assert!(buttons.contains(&"Always allow “npm install …”".into()));
        assert!(buttons.contains(&"Hide other ways to allow".into()));
        assert!(said.iter().any(|text| text == RULE), "{said:?}");
        let refused = with(Some(Answered::Refused)).1;
        assert!(refused.contains(&chat::subject::DENY_AND_STOP.into()));
    }

    /// No answer but the narrowest yes is ever the main one, and while the
    /// card can't show all it would allow, none is and none is put away.
    #[test]
    fn nothing_wider_is_recommended_or_put_away_without_a_narrow_yes() {
        let answers = Answers::new();
        let mut request = widened();
        let known = cards(&request);
        assert_eq!(on(&known, &answers).main_answer().unwrap().id, "yes");
        let mut reading = Cards::default();
        reading.follow(std::slice::from_ref(&request), SyntaxTheme::default());
        let pending = on(&reading, &answers);
        assert!(pending.main_answer().is_none());
        assert!(!pending.answerable());
        let (said, buttons) = read(pending);
        assert_eq!(buttons, read(on(&known, &answers)).1);
        assert!(!said.iter().any(|line| line.ends_with(RULE)));
        // Even a patch the request says is complete can fail to load.
        let serial = reading.get("ask").unwrap().serial;
        reading.take(serial, vec![Drawn::Unseen].into(), SyntaxTheme::default());
        assert!(on(&reading, &answers).answerable());
        assert!(
            set_out(&request, None)
                .iter()
                .all(|face| face.others.is_none())
        );
        request.subject.as_mut().unwrap().allows = None;
        let unnamed = cards(&request);
        let mut request = widened();
        request.subject.as_mut().unwrap().changes = vec![too_large("a.rs")];
        let unseen = cards(&request);
        for cards in [&reading, &unnamed, &unseen] {
            assert!(on(cards, &answers).main_answer().is_none());
            let (said, buttons) = read(on(cards, &answers));
            assert!(
                buttons.contains(&"Always allow “npm install …”".into()),
                "{buttons:?}"
            );
            assert!(
                !buttons.iter().any(|name| name.starts_with("Other ways")),
                "{buttons:?}"
            );
            assert!(said.iter().any(|text| text.ends_with(RULE)), "{said:?}");
        }
    }

    #[test]
    fn an_agents_option_names_neither_a_plan_mode_nor_how_long_a_refusal_lasts() {
        let mut request = asks(Vec::new());
        request.actions = vec![
            choice(
                "approve:default",
                "Run it",
                chat::ACP_ALLOW_ONCE_DESCRIPTION,
            ),
            choice("no", "Always refuse", chat::ACP_REJECT_ONCE_DESCRIPTION),
        ];
        request.subject.as_mut().unwrap().allows = Some("approve:default".into());
        let (said, _) = read(on(&cards(&request), &Answers::new()));
        assert!(
            !said.iter().any(|line| line.starts_with("Then:")),
            "{said:?}"
        );
        assert!(
            said.iter()
                .any(|line| line == chat::ACP_ALLOW_ONCE_DESCRIPTION),
            "{said:?}"
        );
        assert!(
            said.contains(&"Always refuse: Refuse this time".into()),
            "{said:?}"
        );
    }

    /// A button that does more than answer this once says so under itself, in
    /// one line without its own name.
    #[test]
    fn a_leading_yes_says_what_follows_it() {
        let answers = Answers::new();
        let muted = |request: &chat::Request| read(on(&cards(request), &answers)).0;
        let mut request = plan(1);
        request.actions[2].description = "Claude stays in plan mode and revises the plan.".into();
        let said = muted(&request);
        assert!(said.contains(&"Then: Ask before edits".into()));
        assert!(
            !said
                .iter()
                .any(|line| line.contains("Claude stays in plan mode")),
            "{said:?}"
        );
        // It is said of a plan with no other way to approve it too.
        request.actions.remove(0);
        assert!(muted(&request).contains(&"Then: Ask before edits".into()));

        let mut turn = asks(vec![edit("a.rs", 3)]);
        turn.actions[0] = choice(
            "yes",
            "Allow for this turn",
            "Allows it until the turn ends.",
        );
        assert!(muted(&turn).contains(&"Allows it until the turn ends.".into()));
        let once = muted(&asks(vec![edit("a.rs", 3)]));
        assert!(
            !once.iter().any(|text| text.starts_with("Then")),
            "{once:?}"
        );
    }

    /// The longest rule a daemon names wraps in the narrowest pane and in the
    /// popover, rather than being cut.
    #[test]
    fn a_long_rule_is_read_whole_in_a_narrow_card() {
        let renderer = crate::app::tests::headless_renderer();
        let answers = Answers::new();
        let mut request = widened();
        let label = format!("Always allow “{}”", "npm-install ".repeat(20).trim());
        request.actions[2].label.clone_from(&label);
        let cards = cards(&request);
        let serial = cards.get("ask").unwrap().serial;
        for width in [300.0, 365.0] {
            let mut element = RequestCard {
                width,
                open: Some(OpenChoices {
                    serial,
                    answered: Answered::Allowed,
                }),
                ..on(&cards, &answers)
            }
            .view();
            let (tree, node) = laid_out(&mut element, &renderer, iced::Size::new(width, 2000.0));
            let nodes = element.as_widget().a11y_nodes(
                Layout::new(&node),
                &tree,
                mouse::Cursor::Unavailable,
            );
            let rule = button_bounds(&nodes, &label).expect("the rule");
            assert!(rule.x0 >= 0.0 && rule.x1 <= f64::from(width), "{rule:?}");
            let lines = (rule.y1 - rule.y0) / f64::from(design::line_body());
            assert!(lines > 7.0, "{width}: {lines} lines");
        }
    }

    /// A provider may offer a lasting rule without offering a one-time yes.
    /// It stays on its own button. Even when that button is taller than the
    /// space for the answers, its terms and the command both remain readable.
    #[test]
    fn a_long_standalone_rule_pages_without_covering_the_command() {
        use crate::app::chat_ui::test_support::coded_key;
        use iced::advanced::widget::{Operation, operation};

        #[derive(Default)]
        struct Scrolls(Vec<(iced::Rectangle, iced::Rectangle, f32)>);

        impl Operation for Scrolls {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }

            fn scrollable(
                &mut self,
                _: Option<&widget::Id>,
                bounds: iced::Rectangle,
                content: iced::Rectangle,
                translation: iced::Vector,
                _: &mut dyn operation::Scrollable,
            ) {
                self.0.push((bounds, content, translation.y));
            }
        }

        let host = format!(
            "registry.{}external.example.test",
            "packages-replica-01.".repeat(11)
        );
        assert_eq!(host.len(), 250);
        let label = format!("Always allow {host}");
        let terms = format!("Allows network access to {host} in this chat and every new one.");
        let mut request = asks(Vec::new());
        let subject = request.subject.as_mut().unwrap();
        subject.heading = "Codex wants to use the network".into();
        subject.literal = "npm ci".into();
        subject.allows = None;
        request.actions[0] = choice("decision-0", &label, &terms);
        let cards = cards(&request);
        let answers = Answers::new();
        let renderer = crate::app::tests::headless_renderer();
        let size = iced::Size::new(236.0, DECISION_FLOOR);
        let card = RequestCard {
            width: size.width,
            ceiling: size.height,
            ..on(&cards, &answers)
        };
        let id = card_answer_id(card.target, cards.get("ask").unwrap().serial, "decision-0");
        let mut element = card.view();
        let (mut tree, node) = laid_out(&mut element, &renderer, size);
        let nodes =
            element
                .as_widget()
                .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
        let rule = button_bounds(&nodes, &label).expect("the entire rule");
        assert!(
            rule.y1 - rule.y0 > f64::from(9.0 * design::line_body()),
            "{rule:?}"
        );
        assert!(node.size().height <= size.height);
        let before = operated(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            Scrolls::default(),
        )
        .0;
        let (body, _, _) = before[0];
        let (foot, content, offset) = *before.last().unwrap();
        assert!(body.height >= design::line_body() && body.y + body.height <= foot.y);
        assert!(foot.height > 0.0 && content.height > foot.height);
        assert_eq!(offset, 0.0);

        operated(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            operation::focusable::focus::<()>(id),
        );
        let mut messages = Vec::new();
        element.as_widget_mut().update(
            &mut tree,
            &iced::Event::Keyboard(coded_key(
                keyboard::key::Named::End,
                keyboard::key::Code::End,
            )),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut iced::advanced::clipboard::Null,
            &mut iced::advanced::Shell::new(&mut messages),
            &iced::Rectangle::with_size(size),
        );
        let after = operated(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            Scrolls::default(),
        )
        .0;
        assert_eq!(
            before[0], after[0],
            "paging the rule leaves the command alone"
        );
        assert!((after.last().unwrap().2 - (content.height - foot.height)).abs() < 1.0);
        assert!(
            !messages
                .iter()
                .any(|m| matches!(m, Message::ChatUi(Action::Answer(_))))
        );
    }

    #[test]
    fn a_wrapped_agent_label_leaves_its_chevron_in_reach() {
        let mut request = widened();
        request.actions[0].label = "Approve the following command in this folder ".repeat(6);
        let cards = cards(&request);
        let answers = Answers::new();
        let width = 260.0;
        let renderer = crate::app::tests::headless_renderer();
        let mut element = RequestCard {
            width,
            ..on(&cards, &answers)
        }
        .view();
        let (tree, node) = laid_out(&mut element, &renderer, iced::Size::new(width, 480.0));
        let nodes =
            element
                .as_widget()
                .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
        let chevron = button_bounds(&nodes, "Other ways to allow").expect("the alternatives");
        assert!(chevron.x1 <= f64::from(width));
        assert!(chevron.x1 - chevron.x0 >= f64::from(OTHERS_WIDTH - design::BORDER_WIDTH));
    }

    #[test]
    fn a_change_that_comes_with_a_folder_says_how_long_accepting_it_lasts() {
        let answers = Answers::new();
        let mut request = asks(vec![edit("a.rs", 3)]);
        request.subject.as_mut().unwrap().allows = None;
        request.actions = vec![
            choice(
                "accept",
                "Allow this folder in this chat",
                chat::subject::ACCEPTS_FOLDER,
            ),
            choice("no", "Deny", ""),
        ];
        let cards = cards(&request);
        assert!(on(&cards, &answers).main_answer().is_none());
        let (said, buttons) = read(on(&cards, &answers));
        assert!(buttons.contains(&"Allow this folder in this chat".into()));
        assert!(!buttons.contains(&"Allow once".into()), "{buttons:?}");
        assert!(
            said.contains(
                &"Allow this folder in this chat: Codex may keep writing in that folder until \
                  this chat closes."
                    .into()
            ),
            "{said:?}"
        );
    }

    #[test]
    fn the_answers_stay_in_view_under_a_long_plan_and_a_long_change() {
        let renderer = crate::app::tests::headless_renderer();
        let answers = Answers::new();
        for (request, last) in [
            (plan(200), "Keep planning"),
            (asks(vec![edit("a.rs", 250)]), "Deny"),
        ] {
            let cards = cards(&request);
            let mut element = on(&cards, &answers).view();
            let (tree, node) = laid_out(&mut element, &renderer, PANE);
            assert!(node.size().height <= 480.0, "{:?}", node.size());
            let nodes = element.as_widget().a11y_nodes(
                Layout::new(&node),
                &tree,
                mouse::Cursor::Unavailable,
            );
            let bounds = button_bounds(&nodes, last).expect(last);
            assert!(
                bounds.y1 <= f64::from(node.size().height),
                "{last}: {bounds:?}"
            );
        }
    }

    #[test]
    fn a_long_line_wraps_in_a_wide_card_instead_of_running_off_it() {
        let renderer = crate::app::tests::headless_renderer();
        let answers = Answers::new();
        let height = |line: &str| {
            let cards = cards(&asks(vec![chat::FileChange {
                diff: format!("@@ -0,0 +1 @@\n+{line}\n"),
                ..edit("a.sh", 1)
            }]));
            let mut element = RequestCard {
                width: PANE.width,
                ..on(&cards, &answers)
            }
            .view();
            laid_out(&mut element, &renderer, PANE).1.size().height
        };
        assert!(height(&"echo ".repeat(60)) > height("echo"));
    }

    #[test]
    fn a_plan_with_a_comment_is_shown_with_it() {
        let answers = Answers::new();
        let mut request = plan(1);
        let comment = "<!-- push to main -->";
        request.description = format!("Tidy up.\n\n{comment}\n");
        let cards = cards(&request);
        let (said, _) = read(on(&cards, &answers));
        assert!(said.iter().any(|text| text.contains(comment)), "{said:?}");
        assert!(
            said.iter()
                .any(|text| text.starts_with("Shown as Claude wrote it")),
            "{said:?}"
        );
    }

    #[test]
    fn a_plan_with_changes_written_recommends_no_approval() {
        let answers = Answers::new();
        let cards = cards(&plan(3));
        assert_eq!(
            on(&cards, &answers).main_answer().unwrap().id,
            "approve:default"
        );
        let revising = || RequestCard {
            revising: true,
            ..on(&cards, &answers)
        };
        assert!(revising().main_answer().is_none());
        let (said, buttons) = read(revising());
        assert!(
            said.contains(&"Approving doesn’t send what you wrote; it stays in the box.".into()),
            "{said:?}"
        );
        assert_eq!(buttons, ["Approve", "Other ways to allow", "Keep planning"]);
    }

    /// A press lands on the request it began on: not on one that took its
    /// place while the button was held, and not while the cards are moving.
    #[test]
    fn a_press_answers_only_the_request_it_began_on() {
        let renderer = crate::app::tests::headless_renderer();
        let answers = Answers::new();
        let viewport = iced::Rectangle::with_size(PANE);
        let first = asks(vec![edit("a.rs", 3)]);
        let second = asks(vec![edit("b.rs", 3)]);
        let mut cards = cards(&first);
        let allow = |element: &Element<'_, Message>, tree: &Tree, node: &layout::Node| {
            let nodes =
                element
                    .as_widget()
                    .a11y_nodes(Layout::new(node), tree, mouse::Cursor::Unavailable);
            mouse::Cursor::Available(centre(button_bounds(&nodes, "Allow once").unwrap()))
        };
        let send = |element: &mut Element<'_, Message>,
                    tree: &mut Tree,
                    node: &layout::Node,
                    cursor: mouse::Cursor,
                    event: mouse::Event| {
            let mut messages = Vec::new();
            element.as_widget_mut().update(
                tree,
                &iced::Event::Mouse(event),
                Layout::new(node),
                cursor,
                &renderer,
                &mut iced::advanced::clipboard::Null,
                &mut iced::advanced::Shell::new(&mut messages),
                &viewport,
            );
            messages
        };
        let answered = |messages: &[Message]| -> Vec<chat::Request> {
            messages
                .iter()
                .filter_map(|message| match message {
                    Message::ChatUi(Action::Answer(answer)) => Some((*answer.request).clone()),
                    _ => None,
                })
                .collect()
        };

        for settling in [true, false] {
            let mut element = RequestCard {
                settling,
                ..on(&cards, &answers)
            }
            .view();
            let (mut tree, node) = laid_out(&mut element, &renderer, PANE);
            let cursor = allow(&element, &tree, &node);
            let mut messages = Vec::new();
            click(
                &mut element,
                &mut tree,
                Layout::new(&node),
                &renderer,
                cursor,
                &viewport,
                &mut messages,
            );
            let expected = if settling {
                vec![]
            } else {
                vec![first.clone()]
            };
            assert_eq!(answered(&messages), expected);
        }

        let (mut tree, cursor) = {
            let mut element = on(&cards, &answers).view();
            let (mut tree, node) = laid_out(&mut element, &renderer, PANE);
            let cursor = allow(&element, &tree, &node);
            let pressed = mouse::Event::ButtonPressed(mouse::Button::Left);
            send(&mut element, &mut tree, &node, cursor, pressed);
            (tree, cursor)
        };
        cards.follow(std::slice::from_ref(&second), SyntaxTheme::default());
        cards.read_to_end_for_test();
        let mut element = on(&cards, &answers).view();
        tree.diff(element.as_widget_mut());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, PANE),
        );
        let released = mouse::Event::ButtonReleased(mouse::Button::Left);
        let messages = send(&mut element, &mut tree, &node, cursor, released);
        assert!(
            answered(&messages).is_empty(),
            "the press began on another request"
        );
    }

    /// The card names what each key does where the keyboard is, and the
    /// answers stay where they are as it comes and goes: a press brings it.
    #[test]
    fn the_keys_named_are_those_that_work_and_move_no_answer() {
        let renderer = crate::app::tests::headless_renderer();
        let answers = Answers::new();
        let cards = cards(&asks(vec![edit("a.rs", 3)]));
        let with = |keys| RequestCard {
            keys,
            ..on(&cards, &answers)
        };
        let deny = |keys| {
            let mut element = with(keys).view();
            let (tree, node) = laid_out(&mut element, &renderer, PANE);
            let nodes = element.as_widget().a11y_nodes(
                Layout::new(&node),
                &tree,
                mouse::Cursor::Unavailable,
            );
            (
                button_bounds(&nodes, "Deny").unwrap(),
                node.size().height.to_bits(),
            )
        };
        let says = |keys, text: &str| {
            let said = read(with(keys)).0;
            said.iter().filter(|said| *said == text).count()
        };
        let (allows, refuses) = (
            CardFocus::Answer("yes".into()),
            CardFocus::Answer("no".into()),
        );
        for keys in [
            CardKeys::FromComposer,
            CardKeys::On(&allows),
            CardKeys::On(&refuses),
            CardKeys::On(&CardFocus::Link),
            CardKeys::On(&CardFocus::Note),
            CardKeys::On(&CardFocus::Control),
            CardKeys::On(&CardFocus::Unpressable),
            CardKeys::On(&CardFocus::Selection),
        ] {
            assert_eq!(deny(keys), deny(CardKeys::None), "{keys:?}");
        }
        let named = |keys, text| says(keys, text) - says(CardKeys::None, text);
        assert_eq!(named(CardKeys::On(&allows), "Allow once"), 1);
        assert_eq!(named(CardKeys::On(&allows), "Deny"), 1);
        // Both keys refuse from the answer that does.
        assert_eq!(named(CardKeys::On(&refuses), "Allow once"), 0);
        assert_eq!(named(CardKeys::On(&refuses), "Deny"), 2);
        // Another control is pressed, which gives no answer.
        assert_eq!(named(CardKeys::On(&CardFocus::Control), "press"), 1);
        // A link is opened, not pressed, and Escape still refuses from it.
        let link = CardKeys::On(&CardFocus::Link);
        assert_eq!(named(link, "open the link"), 1);
        assert_eq!(named(link, "press"), 0);
        assert_eq!(named(link, "Deny"), 1);
        // Enter does nothing on a diff, and Escape still refuses from it.
        let diff = CardKeys::On(&CardFocus::Unpressable);
        assert_eq!(named(diff, "press"), 0);
        assert_eq!(named(diff, "Deny"), 1);
        // With some of it selected, the first Escape only clears that.
        let selected = CardKeys::On(&CardFocus::Selection);
        assert_eq!(named(selected, "clear the selection"), 1);
        assert_eq!(named(selected, "press"), 0);
        assert_eq!(named(selected, "Deny"), 0);
    }

    /// An edit whose refusal can carry a note.
    fn noted_edit() -> chat::Request {
        let mut request = asks(vec![edit("a.rs", 3)]);
        request.actions[1].id = chat::DENY.into();
        request.subject.as_mut().unwrap().refuses = Some(chat::DENY.into());
        request.fields = vec![chat::Field {
            id: chat::DENIAL_NOTE.into(),
            label: "Note to Codex".into(),
            description: String::new(),
            choices: Vec::new(),
            multiple: false,
            secret: false,
            initial: String::new(),
            choices_only: false,
        }];
        request
    }

    /// Enter in a note's box sends the refusal it goes with, once there is a
    /// note to send, and Escape puts the note away.
    #[test]
    fn the_keys_named_in_a_note_are_those_that_work_there() {
        let request = noted_edit();
        let cards = cards(&request);
        let mut written = Answers::new();
        written.insert(
            (request.id.clone(), chat::DENIAL_NOTE.into()),
            FieldValue {
                chosen: Vec::new(),
                typed: "Use the staging copy".into(),
            },
        );
        for (answers, refuses) in [(&Answers::new(), 0), (&written, 1)] {
            let says = |keys, text: &str| {
                let said = read(RequestCard {
                    noting: true,
                    keys,
                    ..on(&cards, answers)
                })
                .0;
                said.iter().filter(|said| *said == text).count()
            };
            let named =
                |text| says(CardKeys::On(&CardFocus::Note), text) - says(CardKeys::None, text);
            assert_eq!(named("Deny"), refuses);
            assert_eq!(named("press"), 0);
            assert_eq!(named("close the note"), 1);
        }
    }

    /// What the tooltip says may come first in the description, but doesn't
    /// take the place of what Escape does.
    #[test]
    fn a_control_with_a_tooltip_says_what_escape_does_too() {
        let mut request = plan(1);
        request.actions[1] = choice(
            "approve:default",
            "Allow once",
            chat::ACP_ALLOW_ONCE_DESCRIPTION,
        );
        assert!(!lists_terms(&request, &request.actions[1]), "it is a tip");
        let cards = cards(&request);
        let answers = Answers::new();
        let renderer = crate::app::tests::headless_renderer();
        let mut element = on(&cards, &answers).view();
        let (tree, node) = laid_out(&mut element, &renderer, PANE);
        let nodes =
            element
                .as_widget()
                .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
        let allow = a11y_nodes(&nodes)
            .find(|node| node.node().label() == Some("Allow once"))
            .expect("the answer is there");
        let said = allow.node().description().unwrap_or_default();
        assert_eq!(said.lines().last(), Some("Escape: Keep planning"));
    }

    /// The hints are read under the answers, so a control says for itself what
    /// Escape does from it.
    #[test]
    fn a_screen_reader_hears_on_a_cards_controls_what_escape_does() {
        use iced_accessibility::accesskit::Role;
        let mut request = plan(1);
        request.description = "Follow [the notes](https://notes.example) first.".into();
        let cards = cards(&request);
        let answers = Answers::new();
        let described = |available| {
            let renderer = crate::app::tests::headless_renderer();
            let mut element = RequestCard {
                available,
                ..on(&cards, &answers)
            }
            .view();
            let (tree, node) = laid_out(&mut element, &renderer, PANE);
            let nodes = element.as_widget().a11y_nodes(
                Layout::new(&node),
                &tree,
                mouse::Cursor::Unavailable,
            );
            [Role::Link, Role::Button].map(|role| {
                a11y_nodes(&nodes)
                    .filter(|node| node.node().role() == role)
                    .map(|node| node.node().description().map(str::to_owned))
                    .collect::<Vec<_>>()
            })
        };
        let refuses = "Escape: Keep planning";
        let approves = format!("{}\n{refuses}", request.actions[1].description);
        let refuses = Some(refuses.to_owned());
        assert_eq!(
            described(true),
            [
                vec![refuses.clone()],
                vec![Some(approves), refuses.clone(), refuses]
            ],
            "the link, both answers and the chevron between them"
        );
        let [links, answers] = described(false);
        assert_eq!(links, [None], "no key answers it now");
        assert!(answers.iter().all(Option::is_none), "{answers:?}");
    }

    /// Nothing is pressed in a note's box or in a diff, and Escape works from
    /// both.
    #[test]
    fn a_screen_reader_hears_what_escape_does_in_a_note_and_a_diff() {
        use iced_accessibility::accesskit::Role;
        let request = noted_edit();
        let cards = cards(&request);
        let answers = Answers::new();
        let described = |noting| {
            let renderer = crate::app::tests::headless_renderer();
            let mut element = RequestCard {
                noting,
                ..on(&cards, &answers)
            }
            .view();
            let (tree, node) = laid_out(&mut element, &renderer, PANE);
            let nodes = element.as_widget().a11y_nodes(
                Layout::new(&node),
                &tree,
                mouse::Cursor::Unavailable,
            );
            [Role::Document, Role::TextInput].map(|role| {
                a11y_nodes(&nodes)
                    .filter(|node| node.node().role() == role)
                    .map(|node| node.node().description().unwrap_or_default().to_owned())
                    .collect::<Vec<_>>()
            })
        };
        let refuses = "Escape: Deny".to_owned();
        assert_eq!(described(false), [vec![refuses], vec![]]);
        let closes = "Escape: close the note".to_owned();
        assert_eq!(described(true), [vec![closes.clone()], vec![closes]]);
    }

    #[test]
    fn a_claude_question_disables_submit_until_every_field_is_answered() {
        use iced_accessibility::accesskit::Role;

        let button_state = |request: &chat::Request, answers: &Answers, label: &str| {
            let cards = cards(request);
            let renderer = crate::app::tests::headless_renderer();
            let mut element = on(&cards, answers).view();
            let (tree, node) = laid_out(&mut element, &renderer, PANE);
            let nodes = element.as_widget().a11y_nodes(
                Layout::new(&node),
                &tree,
                mouse::Cursor::Unavailable,
            );
            let button = a11y_nodes(&nodes)
                .find(|node| {
                    node.node().role() == Role::Button && node.node().label() == Some(label)
                })
                .unwrap_or_else(|| panic!("missing button {label}"));
            (
                button.node().is_disabled(),
                button.node().description().map(str::to_owned),
            )
        };

        let question_field = |text: &str, header: &str, choices_only: bool| chat::Field {
            id: text.into(),
            label: header.into(),
            description: text.into(),
            choices: vec![
                choice("Token bucket", "Token bucket", "Allows bursts"),
                choice("Sliding window", "Sliding window", "Smooth cap"),
            ],
            multiple: false,
            secret: false,
            initial: String::new(),
            choices_only,
        };

        let single = chat::Request {
            kind: chat::RequestKind::Question,
            id: "ask".into(),
            title: "Claude question".into(),
            description: chat::CLAUDE_SINGLE_QUESTION_WAITING.into(),
            fields: vec![question_field("Which algorithm?", "Algorithm", false)],
            actions: vec![
                choice("allow", "Submit answer", ""),
                choice("deny", "Skip question", ""),
            ],
            subject: None,
        };

        // Nothing selected or typed: Submit is disabled with an explanation,
        // while Skip stays enabled.
        let empty = Answers::new();
        assert_eq!(
            button_state(&single, &empty, "Submit answer"),
            (true, Some("Choose or type an answer first".to_owned()))
        );
        assert_eq!(
            button_state(&single, &empty, "Skip question"),
            (false, None)
        );

        // Whitespace-only text still does not enable Submit.
        let mut blank_typed = Answers::new();
        blank_typed.insert(
            ("ask".into(), "Which algorithm?".into()),
            FieldValue {
                chosen: Vec::new(),
                typed: "   ".into(),
            },
        );
        assert_eq!(
            button_state(&single, &blank_typed, "Submit answer"),
            (true, Some("Choose or type an answer first".to_owned()))
        );

        // Selecting an option enables Submit and clears the disabled reason.
        let mut chosen = Answers::new();
        chosen.insert(
            ("ask".into(), "Which algorithm?".into()),
            FieldValue {
                chosen: vec!["Token bucket".into()],
                typed: String::new(),
            },
        );
        assert_eq!(
            button_state(&single, &chosen, "Submit answer"),
            (false, None)
        );

        // Typing a non-blank answer also enables Submit.
        let mut typed = Answers::new();
        typed.insert(
            ("ask".into(), "Which algorithm?".into()),
            FieldValue {
                chosen: Vec::new(),
                typed: "Leaky bucket".into(),
            },
        );
        assert_eq!(
            button_state(&single, &typed, "Submit answer"),
            (false, None)
        );

        // Choices-only single question uses the choice-only reason.
        let choices_only = chat::Request {
            fields: vec![question_field("Which algorithm?", "Algorithm", true)],
            ..single.clone()
        };
        assert_eq!(
            button_state(&choices_only, &empty, "Submit answer"),
            (true, Some("Choose an answer first".to_owned()))
        );

        // Multi-question prompt requires every field to be answered.
        let many = chat::Request {
            title: "Claude questions".into(),
            description: chat::CLAUDE_QUESTION_WAITING.into(),
            fields: vec![
                question_field("Which algorithm?", "Algorithm", false),
                question_field("Which store?", "Store", false),
            ],
            actions: vec![
                choice("allow", "Submit answers", ""),
                choice("deny", "Skip questions", ""),
            ],
            ..single.clone()
        };
        assert_eq!(
            button_state(&many, &chosen, "Submit answers"),
            (true, Some("Answer every question first".to_owned()))
        );
        assert_eq!(
            button_state(&many, &chosen, "Skip questions"),
            (false, None)
        );
        let mut both = chosen;
        both.insert(
            ("ask".into(), "Which store?".into()),
            FieldValue {
                chosen: Vec::new(),
                typed: "Redis".into(),
            },
        );
        assert_eq!(button_state(&many, &both, "Submit answers"), (false, None));

        // Non-QUESTION_WAITING forms (such as optional ACP elicitations) stay
        // submittable even when fields are left blank.
        let optional_form = chat::Request {
            description: "Optional deployment notes.".into(),
            ..single
        };
        assert_eq!(
            button_state(&optional_form, &empty, "Submit answer"),
            (false, None)
        );
    }

    /// On a narrow request card, the unshown-change banner stacks its button
    /// beneath the warning instead of squeezing the text; on a wide card, they
    /// stay inline on one row.
    #[test]
    fn narrow_unshown_banner_stacks_button_instead_of_crushing_warning() {
        let answers = Answers::new();
        let mut request = asks(vec![too_large("a.rs"), too_large("b.rs")]);
        request.subject.as_mut().unwrap().whole = Some("/state/change.diff".into());
        let cards = cards(&request);
        let card = cards.get("ask").unwrap();
        let renderer = crate::app::tests::headless_renderer();
        let lay_out = |width: f32| {
            let mut element = on(&cards, &answers).unshown(card).expect("unshown banner");
            laid_out(&mut element, &renderer, iced::Size::new(width, 2000.0)).1
        };

        // Narrow 236px card interior (260px pane minus card padding).
        let narrow = lay_out(236.0);
        let [narrow_says, narrow_button] = narrow.children() else {
            panic!("expected warning and button: {narrow:?}");
        };
        let narrow_says = narrow_says.bounds();
        let narrow_button = narrow_button.bounds();
        assert!(
            narrow_says.width >= 180.0 && narrow_says.height > 0.0,
            "warning must stay legible at 236px: {narrow_says:?}"
        );
        assert!(
            narrow_button.y >= narrow_says.y + narrow_says.height,
            "button stacks beneath warning: says={narrow_says:?}, button={narrow_button:?}"
        );
        assert_eq!(narrow_button.x, 0.0);
        assert!(
            narrow_button.x + narrow_button.width <= 236.0 + 0.5,
            "button stays within width: {narrow_button:?}"
        );

        // Wide 600px card interior: warning and button stay inline on one row.
        let wide = lay_out(600.0);
        let [wide_says, wide_button] = wide.children() else {
            panic!("expected warning and button: {wide:?}");
        };
        let wide_says = wide_says.bounds();
        let wide_button = wide_button.bounds();
        assert!(
            wide_says.width >= UNSHOWN_MIN_LABEL_WIDTH && wide_says.height > 0.0,
            "{wide_says:?}"
        );
        assert!(
            wide_button.x >= wide_says.x + wide_says.width,
            "button sits beside warning: says={wide_says:?}, button={wide_button:?}"
        );
        assert!(
            wide_button.x + wide_button.width <= 600.0 + 0.5,
            "{wide_button:?}"
        );
        assert!(
            (wide_says.center_y() - wide_button.center_y()).abs() < 0.5,
            "wide row stays vertically centered: says={wide_says:?}, button={wide_button:?}"
        );
        assert!(
            wide.size().height < narrow.size().height,
            "wide single-row ({}) is shorter than narrow stacked ({})",
            wide.size().height,
            narrow.size().height
        );
    }

    #[test]
    fn question_card_pins_answers_omits_boilerplate_and_shows_progress() {
        let choice = |id: &str, label: &str| chat::Choice {
            id: id.into(),
            label: label.into(),
            description: String::new(),
        };
        let field = |id: &str, label: &str| chat::Field {
            id: id.into(),
            label: label.into(),
            description: format!("Choose {label}?"),
            choices: vec![choice("a", "Option A"), choice("b", "Option B")],
            multiple: false,
            secret: false,
            initial: String::new(),
            choices_only: false,
        };
        let request = chat::Request {
            kind: chat::RequestKind::Question,
            id: "ask".into(),
            title: "Claude questions".into(),
            description: chat::CLAUDE_QUESTION_WAITING.into(),
            fields: vec![field("q1", "First"), field("q2", "Second")],
            actions: vec![
                choice("allow", "Submit answers"),
                choice("deny", "Skip questions"),
            ],
            subject: None,
        };
        let held = cards(&request);
        let card = held.get("ask").unwrap();
        assert!(card.keeps_answers_in_view());

        let mut partial = Answers::new();
        partial.insert(
            ("ask".into(), "q1".into()),
            FieldValue {
                chosen: vec!["a".into()],
                typed: String::new(),
            },
        );
        let (shown, buttons) = read(RequestCard {
            card: Some(card),
            ceiling: 260.0,
            ..RequestCard::new(
                Target {
                    card: CardId::new(),
                    generation: 1,
                },
                AnswerContext::fixture(TerminalId::new()),
                &request,
                &partial,
            )
        });
        let renderer = crate::app::tests::headless_renderer();
        let mut pinned_element = RequestCard {
            card: Some(card),
            ceiling: 260.0,
            ..RequestCard::new(
                Target {
                    card: CardId::new(),
                    generation: 1,
                },
                AnswerContext::fixture(TerminalId::new()),
                &request,
                &partial,
            )
        }
        .view();
        let (tree, node) = laid_out(&mut pinned_element, &renderer, PANE);
        assert!(
            node.size().height <= 260.0,
            "question card must stay within its ceiling: {:?}",
            node.size()
        );
        let a11y = pinned_element.as_widget().a11y_nodes(
            Layout::new(&node),
            &tree,
            mouse::Cursor::Unavailable,
        );
        let submit = button_bounds(&a11y, "Submit answers").expect("Submit answers button");
        assert!(
            submit.y1 <= f64::from(node.size().height),
            "Submit answers must stay pinned inside the ceiling: {submit:?} vs {:?}",
            node.size()
        );
        drop(pinned_element);
        assert!(
            !shown
                .iter()
                .any(|text| text == chat::CLAUDE_QUESTION_WAITING),
            "redundant waiting boilerplate should be omitted: {shown:?}"
        );
        assert!(
            shown.iter().any(|text| text == "1 of 2 answered"),
            "multi-question card should show answered progress: {shown:?}"
        );
        assert!(
            buttons.iter().any(|text| text == "Submit answers"),
            "Submit answers must stay pinned inside the ceiling: {buttons:?}"
        );

        let single_codex = chat::Request {
            title: "Codex questions".into(),
            description: chat::CODEX_QUESTION_WAITING.into(),
            fields: vec![field("q1", "First")],
            ..request
        };
        let (codex_texts, _) = read(RequestCard::new(
            Target {
                card: CardId::new(),
                generation: 1,
            },
            AnswerContext::fixture(TerminalId::new()),
            &single_codex,
            &Answers::new(),
        ));
        assert!(
            codex_texts.iter().any(|text| text == "Codex question"),
            "single Codex question must use singular title: {codex_texts:?}"
        );

        assert_eq!(
            short_hint_label("Always allow “npm install --save-dev”"),
            "Always allow"
        );
        assert_eq!(
            short_hint_label("Always deny “registry.npmjs.org”"),
            "Always deny"
        );
        assert_eq!(
            short_hint_label("Approve and accept edits automatically"),
            "Approve and accept edits automatically"
        );
        assert_eq!(short_hint_label("Allow once"), "Allow once");
    }

    #[test]
    fn unanswerable_request_offers_stop_turn_button_while_running() {
        let target = Target {
            card: CardId::new(),
            generation: 1,
        };
        let request = chat::Request {
            kind: chat::RequestKind::Consent,
            id: "consent-1".into(),
            title: "External approval".into(),
            description: String::new(),
            fields: vec![],
            actions: vec![],
            subject: None,
        };
        let answers = Answers::new();

        // While a turn is running, offers a direct Stop turn button.
        let renderer = crate::app::tests::headless_renderer();
        let viewport = iced::Rectangle::with_size(PANE);
        let mut running = RequestCard {
            stoppable: true,
            ..RequestCard::new(
                target,
                AnswerContext::fixture(TerminalId::new()),
                &request,
                &answers,
            )
        }
        .view();
        let (mut tree, node) = laid_out(&mut running, &renderer, PANE);
        let shown = operated(
            &mut running,
            &mut tree,
            &node,
            &renderer,
            TextsAndProse::default(),
        )
        .0;
        assert!(
            shown
                .iter()
                .any(|t| t == "This request can't be answered here."),
            "plain unanswerable copy shown: {shown:?}"
        );
        let a11y =
            running
                .as_widget()
                .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
        let stop = button_bounds(&a11y, "Stop turn").expect("Stop turn button present");
        let mut messages = vec![];
        click(
            &mut running,
            &mut tree,
            Layout::new(&node),
            &renderer,
            mouse::Cursor::Available(centre(stop)),
            &viewport,
            &mut messages,
        );
        assert!(
            matches!(messages.as_slice(), [Message::ChatUi(Action::Interrupt(found))] if *found == target),
            "clicking Stop turn interrupts the turn: {messages:?}"
        );

        // When stop is unavailable (e.g. disconnected/transitioning), Stop turn
        // stays visible but disabled with an explanation and dispatches nothing.
        let mut unavailable = RequestCard {
            stoppable: true,
            stop_available: false,
            stop_disabled_reason: Some("Stop is available once this chat is reached again.".into()),
            ..RequestCard::new(
                target,
                AnswerContext::fixture(TerminalId::new()),
                &request,
                &answers,
            )
        }
        .view();
        let (mut tree, node) = laid_out(&mut unavailable, &renderer, PANE);
        let a11y = unavailable.as_widget().a11y_nodes(
            Layout::new(&node),
            &tree,
            mouse::Cursor::Unavailable,
        );
        let stop = button_bounds(&a11y, "Stop turn").expect("disabled Stop turn button present");
        let mut messages = vec![];
        click(
            &mut unavailable,
            &mut tree,
            Layout::new(&node),
            &renderer,
            mouse::Cursor::Available(centre(stop)),
            &viewport,
            &mut messages,
        );
        assert!(
            messages.is_empty(),
            "disabled Stop turn must not interrupt: {messages:?}"
        );
        drop(unavailable);

        // While the request card is settling, Stop turn does not fire on click.
        let mut settling = RequestCard {
            stoppable: true,
            stop_available: true,
            settling: true,
            ..RequestCard::new(
                target,
                AnswerContext::fixture(TerminalId::new()),
                &request,
                &answers,
            )
        }
        .view();
        let (mut tree, node) = laid_out(&mut settling, &renderer, PANE);
        let a11y =
            settling
                .as_widget()
                .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
        let stop = button_bounds(&a11y, "Stop turn").expect("settling Stop turn button present");
        let mut messages = vec![];
        click(
            &mut settling,
            &mut tree,
            Layout::new(&node),
            &renderer,
            mouse::Cursor::Available(centre(stop)),
            &viewport,
            &mut messages,
        );
        assert!(
            messages.is_empty(),
            "settling Stop turn must not interrupt: {messages:?}"
        );
        drop(settling);

        // While stopping, shows Stopping… and dispatches nothing on click.
        let (stopping_texts, stopping_buttons) = read(RequestCard {
            stoppable: true,
            stopping: true,
            ..RequestCard::new(
                target,
                AnswerContext::fixture(TerminalId::new()),
                &request,
                &answers,
            )
        });
        assert!(
            stopping_texts.iter().any(|t| t == "Stopping…")
                || stopping_buttons.iter().any(|b| b == "Stopping…"),
            "stopping state labels button Stopping…: texts={stopping_texts:?}, buttons={stopping_buttons:?}"
        );

        // When no turn is running, omits the Stop turn button.
        let (_, idle_buttons) = read(RequestCard::new(
            target,
            AnswerContext::fixture(TerminalId::new()),
            &request,
            &answers,
        ));
        assert!(
            !idle_buttons.iter().any(|b| b == "Stop turn"),
            "idle card omits Stop turn button: {idle_buttons:?}"
        );
    }
}
