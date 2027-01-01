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
//! the reply set as Markdown, with its facts in a short heading above. The
//! task another session started it with comes first, under that one's name.

use super::super::palette_ui::matching::{highlighted_ranges, written_ranges};
use super::*;
use crate::interaction::UniformRows;
use crate::ui_controls::{FadeEdge, FadeText};
use cosmic::widget::markdown;

#[cfg(test)]
thread_local! {
    /// How many times a retained resume row's pure builder ran.
    static RESUME_ROW_RETAINED_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// How many times the retained resume preview heading's pure builder ran.
    static RESUME_PREVIEW_HEADING_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// How many times the retained resume preview prompts' pure builder ran.
    static RESUME_PREVIEW_PROMPTS_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// How many times the retained resume reaches bar's pure builder ran.
    static RESUME_REACHES_RETAINED_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Visual environment inputs read implicitly by retained resume widgets during
/// build and layout so theme, contrast, accent, or typography changes always
/// invalidate cached subtrees.
#[derive(Clone, Copy, PartialEq, Eq)]
struct ResumeThemeKey {
    dark: bool,
    high_contrast: bool,
    text_body_bits: u32,
    accent_bits: [u32; 4],
}

impl ResumeThemeKey {
    fn current() -> Self {
        let theme = cosmic::theme::active();
        let accent = design::accent_color(&theme);
        Self {
            dark: cosmic::theme::is_dark(),
            high_contrast: theme.cosmic().is_high_contrast,
            text_body_bits: design::text_body().to_bits(),
            accent_bits: [
                accent.r.to_bits(),
                accent.g.to_bits(),
                accent.b.to_bits(),
                accent.a.to_bits(),
            ],
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TextTone {
    Accent,
    Muted,
    Warning,
}

impl TextTone {
    fn style(self) -> fn(&cosmic::Theme) -> iced::widget::text::Style {
        match self {
            Self::Accent => design::accent_text,
            Self::Muted => design::muted_text,
            Self::Warning => design::warning_text,
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct ResumeRowProps {
    card: CardId,
    selected: bool,
    admitted: bool,
    offers_discard: bool,
    copies_unsent_words: bool,
    provider: Provider,
    theme: ResumeThemeKey,
    title: String,
    about: String,
    title_marks: Vec<std::ops::Range<usize>>,
    about_marks: Vec<std::ops::Range<usize>>,
    when: Option<(String, String)>,
    state: Option<(&'static str, TextTone)>,
}

fn build_resume_row_content(props: &ResumeRowProps) -> Element<'static, Message> {
    let mark = crate::ui_controls::icon_slot(crate::ui_controls::passive_icon(
        crate::ui_controls::provider_icon(props.provider),
        design::ROW_ICON_SIZE,
    ));
    let accent = || cosmic::theme::Text::Custom(design::accent_text);
    let when: Option<Element<'static, Message>> = props.when.as_ref().map(|(short, full)| {
        if props.selected && props.offers_discard {
            // As wide, so the title keeps the room it had.
            iced::widget::Space::new()
                .width(design::PRIMARY_CONTROL_SIZE)
                .into()
        } else {
            crate::interaction::tooltip(
                design::caption(short.clone()).wrapping(iced::widget::text::Wrapping::None),
                full.clone(),
            )
        }
    });
    let state: Option<Element<'static, Message>> = props.state.map(|(label, tone)| {
        design::caption(label)
            .class(cosmic::theme::Text::Custom(tone.style()))
            .into()
    });
    let line = |text: Element<'static, Message>, trailing: Option<Element<'static, Message>>| {
        let mut line = vec![text];
        line.extend(trailing);
        widget::row::with_children(line)
            .spacing(space::S)
            .align_y(Alignment::Center)
    };
    let text = widget::column::with_children(vec![
        line(
            crate::ui_controls::fade_text(props.title.clone())
                .width(Length::Fill)
                .highlight(&props.title_marks, accent())
                .into(),
            when,
        )
        .into(),
        line(
            FadeText::caption(props.about.clone())
                .width(Length::Fill)
                .highlight(&props.about_marks, accent())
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

fn build_resume_row(props: &ResumeRowProps) -> Element<'static, Message> {
    #[cfg(test)]
    RESUME_ROW_RETAINED_BUILDS.with(|count| count.set(count.get() + 1));
    let content = build_resume_row_content(props);
    let choosing = if props.copies_unsent_words {
        format!("Copy the unsent message of {}", props.title)
    } else {
        format!("Resume {}", props.title)
    };
    let button = widget::button::custom(content)
        .id(row_id(props.card))
        .name(choosing)
        .selected(props.selected)
        .class(sidebar::navigation_row_style(props.selected))
        .padding(0)
        .width(Length::Fill)
        .on_press_maybe(
            props
                .admitted
                .then_some(Message::ResumeConversation(Action::Resume(props.card))),
        );
    if props.selected && props.offers_discard {
        // Where the row says when, which the preview says as well.
        let discard = crate::ui_controls::icon_button(
            crate::ui_controls::Icon::Delete,
            "Discard unsent message",
        )
        .on_press(Message::ResumeConversation(Action::Discard(props.card)));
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
    }
}

#[derive(Clone, PartialEq, Eq)]
struct ResumePreviewHeadingProps {
    theme: ResumeThemeKey,
    provider: Provider,
    title: String,
    identity: String,
    facts: String,
    directory: String,
    notice: Option<(String, TextTone)>,
}

fn build_resume_preview_heading(props: &ResumePreviewHeadingProps) -> Element<'static, Message> {
    #[cfg(test)]
    RESUME_PREVIEW_HEADING_BUILDS.with(|count| count.set(count.get() + 1));
    let muted = cosmic::theme::Text::Custom(design::muted_text);
    let mut lines: Vec<Element<'static, Message>> = vec![
        FadeText::heading(props.title.clone()).lines(2).into(),
        FadeText::caption(props.identity.clone())
            .width(Length::Fill)
            .into(),
        FadeText::caption(props.facts.clone())
            .width(Length::Fill)
            .into(),
        // The path, where two checkouts of a project are told apart, by
        // its end.
        FadeText::caption(props.directory.clone())
            .edge(FadeEdge::Start)
            .width(Length::Fill)
            .class(muted)
            .into(),
    ];
    lines.extend(props.notice.as_ref().map(|(text, tone)| {
        design::caption(text.clone())
            .class(cosmic::theme::Text::Custom(tone.style()))
            .into()
    }));
    widget::container(
        widget::row::with_children(vec![
            widget::container(crate::ui_controls::passive_icon(
                crate::ui_controls::provider_icon(props.provider),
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

#[derive(Clone, PartialEq, Eq)]
struct ResumePreviewPromptsProps {
    theme: ResumeThemeKey,
    unsent_about: Option<String>,
    unsent_messages: Vec<String>,
    unsent_files: Vec<String>,
    task: Option<(String, usize)>,
    first_prompt: Option<(String, usize)>,
    passage: Option<(bool, String, String)>,
    between: usize,
    last_prompt: Option<(String, usize)>,
}

impl ResumePreviewPromptsProps {
    fn is_empty(&self) -> bool {
        self.unsent_about.is_none()
            && self.unsent_messages.is_empty()
            && self.unsent_files.is_empty()
            && self.task.is_none()
            && self.first_prompt.is_none()
            && self.passage.is_none()
            && self.between == 0
            && self.last_prompt.is_none()
    }
}

fn build_resume_preview_prompts(props: &ResumePreviewPromptsProps) -> Element<'static, Message> {
    #[cfg(test)]
    RESUME_PREVIEW_PROMPTS_BUILDS.with(|count| count.set(count.get() + 1));
    let mut parts: Vec<Element<'static, Message>> = Vec::new();
    if let Some(about) = &props.unsent_about {
        parts.push(
            design::caption(about.clone())
                .class(cosmic::theme::Text::Custom(design::muted_text))
                .into(),
        );
    }
    if !props.unsent_messages.is_empty() || !props.unsent_files.is_empty() {
        let mut unsent_parts: Vec<Element<'static, Message>> = props
            .unsent_messages
            .iter()
            .map(|text| {
                crate::ui_controls::fade_text(text.clone())
                    .lines(UNSENT_LINES)
                    .width(Length::Fill)
                    .into()
            })
            .collect();
        if !props.unsent_files.is_empty() {
            unsent_parts.push(
                FadeText::caption(props.unsent_files.join(", "))
                    .lines(2)
                    .width(Length::Fill)
                    .into(),
            );
        }
        parts.push(
            widget::column::with_children(unsent_parts)
                .spacing(space::S)
                .width(Length::Fill)
                .into(),
        );
    }
    let mut conversation_parts: Vec<Element<'static, Message>> = Vec::new();
    if let Some((shown, limit)) = &props.task {
        conversation_parts.push(
            crate::ui_controls::fade_text(shown.clone())
                .class(cosmic::theme::Text::Custom(design::muted_text))
                .lines(PROMPT_LINES)
                .limit(*limit)
                .into(),
        );
    }
    if let Some((text, limit)) = &props.first_prompt {
        conversation_parts.push(bubble(
            crate::ui_controls::fade_text(text.clone())
                .lines(PROMPT_LINES)
                .limit(*limit),
        ));
    }
    if let Some((by_reader, passage, query)) = &props.passage {
        if !conversation_parts.is_empty() {
            conversation_parts.push(aside(FURTHER_ON));
        }
        let passage = marked(passage, query);
        conversation_parts.push(if *by_reader {
            bubble(passage)
        } else {
            widget::container(passage).width(Length::Fill).into()
        });
    }
    if props.between > 0 && !conversation_parts.is_empty() {
        conversation_parts.push(aside(match props.between {
            1 => "1 more message".to_owned(),
            count => format!("{count} more messages"),
        }));
    }
    if let Some((text, limit)) = &props.last_prompt {
        conversation_parts.push(bubble(
            crate::ui_controls::fade_text(text.clone())
                .lines(PROMPT_LINES)
                .limit(*limit),
        ));
    }
    if !conversation_parts.is_empty() {
        parts.push(
            widget::column::with_children(conversation_parts)
                .spacing(space::M)
                .width(Length::Fill)
                .into(),
        );
    }
    widget::column::with_children(parts)
        .spacing(space::M)
        .width(Length::Fill)
        .into()
}

#[derive(Clone, PartialEq, Eq)]
struct ResumeReachesProps {
    theme: ResumeThemeKey,
    selected: Reach,
    segments: Vec<(Reach, String, String, usize)>,
}

fn build_resume_reaches(props: &ResumeReachesProps) -> Element<'static, Message> {
    #[cfg(test)]
    RESUME_REACHES_RETAINED_BUILDS.with(|count| count.set(count.get() + 1));
    crate::ui_controls::segmented_controls(
        props
            .segments
            .iter()
            .map(|(reach, label, name, count)| {
                let reach = *reach;
                let selected = reach == props.selected;
                let count = count.to_string();
                let room = "0".repeat(count.len().max(3));
                let counted = |count: String| -> Element<'static, Message> {
                    let label = if selected {
                        FadeText::heading(label.clone())
                    } else {
                        crate::ui_controls::fade_text(label.clone())
                    };
                    widget::row::with_children(vec![
                        widget::container(label).max_width(REACH_LABEL).into(),
                        crate::ui_controls::filter_count_badge(count, selected),
                    ])
                    .spacing(space::XS + space::XXS)
                    .align_y(Alignment::Center)
                    .into()
                };
                let mut contents: Vec<Element<'static, Message>> = Vec::new();
                if let Some(icon) = reach.icon() {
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
                .name(name.clone())
                .selected(selected)
                .padding([space::XXS + 1.0, space::S + space::XXS])
                .class(crate::ui_controls::segment_button_style(selected))
                .on_press(Message::ResumeConversation(Action::Reach(reach)))
                .into()
            })
            .collect(),
    )
}

impl ResumeReachesProps {
    fn from_scope(
        scope: &Scope,
        unsent: bool,
        counts: &[usize; Reach::ALL.len()],
        theme: ResumeThemeKey,
    ) -> Self {
        Self {
            theme,
            selected: scope.reach,
            segments: scope
                .reaches(unsent)
                .map(|reach| {
                    let name = match reach {
                        Reach::Unsent => "Show chats with something unsent".to_owned(),
                        reach => format!("Show chats {}", scope.place(reach)),
                    };
                    (reach, scope.label(reach), name, counts[reach.index()])
                })
                .collect(),
        }
    }
}

fn resume_reaches_retained(
    scope: &Scope,
    unsent: bool,
    counts: &[usize; Reach::ALL.len()],
    theme: ResumeThemeKey,
) -> Element<'static, Message> {
    let props = ResumeReachesProps::from_scope(scope, unsent, counts, theme);
    cagents_ui_kit::retained_subtree::RetainedSubtree::pure(props, build_resume_reaches)
        .with_size(iced::Size::new(Length::Shrink, Length::Shrink))
        .into()
}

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
/// it listed nothing, adds one [`notice_height`].
const HEADER_HEIGHT: f32 = 115.0;
const PLACES_HEIGHT: f32 = 36.0;
/// How tall the list is taken to be until it first reports its view: as in a
/// window with room for the whole panel.
pub(super) const FIRST_VIEW: f32 = PANEL_MAX_HEIGHT - HEADER_HEIGHT;
/// Actual list viewport height before the first scroll report (excluding the
/// panel footer), used to size the initial row window without overshooting.
const INITIAL_LIST_VIEW: f32 = PANEL_MAX_HEIGHT - HEADER_HEIGHT - workspace_switcher::FOOTER_HEIGHT;

/// Overscan built above and below the visible results: half a viewport (at
/// least four rows) so wheel turns never show a blank edge while avoiding a
/// full viewport of offscreen row shaping on every batch or keystroke.
fn list_overscan(view: f32) -> f32 {
    (view * 0.5).max(4.0 * ROWS.pitch())
}

/// The rows built for the resume picker list at `scroll` in a viewport `view`
/// tall.
pub(super) fn resume_list_built(scroll: f32, view: f32, count: usize) -> std::ops::Range<usize> {
    let scroll = scroll.min((ROWS.content(count) - view).max(0.0));
    let overscan = list_overscan(view);
    let top = scroll - ROWS.padding - overscan;
    let bottom = scroll - ROWS.padding + view + overscan;
    let first = (top / ROWS.pitch()).floor().max(0.0) as usize;
    let end = ((bottom / ROWS.pitch()).ceil().max(0.0) as usize).min(count);
    first.min(end)..end
}

fn resume_list_rebuilds(
    (scroll, view): (f32, f32),
    (known, known_view): (f32, f32),
    count: usize,
) -> bool {
    if (view - known_view).abs() > 0.5 {
        return true;
    }
    let built = resume_list_built(known, view, count);
    let scroll = scroll.min((ROWS.content(count) - view).max(0.0));
    let margin = list_overscan(view) * 0.5;
    let top = scroll - ROWS.padding - margin;
    let bottom = scroll - ROWS.padding + view + margin;
    let first = (top / ROWS.pitch()).floor().max(0.0) as usize;
    let end = ((bottom / ROWS.pitch()).ceil().max(0.0) as usize).min(count);
    first < built.start || end > built.end
}
fn notice_height() -> f32 {
    design::line_caption() + space::S
}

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
fn details_height() -> f32 {
    4.0 * design::line_caption() + 4.0 * space::XXS + space::S
}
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
            ROWS.content(rows) + details_height()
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
                    * notice_height(),
        )
    }

    pub(in crate::app) fn resume_dialog(&self) -> Option<Element<'_, Message>> {
        if !self.resume_ui.open {
            return None;
        }
        let theme = ResumeThemeKey::current();
        let geometry = self.resume_geometry();
        let panel = widget::container(
            widget::column::with_children(vec![
                self.resume_header(theme),
                widget::container(self.resume_body(geometry, theme))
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
    fn resume_header(&self, theme: ResumeThemeKey) -> Element<'_, Message> {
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
        let search =
            crate::ui_controls::field::search("Search titles, messages, branches", &state.query)
                .id(focus_id())
                .on_input(|query| Message::ResumeConversation(Action::Query(query)))
                .on_submit_maybe(
                    chosen
                        .is_some_and(|row| self.resume_row_admitted(row))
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
            header = header.push(resume_reaches_retained(
                scope,
                state.holds_unsent(),
                &state.counts,
                theme,
            ));
        }
        for unlisted in self.resume_unlisted() {
            // Text, so on the title's column; the field and the reach
            // control keep the edge they share with the rows' highlights.
            header = header.push(
                widget::container(design::caption(unlisted)).padding([0.0, design::list::INSET]),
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
                    .size(design::text_caption())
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
    fn resume_body(&self, geometry: Geometry, theme: ResumeThemeKey) -> Element<'_, Message> {
        let state = &self.resume_ui;
        if state.visible.is_empty() {
            return self.resume_empty();
        }
        let now = chat::now_ms().map_or(0, |now| now as i64);
        let list = widget::container(self.resume_list(now, theme))
            .width(if geometry.detail {
                Length::Fixed(geometry.list)
            } else {
                Length::Fill
            })
            .height(Length::Fill);
        let chosen = state.selected_row();
        if geometry.detail {
            let preview: Element<'_, Message> = match chosen {
                Some(row) => self.resume_preview(row, now, theme),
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
                .height(Length::Fixed(details_height() - design::BORDER_WIDTH))
                .into(),
        ])
        .height(Length::Fill)
        .into()
    }

    /// The rows in and near view, each one line for what the conversation
    /// is and one for where it ran.
    fn resume_list(&self, now: i64, theme: ResumeThemeKey) -> Element<'_, Message> {
        let state = &self.resume_ui;
        let search = Search::of(state);
        let selected = state.selected_index();
        let calendar = u64::try_from(now)
            .ok()
            .map(crate::ui_controls::Calendar::at_unix_ms);
        let count = state.visible.len();
        let built = resume_list_built(
            state.results.offset(),
            state.results.view_or(INITIAL_LIST_VIEW),
            count,
        );
        let rows = ROWS.options_keyed(built, count, |index| {
            let row = &state.rows[state.visible[index]];
            let fit = state.visible_fit(index);
            (
                row.card,
                self.resume_row(
                    index,
                    row,
                    selected == Some(index),
                    calendar.as_ref(),
                    search.as_ref(),
                    fit,
                    theme,
                ),
            )
        });
        let rows = crate::ui_controls::listbox::listbox(rows, listbox_id(), "Conversations");
        // Scrolling is told only when it would build other rows, not on
        // every frame it moves.
        ROWS.report_scroll_with(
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
            move |now, known| resume_list_rebuilds(now, known, count),
            |offset, viewport| Message::ResumeConversation(Action::Scrolled { offset, viewport }),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn resume_row<'a>(
        &'a self,
        index: usize,
        row: &'a Row,
        selected: bool,
        calendar: Option<&crate::ui_controls::Calendar>,
        search: Option<&Search<'_>>,
        fit: Option<Fit>,
        theme: ResumeThemeKey,
    ) -> Element<'a, Message> {
        let props = self.resume_row_props(row, calendar, search, fit, selected, theme);
        let row_view: Element<'a, Message> =
            cagents_ui_kit::retained_subtree::RetainedSubtree::pure(props, build_resume_row)
                .with_size(iced::Size::new(Length::Fill, Length::Fixed(ROWS.height)))
                .into();
        // Pointing at a row selects it, so the preview always describes
        // the highlighted row. A row does not hear the pointer leave the
        // list, so a pointer-only preview could outlive the pointer.
        // Only the rows in and near view are built, so each says where it
        // is among all the matches. Keeping `pointed` and `option_of` outside
        // the retained row lets unchanged rows skip rebuilds and layout even
        // when `visible.len()` or the row's index shifts.
        crate::ui_controls::listbox::option_of(
            crate::ui_controls::pointed(
                row_view,
                (!selected).then_some(Message::ResumeConversation(Action::Point(index, row.card))),
            ),
            selected,
            index,
            self.resume_ui.visible.len(),
        )
    }

    /// The newest `count` conversations, for the start page. Each opens as
    /// it does from the picker.
    pub(in crate::app) fn latest_conversations(&self, count: usize) -> Vec<Element<'_, Message>> {
        let state = &self.resume_ui;
        let theme = ResumeThemeKey::current();
        let now = chat::now_ms().map_or(0, |now| now as i64);
        let calendar = u64::try_from(now)
            .ok()
            .map(crate::ui_controls::Calendar::at_unix_ms);
        state
            .visible
            .iter()
            .take(count)
            .filter_map(|&index| state.rows.get(index))
            .map(|row| {
                let props = self.resume_row_props(row, calendar.as_ref(), None, None, false, theme);
                widget::button::custom(build_resume_row_content(&props))
                    .id(widget::Id::new(format!("start.resume.{}", row.card)))
                    .name(choosing_name(row))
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

    /// Captures the owned inputs of a row so `RetainedSubtree` skips building
    /// and laying it out on every unchanged frame.
    fn resume_row_props(
        &self,
        row: &Row,
        calendar: Option<&crate::ui_controls::Calendar>,
        search: Option<&Search<'_>>,
        fit: Option<Fit>,
        selected: bool,
        theme: ResumeThemeKey,
    ) -> ResumeRowProps {
        let passage = search.and_then(|search| search.passage_with(row, Some(&self.account_ui)));
        let marks =
            |text: &str| search.map_or_else(Vec::new, |search| written_ranges(text, search.text));
        let about = passage.unwrap_or_else(|| row.place.clone());
        let (title_marks, about_marks) = match search {
            // Its title or place has only the letters.
            Some(search) if fit.or_else(|| search.fit(row)) == Some(Fit::Loose) => {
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
        let when = (row.updated_at_unix_ms > 0)
            .then(|| {
                let at =
                    crate::ui_controls::timestamp_ms(u64::try_from(row.updated_at_unix_ms).ok()?)?;
                let calendar = calendar?;
                Some((calendar.recent(at).text, calendar.full(at)))
            })
            .flatten();
        ResumeRowProps {
            card: row.card,
            selected,
            admitted: self.resume_row_admitted(row),
            offers_discard: self.offers_discard(row),
            copies_unsent_words: row.copies_unsent_words(),
            provider: row.provider,
            theme,
            title: row.title.clone(),
            about,
            title_marks,
            about_marks,
            when,
            state: self.row_state_tone(row),
        }
    }

    fn row_state_tone(&self, row: &Row) -> Option<(&'static str, TextTone)> {
        if let Some(unsent) = &row.unsent {
            Some((unsent.label(), TextTone::Accent))
        } else if row.elsewhere {
            Some(("Open elsewhere", TextTone::Muted))
        } else if row.open {
            Some(("Open", TextTone::Accent))
        } else if self.resume_ui.missing.contains(&row.directory) {
            Some(("Folder missing", TextTone::Muted))
        } else if row.held {
            Some(("In use", TextTone::Muted))
        } else {
            None
        }
    }

    /// What a row says of the conversation's state, in the tone it says it.
    #[cfg(test)]
    pub(super) fn row_state(
        &self,
        row: &Row,
    ) -> Option<(
        &'static str,
        fn(&cosmic::Theme) -> iced::widget::text::Style,
    )> {
        self.row_state_tone(row)
            .map(|(label, tone)| (label, tone.style()))
    }

    fn resume_notice_tone(&self, row: &Row, now: i64) -> Option<(String, TextTone)> {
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
                TextTone::Muted,
            ));
        }
        if row.open {
            return Some((
                if row.unsent.is_some() {
                    "Already open. Resuming brings this message to it."
                } else {
                    "Already open. Resuming switches to it."
                }
                .to_owned(),
                TextTone::Accent,
            ));
        }
        let missing = self.resume_ui.missing.contains(&row.directory);
        missing
            .then(|| self.unsent_while_agent_runs(row))
            .flatten()
            .map(str::to_owned)
            .or_else(|| resume_warning(row, now, missing, self.last_ran_here(row)))
            .map(|text| {
                // Only a missing folder needs the person before it goes on.
                let tone = if missing {
                    TextTone::Warning
                } else {
                    TextTone::Muted
                };
                (text, tone)
            })
    }

    /// That the chosen conversation is open already, or what may stop it
    /// from resuming as the reader expects.
    pub(super) fn resume_notice(
        &self,
        row: &Row,
        now: i64,
    ) -> Option<(String, fn(&cosmic::Theme) -> iced::widget::text::Style)> {
        self.resume_notice_tone(row, now)
            .map(|(text, tone)| (text, tone.style()))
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
            .as_deref()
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
            let here = scope.place(scope.reach);
            if looking {
                format!("Looking for chats {here}…")
            } else {
                format!("No chats {here} yet.")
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
    fn resume_preview<'a>(
        &'a self,
        row: &'a Row,
        now: i64,
        theme: ResumeThemeKey,
    ) -> Element<'a, Message> {
        widget::column::with_children(vec![
            self.resume_preview_heading_retained(row, now, theme),
            workspace_switcher::rule(Length::Fill, Length::Fixed(design::BORDER_WIDTH)),
            crate::interaction::overflow_fade_y(
                widget::scrollable(
                    widget::container(self.resume_said(row, now, theme))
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

    #[cfg(test)]
    pub(super) fn resume_preview_heading<'a>(
        &'a self,
        row: &'a Row,
        now: i64,
    ) -> Element<'a, Message> {
        self.resume_preview_heading_retained(row, now, ResumeThemeKey::current())
    }

    fn resume_preview_heading_retained(
        &self,
        row: &Row,
        now: i64,
        theme: ResumeThemeKey,
    ) -> Element<'static, Message> {
        // A chat never started is listed by what the preview shows in full
        // just below.
        let named_by_message = row
            .unsent
            .as_deref()
            .and_then(unsent::Unsent::beginning)
            .is_some_and(|beginning| row.never_started() && beginning == row.title);
        let title = if named_by_message {
            crate::workspace_model::NEW_CHAT.to_owned()
        } else {
            row.title.clone()
        };
        let props = ResumePreviewHeadingProps {
            theme,
            provider: row.provider,
            title,
            identity: resume_identity_with(row, &self.account_ui).join(" · "),
            facts: resume_facts(row, now).join(" · "),
            directory: display_path(&row.directory).into_owned(),
            notice: self.resume_notice_tone(row, now),
        };
        cagents_ui_kit::retained_subtree::RetainedSubtree::pure(props, build_resume_preview_heading)
            .with_size(iced::Size::new(Length::Fill, Length::Shrink))
            .into()
    }

    /// What the chosen chat had not sent, then how its conversation went.
    fn resume_said<'a>(
        &'a self,
        row: &'a Row,
        now: i64,
        theme: ResumeThemeKey,
    ) -> Element<'a, Message> {
        let mut prompts = ResumePreviewPromptsProps {
            theme,
            unsent_about: None,
            unsent_messages: Vec::new(),
            unsent_files: Vec::new(),
            task: None,
            first_prompt: None,
            passage: None,
            between: 0,
            last_prompt: None,
        };
        if let Some(unsent) = &row.unsent {
            let ends = unsent.ends(now).map(|day| format!("Kept until {day}"));
            // The row says that it was not sent. This tells it from the
            // conversation below it.
            let wrote = if unsent.cut {
                Some("Only part was saved".to_owned())
            } else {
                (!row.never_started()).then(|| "You wrote".to_owned())
            };
            let about: Vec<_> = wrote.into_iter().chain(ends).collect();
            if !about.is_empty() {
                prompts.unsent_about = Some(about.join(" · "));
            }
            prompts.unsent_messages = unsent.messages.clone();
            prompts.unsent_files = unsent.files.clone();
            if row.never_started() {
                return cagents_ui_kit::retained_subtree::RetainedSubtree::pure(
                    prompts,
                    build_resume_preview_prompts,
                )
                .with_size(iced::Size::new(Length::Fill, Length::Shrink))
                .into();
            }
        }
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
            let missing_notice = notice(if row.provider.speaks_acp() {
                format!(
                    "{} keeps this chat's messages. Resuming loads them.",
                    row.provider.label()
                )
            } else if state.indexing.is_some() {
                "Reading its transcript…".to_owned()
            } else {
                "Its transcript was not found, so only its saved details are shown.".to_owned()
            });
            if prompts.is_empty() {
                return missing_notice;
            }
            return widget::column::with_children(vec![
                cagents_ui_kit::retained_subtree::RetainedSubtree::pure(
                    prompts,
                    build_resume_preview_prompts,
                )
                .with_size(iced::Size::new(Length::Fill, Length::Shrink))
                .into(),
                missing_notice,
            ])
            .spacing(space::M)
            .width(Length::Fill)
            .into();
        };
        let first = summary.first_prompt.as_deref();
        let last = summary.last_prompt.as_deref();
        let mut shown = 0;
        if let Some(task) = &summary.task {
            let heading = task_heading(task);
            let (text, limit) = scan::shown_excerpt(&task.text);
            let line = format!("{heading} · {text}");
            let limit = limit + line.chars().count() - text.chars().count();
            prompts.task = Some((line, limit));
            shown += 1;
        }
        if let Some(first) = first.filter(|first| Some(*first) != last) {
            let (text, limit) = scan::shown_excerpt(first);
            prompts.first_prompt = Some((text.to_owned(), limit));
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
        prompts.between = (summary.messages() as usize).saturating_sub(shown);
        if let Some((by_reader, passage)) = passage {
            prompts.passage = Some((by_reader, passage, state.query.clone()));
        }
        if let Some(last) = last {
            let (text, limit) = scan::shown_excerpt(last);
            prompts.last_prompt = Some((text.to_owned(), limit));
        }
        let has_prompts = !prompts.is_empty();
        let reply_element = reply.map(|reply| {
            let active_theme = cosmic::theme::active();
            let settings = design::markdown_settings(&active_theme, design::text_body());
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
            }
        });
        if !has_prompts && reply_element.is_none() {
            return notice("Nothing was said in it yet.".to_owned());
        }
        let mut parts: Vec<Element<'a, Message>> = Vec::with_capacity(2);
        if has_prompts {
            parts.push(
                cagents_ui_kit::retained_subtree::RetainedSubtree::pure(
                    prompts,
                    build_resume_preview_prompts,
                )
                .with_size(iced::Size::new(Length::Fill, Length::Shrink))
                .into(),
            );
        }
        if let Some(reply) = reply_element {
            parts.push(reply);
        }
        widget::column::with_children(parts)
            .spacing(space::M)
            .width(Length::Fill)
            .into()
    }

    /// How the conversation went, as its pane shows it: the task another
    /// session started it with, the reader's first message, how many came
    /// between, and the last exchange, its reply set as Markdown.
    #[cfg(test)]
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
        if let Some(task) = &summary.task {
            parts.push(task_line(task));
            shown += 1;
        }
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
            let settings = design::markdown_settings(&theme, design::text_body());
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

    fn resume_footer(&self) -> Element<'_, Message> {
        let state = &self.resume_ui;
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
            // nothing to choose or resume, and without places to look Tab
            // has nowhere to go.
            let listed = !state.visible.is_empty();
            let chosen = state.selected_row();
            let copies = chosen.is_some_and(Row::copies_unsent_words);
            let hints: [(&[&str], &str, bool); 5] = [
                (&["Up", "Down"], "choose", listed),
                (
                    &["Enter"],
                    if copies { "copy" } else { "resume" },
                    chosen.is_some(),
                ),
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
        workspace_switcher::panel_footer(
            status,
            Some(
                crate::ui_controls::button::secondary("Cancel")
                    .id(widget::Id::new("conversation-resume.cancel"))
                    .on_press(Message::ResumeConversation(Action::Close))
                    .into(),
            ),
        )
    }
}

/// An excerpt as the preview shows it: one cut short ends on an ellipsis,
/// which rendered Markdown cannot fade into.
fn shown(excerpt: &str) -> String {
    let (text, limit) = scan::shown_excerpt(excerpt);
    let mut chars = text.char_indices();
    match chars.nth(limit) {
        Some((end, _)) => format!("{}…", text[..end].trim_end()),
        None => text.to_owned(),
    }
}

enum QueryRef<'a> {
    Borrowed(&'a Query),
    Owned(Box<Query>),
}

impl std::ops::Deref for QueryRef<'_> {
    type Target = Query;

    fn deref(&self) -> &Query {
        match self {
            Self::Borrowed(query) => query,
            Self::Owned(query) => query,
        }
    }
}

/// What the picker is searched for.
pub(super) struct Search<'a> {
    query: QueryRef<'a>,
    text: &'a str,
    heard: &'a heard::Listening,
}

impl<'a> Search<'a> {
    pub(super) fn of(state: &'a State) -> Option<Self> {
        let text = state.query.trim();
        (!text.is_empty()).then(|| Self {
            query: match state.cached_query() {
                Some(query) => QueryRef::Borrowed(query),
                None => QueryRef::Owned(Box::new(Query::new(text))),
            },
            text,
            heard: &state.listening,
        })
    }

    fn fit(&self, row: &Row) -> Option<Fit> {
        self.query
            .fit_with(&row.keys, || self.heard.told(row, &self.query))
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
        if self.query.named_by(&row.keys) {
            return None;
        }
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
        .size(design::text_body())
        .font(cosmic::font::default())
        .line_height(iced::widget::text::LineHeight::Absolute(
            design::line_body().into(),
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

/// Who gave a conversation its task, as the chat pane heads their message.
fn task_heading(task: &scan::Task) -> String {
    chat::delivery_heading(chat::DeliveryKind::Message, &task.from, "", "")
}

/// The task another session gave the conversation. The reader didn't write it,
/// so it has no bubble and says who did.
#[cfg(test)]
fn task_line(task: &scan::Task) -> Element<'_, Message> {
    let heading = task_heading(task);
    let (text, limit) = scan::shown_excerpt(&task.text);
    let shown = format!("{heading} · {text}");
    let limit = limit + shown.chars().count() - text.chars().count();
    crate::ui_controls::fade_text(shown)
        .class(cosmic::theme::Text::Custom(design::muted_text))
        .lines(PROMPT_LINES)
        .limit(limit)
        .into()
}

/// One of the reader's messages, in the chat pane's bubble on its right.
#[cfg(test)]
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

/// What pressing the row of a chat does, for a reader who hears it.
fn choosing_name(row: &Row) -> String {
    if row.copies_unsent_words() {
        format!("Copy the unsent message of {}", row.title)
    } else {
        format!("Resume {}", row.title)
    }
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
/// One the reader wrote nothing in shows the task it was given instead.
fn resume_exchange(row: &Row) -> impl Iterator<Item = Element<'_, Message>> {
    let summary = row.summary.as_deref();
    let line = |label: &str, text: &str| -> Element<'static, Message> {
        FadeText::caption(format!("{label}: {text}"))
            .width(Length::Fill)
            .into()
    };
    [
        summary.and_then(|summary| match (&summary.last_prompt, &summary.task) {
            (Some(text), _) => Some(line("Asked", text)),
            (None, Some(task)) => Some(line(&task_heading(task), &task.text)),
            (None, None) => None,
        }),
        summary
            .and_then(|summary| summary.last_reply.as_deref())
            .map(|text| line("Replied", text)),
    ]
    .into_iter()
    .flatten()
}

/// Where the picker looks, with how many conversations each place holds.
#[cfg(test)]
pub(super) fn resume_reaches<'a>(
    scope: &Scope,
    unsent: bool,
    counts: &[usize; Reach::ALL.len()],
) -> Element<'a, Message> {
    let props = ResumeReachesProps::from_scope(scope, unsent, counts, ResumeThemeKey::current());
    build_resume_reaches(&props)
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
            Geometry::new(window, 2, HEADER_HEIGHT + notice_height()).height,
            few.height + notice_height()
        );
    }

    #[test]
    fn a_narrow_or_short_window_keeps_the_panel_inside_it() {
        let narrow = Geometry::new(iced::Size::new(640.0, 900.0), 3, HEADER_HEIGHT);
        assert!(!narrow.detail);
        assert_eq!(narrow.width, 640.0 - 2.0 * space::XL);
        assert_eq!(
            narrow.height,
            HEADER_HEIGHT + ROWS.content(3) + details_height() + workspace_switcher::FOOTER_HEIGHT
        );
        for (width, height) in [(1_100.0, 600.0), (880.0, 480.0), (400.0, 300.0)] {
            let geometry = Geometry::new(
                iced::Size::new(width, height),
                600,
                HEADER_HEIGHT + 2.0 * notice_height(),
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
    }

    #[test]
    fn compact_list_window_covers_viewport_and_scroll_without_full_viewport_overscan() {
        let count = 1_000;
        let top = resume_list_built(0.0, INITIAL_LIST_VIEW, count);
        let full = ROWS.built(0.0, FIRST_VIEW, count);
        assert_eq!(top.start, 0);
        assert!(
            top.len() < full.len(),
            "compact window ({}) builds fewer offscreen rows than full-viewport overscan ({})",
            top.len(),
            full.len()
        );
        // Covers the visible viewport plus at least two wheel ticks below it.
        assert!(ROWS.top(top.end) >= INITIAL_LIST_VIEW + 240.0);
        // Small wheel scroll stays inside the built window without forcing a rebuild.
        assert!(!resume_list_rebuilds(
            (120.0, INITIAL_LIST_VIEW),
            (0.0, INITIAL_LIST_VIEW),
            count,
        ));
        // Scrolling past half the overscan requests a fresh window before blank space appears.
        assert!(resume_list_rebuilds(
            (200.0, INITIAL_LIST_VIEW),
            (0.0, INITIAL_LIST_VIEW),
            count,
        ));
    }

    #[test]
    fn retained_resume_rows_preview_and_reaches_skip_rebuilds_across_unchanged_and_shifted_frames()
    {
        use cosmic::iced::runtime::{UserInterface, user_interface::Cache};

        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.window_geometry.width = 1_400.0;
        app.window_geometry.height = 900.0;
        app.resume_ui.open = true;
        app.resume_ui.scope = Some(Scope {
            reach: Reach::Project,
            project: "project".into(),
            roots: vec![PathBuf::from("/workspace/project")],
            worktree: Some(WorktreeScope {
                label: "main".into(),
                roots: vec![PathBuf::from("/workspace/project")],
                nested: Vec::new(),
            }),
            ..Scope::default()
        });
        app.resume_ui.counts = [3, 3, 3, 0];

        let make_row = |index: usize| {
            let mut session = chat::fresh_session(
                Provider::Claude,
                TerminalId::new(),
                PathBuf::from("/workspace/project"),
                &Account::system(Provider::Claude),
            )
            .expect("session");
            session.launch.session_id = Some(format!("session-{index}"));
            let mut row = Row::saved(
                SavedConversation {
                    card: CardId::new(),
                    title: format!("Check the build {index}"),
                    session,
                    open: false,
                    updated_at_unix_ms: (index as i64 + 1) * 1_000,
                },
                "Work".into(),
                "project › main".into(),
            );
            row.summary = Some(Arc::new(scan::Summary {
                id: format!("session-{index}"),
                directory: PathBuf::from("/workspace/project"),
                first_prompt: Some("Check the build".into()),
                last_prompt: Some("Fix the failure".into()),
                last_reply: Some("All green.".into()),
                ..Default::default()
            }));
            row
        };

        app.resume_ui.rows = (0..3).map(make_row).collect();
        app.resume_ui.visible = vec![2, 1, 0];
        app.resume_ui.selected = Some(0);
        app.settle_resume_preview();

        let size = iced::Size::new(1_400.0, 900.0);
        let mut renderer = crate::app::tests::headless_renderer();
        let reset = || {
            RESUME_ROW_RETAINED_BUILDS.with(|c| c.set(0));
            RESUME_PREVIEW_HEADING_BUILDS.with(|c| c.set(0));
            RESUME_PREVIEW_PROMPTS_BUILDS.with(|c| c.set(0));
            RESUME_REACHES_RETAINED_BUILDS.with(|c| c.set(0));
        };
        let counts = || {
            (
                RESUME_ROW_RETAINED_BUILDS.with(std::cell::Cell::get),
                RESUME_PREVIEW_HEADING_BUILDS.with(std::cell::Cell::get),
                RESUME_PREVIEW_PROMPTS_BUILDS.with(std::cell::Cell::get),
                RESUME_REACHES_RETAINED_BUILDS.with(std::cell::Cell::get),
            )
        };

        // Frame 1: initial build populates every retained subtree once.
        reset();
        let ui = UserInterface::build(
            app.resume_dialog().expect("picker open"),
            size,
            Cache::new(),
            &mut renderer,
        );
        let cache = ui.into_cache();
        assert_eq!(counts(), (3, 1, 1, 1));

        // Frame 2: identical state hits every retained cache with zero rebuilds.
        reset();
        let ui = UserInterface::build(
            app.resume_dialog().expect("picker open"),
            size,
            cache,
            &mut renderer,
        );
        let cache = ui.into_cache();
        assert_eq!(counts(), (0, 0, 0, 0));

        // Frame 3: prepend a newer row at index 0 while keeping the selected
        // row (`rows[2]`) selected at index 1. Existing rows shift indices
        // (`0->1`, `1->2`, `2->3`) but stay keyed by `CardId`, so only the new
        // row builds (plus the reaches bar for the updated count).
        app.resume_ui.rows.push(make_row(3));
        app.resume_ui.visible = vec![3, 2, 1, 0];
        app.resume_ui.selected = Some(1);
        app.resume_ui.counts = [4, 4, 4, 0];
        reset();
        let ui = UserInterface::build(
            app.resume_dialog().expect("picker open"),
            size,
            cache,
            &mut renderer,
        );
        let cache = ui.into_cache();
        assert_eq!(counts(), (1, 0, 0, 1));

        // Frame 4: searching compiles the query once and a subsequent
        // unchanged frame (such as an empty daemon answer) rebuilds nothing.
        drop(app.update(Message::ResumeConversation(Action::Query("build".into()))));
        assert!(app.resume_ui.cached_query().is_some());
        assert_eq!(
            app.resume_ui.visible_fits.len(),
            app.resume_ui.visible.len()
        );
        let ui = UserInterface::build(
            app.resume_dialog().expect("picker open"),
            size,
            cache,
            &mut renderer,
        );
        let cache = ui.into_cache();
        reset();
        let ui = UserInterface::build(
            app.resume_dialog().expect("picker open"),
            size,
            cache,
            &mut renderer,
        );
        drop(ui);
        assert_eq!(counts(), (0, 0, 0, 0));
    }
}
