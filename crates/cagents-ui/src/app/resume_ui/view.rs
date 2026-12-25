//! The picker as it is drawn: a panel like the workspace switcher's, with
//! the search and where it looks above, compact rows of one height beside a
//! preview of the chosen conversation, and the keys and Cancel beneath.
//!
//! The rows are built only in and near view, so thousands of conversations
//! cost no more to draw than ten. The panel is as tall as what it lists, up
//! to a limit, and hangs from a fixed top edge, so the search the reader is
//! typing in stays where it is while the matches change under it.
//!
//! The preview reads as the conversation does: what was first asked and
//! the last exchange, the reader's messages in the chat pane's bubbles and
//! the reply set as Markdown, with its facts in a short heading above.

use super::super::palette_ui::matching::{highlighted_ranges, written_ranges};
use super::*;
use crate::interaction::UniformRows;
use crate::ui_controls::{FadeEdge, FadeText};
use cosmic::widget::markdown;

/// One row each: the conversation's title, then where it ran, with when
/// and its state at the trailing edge. The switcher's rows are as tall.
/// The rows keep the list grid's gutter, with the scrollbar's rail inside
/// it, as the search field above them does, so the field's edges, glyph and
/// placeholder line up with the rows' highlights, icons and titles; see
/// `design::list`.
pub(super) const ROWS: UniformRows = UniformRows {
    height: 52.0,
    gap: space::XXS,
    padding: design::list::GUTTER,
    rail_in_padding: true,
};
/// Characters of a passage before its match in a row, few enough that the
/// match shows in the narrowest list.
const ROW_LEAD: usize = 20;
/// The list beside a preview: a share of the panel, so titles get the room a
/// wide panel has, between these widths. Without a preview it takes the
/// panel's width.
const LIST_WIDTH: f32 = 400.0;
const LIST_MAX_WIDTH: f32 = 520.0;
const LIST_SHARE: f32 = 0.5;
/// Narrower than this beside the list, the preview shows too little of a
/// conversation to be worth the room it takes from the titles.
const DETAIL_MIN_WIDTH: f32 = 360.0;
const PANEL_MAX_WIDTH: f32 = 1040.0;
/// The most of a project's or worktree's name its segment shows.
const REACH_LABEL: f32 = 200.0;
const PANEL_MAX_HEIGHT: f32 = 720.0;
/// The room beneath the header the preview keeps however few rows there
/// are, so a single match still shows how its conversation went.
const DETAIL_MIN_HEIGHT: f32 = 360.0;
/// The room an empty list keeps for saying why, and where else to look.
const EMPTY_HEIGHT: f32 = 3.0 * 52.0;
/// The header above the list: the title and the search, then the places to
/// look when there is a choice of them. Each line an agent adds, saying why
/// it listed nothing, adds one [`NOTICE_HEIGHT`].
const HEADER_HEIGHT: f32 = 115.0;
const PLACES_HEIGHT: f32 = 36.0;
/// How tall the list is taken to be until it first reports its view: as in a
/// window with room for the whole panel.
pub(super) const FIRST_VIEW: f32 = PANEL_MAX_HEIGHT - HEADER_HEIGHT;
const NOTICE_HEIGHT: f32 = design::LINE_CAPTION + space::S;

/// How tall the header is laid out, with or without the places to look.
pub(super) fn header_height(places: bool) -> f32 {
    if places {
        HEADER_HEIGHT
    } else {
        HEADER_HEIGHT - PLACES_HEIGHT
    }
}
/// Beneath a list too narrow for a preview, the chosen conversation in four
/// lines: who answered, where and when; whether it is open or may not resume
/// as expected; and its last exchange. Kept whatever the chosen row holds, so
/// the panel's edge stays put while the selection moves.
const DETAILS_HEIGHT: f32 = 4.0 * design::LINE_CAPTION + 4.0 * space::XXS + space::S;
/// Above what the search found a conversation by, beneath its first message.
const FURTHER_ON: &str = "Further on";
/// Lines of a prompt the preview shows in its bubble, and characters that fit
/// in them in the narrowest preview.
const PROMPT_LINES: usize = 4;
const PROMPT_IN_VIEW: usize = 140;
/// Lines of an unsent message it shows, which no transcript has.
const UNSENT_LINES: usize = 12;

pub(super) fn results_id() -> widget::Id {
    widget::Id::new("conversation-resume.results")
}

/// The matches' list box, which the search field controls.
fn listbox_id() -> widget::Id {
    crate::ui_controls::listbox::option_id("conversation-resume.matches")
}

/// The button of `card`'s row, the same node in every snapshot: the search
/// field names the chosen one as its active descendant.
pub(super) fn row_id(card: CardId) -> widget::Id {
    crate::ui_controls::listbox::option_id(format!("conversation-resume.row.{card}"))
}

/// The chosen conversation's last reply, parsed and with its fences
/// highlighted, for as long as it stays chosen and its transcript unchanged.
pub(in crate::app) struct Preview {
    card: CardId,
    summary: Arc<scan::Summary>,
    reply: Arc<[markdown::Item]>,
    fences: crate::code_fence::Fences,
    /// The syntax theme its fences were highlighted in.
    theme: crate::settings::SyntaxTheme,
}

/// The panel's size in a window, for `rows` matches.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Geometry {
    width: f32,
    height: f32,
    /// How far below the window's top edge the panel starts.
    top: f32,
    detail: bool,
    /// The list's width beside the preview.
    list: f32,
}

impl Geometry {
    fn new(window: iced::Size, rows: usize, header: f32) -> Self {
        let width = (window.width - 2.0 * space::XL).clamp(0.0, PANEL_MAX_WIDTH);
        let detail = width >= LIST_WIDTH + DETAIL_MIN_WIDTH;
        let list = (width * LIST_SHARE)
            .clamp(LIST_WIDTH, LIST_MAX_WIDTH)
            .min(width - DETAIL_MIN_WIDTH);
        // Where a panel of the greatest height would start, centred, and no
        // nearer the top than the dialog's margin.
        let top = ((window.height - PANEL_MAX_HEIGHT) / 2.0).max(space::L);
        let available = (window.height - top - space::L).clamp(0.0, PANEL_MAX_HEIGHT);
        let body = if rows == 0 {
            EMPTY_HEIGHT
        } else if detail {
            ROWS.content(rows).max(DETAIL_MIN_HEIGHT)
        } else {
            ROWS.content(rows) + DETAILS_HEIGHT
        };
        let natural = header + body + workspace_switcher::FOOTER_HEIGHT;
        Self {
            width,
            height: natural.min(available),
            top,
            detail,
            list,
        }
    }
}

impl Cagents {
    /// Brings the preview's parsed reply in line with the chosen row, after
    /// every update: whatever moved the selection or changed its transcript,
    /// the preview follows it, and parses the reply once rather than every
    /// frame.
    pub(in crate::app) fn settle_resume_preview(&mut self) {
        let state = &mut self.resume_ui;
        let wanted = state
            .open
            .then(|| state.selected_row())
            .flatten()
            .and_then(|row| Some((row.card, row.summary.clone()?)))
            .filter(|(_, summary)| summary.last_reply.is_some());
        let Some((card, summary)) = wanted else {
            state.preview = None;
            return;
        };
        let theme = self.settings.syntax_theme();
        if state.preview.as_ref().is_some_and(|preview| {
            preview.card == card
                && Arc::ptr_eq(&preview.summary, &summary)
                && preview.theme == theme
        }) {
            return;
        }
        let reply = shown(summary.last_reply.as_deref().unwrap_or_default());
        let reply = crate::code_fence::parse(&reply);
        let mut fences = crate::code_fence::Fences::default();
        fences.sync(theme, [&reply]);
        self.resume_ui.preview = Some(Preview {
            card,
            summary,
            reply,
            fences,
            theme,
        });
    }

    fn resume_geometry(&self) -> Geometry {
        let state = &self.resume_ui;
        Geometry::new(
            self.window_geometry.size(),
            state.visible.len(),
            header_height(state.scope.is_some())
                + (self.resume_unlisted().len() + usize::from(state.withdrawn.is_some())) as f32
                    * NOTICE_HEIGHT,
        )
    }

    pub(in crate::app) fn resume_dialog(&self) -> Option<Element<'_, Message>> {
        if !self.resume_ui.open {
            return None;
        }
        let geometry = self.resume_geometry();
        let panel = widget::container(
            widget::column::with_children(vec![
                self.resume_header(),
                widget::container(self.resume_body(geometry))
                    .height(Length::Fill)
                    .into(),
                self.resume_footer(),
            ])
            .width(Length::Fixed(geometry.width))
            .height(Length::Fixed(geometry.height)),
        )
        .class(design::elevated());
        Some(dialog_ui::overlay_from_top(
            panel.into(),
            Some(Message::ResumeConversation(Action::Close)),
            geometry.top,
        ))
    }

    /// The title and how the search is going, the search, and where it
    /// looks, with why an agent listed nothing.
    fn resume_header(&self) -> Element<'_, Message> {
        let state = &self.resume_ui;
        // A device window lists the device's conversations, not this
        // computer's, and says whose they are.
        let place = crate::device::selected()
            .map(|device| format!(" on {}", device.name))
            .unwrap_or_default();
        let progress = match (state.indexing, self.resume_asking()) {
            (Some((_, 0)), _) => format!("Looking for chats{place}…"),
            (Some((read, total)), _) => format!("Reading {read} of {total} transcripts{place}…"),
            (None, Some(agents)) => format!("Asking {agents}{place}…"),
            (None, None) => {
                let found = match state.visible.len() {
                    1 => format!("1 chat{place}"),
                    count => format!("{count} chats{place}"),
                };
                // Said while it may change what the search finds.
                match state.listening.progress() {
                    Some(progress) if !state.query.trim().is_empty() => {
                        format!("{found}, {progress}")
                    }
                    _ => found,
                }
            }
        };
        let chosen = state.selected_row();
        let chosen_action = chosen.map(|row| self.resume_row_action(row));
        let search =
            crate::ui_controls::field::search("Search titles, messages, branches…", &state.query)
                .id(focus_id())
                .on_input(|query| Message::ResumeConversation(Action::Query(query)))
                .on_submit_maybe(
                    (!state.loading && chosen_action.is_some_and(RowAction::is_enabled))
                        .then_some(|_| Message::ResumeConversation(Action::Submit)),
                )
                // Focus stays in the field while the keys move the selection, so
                // the field names the chosen conversation to a screen reader.
                .combobox(listbox_id(), chosen.map(|row| row_id(row.card)));
        let mut header = widget::column::with_children(vec![
            widget::row::with_children(vec![
                design::title("Resume chat").width(Length::Fill).into(),
                design::caption(progress)
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .into(),
            ])
            .align_y(Alignment::Center)
            .spacing(space::S)
            // The title starts on the rows' icon column.
            .padding([0.0, design::list::INSET])
            .into(),
            search.into(),
        ])
        .spacing(space::S);
        if let Some(scope) = &state.scope {
            header = header.push(resume_reaches(scope, state.holds_unsent(), &state.counts));
        }
        for unlisted in self.resume_unlisted() {
            // Text, so on the title's column; the field and the reach
            // control keep the edge they share with the rows' highlights.
            header = header.push(
                widget::container(
                    design::caption(unlisted)
                        .class(cosmic::theme::Text::Custom(design::warning_text)),
                )
                .padding([0.0, design::list::INSET]),
            );
        }
        if let Some(transcript) = &state.withdrawn {
            // Selectable, so the path can be copied to put the file back.
            header = header.push(
                widget::container(
                    widget::selectable_text(format!(
                        "Restore {}, then open Resume again to continue it.",
                        transcript.display()
                    ))
                    .focus_stop(true)
                    .size(design::TEXT_CAPTION)
                    .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                    .width(Length::Fill)
                    .class(cosmic::theme::Text::Custom(design::warning_text)),
                )
                .padding([0.0, design::list::INSET]),
            );
        }
        widget::column::with_children(vec![
            widget::container(header)
                .padding([
                    space::M,
                    design::list::GUTTER,
                    space::S,
                    design::list::GUTTER,
                ])
                .width(Length::Fill)
                .into(),
            workspace_switcher::rule(Length::Fill, Length::Fixed(design::BORDER_WIDTH)),
        ])
        .into()
    }

    /// The matches and, when there is room, the chosen one's preview beside
    /// them; or, with no matches, why, across the whole panel.
    fn resume_body(&self, geometry: Geometry) -> Element<'_, Message> {
        let state = &self.resume_ui;
        if state.visible.is_empty() {
            return self.resume_empty();
        }
        let now = chat::now_ms().map_or(0, |now| now as i64);
        let list = widget::container(self.resume_list(now))
            .width(if geometry.detail {
                Length::Fixed(geometry.list)
            } else {
                Length::Fill
            })
            .height(Length::Fill);
        let chosen = state.selected_row();
        if geometry.detail {
            let preview: Element<'_, Message> = match chosen {
                Some(row) => self.resume_preview(row, now),
                None => iced::widget::Space::new().into(),
            };
            return widget::row::with_children(vec![
                list.into(),
                workspace_switcher::rule(Length::Fixed(design::BORDER_WIDTH), Length::Fill),
                preview,
            ])
            .height(Length::Fill)
            .into();
        }
        // Without room beside the list, what the preview would say about
        // the chosen conversation shows under it, a line for each part.
        let details: Element<'_, Message> = match chosen {
            Some(row) => self.resume_details(row, now),
            None => iced::widget::Space::new().into(),
        };
        widget::column::with_children(vec![
            list.into(),
            workspace_switcher::rule(Length::Fill, Length::Fixed(design::BORDER_WIDTH)),
            widget::container(details)
                // From the rows' icon column, as the title above is.
                .padding([
                    space::XXS,
                    design::list::icon_x(),
                    space::S,
                    design::list::icon_x(),
                ])
                .width(Length::Fill)
                .height(Length::Fixed(DETAILS_HEIGHT - design::BORDER_WIDTH))
                .into(),
        ])
        .height(Length::Fill)
        .into()
    }

    /// The rows in and near view, each one line for what the conversation
    /// is and one for where it ran.
    fn resume_list(&self, now: i64) -> Element<'_, Message> {
        let state = &self.resume_ui;
        let search = Search::of(state);
        let selected = state.selected_index();
        let rows = ROWS.options(
            state.results.offset(),
            state.results.view_or(FIRST_VIEW),
            state.visible.len(),
            |index| {
                let row = &state.rows[state.visible[index]];
                self.resume_row(index, row, selected == Some(index), now, search.as_ref())
            },
        );
        let rows = crate::ui_controls::listbox::listbox(rows, listbox_id(), "Conversations");
        // Scrolling is told only when it would build other rows, not on
        // every frame it moves.
        ROWS.report_scroll(
            crate::interaction::overflow_fade_y(
                widget::scrollable(rows)
                    .id(results_id())
                    .direction(iced::widget::scrollable::Direction::Vertical(
                        design::scrollbar(),
                    ))
                    .class(cosmic::style::iced::Scrollable::Minimal)
                    .width(Length::Fill)
                    .height(Length::Fill),
                workspace_switcher::panel_color,
            ),
            &state.results,
            state.visible.len(),
            |offset, viewport| Message::ResumeConversation(Action::Scrolled { offset, viewport }),
        )
    }

    fn resume_row<'a>(
        &'a self,
        index: usize,
        row: &'a Row,
        selected: bool,
        now: i64,
        search: Option<&Search<'_>>,
    ) -> Element<'a, Message> {
        let content = self.resume_row_content(row, now, search, selected);
        let row_action = self.resume_row_action(row);
        let button = widget::button::custom(content)
            .id(row_id(row.card))
            .name(row_action.accessible_name(row))
            .selected(selected)
            .class(sidebar::navigation_row_style(selected))
            .padding(0)
            .width(Length::Fill)
            .on_press_maybe(
                self.resume_row_admitted(row)
                    .then_some(Message::ResumeConversation(Action::Resume(row.card))),
            );
        // Pointing at a row selects it, so the preview always describes
        // the highlighted row. A row does not hear the pointer leave the
        // list, so a pointer-only preview could outlive the pointer.
        // Only the rows in and near view are built, so each says where it
        // is among all the matches.
        let row_view: Element<'a, Message> = if selected && self.offers_discard(row) {
            // Where the row says when, which the preview says as well.
            let discard = crate::ui_controls::icon_button(
                crate::ui_controls::Icon::Delete,
                "Discard unsent message",
            )
            .on_press(Message::ResumeConversation(Action::Discard(row.card)));
            iced::widget::stack![
                button,
                widget::container(discard)
                    .padding([0.0, design::list::INSET])
                    .align_x(Alignment::End)
                    .align_y(Alignment::Center)
                    .width(Length::Fill)
                    .height(ROWS.height / 2.0)
            ]
            .into()
        } else {
            button.into()
        };
        crate::ui_controls::listbox::option_of(
            iced::widget::mouse_area(row_view)
                .on_enter(Message::ResumeConversation(Action::Point(index, row.card))),
            selected,
            index,
            self.resume_ui.visible.len(),
        )
    }

    /// The newest `count` conversations, for the start page. Each opens as
    /// it does from the picker.
    pub(in crate::app) fn latest_conversations(&self, count: usize) -> Vec<Element<'_, Message>> {
        let state = &self.resume_ui;
        let now = chat::now_ms().map_or(0, |now| now as i64);
        state
            .visible
            .iter()
            .take(count)
            .filter_map(|&index| state.rows.get(index))
            .map(|row| {
                let row_action = self.resume_row_action(row);
                widget::button::custom(self.resume_row_content(row, now, None, false))
                    .id(widget::Id::new(format!("start.resume.{}", row.card)))
                    .name(row_action.accessible_name(row))
                    .class(sidebar::navigation_row_style(false))
                    .padding(0)
                    .width(Length::Fill)
                    .on_press_maybe(
                        (self.resume_row_admitted(row) && !state.loading)
                            .then_some(Message::ResumeConversation(Action::Resume(row.card))),
                    )
                    .into()
            })
            .collect()
    }

    /// What a row says of its conversation: its title, then where it ran, or
    /// what was said in it that `search` found it by. The `selected` one leaves
    /// room for the button that throws its unsent message away.
    fn resume_row_content<'a>(
        &'a self,
        row: &'a Row,
        now: i64,
        search: Option<&Search<'_>>,
        selected: bool,
    ) -> Element<'a, Message> {
        let mark = crate::ui_controls::icon_slot(crate::ui_controls::passive_icon(
            crate::ui_controls::provider_icon(row.provider),
            design::ROW_ICON_SIZE,
        ));
        let passage = search.and_then(|search| search.passage_with(row, Some(&self.account_ui)));
        let marks =
            |text: &str| search.map_or_else(Vec::new, |search| written_ranges(text, search.text));
        let accent = || cosmic::theme::Text::Custom(design::accent_text);
        let about = passage.unwrap_or_else(|| row.place.clone());
        let (title_marks, about_marks) = match search {
            // Its title or place has only the letters.
            Some(search) if search.fit(row) == Some(Fit::Loose) => {
                let title = highlighted_ranges(&row.title, search.text, 0);
                let place = if title.is_empty() {
                    highlighted_ranges(&about, search.text, 0)
                } else {
                    Vec::new()
                };
                (title, place)
            }
            _ => (marks(&row.title), marks(&about)),
        };
        // An agent need not say when a conversation was last active.
        let when: Option<Element<'a, Message>> = (row.updated_at_unix_ms > 0)
            .then(|| {
                let at =
                    crate::ui_controls::timestamp_ms(u64::try_from(row.updated_at_unix_ms).ok()?)?;
                let calendar = crate::ui_controls::Calendar::at_unix_ms(u64::try_from(now).ok()?);
                Some(crate::ui_controls::time_caption(&calendar, at))
            })
            .flatten()
            .map(|when| {
                if selected && self.offers_discard(row) {
                    // As wide, so the title keeps the room it had.
                    iced::widget::Space::new()
                        .width(design::PRIMARY_CONTROL_SIZE)
                        .into()
                } else {
                    when
                }
            });
        let state: Option<Element<'a, Message>> = self.row_state(row).map(|(label, tone)| {
            design::caption(label)
                .class(cosmic::theme::Text::Custom(tone))
                .into()
        });
        let line = |text: Element<'a, Message>, trailing: Option<Element<'a, Message>>| {
            let mut line = vec![text];
            line.extend(trailing);
            widget::row::with_children(line)
                .spacing(space::S)
                .align_y(Alignment::Center)
        };
        let text = widget::column::with_children(vec![
            line(
                crate::ui_controls::fade_text(row.title.as_str())
                    .width(Length::Fill)
                    .highlight(&title_marks, accent())
                    .into(),
                when,
            )
            .into(),
            line(
                FadeText::caption(about)
                    .width(Length::Fill)
                    .highlight(&about_marks, accent())
                    .into(),
                state,
            )
            .into(),
        ])
        .spacing(space::XXS)
        .width(Length::Fill);
        widget::container(
            widget::row::with_children(vec![mark, text.into()])
                .spacing(design::list::GAP)
                .align_y(Alignment::Center),
        )
        .padding([0.0, design::list::INSET])
        .height(ROWS.height)
        .width(Length::Fill)
        .align_y(Alignment::Center)
        .into()
    }

    /// What a row says of the conversation's state, in the tone it says it.
    pub(super) fn row_state(
        &self,
        row: &Row,
    ) -> Option<(
        &'static str,
        fn(&cosmic::Theme) -> iced::widget::text::Style,
    )> {
        // First, as it is what sets the chat apart from others open again; the
        // preview says where it is open.
        if let Some(unsent) = &row.unsent {
            Some((unsent.label(), design::accent_text))
        } else if row.elsewhere {
            Some(("Open elsewhere", design::warning_text))
        } else if row.open {
            Some(("Open", design::accent_text))
        } else if self.resume_ui.missing.contains(&row.directory) {
            Some(("Folder missing", design::warning_text))
        } else if row.held {
            Some(("In use", design::warning_text))
        } else {
            None
        }
    }

    /// That the chosen conversation is open already, or what may stop it
    /// from resuming as the reader expects.
    pub(super) fn resume_notice(
        &self,
        row: &Row,
        now: i64,
    ) -> Option<(String, fn(&cosmic::Theme) -> iced::widget::text::Style)> {
        if row.elsewhere {
            return Some((
                if row.copies_unsent_words() {
                    "Open in another window. Choose it to copy this message."
                } else if row.unsent.is_some() {
                    "Open in another window. Close it there to get these files here."
                } else {
                    "Open in another window. Continue it there."
                }
                .to_owned(),
                design::warning_text,
            ));
        }
        if row.open {
            return Some((
                if row.unsent.is_some() {
                    "Already open in this window. Brings this message to it."
                } else {
                    "Already open in this window."
                }
                .to_owned(),
                design::accent_text,
            ));
        }
        let missing = self.resume_ui.missing.contains(&row.directory);
        missing
            .then(|| self.unsent_while_agent_runs(row))
            .flatten()
            .map(str::to_owned)
            .or_else(|| resume_warning(row, now, missing, self.last_ran_here(row)))
            .map(|text| (text, design::warning_text as fn(&_) -> _))
    }

    /// The preview's account of the chosen conversation, a line each, for a
    /// panel too narrow to show it beside the list.
    fn resume_details<'a>(&'a self, row: &'a Row, now: i64) -> Element<'a, Message> {
        // First, as the end of a long line fades out.
        let ends = row.unsent.as_ref().and_then(|unsent| unsent.ends(now));
        let mut about: Vec<_> = ends
            .map(|day| format!("Kept until {day}"))
            .into_iter()
            .collect();
        about.extend(resume_identity_with(row, &self.account_ui));
        about.extend(resume_facts(row, now));
        let mut lines: Vec<Element<'a, Message>> = vec![
            FadeText::caption(about.join(" · "))
                .width(Length::Fill)
                .class(cosmic::theme::Text::Custom(design::muted_text))
                .into(),
        ];
        lines.extend(self.resume_notice(row, now).map(|(text, style)| {
            FadeText::caption(text)
                .width(Length::Fill)
                .class(cosmic::theme::Text::Custom(style))
                .into()
        }));
        // The unsent message takes the place of one line of the last exchange,
        // so there are as many as the panel keeps room for. A chat never
        // started has it as its title, just above.
        let unsent: Option<Element<'a, Message>> = row
            .unsent
            .as_ref()
            .and_then(unsent::Unsent::beginning)
            .filter(|beginning| *beginning != row.title)
            .map(|beginning| {
                FadeText::caption(format!("Wrote: {beginning}"))
                    .width(Length::Fill)
                    .into()
            });
        lines.extend(unsent.into_iter().chain(resume_exchange(row)).take(2));
        widget::column::with_children(lines)
            .spacing(space::XXS)
            .into()
    }

    /// Why nothing is listed. Nothing is said to be missing while chats are
    /// still being read.
    pub(super) fn resume_empty_reason(&self) -> String {
        let state = &self.resume_ui;
        let looking = state.indexing.is_some() || !state.asking.is_empty();
        let query = state.query.trim();
        if state.rows.is_empty() && looking {
            "Looking for chats…".to_owned()
        } else if state.rows.is_empty() && state.withdrawn.is_some() {
            "No other chats to resume.".to_owned()
        } else if state.rows.is_empty() && state.error.is_some() {
            // The footer says why; "none yet" would deny what it reports.
            "No chats could be listed.".to_owned()
        } else if state.rows.is_empty() {
            "No chats yet. Chats with your agents appear here once they have started.".to_owned()
        } else if !query.is_empty() && (looking || state.listening.pending()) {
            format!("No chats match “{query}” yet. Still looking…")
        } else if !query.is_empty() {
            format!("No chats match “{query}”.")
        } else if let Some(scope) = &state.scope {
            if scope.reach == Reach::Unsent {
                return "Nothing is unsent.".to_owned();
            }
            let here = scope.label(scope.reach);
            if looking {
                format!("Looking for chats in {here}…")
            } else {
                format!("No chats in {here} yet.")
            }
        } else {
            "No chats yet.".to_owned()
        }
    }

    /// Why nothing is listed, and where else to look.
    fn resume_empty(&self) -> Element<'_, Message> {
        let state = &self.resume_ui;
        // The nearest place, in the order Tab visits them, that has matches.
        let elsewhere = state.scope.as_ref().and_then(|scope| {
            let order: Vec<Reach> = scope.reaches(state.holds_unsent()).collect();
            let at = order.iter().position(|reach| *reach == scope.reach)?;
            (1..order.len()).find_map(|presses| {
                let reach = order[(at + presses) % order.len()];
                let count = state.counts[reach.index()];
                (count > 0).then(|| {
                    let place = match reach {
                        Reach::Everywhere => "other projects".to_owned(),
                        reach => scope.label(reach),
                    };
                    (place, count, presses)
                })
            })
        });
        let mut lines = vec![self.resume_empty_reason()];
        if let Some((place, count, presses)) = elsewhere {
            lines.push(format!(
                "{} in {place}. Press Tab{} to look there.",
                match count {
                    1 => "1 chat".to_owned(),
                    count => format!("{count} chats"),
                },
                match presses {
                    1 => "",
                    2 => " twice",
                    _ => " three times",
                }
            ));
        }
        let mut lines = lines.into_iter();
        let mut column = widget::column::with_children(vec![
            design::body(lines.next().unwrap_or_default()).into(),
        ]);
        for line in lines {
            column = column
                .push(design::caption(line).class(cosmic::theme::Text::Custom(design::muted_text)));
        }
        widget::container(column.spacing(space::XS).align_x(Alignment::Center))
            .padding(space::M)
            .center(Length::Fill)
            .into()
    }

    /// The chosen conversation: a heading saying what it is, who answered
    /// and where and when it ran, then how it went.
    fn resume_preview<'a>(&'a self, row: &'a Row, now: i64) -> Element<'a, Message> {
        widget::column::with_children(vec![
            self.resume_preview_heading(row, now),
            workspace_switcher::rule(Length::Fill, Length::Fixed(design::BORDER_WIDTH)),
            crate::interaction::overflow_fade_y(
                widget::scrollable(
                    widget::container(self.resume_said(row, now))
                        .padding(design::with_vertical_rail(Padding::new(space::M)))
                        .width(Length::Fill),
                )
                .direction(iced::widget::scrollable::Direction::Vertical(
                    design::scrollbar(),
                ))
                .class(cosmic::style::iced::Scrollable::Minimal)
                .height(Length::Fill),
                workspace_switcher::panel_color,
            ),
        ])
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
    }

    pub(super) fn resume_preview_heading<'a>(
        &'a self,
        row: &'a Row,
        now: i64,
    ) -> Element<'a, Message> {
        let muted = cosmic::theme::Text::Custom(design::muted_text);
        // A chat never started is listed by what the preview shows in full
        // just below.
        let named_by_message = row
            .unsent
            .as_ref()
            .and_then(unsent::Unsent::beginning)
            .is_some_and(|beginning| row.never_started() && beginning == row.title);
        let title = if named_by_message {
            crate::workspace_model::NEW_CHAT
        } else {
            row.title.as_str()
        };
        let mut lines: Vec<Element<'a, Message>> = vec![
            FadeText::heading(title).lines(2).into(),
            FadeText::caption(resume_identity_with(row, &self.account_ui).join(" · "))
                .width(Length::Fill)
                .into(),
            FadeText::caption(resume_facts(row, now).join(" · "))
                .width(Length::Fill)
                .into(),
            // The path, where two checkouts of a project are told apart, by
            // its end.
            FadeText::caption(display_path(&row.directory))
                .edge(FadeEdge::Start)
                .width(Length::Fill)
                .class(muted)
                .into(),
        ];
        lines.extend(self.resume_notice(row, now).map(|(text, style)| {
            design::caption(text)
                .class(cosmic::theme::Text::Custom(style))
                .into()
        }));
        widget::container(
            widget::row::with_children(vec![
                widget::container(crate::ui_controls::passive_icon(
                    crate::ui_controls::provider_icon(row.provider),
                    design::ROW_ICON_SIZE,
                ))
                .padding([space::XXS, 0.0])
                .into(),
                widget::column::with_children(lines)
                    .spacing(space::XXS)
                    .width(Length::Fill)
                    .into(),
            ])
            .spacing(space::S),
        )
        .padding([space::S, space::M])
        .width(Length::Fill)
        .into()
    }

    /// What the chosen chat had not sent, then how its conversation went.
    fn resume_said<'a>(&'a self, row: &'a Row, now: i64) -> Element<'a, Message> {
        let Some(unsent) = &row.unsent else {
            return self.resume_conversation(row);
        };
        let ends = unsent.ends(now).map(|day| format!("Kept until {day}"));
        // The row says that it was not sent. This tells it from the
        // conversation below it.
        let wrote = (!row.never_started()).then(|| "You wrote".to_owned());
        let about: Vec<_> = wrote.into_iter().chain(ends).collect();
        let mut parts: Vec<Element<'a, Message>> = Vec::new();
        if !about.is_empty() {
            parts.push(
                design::caption(about.join(" · "))
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .into(),
            );
        }
        parts.push(unsent_text(unsent));
        if !row.never_started() {
            parts.push(self.resume_conversation(row));
        }
        widget::column::with_children(parts)
            .spacing(space::M)
            .width(Length::Fill)
            .into()
    }

    /// How the conversation went, as its pane shows it: the reader's first
    /// message, how many came between, and the last exchange, its reply set
    /// as Markdown.
    pub(super) fn resume_conversation<'a>(&'a self, row: &'a Row) -> Element<'a, Message> {
        let state = &self.resume_ui;
        let notice = |text: String| -> Element<'a, Message> {
            widget::container(
                design::caption(text).class(cosmic::theme::Text::Custom(design::muted_text)),
            )
            .padding(space::M)
            .center_x(Length::Fill)
            .into()
        };
        let Some(summary) = row.summary.as_deref() else {
            return notice(if row.provider.speaks_acp() {
                format!(
                    "{} keeps this chat's messages. Resuming loads them.",
                    row.provider.label()
                )
            } else if state.indexing.is_some() {
                "Reading its transcript…".to_owned()
            } else {
                "Its transcript was not found, so only its saved details are shown.".to_owned()
            });
        };
        let first = summary.first_prompt.as_deref();
        let last = summary.last_prompt.as_deref();
        let mut shown = 0;
        let mut parts: Vec<Element<'a, Message>> = Vec::new();
        if let Some(first) = first.filter(|first| Some(*first) != last) {
            parts.push(prompt_bubble(first));
            shown += 1;
        }
        let reply = summary.last_reply.as_deref();
        shown += usize::from(last.is_some()) + usize::from(reply.is_some());
        // What the search found it by, unless the messages around it show that.
        let passage = Search::of(state).and_then(|search| {
            let prompts = [first, last].map(|prompt| in_view(prompt.unwrap_or_default()));
            let beside: [&str; 3] = [&prompts[0], &prompts[1], reply.unwrap_or_default()];
            search.said_beside(row, summary, &beside)
        });
        // It can be from one of those, further on than its bubble shows.
        let apart = passage.as_ref().is_some_and(|(_, passage)| {
            let passage = passage.trim_matches('…');
            ![first, last].into_iter().flatten().any(|prompt| {
                let words: Vec<_> = prompt.split_whitespace().collect();
                words.join(" ").contains(passage)
            })
        });
        shown += usize::from(apart);
        let between = (summary.messages() as usize).saturating_sub(shown);
        if let Some((by_reader, passage)) = passage {
            // Right under the first message it would read as its answer.
            if !parts.is_empty() {
                parts.push(aside(FURTHER_ON));
            }
            let passage = marked(&passage, &state.query);
            parts.push(if by_reader {
                bubble(passage)
            } else {
                widget::container(passage).width(Length::Fill).into()
            });
        }
        if between > 0 && !parts.is_empty() {
            parts.push(aside(match between {
                1 => "1 more message".to_owned(),
                count => format!("{count} more messages"),
            }));
        }
        if let Some(last) = last {
            parts.push(prompt_bubble(last));
        }
        if let Some(reply) = reply {
            let theme = cosmic::theme::active();
            let settings = design::markdown_settings(&theme, design::TEXT_BODY);
            parts.push(
                match state
                    .preview
                    .as_ref()
                    .filter(|preview| preview.card == row.card)
                {
                    // A picture of the reply, as the switcher's preview is:
                    // a press on it is the row's, so its links open nothing.
                    Some(preview) => crate::interaction::inert(
                        crate::code_fence::view(&preview.reply, settings, &preview.fences)
                            .map(|_| Message::ResumeConversation(Action::Submit)),
                    ),
                    // Until the update that chose it parses the reply.
                    None => {
                        let (text, limit) = scan::shown_excerpt(reply);
                        crate::ui_controls::fade_text(text)
                            .lines(8)
                            .limit(limit)
                            .into()
                    }
                },
            );
        }
        if parts.is_empty() {
            return notice("Nothing was said in it yet.".to_owned());
        }
        widget::column::with_children(parts)
            .spacing(space::M)
            .width(Length::Fill)
            .into()
    }

    /// What acting on `row` does right now, driving the primary footer button,
    /// the Enter key hint, and the row's accessible name from one rule.
    pub(super) fn resume_row_action(&self, row: &Row) -> RowAction {
        if !self.resume_row_admitted(row) {
            return RowAction::Blocked;
        }
        if row.elsewhere {
            return if row.copies_unsent_words() {
                RowAction::CopyMessage
            } else {
                RowAction::Blocked
            };
        }
        if row.open {
            return if row.unsent.is_some() {
                RowAction::OpenWithMessage
            } else {
                RowAction::Switch
            };
        }
        if self.resume_ui.missing.contains(&row.directory) {
            let reads_history = self
                .resume_row_entry(row)
                .is_some_and(|entry| entry.session.launch.reads_history_once_gone());
            if self.unsent_while_agent_runs(row).is_some() {
                return if reads_history {
                    RowAction::OpenReadOnly
                } else {
                    RowAction::Blocked
                };
            }
            if row.unsent.is_some() {
                return RowAction::OpenInNewChat;
            }
            return if reads_history {
                RowAction::OpenReadOnly
            } else {
                RowAction::Blocked
            };
        }
        RowAction::Resume
    }

    fn resume_row_blocked_reason(&self, row: &Row) -> &'static str {
        if !self.resume_row_admitted(row) {
            return "This workspace is read-only right now.";
        }
        if row.elsewhere {
            return "This chat is already open in another window.";
        }
        if let Some(reason) = self.unsent_while_agent_runs(row) {
            return reason;
        }
        if self.resume_ui.missing.contains(&row.directory) {
            return "Its folder no longer exists.";
        }
        "This chat cannot be resumed here."
    }

    pub(super) fn resume_footer(&self) -> Element<'_, Message> {
        let state = &self.resume_ui;
        let chosen = state.selected_row();
        let chosen_action = chosen.map(|row| self.resume_row_action(row));
        let status: Element<'_, Message> = if let Some(reason) = self.workspace_write_hold_reason()
        {
            design::caption(reason).into()
        } else if let Some(error) = &state.error {
            design::caption(error.as_str())
                .class(cosmic::theme::Text::Custom(design::destructive_text))
                .into()
        } else if state.loading {
            design::caption("Opening the chat…").into()
        } else {
            // Only the keys that do something now: nothing listed is
            // nothing to choose or resume, blocked rows don't claim Enter
            // works, and without places to look Tab has nowhere to go.
            let listed = !state.visible.is_empty();
            let enter_hint = chosen_action.and_then(RowAction::enter_hint);
            let hints: [(&[&str], &str, bool); 5] = [
                (&["Up", "Down"], "choose", listed),
                (&["Enter"], enter_hint.unwrap_or(""), enter_hint.is_some()),
                (&["Delete"], "discard message", self.delete_discards()),
                (&["Tab"], "where to look", state.scope.is_some()),
                (&["Escape"], "close", true),
            ];
            crate::interaction::key_hints(
                hints
                    .into_iter()
                    .filter(|(_, _, offered)| *offered)
                    .map(|(keys, what, _)| (keys, what)),
            )
        };
        // Whatever else there is to say: closing makes it final.
        let status = if state.discarded.is_empty() {
            status
        } else {
            widget::row::with_children(vec![
                design::caption("Discarded.").into(),
                crate::interaction::tooltip_above(
                    crate::ui_controls::button::secondary("Undo")
                        .compact()
                        .name("Undo discard")
                        .on_press(Message::ResumeConversation(Action::UndoDiscard)),
                    crate::interaction::RichTip::new("Undo")
                        .shortcut(format!("{}+Z", settings::ModifierNames::CURRENT.primary)),
                ),
                status,
            ])
            .spacing(space::S)
            .align_y(Alignment::Center)
            .into()
        };
        let primary_label = chosen_action.map_or("Resume", RowAction::button_label);
        let primary_enabled = !state.loading && chosen_action.is_some_and(RowAction::is_enabled);
        let mut primary = crate::ui_controls::button::primary(primary_label)
            .id(widget::Id::new("conversation-resume.submit"))
            .on_press_maybe(primary_enabled.then_some(Message::ResumeConversation(Action::Submit)));
        if !state.loading && chosen_action == Some(RowAction::Blocked) {
            primary = primary.disabled_reason(
                chosen.map_or("This chat cannot be resumed here.", |row| {
                    self.resume_row_blocked_reason(row)
                }),
            );
        }
        let trailing: Element<'_, Message> = widget::row::with_children(vec![
            crate::ui_controls::button::secondary("Cancel")
                .id(widget::Id::new("conversation-resume.cancel"))
                .on_press(Message::ResumeConversation(Action::Close))
                .into(),
            primary.into(),
        ])
        .spacing(space::S)
        .align_y(Alignment::Center)
        .into();
        workspace_switcher::panel_footer(status, Some(trailing))
    }
}

/// What pressing Enter or the primary button does for a chosen resume row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RowAction {
    Resume,
    Switch,
    OpenWithMessage,
    CopyMessage,
    OpenReadOnly,
    OpenInNewChat,
    Blocked,
}

impl RowAction {
    fn is_enabled(self) -> bool {
        self != Self::Blocked
    }

    fn button_label(self) -> &'static str {
        match self {
            Self::Resume | Self::Blocked => "Resume",
            Self::Switch => "Switch to chat",
            Self::OpenWithMessage => "Open chat",
            Self::CopyMessage => "Copy message",
            Self::OpenReadOnly => "Open read-only",
            Self::OpenInNewChat => "Open in new chat",
        }
    }

    fn enter_hint(self) -> Option<&'static str> {
        Some(match self {
            Self::Resume => "resume",
            Self::Switch => "switch",
            Self::OpenWithMessage => "open",
            Self::CopyMessage => "copy",
            Self::OpenReadOnly => "open read-only",
            Self::OpenInNewChat => "open in new chat",
            Self::Blocked => return None,
        })
    }

    fn accessible_name(self, row: &Row) -> String {
        match self {
            Self::CopyMessage => format!("Copy the unsent message of {}", row.title),
            Self::Switch => format!("Switch to {}", row.title),
            Self::OpenWithMessage => format!("Open {} with unsent message", row.title),
            Self::OpenReadOnly => format!("Open {} read-only", row.title),
            Self::OpenInNewChat => format!("Open unsent message of {} in new chat", row.title),
            Self::Resume => format!("Resume {}", row.title),
            Self::Blocked => format!("{}, unavailable here", row.title),
        }
    }
}

/// An excerpt as the preview shows it: one cut short trims back to a word
/// boundary, balances any open code fence or inline code span, and ends on an
/// ellipsis, which rendered Markdown cannot fade into.
fn shown(excerpt: &str) -> String {
    let (text, limit) = scan::shown_excerpt(excerpt);
    let Some((raw_end, _)) = text.char_indices().nth(limit) else {
        return text.to_owned();
    };
    let mut prefix = &text[..raw_end];
    if text[raw_end..]
        .chars()
        .next()
        .is_some_and(|ch| !ch.is_whitespace())
        && let Some(boundary) = prefix.rfind(char::is_whitespace)
        && boundary > 0
    {
        prefix = &prefix[..boundary];
    }
    let kept = prefix.trim_end();

    let mut open_fence: Option<(char, usize)> = None;
    let mut inline_ticks: usize = 0;
    let mut fence_lines_after_open: usize = 0;
    let mut last_fence_line_start: usize = 0;
    let mut offset: usize = 0;
    for line in kept.split('\n') {
        let trimmed_line = line.trim_start();
        if let Some((fence, count)) = open_fence {
            let leading = trimmed_line.chars().take_while(|&ch| ch == fence).count();
            if leading >= count && trimmed_line[leading * fence.len_utf8()..].trim().is_empty() {
                open_fence = None;
                fence_lines_after_open = 0;
            } else {
                fence_lines_after_open += 1;
            }
        } else if trimmed_line.is_empty() {
            inline_ticks = 0;
        } else if (trimmed_line.starts_with("```") || trimmed_line.starts_with("~~~")) && {
            let fence = trimmed_line.chars().next().unwrap();
            let count = trimmed_line.chars().take_while(|&ch| ch == fence).count();
            fence != '`' || !trimmed_line[count..].contains('`')
        } {
            let fence = trimmed_line.chars().next().unwrap();
            let count = trimmed_line.chars().take_while(|&ch| ch == fence).count();
            open_fence = Some((fence, count));
            inline_ticks = 0;
            fence_lines_after_open = 0;
            last_fence_line_start = offset;
        } else {
            let mut chars = line.chars().peekable();
            while let Some(ch) = chars.next() {
                if ch == '`' {
                    let mut count = 1;
                    while chars.peek() == Some(&'`') {
                        chars.next();
                        count += 1;
                    }
                    if inline_ticks == 0 {
                        inline_ticks = count;
                    } else if inline_ticks == count {
                        inline_ticks = 0;
                    }
                }
            }
        }
        offset += line.len() + 1;
    }

    if let Some((fence, count)) = open_fence {
        if fence_lines_after_open == 0 {
            let before = kept[..last_fence_line_start].trim_end();
            if !before.is_empty() {
                return format!("{before}…");
            }
        }
        let close: String = std::iter::repeat_n(fence, count).collect();
        return format!("{kept}\n{close}\n…");
    }
    if inline_ticks > 0 {
        let without_ticks = kept.trim_end_matches('`');
        if kept.len() - without_ticks.len() >= inline_ticks {
            let before = without_ticks.trim_end();
            if !before.is_empty() {
                return format!("{before}…");
            }
        }
        let close = "`".repeat(inline_ticks);
        return format!("{kept}{close}…");
    }
    let stripped = kept
        .trim_end_matches(['(', '[', '{', '"', '\'', ',', ';', ':', '.'])
        .trim_end();
    let prose = if stripped.is_empty() { kept } else { stripped };
    format!("{prose}…")
}

/// What the picker is searched for.
pub(super) struct Search<'a> {
    query: Query,
    text: &'a str,
    heard: &'a heard::Listening,
}

impl<'a> Search<'a> {
    pub(super) fn of(state: &'a State) -> Option<Self> {
        let text = state.query.trim();
        (!text.is_empty()).then(|| Self {
            query: Query::new(text),
            text,
            heard: &state.listening,
        })
    }

    fn fit(&self, row: &Row) -> Option<Fit> {
        self.query
            .fit_told(&row.keys, self.heard.told(row, &self.query))
    }

    /// What was said in `row` that it was found by and the messages `beside`
    /// it in the preview don't show, and whether the reader said it.
    pub(super) fn said_beside(
        &self,
        row: &Row,
        summary: &scan::Summary,
        beside: &[&str],
    ) -> Option<(bool, String)> {
        let heard = self.heard.passages(row);
        let (by_reader, said): (Vec<_>, Vec<_>) = summary
            .asked
            .lines()
            .map(|asked| (true, asked))
            .chain(
                heard
                    .iter()
                    .map(|heard| (heard.by_reader, heard.text.as_str())),
            )
            .unzip();
        let (index, passage) = self.query.passage_of(&row.keys, &said, beside, LEAD)?;
        Some((by_reader[index], passage))
    }

    /// What to look for in `row` to come to what was said in it that it was
    /// found by: the query where one message has all of it, else the words of
    /// it that the message with the most of them has. Nothing where it was
    /// found by what it had not sent, which its composer has.
    pub(super) fn words_said(&self, row: &Row) -> Option<String> {
        let (mut said, unsent) = self.messages(row);
        let (index, _) = self.query.passage_of(&row.keys, &said, &[], ROW_LEAD)?;
        if unsent.contains(&index) {
            return None;
        }
        let found = said[index];
        said.drain(unsent);
        let words: Vec<_> = self.text.split_whitespace().collect();
        let has = |message: &str| {
            let message = message.to_lowercase();
            let words = words.iter().copied();
            words
                .filter(|word| message.contains(&word.to_lowercase()))
                .collect::<Vec<_>>()
        };
        // Of a long message only the lines around its words are told, so
        // whether it has them all is told beside them.
        let looked_for = if self.heard.told(row, &self.query).together
            || said.iter().any(|message| has(message).len() == words.len())
        {
            words.clone()
        } else {
            has(found)
        };
        (!looked_for.is_empty()).then(|| looked_for.join(" "))
    }

    /// The messages known of `row`, and which of them it had not sent.
    fn messages<'r>(&self, row: &'r Row) -> (Vec<&'r str>, std::ops::Range<usize>)
    where
        'a: 'r,
    {
        let summary = row.summary.as_deref();
        let mut messages: Vec<_> = summary.into_iter().flat_map(said).collect();
        let sent = messages.len();
        let unsent = row.unsent.iter().flat_map(|unsent| &unsent.words);
        messages.extend(unsent.map(String::as_str));
        let unsent = sent..messages.len();
        // Last, so of lines that say as much a row keeps the one it had once
        // the daemon answers.
        let heard = self.heard.passages(row).iter();
        messages.extend(heard.map(|passage| passage.text.as_str()));
        (messages, unsent)
    }

    /// What was said in `row`, or else which of its facts, the search found
    /// it by, when its title and place don't say why it is listed.
    #[cfg(test)]
    pub(super) fn passage(&self, row: &Row) -> Option<String> {
        self.passage_with(row, None)
    }

    pub(super) fn passage_with(
        &self,
        row: &Row,
        accounts: Option<&account_ui::State>,
    ) -> Option<String> {
        let passage = |texts: &[&str]| self.query.passage(&row.keys, texts, &[], ROW_LEAD);
        let summary = row.summary.as_deref();
        let (messages, _) = self.messages(row);
        passage(&messages).or_else(|| {
            let human_identity = accounts
                .map(|accounts| resume_identity_with(row, accounts).join(" · "))
                .unwrap_or_default();
            let raw_identity = resume_identity(row).join(" · ");
            let branch = summary
                .and_then(|summary| summary.branch.as_deref())
                .unwrap_or_default();
            let directory = row.directory.to_string_lossy();
            let mut facts: Vec<&str> = Vec::with_capacity(4);
            if !human_identity.is_empty() {
                facts.push(&human_identity);
            }
            if raw_identity != human_identity {
                facts.push(&raw_identity);
            }
            facts.push(branch);
            facts.push(&directory);
            passage(&facts)
        })
    }
}

/// The start of a `prompt` that its bubble shows however narrow it is.
fn in_view(prompt: &str) -> String {
    let lines: Vec<_> = prompt.lines().take(PROMPT_LINES).collect();
    lines.join("\n").chars().take(PROMPT_IN_VIEW).collect()
}

/// A short `passage` of a message, all of it, with the words of `query` set as
/// a row sets them.
fn marked<'a>(passage: &str, query: &str) -> Element<'a, Message> {
    type Span = iced::advanced::text::Span<'static, (), iced::Font>;
    let accent = design::accent_color(&cosmic::theme::active());
    let bold = iced::Font {
        weight: iced::font::Weight::Bold,
        ..cosmic::font::default()
    };
    let mut spans: Vec<Span> = Vec::new();
    let mut end = 0;
    for range in written_ranges(passage, query.trim()) {
        spans.push(Span::new(passage[end..range.start].to_owned()));
        end = range.end;
        let word = Span::new(passage[range].to_owned());
        spans.push(word.font(bold).color(accent));
    }
    spans.push(Span::new(passage[end..].to_owned()));
    iced::widget::rich_text(spans)
        .size(design::TEXT_BODY)
        .font(cosmic::font::default())
        .line_height(iced::widget::text::LineHeight::Absolute(
            design::LINE_BODY.into(),
        ))
        .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
        .into()
}

/// What the preview says of the conversation between its messages.
fn aside<'a>(text: impl Into<std::borrow::Cow<'a, str>> + 'a) -> Element<'a, Message> {
    widget::container(design::caption(text))
        .center_x(Length::Fill)
        .into()
}

/// One of the reader's messages, in the chat pane's bubble on its right.
fn prompt_bubble(text: &str) -> Element<'_, Message> {
    let (text, limit) = scan::shown_excerpt(text);
    bubble(
        crate::ui_controls::fade_text(text)
            .lines(PROMPT_LINES)
            .limit(limit),
    )
}

fn bubble<'a>(text: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    widget::container(
        widget::container(text)
            .class(design::surface(
                Some(design::accent_wash),
                [design::RADIUS_M; 4],
                false,
            ))
            .padding([space::S, space::M])
            .max_width(design::READABLE_MEASURE * 0.75),
    )
    .align_x(Alignment::End)
    .width(Length::Fill)
    .into()
}

/// What a chat had not sent: its messages, then the names of its files.
fn unsent_text(unsent: &unsent::Unsent) -> Element<'_, Message> {
    let mut parts: Vec<Element<'_, Message>> = unsent
        .messages
        .iter()
        .map(|text| {
            crate::ui_controls::fade_text(text.as_str())
                .lines(UNSENT_LINES)
                .width(Length::Fill)
                .into()
        })
        .collect();
    if !unsent.files.is_empty() {
        parts.push(
            FadeText::caption(unsent.files.join(", "))
                .lines(2)
                .width(Length::Fill)
                .into(),
        );
    }
    widget::column::with_children(parts)
        .spacing(space::S)
        .width(Length::Fill)
        .into()
}

/// What may stop a conversation that is not open here from resuming as
/// the reader expects: its folder is gone, or it may be running elsewhere.
pub(super) fn resume_warning(row: &Row, now: i64, missing: bool, ran_here: bool) -> Option<String> {
    if missing {
        return Some(if row.unsent.is_some() {
            "Its folder no longer exists, so its unsent message opens in a new chat.".to_owned()
        } else if row.provider == Provider::Claude {
            "Its folder no longer exists, so it opens read-only. Restore the folder to continue it."
                .to_owned()
        } else {
            "Its folder no longer exists. Restore the folder to resume it.".to_owned()
        });
    }
    if row.provider.speaks_acp() {
        // Its agent's lock says whether it runs elsewhere, so recent
        // activity alone does not.
        return row.held.then(|| {
            format!(
                "{} is using this chat now, perhaps in another terminal. Resuming it may not work until that ends.",
                row.provider.label()
            )
        });
    }
    // Only its transcript says that it ran: a row's own time is also when
    // this window saved it.
    let written = row.written_at_unix_ms.filter(|_| !ran_here)?;
    (now - written < RECENT_MS).then(|| {
        "Active moments ago. It may still be running in another window or terminal.".to_owned()
    })
}

/// Who answered a conversation: the agent, its model and the account.
fn resume_identity(row: &Row) -> Vec<String> {
    let mut identity = vec![row.provider.label().to_owned()];
    identity.extend(row.model().map(str::to_owned));
    if !row.account.is_empty() {
        identity.push(row.account.clone());
    }
    identity
}

/// [`resume_identity`] with the provider's model ID turned into the human name
/// the model picker gives it, where known.
fn resume_identity_with(row: &Row, accounts: &crate::app::account_ui::State) -> Vec<String> {
    let mut identity = vec![row.provider.label().to_owned()];
    identity.extend(
        row.model()
            .map(|model| accounts.model_label(row.provider, model).into_owned()),
    );
    if !row.account.is_empty() {
        identity.push(row.account.clone());
    }
    identity
}

/// Where a conversation ran, how long it is and when it was last active.
fn resume_facts(row: &Row, now: i64) -> Vec<String> {
    let mut facts = vec![row.place.clone()];
    if let Some(summary) = &row.summary {
        facts.push(messages(summary.messages()));
    }
    facts.extend(row.bytes.map(chat::approximate_size));
    if row.updated_at_unix_ms > 0 {
        let went_on = row.written_at_unix_ms == Some(row.updated_at_unix_ms);
        let what = if row.unsent.is_some() && !row.open && !went_on {
            "closed"
        } else {
            "active"
        };
        facts.extend(
            age(now, row.updated_at_unix_ms).map(|when| format!("{what} {}", when.in_sentence())),
        );
    }
    facts
}

/// The last exchange, in a line each, for a picker too narrow for a preview.
fn resume_exchange(row: &Row) -> impl Iterator<Item = Element<'_, Message>> {
    let summary = row.summary.as_deref();
    let line = |label: &str, text: &str| -> Element<'static, Message> {
        FadeText::caption(format!("{label}: {text}"))
            .width(Length::Fill)
            .into()
    };
    [
        summary
            .and_then(|summary| summary.last_prompt.as_deref())
            .map(|text| line("Asked", text)),
        summary
            .and_then(|summary| summary.last_reply.as_deref())
            .map(|text| line("Replied", text)),
    ]
    .into_iter()
    .flatten()
}

/// Where the picker looks, with how many conversations each place holds.
pub(super) fn resume_reaches<'a>(
    scope: &Scope,
    unsent: bool,
    counts: &[usize; Reach::ALL.len()],
) -> Element<'a, Message> {
    crate::ui_controls::segmented_controls(
        scope
            .reaches(unsent)
            .map(|reach| {
                let selected = reach == scope.reach;
                let count = counts[reach.index()].to_string();
                // As a scan finds conversations, the counts climb; each
                // segment keeps room for three digits, so the others don't
                // shuffle along the bar while it does.
                let room = "0".repeat(count.len().max(3));
                let counted = |count: String| -> Element<'a, Message> {
                    let label = if selected {
                        FadeText::heading(scope.label(reach))
                    } else {
                        crate::ui_controls::fade_text(scope.label(reach))
                    };
                    widget::row::with_children(vec![
                        // A long branch leaves the other reaches their room.
                        widget::container(label).max_width(REACH_LABEL).into(),
                        crate::ui_controls::filter_count_badge(count, selected),
                    ])
                    .spacing(space::XS + space::XXS)
                    .align_y(Alignment::Center)
                    .into()
                };
                // The sidebar's icons: its worktree glyph for a worktree, a
                // folder for a project.
                let icon = match reach {
                    Reach::Worktree => Some(crate::ui_controls::Icon::Worktree),
                    Reach::Project => Some(crate::ui_controls::Icon::Folder),
                    Reach::Everywhere | Reach::Unsent => None,
                };
                let mut contents: Vec<Element<'_, Message>> = Vec::new();
                if let Some(icon) = icon {
                    contents.push(crate::ui_controls::passive_icon(
                        icon,
                        design::COMPACT_ICON_SIZE + 2,
                    ));
                }
                contents.push(crate::ui_controls::reserved(
                    counted(count),
                    [counted(room)],
                    iced::alignment::Horizontal::Left,
                ));
                widget::button::custom(
                    widget::row::with_children(contents)
                        .spacing(space::XS)
                        .align_y(Alignment::Center),
                )
                .name(match reach {
                    Reach::Unsent => "Show chats with something unsent".to_owned(),
                    reach => format!("Show chats from {}", scope.label(reach)),
                })
                .selected(selected)
                .padding([space::XXS + 1.0, space::S + space::XXS])
                .class(crate::ui_controls::segment_button_style(selected))
                .on_press(Message::ResumeConversation(Action::Reach(reach)))
                .into()
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_panel_is_as_tall_as_what_it_lists_and_keeps_its_top_edge() {
        let window = iced::Size::new(1_600.0, 1_000.0);
        let few = Geometry::new(window, 2, HEADER_HEIGHT);
        let many = Geometry::new(window, 600, HEADER_HEIGHT);
        assert!(few.detail && many.detail);
        assert_eq!(many.height, PANEL_MAX_HEIGHT);
        // A couple of matches keep only the room the preview needs.
        assert_eq!(
            few.height,
            HEADER_HEIGHT + DETAIL_MIN_HEIGHT + workspace_switcher::FOOTER_HEIGHT
        );
        assert!(few.height < many.height);
        // Both hang from the same top edge, so the search never moves.
        assert_eq!(few.top, many.top);
        assert_eq!(many.top, (1_000.0 - PANEL_MAX_HEIGHT) / 2.0);
        // Nothing listed: a short panel saying why.
        let none = Geometry::new(window, 0, HEADER_HEIGHT);
        assert!(none.height < few.height);
        assert_eq!(none.top, many.top);
        // An agent's notice takes its own line from the list.
        assert_eq!(
            Geometry::new(window, 2, HEADER_HEIGHT + NOTICE_HEIGHT).height,
            few.height + NOTICE_HEIGHT
        );
    }

    #[test]
    fn a_narrow_or_short_window_keeps_the_panel_inside_it() {
        let narrow = Geometry::new(iced::Size::new(640.0, 900.0), 3, HEADER_HEIGHT);
        assert!(!narrow.detail);
        assert_eq!(narrow.width, 640.0 - 2.0 * space::XL);
        assert_eq!(
            narrow.height,
            HEADER_HEIGHT + ROWS.content(3) + DETAILS_HEIGHT + workspace_switcher::FOOTER_HEIGHT
        );
        for (width, height) in [(1_100.0, 600.0), (880.0, 480.0), (400.0, 300.0)] {
            let geometry = Geometry::new(
                iced::Size::new(width, height),
                600,
                HEADER_HEIGHT + 2.0 * NOTICE_HEIGHT,
            );
            assert!(
                geometry.top + geometry.height + space::L <= height,
                "{width}x{height}: {geometry:?}"
            );
            assert!(geometry.width <= width);
        }
    }

    #[test]
    fn a_wide_panel_gives_its_list_more_room_for_titles() {
        let list = |width: f32| Geometry::new(iced::Size::new(width, 900.0), 40, HEADER_HEIGHT);
        // The narrowest panel that keeps a preview gives the list its least.
        let least = LIST_WIDTH + DETAIL_MIN_WIDTH + 2.0 * space::XL;
        assert!(list(least).detail);
        assert_eq!(list(least).list, LIST_WIDTH);
        // Wider, the list takes its share, then stops growing.
        let wide = list(1_400.0);
        assert!(wide.list > LIST_WIDTH && wide.list <= LIST_MAX_WIDTH);
        assert!(wide.width - wide.list >= DETAIL_MIN_WIDTH);
        assert_eq!(list(4_000.0).list, LIST_MAX_WIDTH);
    }

    #[test]
    fn a_cut_reply_ends_on_an_ellipsis() {
        assert_eq!(shown("**Done.** All green."), "**Done.** All green.");
        let long = "word ".repeat(400);
        let cut = shown(&long);
        assert!(cut.ends_with("word…"), "{cut:?}");
        assert!(cut.chars().count() <= 601);

        // Cutting mid-word trims back to the previous word boundary and avoids
        // trailing sentence punctuation right before the ellipsis.
        let sentence = format!(
            "{}All 14 auth tests pass. Want me to open a pull request?",
            "a ".repeat(288)
        );
        let cut = shown(&sentence);
        assert!(
            cut.ends_with("All 14 auth tests pass…"),
            "expected clean word boundary, got {cut:?}"
        );

        // Cutting inside an inline code span closes it so Markdown stays balanced.
        let inline = format!(
            "{}See `cargo test --lib account_ui` for details",
            "x ".repeat(290)
        );
        let cut = shown(&inline);
        assert!(cut.ends_with("`…") || !cut.contains('`'), "{cut:?}");
        assert_eq!(
            cut.matches('`').count() % 2,
            0,
            "unbalanced backticks: {cut:?}"
        );

        // Cutting inside a fenced code block closes the fence cleanly without
        // stripping code syntax like `{` from the last retained line.
        let fenced = format!(
            "{}\n```rust\nfn main() {{\n    println!(\"hi\");\n}}\n```",
            "y ".repeat(288)
        );
        let cut = shown(&fenced);
        assert!(cut.ends_with("\n```\n…"), "unclosed fence: {cut:?}");
        assert!(cut.contains("fn main() {"), "code brace preserved: {cut:?}");
    }
}
