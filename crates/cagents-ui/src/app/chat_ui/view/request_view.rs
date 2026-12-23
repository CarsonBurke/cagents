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
use crate::app::chat_ui::request_card::{Card, Drawn, FileEvent, FileView};
use crate::chat::subject::{says_more, spelled_out};

/// The column that holds the names of a request's details, so that their
/// values line up beside them.
const DETAIL_LABEL: f32 = 96.0;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::app::chat_ui) enum RequestSurface {
    Transcript,
    /// Shown above the subagent bar while a subagent's transcript is open, so
    /// the card makes clear that the request belongs to the main conversation.
    TranscriptOverSubagent,
    Permissions,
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
    /// Whether the cards just moved, and a press may not be meant for them.
    pub(in crate::app::chat_ui) settling: bool,
    pub(in crate::app::chat_ui) surface: RequestSurface,
    pub(in crate::app::chat_ui) prompt_answering: Option<crate::prompt_answering_ui::PromptNote>,
    /// The conversation's directory, which paths are shown relative to.
    pub(in crate::app::chat_ui) directory: &'a std::path::Path,
    pub(in crate::app::chat_ui) width: f32,
    /// How tall the card may grow before what it asks about scrolls.
    pub(in crate::app::chat_ui) ceiling: f32,
    pub(in crate::app::chat_ui) theme: crate::settings::SyntaxTheme,
}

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
            settling: false,
            surface: RequestSurface::Transcript,
            prompt_answering: None,
            directory: std::path::Path::new(""),
            width: 600.0,
            ceiling: request_ceiling(f32::INFINITY),
            theme: crate::settings::SyntaxTheme::default(),
        }
    }

    pub(in crate::app::chat_ui) fn view(self) -> Element<'a, Message> {
        let content = match self.card {
            Some(card) if card.keeps_answers_in_view() => {
                let mut top = self.heading();
                top.push(match &card.plan {
                    Some(plan) => self.plan(plan),
                    None => self.asked(card),
                });
                crate::interaction::footed(
                    widget::column::with_children(top)
                        .spacing(step::GAP_M)
                        .width(Length::Fill),
                    widget::container(
                        widget::column::with_children(self.foot())
                            .spacing(step::GAP_M)
                            .width(Length::Fill),
                    )
                    .padding(iced::Padding::ZERO.top(step::GAP_M)),
                )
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
        match self.card {
            // A press begun on a card that was replaced must not end on the
            // one that took its place.
            Some(kept) => {
                let card = if kept.keeps_answers_in_view() {
                    card.max_height(self.ceiling)
                } else {
                    card
                };
                iced::widget::keyed::Column::with_children([(kept.serial, card.into())])
                    .width(Length::Fill)
                    .into()
            }
            None => card.into(),
        }
    }

    fn heading(&self) -> Vec<Element<'a, Message>> {
        // Announce pending requests where they arrive, even if the controls
        // are temporarily disabled. Opening the permissions view shows them
        // again.
        let live = match self.surface {
            RequestSurface::Transcript | RequestSurface::TranscriptOverSubagent => Live::Polite,
            RequestSurface::Permissions => Live::Off,
        };
        let title = self
            .card
            .and_then(|card| card.subject.as_ref())
            .map(|subject| subject.heading.as_str())
            .filter(|heading| !heading.is_empty())
            .unwrap_or(&self.request.title);
        let mut rows: Vec<Element<'a, Message>> = Vec::new();
        if self.surface == RequestSurface::TranscriptOverSubagent {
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
                    crate::sidebar::AttentionState::of_activity(self.request.wait())
                        .expect("a request is a wait"),
                    design::ROW_ICON_SIZE,
                ),
                design::heading(title)
                    .live(live)
                    .width(Length::Fill)
                    .into(),
            ])
            .spacing(step::GAP_S)
            .align_y(Alignment::Center)
            .into(),
        );
        rows
    }

    /// The request as its description says it: the question set at prose
    /// width, and the material it refers to as the literal text it is.
    fn described(&self) -> Vec<Element<'a, Message>> {
        let (question, context) = question_and_context(&self.request.description);
        let mut rows = Vec::new();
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
            rows.extend(subject.details.iter().map(|detail| {
                widget::row::with_children(vec![
                    design::caption(detail.label.as_str())
                        .class(cosmic::theme::Text::Custom(design::muted_text))
                        .line_height(iced::widget::text::LineHeight::Absolute(
                            design::LINE_BODY.into(),
                        ))
                        .width(DETAIL_LABEL)
                        .into(),
                    body(detail.value.as_str()),
                ])
                .spacing(step::GAP_S)
                .into()
            }));
        }
        let files = card.files().len();
        crate::interaction::more_below(
            crate::interaction::overflow_fade_y(
                widget::scrollable(
                    widget::column::with_children(rows)
                        .spacing(step::GAP_M)
                        .padding(design::with_vertical_rail(iced::Padding::ZERO))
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
        view: &FileView,
    ) -> Element<'a, Message> {
        let target = self.target;
        let path = |path: &str| {
            spelled_out(&turn::shown_path(path, self.directory)).into_owned()
        };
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
                .class(cosmic::theme::Text::Custom(design::warning_text))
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
                    theme: self.theme,
                    sides: patch_view::Sides::Change,
                },
                move |change| event(FileEvent::Patch(change)),
                patch_view::plain,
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
            design::markdown_settings(&theme, design::TEXT_BODY),
            &plan.fences,
        )
        .map(move |uri| action(Action::OpenSharedUrl(target, uri.as_str().into())));
        crate::interaction::more_below(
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
        )
    }

    /// Everything that stays in view under what the request is about.
    fn foot(&self) -> Vec<Element<'a, Message>> {
        let mut rows = Vec::new();
        rows.extend(self.card.and_then(|card| self.unshown(card)));
        // A plan's changes are written in the composer. The box for a
        // refusal's note shows only once the reader asks for it, so an
        // approval stays as short as its question.
        for field in &self.request.fields {
            if field.id == chat::DENIAL_NOTE {
                if self.noting {
                    rows.push(self.denial_note(field));
                }
            } else if self.request.kind != chat::RequestKind::Plan {
                rows.push(field_view(
                    self.target,
                    &self.context,
                    self.request,
                    field,
                    self.answers,
                    self.available,
                ));
            }
        }
        for (label, uri) in artifacts::links(self.request) {
            rows.push(crate::interaction::tooltip(
                widget::button::link(format!(
                    "Open artifact: {}",
                    Runtime::short_description(&label, 80)
                ))
                .on_press(action(Action::OpenDocument(self.target, uri.clone()))),
                uri,
            ));
        }
        rows.push(self.answered_by());
        if let Some(note) = self.prompt_answering.clone() {
            rows.push(prompt_answering_view(self.target, note));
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
            widget::row::with_children(vec![
                says.into(),
                crate::ui_controls::button::secondary(if card.opened {
                    "Open again"
                } else {
                    "Open the change"
                })
                .on_press(action(Action::OpenRequestWhole(self.target, card.serial)))
                .into(),
            ])
            .spacing(step::GAP_S)
            .align_y(Alignment::Center)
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
        self.available && !self.settling
    }

    /// The note a refusal carries: why, or what to do instead. Enter refuses
    /// with it and never allows, and does nothing while there is nothing to
    /// send.
    fn denial_note(&self, field: &'a chat::Field) -> Element<'a, Message> {
        let (target, request) = (self.target, self.request);
        let typed = self
            .answers
            .get(&(request.id.clone(), field.id.clone()))
            .and_then(|values| values.first())
            .map(String::as_str)
            .unwrap_or("");
        let (request_id, field_id) = (request.id.clone(), field.id.clone());
        let refuse = noted_refusal(request)
            .filter(|_| self.answerable() && denial_noted(request, self.answers))
            .map(|choice| {
                let refuse = self.answer(choice);
                move |_: String| refuse.clone()
            });
        widget::column::with_children(vec![
            design::caption(field.label.as_str())
                .class(cosmic::theme::Text::Custom(design::muted_text))
                .into(),
            widget::row::with_children(vec![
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
                crate::ui_controls::button::quiet("Remove note")
                    .on_press_maybe(
                        self.available
                            .then(|| action(Action::DenialNote(target, request.id.clone(), false))),
                    )
                    .into(),
            ])
            .spacing(step::GAP_S)
            .align_y(Alignment::Center)
            .into(),
        ])
        .spacing(step::GAP_XS)
        .width(Length::Fill)
        .into()
    }

    /// The answer the card draws as its main one. That is how it looks and
    /// nothing more: no key gives it unless the reader moved to it.
    fn main_answer(&self) -> Option<&'a chat::Choice> {
        let request = self.request;
        if self.noting && denial_noted(request, self.answers) {
            return noted_refusal(request);
        }
        match request.kind {
            chat::RequestKind::Approval => self.card.and_then(Card::main_answer),
            // Approving wouldn't send what the reader wrote.
            chat::RequestKind::Plan if self.revising => None,
            chat::RequestKind::Plan if request.subject.is_some() => {
                self.card.and_then(Card::main_answer)
            }
            _ => primary_answer(request),
        }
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
            // controls failed to appear.
            return design::caption(
                "This request cannot be answered here. Interrupt the turn to cancel it.",
            )
            .class(cosmic::theme::Text::Custom(design::muted_text))
            .into();
        }
        let main = self.main_answer().map(|choice| &choice.id);
        let ordered = ordered_answers(request);
        let mut terms: Vec<Element<'a, Message>> = ordered
            .iter()
            .filter(|choice| lists_terms(request, choice))
            .map(|choice| {
                design::caption(format!("{}: {}", choice.label, choice.description))
                    .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                    .width(Length::Fill)
                    .into()
            })
            .collect();
        if self.revising {
            terms.push(
                design::caption("Approving doesn’t send what you wrote; it stays in the box.")
                    .width(Length::Fill)
                    .into(),
            );
        }
        let mut controls: Vec<Element<'a, Message>> = ordered
            .into_iter()
            .map(|choice| {
                let control = if main == Some(&choice.id) {
                    crate::ui_controls::button::primary(choice.label.as_str())
                } else {
                    crate::ui_controls::button::secondary(choice.label.as_str())
                }
                .on_press_maybe(self.answerable().then(|| self.answer(choice)));
                // Custom IDs retain state globally in iced. The transcript
                // and popup render the same answers simultaneously, so only
                // the popup copy receives its keyboard-navigation ID.
                let control: Element<'a, Message> = match self.surface {
                    RequestSurface::Permissions => control
                        .id(answer_control_id(self.target, request, choice))
                        .into(),
                    RequestSurface::Transcript | RequestSurface::TranscriptOverSubagent => {
                        control.into()
                    }
                };
                if choice.description.is_empty() || lists_terms(request, choice) {
                    control
                } else {
                    crate::interaction::tooltip(control, choice.description.as_str())
                }
            })
            .collect();
        // The permissions popover has keys of its own for moving between
        // answers, so a note is written here, in the conversation, which
        // stays in view beneath it.
        if !self.noting
            && self.surface != RequestSurface::Permissions
            && noted_refusal(request).is_some()
        {
            controls.push(
                crate::ui_controls::button::quiet("Deny with a note")
                    .on_press_maybe(self.available.then(|| {
                        action(Action::DenialNote(self.target, request.id.clone(), true))
                    }))
                    .into(),
            );
        }
        let answers = widget::row::with_children(controls)
            .spacing(step::GAP_S)
            .align_y(Alignment::Center)
            // Answers wrap rather than run off the edge of a narrow pane: an
            // answer a reader cannot see is an answer they do not have.
            .wrap();
        if terms.is_empty() {
            return answers.into();
        }
        widget::column::with_children(vec![
            answers.into(),
            widget::column::with_children(terms)
                .spacing(step::GAP_XS)
                .into(),
        ])
        .spacing(step::GAP_S)
        .into()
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
        let width =
            content_width.min(crate::app::layout::READING_COLUMN) - 2.0 * step::GAP_M;
        let mut decides = false;
        let mut cards: Vec<Element<'a, Message>> = requests
            .iter()
            .map(|request| {
                let card = self.request_cards.get(&request.id);
                decides |= card.is_some_and(Card::keeps_answers_in_view);
                let document = Some(self.working_directory().join(".chat"));
                RequestCard {
                    card,
                    noting: self.denial_notes.contains(&request.id),
                    revising: card.is_some_and(|card| self.revises(card)),
                    available,
                    settling: self.request_cards.settling(),
                    surface,
                    prompt_answering: prompt_answering.and_then(|review| review.note(&request.id)),
                    directory: self.working_directory(),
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
            return cards.remove(0);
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
        widget::container(if several {
            crate::interaction::more_below(cards, |_| "Scroll to see everything asked.".into())
        } else {
            cards
        })
        .max_height(if decides { ceiling } else { REQUEST_CEILING })
        .into()
    }
}

fn prose(text: &str) -> Element<'_, Message> {
    widget::container(body(text))
        .max_width(design::READABLE_MEASURE)
        .into()
}

/// How much is left of what is being read, for `below` pixels of it.
fn lines_below(below: f32) -> String {
    let lines = (below / design::LINE_BODY).ceil().max(1.0) as usize;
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
