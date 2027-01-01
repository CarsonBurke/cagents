use super::coordination::Coordinated;
use super::hover::Room;
use super::make_default::DefaultFooter;
use super::*;
use crate::chat::quotation::Quoted;
use crate::chat::subject::Answered;
use iced_accessibility::accesskit::Live;

mod composer_view;
mod default_footer;
mod find_bar;
mod find_list;
pub(super) use find_list::height as find_list_height;
mod last_run;
mod model_picker;
mod new_chat_row;
mod plan;
mod request_view;
mod runtime_view;
mod schedule;
mod task_stops;
mod transcript_memo;
mod turn_view;
use super::history_space::{Cause, HistoryNotice};
pub(in crate::app) use crate::launch_form::effort_label;
use composer_view::{SessionControls, send_changes_control};
pub(in crate::app) use last_run::LastRun;
use model_picker::*;
pub(super) use model_picker::{
    MODEL_LIST, advertised_default, default_display_parts, model_choice_label,
};
pub(in crate::app) use model_picker::{ModelCatalogs, resolve_model_label};
pub(super) use request_view::highlighted_answer;
#[cfg(test)]
pub(super) use request_view::{RequestCard, RequestSurface};
pub(super) use schedule::{ScheduleStop, stop_prompt};
pub(in crate::app) use schedule::{
    changes_at as schedule_changes_at, row_headline as schedule_row_headline,
};
pub(super) use task_stops::TaskStops;
pub(super) use transcript_memo::{DirtyTranscript, TranscriptMemo};

#[derive(Clone, Copy)]
enum ViewTransition<'a> {
    Idle,
    FirstStart,
    /// A new provider is starting on the conversation of one that stopped.
    Resuming,
    CheckingAccountUsage,
    /// The daemon is choosing which account a new conversation starts on.
    ChoosingAccount,
    PreparingAutomaticDraft,
    /// The conversation is moving to another account, named where known.
    MovingAccount {
        account: Option<&'a str>,
        /// The message in the composer that asked for the move, which is
        /// sent once it is done.
        send: Option<PendingSend>,
    },
    /// Attaching to the conversation again.
    Connecting {
        /// The reader writes on in the message box meanwhile, where no message
        /// waits for it. See [`Cagents::start_keeps_draft`].
        writes: bool,
    },
    /// The conversation's agent is connecting while its page is there to read
    /// and its message box to write in. See [`Cagents::chat_opens_to_page`].
    ConnectingToPage {
        provider: Provider,
        /// A message waits to go once it has, and is fixed until then.
        sends: bool,
        /// It has, and takes over once the file being attached is in.
        attaching: Option<Attaching>,
        /// There is more to the conversation than its page, which its agent
        /// reads first.
        long: bool,
        /// It began too lately to say anything of it.
        quiet: bool,
    },
    /// The conversation is going back to its terminal.
    Returning,
    Closing,
    WaitingForWorkspace,
    SessionChange,
}

/// What a file on its way into a draft still needs.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Attaching {
    /// The person has the file chooser open.
    Choice,
    Loading,
}

/// A message waiting for its conversation to move to another account.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PendingSend {
    Waiting,
    /// The person cancelled it; the move may still answer that it went ahead.
    Cancelling,
}

impl ViewTransition<'_> {
    /// Whether what the pane is in the middle of keeps it from taking
    /// anything, its draft included.
    fn holds_pane(&self) -> bool {
        !matches!(
            self,
            Self::Idle | Self::ConnectingToPage { sends: false, .. }
        )
    }

    /// Whether it keeps the draft as it is too. What the draft holds stays
    /// readable and copyable then.
    fn holds_draft(&self) -> bool {
        self.holds_pane() && !matches!(self, Self::Connecting { writes: true })
    }
}

impl From<Option<&Phase>> for ViewTransition<'_> {
    fn from(phase: Option<&Phase>) -> Self {
        match phase {
            None => Self::Idle,
            Some(Phase::SavingDraft { .. }) => Self::FirstStart,
            Some(Phase::SavingHistoryResume(_)) => Self::Resuming,
            Some(Phase::Starting(attempt)) if attempt.intent == chat::Intent::Resume => {
                Self::Resuming
            }
            Some(Phase::Starting(attempt)) if attempt.recovery.is_some() => Self::MovingAccount {
                account: None,
                send: attempt
                    .recovery
                    .as_ref()
                    .and_then(|recovery| recovery.submit.as_ref())
                    .map(|send| {
                        if send.cancelled.is_some() {
                            PendingSend::Cancelling
                        } else {
                            PendingSend::Waiting
                        }
                    }),
            },
            Some(Phase::Starting(attempt))
                if matches!(
                    attempt.intent,
                    chat::Intent::Start | chat::Intent::RetryStart
                ) =>
            {
                Self::FirstStart
            }
            Some(Phase::Starting(_)) => Self::Connecting { writes: false },
            Some(Phase::Returning { .. }) => Self::Returning,
            Some(Phase::Closing { .. }) => Self::Closing,
        }
    }
}

impl From<bool> for ViewTransition<'_> {
    fn from(transitioning: bool) -> Self {
        if transitioning {
            Self::SessionChange
        } else {
            Self::Idle
        }
    }
}

/// What takes a page's agent so long.
fn connecting_words(provider: Provider, long: bool) -> Cow<'static, str> {
    if long {
        "Reading a long conversation…".into()
    } else {
        format!("Connecting to {}…", provider.label()).into()
    }
}

/// What a pane in the middle of `transition` says it is doing. A message
/// waiting for its conversation to move to another account can be taken
/// back until the move is done.
fn transition_status(transition: ViewTransition<'_>, card: CardId) -> Element<'static, Message> {
    let text = match transition {
        ViewTransition::CheckingAccountUsage => "Checking usage on other accounts…".into(),
        ViewTransition::ChoosingAccount => "Choosing an account for this chat…".into(),
        ViewTransition::FirstStart => "Starting this chat…".into(),
        ViewTransition::PreparingAutomaticDraft => "Preparing to send on another account…".into(),
        ViewTransition::MovingAccount {
            send: Some(PendingSend::Cancelling),
            ..
        } => "Cancelling…".into(),
        ViewTransition::MovingAccount { account, send } => format!(
            "Moving this chat to {}{}…",
            account.unwrap_or("another account"),
            if send.is_some() {
                " before sending your message"
            } else {
                ""
            },
        ),
        ViewTransition::Connecting { .. } => "Connecting to this chat…".into(),
        ViewTransition::ConnectingToPage {
            provider,
            sends,
            attaching,
            long,
            quiet: _,
        } => {
            let words = connecting_words(provider, long);
            let provider = provider.label();
            match attaching {
                _ if sends => format!("Your message is sent once {provider} connects."),
                Some(Attaching::Choice) => {
                    format!("Finish choosing a file, or cancel it, to connect to {provider}.")
                }
                Some(Attaching::Loading) => {
                    format!("{provider} connects once your file has loaded.")
                }
                None => words.into_owned(),
            }
        }
        ViewTransition::Resuming => "Resuming chat…".into(),
        ViewTransition::Returning => "Opening this chat in a terminal…".into(),
        ViewTransition::Closing => "Closing this chat…".into(),
        ViewTransition::WaitingForWorkspace => WAITING_FOR_WORKSPACE.into(),
        _ => "Updating this chat…".into(),
    };
    let send = match transition {
        ViewTransition::CheckingAccountUsage
        | ViewTransition::ChoosingAccount
        | ViewTransition::PreparingAutomaticDraft => Some(PendingSend::Waiting),
        ViewTransition::MovingAccount {
            send: Some(send), ..
        } => Some(send),
        ViewTransition::ConnectingToPage { sends: true, .. } => Some(PendingSend::Waiting),
        ViewTransition::WaitingForWorkspace
        | ViewTransition::ConnectingToPage {
            attaching: Some(Attaching::Choice),
            ..
        } => return body(text),
        _ => None,
    };
    let mut row = widget::row::with_capacity(3)
        .push(crate::ui_controls::activity_spinner(
            f32::from(design::ROW_ICON_SIZE),
            design::accent_color,
        ))
        .push(
            design::body(text)
                .wrapping(iced::widget::text::Wrapping::Word)
                .width(Length::Fill),
        );
    // Once cancelled, the move's answer is all that is left to wait for.
    if send == Some(PendingSend::Waiting) {
        row = row.push(
            crate::ui_controls::button::secondary("Cancel")
                .on_press(action(Action::CancelAutomaticSend(card))),
        );
    }
    row.spacing(step::GAP_S).align_y(Alignment::Center).into()
}

/// Bind a link to the surface that rendered it, before another pane, project,
/// or child conversation can become selected.
pub(super) fn capture_document_link(
    message: Message,
    target: Target,
    document: &Option<PathBuf>,
) -> Message {
    match message {
        Message::ChatUi(Action::OpenDocument(found, raw)) if found == target => {
            action(Action::OpenDocumentFrom(target, document.clone(), raw))
        }
        Message::ChatUi(Action::OpenSharedDocument(found, raw)) if found == target => action(
            Action::OpenDocumentFrom(target, document.clone(), raw.to_string()),
        ),
        message => message,
    }
}

pub(super) fn body<'a>(text: impl Into<Cow<'a, str>> + 'a) -> Element<'a, Message> {
    body_text(text).into()
}

/// The room a scroll area leaves around its content for the focus ring of a
/// [`copied_body`], which it would cut off otherwise: the ring stands 3 pixels
/// off the text.
pub(super) const FOCUS_RING_ROOM: f32 = space::XS;

/// [`body`] that nothing else copies, such as a path or a rule: Tab stops on
/// it, for Ctrl+A and Ctrl+C. At the edge of a scroll area it needs
/// [`FOCUS_RING_ROOM`].
pub(super) fn copied_body<'a>(text: impl Into<Cow<'a, str>> + 'a) -> Element<'a, Message> {
    body_text(text).focus_stop(true).into()
}

fn body_text<'a>(text: impl Into<Cow<'a, str>> + 'a) -> widget::SelectableText<'a> {
    widget::selectable_text(text)
        .font(design::interface_font())
        .size(design::text_body())
        .width(Length::Fill)
}

fn transcript_body(text: impl Into<String>, target: Target) -> Element<'static, Message> {
    widget::container(selectable_prose::plain(
        text,
        design::text_transcript(),
        design::chat_font(),
        target,
    ))
    .width(Length::Fill)
    .into()
}

/// The exchanges [`Runtime::transcript_preview`] draws, from the end.
const PREVIEW_TURNS: usize = 8;

/// The composer's own line height and inner padding.
///
/// Named because the composer's height is computed from the draft rather than
/// fixed, so the two have to agree with what the editor draws.
/// iced's default line height, 1.4 em, at the editor's prose size.
fn composer_line_height() -> f32 {
    composer_line_height_at(design::text_transcript())
}
fn composer_line_height_at(size: f32) -> f32 {
    size * 1.4
}
/// Where the composer's glyphs and captions start: the `+` glyph, and the
/// suggestion hint and footer aligned beneath it.
const COMPOSER_PADDING: f32 = COMPOSER_TOOLBAR_PADDING
    + design::list::glyph_inset(design::PRIMARY_CONTROL_SIZE, design::ROW_ICON_SIZE);
/// The controls' inset from the composer's sides, the same as from its foot,
/// so the hover square of `+` or send sits evenly in the composer's corner,
/// concentric with it.
const COMPOSER_TOOLBAR_PADDING: f32 = space::XS;
/// The editor's vertical inset in the composer row.
///
/// A single line of text is then as tall as a control with a small margin on
/// either side, so the row is no taller than its buttons need.
/// Text taller than its controls keeps the small margin.
fn composer_inset_y() -> f32 {
    composer_inset_y_at(design::text_transcript())
}
fn composer_inset_y_at(size: f32) -> f32 {
    let line = composer_line_height_at(size);
    ((design::PRIMARY_CONTROL_SIZE + 2.0 * space::XS - line) / 2.0).max(space::XS)
}
/// The most lines of a draft shown at once.
const COMPOSER_LINES: f32 = 12.0;
/// The share of its pane a draft in larger text may take, so that a long one
/// leaves the transcript the rest.
const COMPOSER_SHARE: f32 = 0.4;
/// How tall [`COMPOSER_LINES`] of a draft are at `size`.
fn composer_lines_ceiling(size: f32) -> f32 {
    COMPOSER_LINES * composer_line_height_at(size) + 2.0 * composer_inset_y_at(size)
}
/// The tallest a draft at `size` grows in a pane `pane_height` tall. Larger
/// text gets more room than the default size does only up to its share of the
/// pane.
fn composer_ceiling(size: f32, pane_height: f32) -> f32 {
    let default = composer_lines_ceiling(design::TEXT_TRANSCRIPT);
    composer_lines_ceiling(size).min((pane_height * COMPOSER_SHARE).max(default))
}
/// How far a scrolled draft runs on into the editor's vertical inset (#2824):
/// up to the composer's border, never over it.
fn composer_text_reach() -> f32 {
    composer_inset_y() - design::BORDER_WIDTH
}
/// The height of an attachment's chip, an image's or a file's.
const ATTACHMENT_CHIP: f32 = 40.0;
/// How tall a picture above the message is, and the widest and narrowest it
/// is drawn. One of other proportions is whole within that.
pub(super) const PICTURE_HEIGHT: f32 = 96.0;
pub(super) const PICTURE_WIDTH: f32 = 240.0;
const PICTURE_LEAST_WIDTH: f32 = 48.0;
/// What the new-chat box holds besides its message: its project, its
/// controls and the room around them.
const BOX_CONTROLS: f32 = 140.0;
/// How tall the box can be when it shows a second row of pictures.
const BOX_WITH_TWO_PICTURE_ROWS: f32 = 480.0;
/// The side of an image chip's thumbnail, inset in the chip.
const ATTACHMENT_THUMBNAIL: f32 = ATTACHMENT_CHIP - 2.0 * ATTACHMENT_THUMBNAIL_INSET;
const ATTACHMENT_THUMBNAIL_INSET: f32 = 4.0;
/// The most characters of a name a chip shows before it fades out.
const ATTACHMENT_NAME_LIMIT: usize = 32;
/// The × in a tile's corner.
const ATTACHMENT_CLOSE: f32 = 18.0;

/// The keyboard's stop on the tray's `index`th attachment.
pub(super) fn attachment_tile_id(card: CardId, index: usize) -> iced::widget::Id {
    card_control_id(card, &format!("chat-attachment-{index}"))
}

/// What scrolls the pictures above the new-chat box's message.
pub(super) fn pictures_id(card: CardId) -> iced::widget::Id {
    card_control_id(card, "chat-pictures")
}

/// The keyboard's stop on the draft's `index`th quote.
pub(super) fn quote_tile_id(card: CardId, index: usize) -> iced::widget::Id {
    card_control_id(card, &format!("chat-quote-{index}"))
}

/// The keyboard's stop on the `occurrence`th chip of the image whose
/// reference is numbered `reference`, standing in the draft's text. It
/// follows the image rather than its place among the attachments, so a chip
/// keeps its focus when an image before it goes.
pub(super) fn inline_chip_id(card: CardId, reference: u64, occurrence: usize) -> iced::widget::Id {
    card_control_id(card, &format!("chat-image-chip-{reference}-{occurrence}"))
}

/// Whether the tray shows `attachment` as a picture that opens, rather than
/// a file's chip.
pub(super) fn is_image_attachment(attachment: &Attachment) -> bool {
    attachment.reference.is_some()
        || attachment
            .path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| {
                chat::IMAGE_EXTENSIONS
                    .iter()
                    .any(|known| extension.eq_ignore_ascii_case(known))
            })
}

/// The name an attachment goes by: an image by the `[Image N]` reference the
/// message holds for it, a file by its own name.
pub(super) fn attachment_title(attachment: &Attachment) -> String {
    if attachment.reference.is_none() && clipboard_image::is_pasted(&attachment.path) {
        "Pasted image".to_owned()
    } else {
        attachment.label()
    }
}

/// A file's name without its extension, and its type as a reader names it,
/// such as `XLSX`, so a chip that fades a long name still says what kind of
/// file it is. A name without a plain extension has no type to name.
pub(super) fn file_name_and_type(name: &str) -> (&str, Option<String>) {
    match name.rsplit_once('.') {
        Some((stem, extension))
            if !stem.is_empty()
                && (1..=8).contains(&extension.len())
                && extension.chars().all(|c| c.is_ascii_alphanumeric()) =>
        {
            (stem, Some(extension.to_ascii_uppercase()))
        }
        _ => (name, None),
    }
}

/// A file attached by its path, as a chip: a file glyph, the name, faded
/// when long, and its type. `trailing` is the room kept at its end, as for
/// the composer's ×.
fn file_chip<'a>(name: &str, trailing: f32) -> widget::Container<'a, Message, cosmic::Theme> {
    file_chip_face(name, trailing).class(design::surface(
        Some(design::sunken),
        [design::RADIUS_S; 4],
        true,
    ))
}

/// A file chip's glyph, name and type, laid out without its surface, for a
/// chip that draws its own, such as one that opens the file.
fn file_chip_face<'a>(name: &str, trailing: f32) -> widget::Container<'a, Message, cosmic::Theme> {
    let (stem, kind) = file_name_and_type(name);
    let mut row = vec![
        crate::ui_controls::passive_icon(Icon::TextFile, design::ROW_ICON_SIZE),
        crate::ui_controls::FadeText::caption(stem.to_owned())
            .limit(ATTACHMENT_NAME_LIMIT)
            .into(),
    ];
    if let Some(kind) = kind {
        row.push(design::caption(kind).into());
    }
    widget::container(
        widget::row::with_children(row)
            .spacing(step::GAP_XS)
            .align_y(Alignment::Center),
    )
    .padding(iced::Padding::from([0.0, step::GAP_S]).right(trailing))
    .height(Length::Fixed(ATTACHMENT_CHIP))
    .align_y(iced::alignment::Vertical::Center)
}

/// What pressing a quote's chip does.
fn quote_tip(open: bool) -> &'static str {
    if open {
        "Hide it"
    } else {
        "Show what is quoted"
    }
}

/// Quoted lines, folded: a glyph, the file, which lines and of what, and
/// whether they are shown. `trailing` is the room kept at its end, as for the
/// composer's ×.
fn quote_chip_face<'a>(
    quote: &quotes::Quote,
    open: bool,
    trailing: f32,
) -> widget::Container<'a, Message, cosmic::Theme> {
    // A long path keeps its end, which names the file, and fades in.
    let path = quote.path().to_owned();
    let icon = match quote.subject() {
        Quoted::Lines => Icon::Diff,
        Quoted::Discussion => Icon::Comment,
        Quoted::Checks => Icon::Error,
    };
    let chevron = if open {
        Icon::ChevronDown
    } else {
        Icon::ChevronRight
    };
    widget::container(
        widget::row::with_children(vec![
            crate::ui_controls::passive_icon(icon, design::ROW_ICON_SIZE),
            crate::ui_controls::FadeText::caption(path)
                .font(design::transcript_name_font())
                .class(cosmic::theme::Text::Default)
                .edge(crate::ui_controls::FadeEdge::Start)
                .limit(ATTACHMENT_NAME_LIMIT)
                .into(),
            crate::ui_controls::FadeText::caption(quote.place())
                .limit(ATTACHMENT_NAME_LIMIT)
                .class(cosmic::theme::Text::Custom(design::muted_text))
                .into(),
            crate::ui_controls::passive_icon(chevron, design::COMPACT_ICON_SIZE),
        ])
        .spacing(step::GAP_XS)
        .align_y(Alignment::Center),
    )
    .padding(iced::Padding::from([0.0, step::GAP_S]).right(trailing))
    .height(Length::Fixed(ATTACHMENT_CHIP))
    .align_y(iced::alignment::Vertical::Center)
}

/// The most lines of an opened quote seen at once; the rest scroll.
const QUOTE_LINES_SHOWN: f32 = 10.0;

/// An opened quote: its first line, which the chip shortens, then its lines as
/// its comparison colours them. `id` names their scroll position. Those of a
/// sent message are the transcript's block `sent`, where Find looks in them
/// too; a draft's stand on their own.
fn quoted_lines(
    id: iced::advanced::widget::Id,
    target: Target,
    quote: &quotes::Quote,
    sent: Option<(u64, Option<&str>)>,
) -> Element<'static, Message> {
    let theme = cosmic::theme::active();
    let highlight = quote.highlight(
        design::added_text(&theme).color,
        design::removed_text(&theme).color,
    );
    let size = iced::Pixels(design::text_body());
    let font = syntax_fences::CodeBlock::FONT;
    let code = match sent {
        Some((identity, find)) => prose::code_text(
            quote.code().clone(),
            Some(highlight),
            size,
            font,
            target,
            find,
            Some(selectable_prose::Logical::new(identity, 0)),
            None,
            None,
        ),
        None => selectable_prose::text(highlight.all(quote.code()), size, font, target, None),
    };
    // The chip shortens it, and the message says it in full.
    let heading = design::caption(quote.heading())
        .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
        .into();
    let mut lines = vec![heading, code];
    if let Some(note) = quote.note() {
        lines.push(
            design::caption(note.to_owned())
                .class(cosmic::theme::Text::Custom(design::muted_text))
                .into(),
        );
    }
    let lines = widget::column::with_children(lines)
        .spacing(step::GAP_S)
        .padding(design::with_vertical_rail(iced::Padding::from([
            step::GAP_S,
            step::GAP_M,
        ])));
    // Like a tool's output, lines Find marks something in are all in view.
    let found = sent.is_some_and(|(identity, find)| {
        find.is_some() && find_navigation::tool_uncapped(target, identity, quote.code())
    });
    let lines = if found {
        widget::container(lines)
    } else {
        let line = iced::widget::text::LineHeight::default()
            .to_absolute(size)
            .0;
        widget::container(scroll::viewport(widget::scrollable(lines).id(id)))
            .max_height(QUOTE_LINES_SHOWN * line + 2.0 * step::GAP_S)
    };
    lines
        .width(Length::Fill)
        .class(design::surface(
            Some(design::sunken),
            [design::RADIUS_S; 4],
            true,
        ))
        .into()
}

/// The quotes of a message that was written, each a chip that shows its
/// lines beneath, or folds them again. `message` tells this message's lines
/// from another's; to selection and Find they are blocks of `item`.
fn sent_quotes(
    target: Target,
    message: &str,
    item: &str,
    quotes: &[quotes::Quote],
    find: Option<&str>,
    open: Option<usize>,
    toggle: impl Fn(usize) -> Action,
) -> Element<'static, Message> {
    let chips = quotes.iter().enumerate().map(|(index, quote)| {
        let open = open == Some(index);
        crate::interaction::tooltip_above(
            crate::interaction::a11y_target(
                widget::button::custom(quote_chip_face(quote, open, step::GAP_S))
                    .name(quote.name())
                    .class(crate::ui_controls::sunken_control_style())
                    .padding(0)
                    .on_press(action(toggle(index))),
            ),
            quote_tip(open),
        )
    });
    let chips = widget::row::with_children(chips.collect::<Vec<_>>())
        .spacing(step::GAP_S)
        .wrap()
        .vertical_spacing(step::GAP_S)
        .into();
    let lines = open.and_then(|index| Some((index, quotes.get(index)?)));
    let lines = lines.map(|(index, quote)| {
        let id = card_control_id(target.card, &format!("chat-sent-lines-{message}-{index}"));
        let identity = selection::logical_identity(item, &prompt::quote_path(index));
        quoted_lines(id, target, quote, Some((identity, find)))
    });
    widget::container(
        widget::column::with_children(std::iter::once(chips).chain(lines).collect::<Vec<_>>())
            .spacing(step::GAP_XS)
            .align_x(Alignment::End),
    )
    .max_width(PROMPT_MEASURE)
    .into()
}

/// Where an image came from, under its reference: the file it was attached
/// from, or "Pasted image". Nothing where that is already its title.
fn attachment_source(attachment: &Attachment) -> Option<&str> {
    attachment
        .reference
        .as_ref()
        .map(|reference| reference.name.as_str())
        .filter(|name| !name.is_empty())
}

/// An image's thumbnail as a square with sides of `size`, or an image glyph
/// in its place until one is loaded.
fn thumbnail_face(
    thumbnail: Option<&iced::widget::image::Handle>,
    size: f32,
) -> Element<'static, Message> {
    let size = Length::Fixed(size);
    let radius = (design::RADIUS_S - ATTACHMENT_THUMBNAIL_INSET / 2.0).max(2.0);
    match thumbnail {
        Some(handle) => iced::widget::image(handle.clone())
            .width(size)
            .height(size)
            .content_fit(iced::ContentFit::Cover)
            .border_radius([radius; 4])
            .into(),
        None => widget::container(crate::ui_controls::passive_icon(
            Icon::Image,
            design::COMPACT_ICON_SIZE,
        ))
        .center(size)
        .into(),
    }
}

/// An image attachment as one chip: its thumbnail, or an image glyph until
/// one is loaded, beside the reference it goes by and where it came from,
/// each in its own place rather than written over the picture. `trailing`
/// is the room kept at its end, as for the composer's ×.
fn image_chip(
    thumbnail: Option<&iced::widget::image::Handle>,
    title: String,
    source: Option<&str>,
    trailing: f32,
) -> Element<'static, Message> {
    let picture = thumbnail_face(thumbnail, ATTACHMENT_THUMBNAIL);
    let mut names: Vec<Element<'static, Message>> = vec![
        crate::ui_controls::FadeText::caption(title)
            .limit(ATTACHMENT_NAME_LIMIT)
            .into(),
    ];
    if let Some(source) = source {
        names.push(
            crate::ui_controls::FadeText::caption(source.to_owned())
                .limit(ATTACHMENT_NAME_LIMIT)
                .class(cosmic::theme::Text::Custom(design::muted_text))
                .into(),
        );
    }
    widget::container(
        widget::row::with_children(vec![picture, widget::column::with_children(names).into()])
            .spacing(step::GAP_S)
            .align_y(Alignment::Center),
    )
    .padding(
        iced::Padding::from([0.0, ATTACHMENT_THUMBNAIL_INSET]).right(trailing.max(step::GAP_S)),
    )
    .height(Length::Fixed(ATTACHMENT_CHIP))
    .align_y(iced::alignment::Vertical::Center)
    .class(design::surface(
        Some(design::sunken),
        [design::RADIUS_S; 4],
        true,
    ))
    .into()
}

/// An image as a picture above the message, in its own proportions, or the
/// room for one with an image glyph until it is loaded.
fn picture_face(thumbnail: Option<&iced::widget::image::Handle>) -> Element<'static, Message> {
    let width = match thumbnail {
        Some(iced::widget::image::Handle::Rgba { width, height, .. }) if *height > 0 => {
            (PICTURE_HEIGHT * *width as f32 / *height as f32)
                .clamp(PICTURE_LEAST_WIDTH, PICTURE_WIDTH)
        }
        _ => PICTURE_HEIGHT,
    };
    let picture: Element<'static, Message> = match thumbnail {
        Some(handle) => iced::widget::image(handle.clone())
            .width(Length::Fill)
            .height(Length::Fill)
            .content_fit(iced::ContentFit::Contain)
            .border_radius([design::RADIUS_S - design::BORDER_WIDTH; 4])
            .into(),
        None => widget::container(crate::ui_controls::passive_icon(
            Icon::Image,
            design::COMPACT_ICON_SIZE,
        ))
        .center(Length::Fill)
        .into(),
    };
    widget::container(picture)
        .width(Length::Fixed(width))
        .height(Length::Fixed(PICTURE_HEIGHT))
        .padding(design::BORDER_WIDTH)
        .class(design::surface(
            Some(design::sunken),
            [design::RADIUS_S; 4],
            true,
        ))
        .into()
}

/// An image chip in the draft's text: as tall as fits a line of the
/// composer's text with a little air, so a line holding one is no taller
/// than any other.
const INLINE_CHIP_HEIGHT: f32 = 17.0;
/// Its thumbnail, a landscape crop of the image.
const INLINE_THUMBNAIL: (f32, f32) = (22.0, 13.0);
/// Its number's size, and the width each digit takes.
const INLINE_NUMBER_SIZE: f32 = 12.0;
const INLINE_DIGIT: f32 = 7.0;
/// Its ×, a square at its end.
const INLINE_CLOSE: f32 = 15.0;
/// The room at its start, between its thumbnail and number, and before
/// its ×.
const INLINE_INSET: f32 = 2.0;
const INLINE_GAP: f32 = 4.0;

/// How wide an image chip in the text is that shows `number`, with a × or
/// without one in a draft that is fixed.
fn inline_chip_width(number: usize, removable: bool) -> f32 {
    let digits = number.max(1).ilog10() as f32 + 1.0;
    let end = if removable {
        INLINE_GAP / 2.0 + INLINE_CLOSE + 1.0
    } else {
        INLINE_GAP
    };
    INLINE_INSET + INLINE_THUMBNAIL.0 + INLINE_GAP + digits * INLINE_DIGIT + end
}

/// An image chip's face in the text: its thumbnail and the number the
/// message gives it, with room at its end for the × the tile draws there.
fn inline_chip_face(
    thumbnail: Option<&iced::widget::image::Handle>,
    number: usize,
    removable: bool,
) -> Element<'static, Message> {
    let (width, height) = INLINE_THUMBNAIL;
    let picture: Element<'static, Message> = match thumbnail {
        Some(handle) => iced::widget::image(handle.clone())
            .width(Length::Fixed(width))
            .height(Length::Fixed(height))
            .content_fit(iced::ContentFit::Cover)
            .border_radius([3.0; 4])
            .into(),
        None => widget::container(crate::ui_controls::passive_icon(Icon::Image, 12))
            .width(Length::Fixed(width))
            .height(Length::Fixed(height))
            .center_x(Length::Fixed(width))
            .into(),
    };
    let digits = number.max(1).ilog10() as f32 + 1.0;
    let label = widget::text(number.to_string())
        .size(INLINE_NUMBER_SIZE)
        .line_height(iced::widget::text::LineHeight::Absolute(
            INLINE_CHIP_HEIGHT.into(),
        ))
        .wrapping(iced::widget::text::Wrapping::None)
        .width(Length::Fixed(digits * INLINE_DIGIT))
        .align_x(Alignment::Center);
    widget::container(
        widget::row::with_children(vec![picture, label.into()])
            .spacing(INLINE_GAP)
            .align_y(Alignment::Center),
    )
    .padding(iced::Padding::ZERO.left(INLINE_INSET))
    .width(Length::Fixed(inline_chip_width(number, removable)))
    .height(Length::Fixed(INLINE_CHIP_HEIGHT))
    .align_y(iced::alignment::Vertical::Center)
    .class(design::transparent())
    .into()
}

/// An image chip's ×, at its end. Bare until the pointer is on it, as the
/// chip around it is quiet.
fn inline_chip_close<'a>(remove: Option<Message>) -> Element<'a, Message> {
    let Some(remove) = remove else {
        return widget::Space::new().width(0).height(0).into();
    };
    let style = |hovered: bool| {
        move |focused: bool, theme: &cosmic::Theme| {
            let component = &theme.current_container().component;
            let keyboard_focused = focused && !crate::interaction::pointer_pressed_last();
            crate::ui_controls::focus_ring(
                widget::button::Style {
                    background: (hovered && !keyboard_focused)
                        .then(|| iced::Background::Color(design::lift_pressed(theme))),
                    icon_color: Some(if hovered || keyboard_focused {
                        component.on.into()
                    } else {
                        design::muted_icon_color(theme)
                    }),
                    border_radius: 4.0.into(),
                    ..design::button_style()
                },
                focused,
                theme,
            )
        }
    };
    let control = widget::button::custom(
        widget::container(widget::icon(Icon::Close.handle()).size(10))
            .center(Length::Fixed(INLINE_CLOSE)),
    )
    .name("Remove image")
    .padding(0)
    .width(Length::Fixed(INLINE_CLOSE))
    .height(Length::Fixed(INLINE_CLOSE))
    .on_press(remove)
    .class(cosmic::theme::Button::Custom {
        active: Box::new(style(false)),
        disabled: Box::new(move |theme| style(false)(false, theme)),
        hovered: Box::new(style(true)),
        pressed: Box::new(style(true)),
    });
    crate::interaction::tooltip_above(control, "Remove image")
}

/// The tray's small remove button, which sits inside its tile's corner. A
/// fixed draft's tile has none to show, rather than one that does nothing.
fn attachment_close<'a>(remove: Option<Message>) -> Element<'a, Message> {
    let Some(remove) = remove else {
        return widget::Space::new()
            .width(Length::Fixed(ATTACHMENT_CLOSE))
            .height(Length::Fixed(ATTACHMENT_CLOSE))
            .into();
    };
    let style = |hovered: bool| {
        move |focused: bool, theme: &cosmic::Theme| {
            crate::ui_controls::focus_ring(
                widget::button::Style {
                    background: Some(iced::Background::Color(iced::Color {
                        a: if hovered { 0.9 } else { 0.7 },
                        ..iced::Color::BLACK
                    })),
                    border_radius: (ATTACHMENT_CLOSE / 2.0).into(),
                    ..design::button_style()
                },
                focused,
                theme,
            )
        }
    };
    let control = widget::button::custom(
        widget::container(
            widget::icon(Icon::Close.handle())
                .size(10)
                // White on its dark disc in every theme. The container would
                // give the × the theme's own color over the button's.
                .class(cosmic::theme::Svg::Custom(std::rc::Rc::new(|_| {
                    iced::widget::svg::Style {
                        color: Some(iced::Color::WHITE),
                    }
                }))),
        )
        .center(Length::Fixed(ATTACHMENT_CLOSE)),
    )
    .name("Remove attachment")
    .padding(0)
    .width(Length::Fixed(ATTACHMENT_CLOSE))
    .height(Length::Fixed(ATTACHMENT_CLOSE))
    .on_press(remove)
    .class(cosmic::theme::Button::Custom {
        active: Box::new(style(false)),
        disabled: Box::new(move |theme| style(false)(false, theme)),
        hovered: Box::new(style(true)),
        pressed: Box::new(style(true)),
    });
    crate::interaction::tooltip_above(control, "Remove attachment")
}

/// The composer editor's padding: its vertical inset, and its sides with the
/// rail for the vertical scrollbar.
fn composer_editor_padding() -> iced::Padding {
    design::with_vertical_rail(iced::Padding::from([composer_inset_y(), space::XS]))
}
/// How far a composer control sits above the row's foot: centered on a single
/// line of text, and beside the last line of a longer one.
fn composer_control_inset() -> f32 {
    composer_inset_y() + (composer_line_height() - design::PRIMARY_CONTROL_SIZE) / 2.0
}

/// The widest a user's message is drawn.
///
/// Narrower than the measure prose is held to, because a prompt is an aside
/// in the conversation rather than the body of it: keeping it clearly short
/// of the full column is what makes the alternation of asking and answering
/// visible while scrolling.
const PROMPT_MEASURE: f32 = 560.0;

/// The preview height of messages inside coordinating tool cards.
pub(super) const DELIVERY_FOLDED_HEIGHT: f32 = 180.0;
#[cfg(test)]
pub(super) use super::prompt::{NOTICE_CHARS, NOTICE_LINES};

#[cfg(test)]
const MESSAGE_ACTION_HEIGHT: f32 = 24.0;
/// The most characters a footer name shows before it is cut.
const FOOTER_LABEL: usize = 32;
/// The same, in a split pane.
const NARROW_FOOTER_LABEL: usize = 20;
/// The least room a narrow footer draws a name in: about four characters of
/// a caption, enough to tell one account or model from another.
const FOOTER_NAME_LEAST: f32 = 28.0;
/// What the tightest footer keeps for the group at its start: the glyphs of
/// the account, a blocked permission and the schedule, and what they leave of
/// the name of the project a pane works in.
const TIGHT_LEADING_LEAST: f32 = 120.0;
/// What it keeps for the model: the provider's icon and the chevron.
const TIGHT_MODEL_LEAST: f32 =
    2.0 * (design::COMPACT_ICON_SIZE as f32 + CONTROL_PADDING[1]) + step::GAP_XS;
/// What it keeps for the permission mode, enough to tell it by.
const TIGHT_PERMISSIONS_LEAST: f32 = 88.0;
const MESSAGE_ACTION_FOOTER: f32 = 0.0;
/// What one row of the timeline draws: its line box and the padding above
/// and below it. Rows are [`step::GAP_XS`] apart, so this plus that gap is
/// the timeline's pitch.
pub(super) fn timeline_row() -> f32 {
    design::line_transcript() + 2.0 * step::GAP_XS
}

/// How tall a row is taken to be until it is first measured, so a long
/// transcript scrolls without the rows below a mounted one jumping: one
/// timeline row for a line of the timeline, and otherwise its prose, as
/// many lines as its length would fill at `width`, set as answers are.
/// Either way with the room its actions reserve beneath it.
fn row_estimate(item: &chat::Item, rhythm: Rhythm, footer: f32, width: f32) -> f32 {
    let transcript_size = design::text_transcript();
    let drawn = match (rhythm, CachedItem::prose(&item.content)) {
        (Rhythm::Line, _) | (_, None) => timeline_row(),
        (_, Some(body)) => {
            // About half an em a character, on average, at the prose size.
            let per_line = (width / (transcript_size / 2.0)).max(20.0);
            let line = iced::widget::text::LineHeight::default()
                .to_absolute(transcript_size.into())
                .0;
            (body.len() as f32 / per_line).ceil().max(1.0) * line
        }
    };
    drawn + footer
}

/// What a transcript row is to the rows around it, which alone decides the
/// space above it.
///
/// The space is a property of the two rows it separates, never of the group
/// or exchange either belongs to, so a column of timeline rows keeps one
/// pitch whether or not a group boundary, or an item that draws nothing,
/// falls between two of them.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Rhythm {
    /// One line of the timeline: a step, the strip that folds a group of
    /// them, a thought, an agent started or messaged.
    Line,
    /// Something read as a whole: narration, an image.
    Block,
    /// An answer that ends what the agent had to say, which leaves room for
    /// its actions beneath its last line.
    Answer,
    /// The next group of paragraphs in the same logical message, and whether
    /// it is the end of an answer.
    Continuation {
        seam: logical_prose::Seam,
        answer: bool,
    },
    /// What sets itself apart: a message of the reader's, or a part of the
    /// transcript of its own, such as a failure or the closing line.
    Opening,
}

impl Rhythm {
    /// The space between a row of this kind and a row of `next` drawn
    /// beneath it.
    fn gap(self, next: Rhythm) -> f32 {
        match (self, next) {
            (
                Rhythm::Block | Rhythm::Answer | Rhythm::Continuation { .. },
                Rhythm::Continuation { seam, .. },
            ) => match seam {
                logical_prose::Seam::Paragraph => space::S,
                logical_prose::Seam::Forced => 0.0,
            },
            (_, Rhythm::Opening)
            | (Rhythm::Answer | Rhythm::Continuation { answer: true, .. }, _) => step::GAP_L,
            (Rhythm::Line, Rhythm::Line) => step::GAP_XS,
            _ => step::GAP_M,
        }
    }

    /// How a transcript item draws, by its role, slot and what it holds.
    fn of(item: &chat::Item, slot: turn::Slot, card: bool) -> Self {
        match (&item.content, slot) {
            _ if card => Self::Line,
            (ItemContent::Text { .. }, turn::Slot::Thinking) => Self::Line,
            (ItemContent::Text { .. } | ItemContent::Image { .. }, _) => Self::Block,
            // A compaction boundary divider separates the work before and after
            // compaction with full block breathing room, not tight line pitch.
            (content, _) if chat::is_compacted_notice(content) => Self::Block,
            // A step, or a notice the grouping placed among the prose, is
            // drawn as a step's row.
            _ => Self::Line,
        }
    }
}

/// The loaded transcript keeps row descriptions; only its visible rows create
/// widget trees, and a visible row is kept between frames by retained::kept.
///
/// Existing action footers provide separation. Count that space toward the
/// next semantic boundary instead of adding another gap after an invisible row.
struct VirtualRows<'a> {
    children: Vec<virtualized::Row<'a, Message>>,
    /// The kind of the last row drawn, which the next row's gap is measured
    /// from. A row that draws nothing leaves it as it was.
    last: Option<Rhythm>,
    trailing_footer: f32,
}
impl<'a> VirtualRows<'a> {
    fn new() -> Self {
        Self {
            children: vec![],
            last: None,
            trailing_footer: 0.0,
        }
    }
    /// A part of the transcript of its own, set apart from what is above it.
    fn push(&mut self, row: Element<'a, Message>) -> usize {
        self.append(
            virtualized::Row::once(0, 0, 80.0, None, move || row),
            Some(Rhythm::Opening),
            0.0,
        )
    }
    /// A single-line row on the timeline rhythm (e.g. a turn-state row).
    fn push_line(&mut self, row: Element<'a, Message>) -> usize {
        self.append(
            virtualized::Row::once(0, 0, timeline_row(), None, move || row),
            Some(Rhythm::Line),
            0.0,
        )
    }
    /// A row built now under a key of its own, so its measured height stays
    /// with it as rows are added around it, reached through `aliases` while
    /// it is not drawn.
    fn push_keyed(
        &mut self,
        (key, revision, estimate): (u64, u64, f32),
        aliases: Vec<iced::advanced::widget::Id>,
        rhythm: Rhythm,
        row: Element<'a, Message>,
    ) -> usize {
        let mut row = virtualized::Row::once(key, revision, estimate, None, move || row);
        row.aliases = aliases;
        self.append(row, Some(rhythm), 0.0)
    }
    fn lazy(
        &mut self,
        key: u64,
        revision: u64,
        estimate: f32,
        aliases: Vec<iced::advanced::widget::Id>,
        rhythm: Option<Rhythm>,
        footer: f32,
        build: impl Fn() -> Element<'a, Message> + 'a,
    ) -> usize {
        let mut row = virtualized::Row::new(key, revision, estimate, None, build);
        row.aliases = aliases;
        self.append(row, rhythm, footer)
    }
    /// Lets the newest row also stand for `id`, which draws nothing of its
    /// own.
    fn alias_last(&mut self, id: iced::advanced::widget::Id) {
        if let Some(row) = self.children.last_mut() {
            row.aliases.push(id);
        }
    }
    /// Appends `row`, after the gap its kind takes from the last row drawn.
    /// A row without a kind draws nothing: it takes no gap, and the next row
    /// is spaced from the one before it as if it were not there.
    fn append(
        &mut self,
        mut row: virtualized::Row<'a, Message>,
        rhythm: Option<Rhythm>,
        footer: f32,
    ) -> usize {
        if let (Some(last), Some(next)) = (self.last, rhythm) {
            let gap = (last.gap(next) - self.trailing_footer).max(0.0);
            if gap > 0.0 {
                // A gap is keyed by the row it precedes, so history loaded
                // above it does not hand it another gap's measured height.
                let key = match row.key {
                    0 => self.children.len() as u64,
                    key => key.rotate_left(1) ^ GAP_KEY,
                };
                self.children
                    .push(virtualized::Row::space(key, u64::from(gap.to_bits()), gap));
            }
        }
        let index = self.children.len();
        if row.key == 0 {
            row.key = index as u64;
        }
        self.children.push(row);
        if rhythm.is_some() {
            self.last = rhythm;
            self.trailing_footer = footer;
        }
        index
    }
}

#[cfg(test)]
thread_local! {
    /// How many text messages this thread has built a view of.
    pub(super) static TEXT_VIEWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// How many page cards this thread has built a view of.
    pub(super) static PAGE_CARD_VIEWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// How many virtual row descriptors this thread has submitted to chat pane views.
    static TRANSCRIPT_ROWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// How many times a retained main transcript rebuilt its `'static` shell.
    static TRANSCRIPT_SUBTREE_RETAINED_BUILDS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    /// How many times a retained main transcript ran its layout builder.
    static TRANSCRIPT_SUBTREE_LAYOUT_BUILDS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(super) fn transcript_subtree_retained_builds() -> usize {
    TRANSCRIPT_SUBTREE_RETAINED_BUILDS.with(std::cell::Cell::get)
}

#[cfg(test)]
pub(super) fn transcript_subtree_layout_builds() -> usize {
    TRANSCRIPT_SUBTREE_LAYOUT_BUILDS.with(std::cell::Cell::get)
}

/// Compares two `Rc` allocations by pointer identity while keeping the
/// allocation strongly pinned so ABA reuse is structurally impossible.
struct RcIdentity<T: ?Sized>(std::rc::Rc<T>);

impl<T: ?Sized> Clone for RcIdentity<T> {
    fn clone(&self) -> Self {
        Self(std::rc::Rc::clone(&self.0))
    }
}

impl<T: ?Sized> PartialEq for RcIdentity<T> {
    fn eq(&self, other: &Self) -> bool {
        std::rc::Rc::ptr_eq(&self.0, &other.0)
    }
}

impl<T: ?Sized> Eq for RcIdentity<T> {}

/// Compares two `Arc` allocations by pointer identity while keeping the
/// allocation strongly pinned so ABA reuse is structurally impossible.
struct ArcIdentity<T: ?Sized>(Arc<T>);

impl<T: ?Sized> Clone for ArcIdentity<T> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<T: ?Sized> PartialEq for ArcIdentity<T> {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl<T: ?Sized> Eq for ArcIdentity<T> {}

/// Dependency key for the retained chat transcript subtree.
///
/// While this key compares equal across frames, `RetainedSubtree` skips
/// building the transcript wrapper, diffing its widget tree, sweeping its
/// named states (`Tree::take_all_named()`), and running `Anchored::layout` /
/// `virtualized::Column::layout`.
///
/// Reference-counted inputs (`descriptors`, `aliases`, `selection_catalog`,
/// `selection_bookmark`) compare by pointer identity via [`RcIdentity`] /
/// [`ArcIdentity`], keeping strong references pinned in the key so allocator
/// ABA reuse is structurally impossible.
#[derive(Clone, PartialEq, Eq)]
enum TranscriptSubtreeKey {
    Hidden,
    Main(Box<MainTranscriptKey>),
}

#[derive(Clone, PartialEq, Eq)]
struct MainTranscriptKey {
    target: Target,
    stamp: virtualized::DescriptorStamp,
    descriptors: RcIdentity<Vec<virtualized::Descriptor>>,
    theme_hash: u64,
    has_header_above: bool,
    transcript_clearance_bits: u32,
    under_toggle: bool,
    follow_end: bool,
    aliases: RcIdentity<scroll::Aliases>,
    restoration_pending: bool,
    preparing_hash: u64,
    find_intent_epoch: u64,
    history_pages: scroll::Pages,
    history_pivot: Option<scroll::Pivot>,
    history_unloaded: (u32, u32),
    history_landing: Option<String>,
    history_answer: Option<String>,
    history_window_layout: Option<HistoryLayout>,
    history_awaiting_navigation: bool,
    history_covered_bits: u32,
    scroll_memory_revision: u64,
    selection_catalog: Option<ArcIdentity<selection::Catalog>>,
    selection_document: find_navigation::DocumentEpoch,
    selection_building: bool,
    selection_bookmark: RcIdentity<std::cell::RefCell<selection::Bookmark>>,
    transitioning: bool,
}

/// Shared wrapper inputs for the retained main transcript shell so both the
/// `'static` retained tree and its frame-scoped layout companion construct the
/// exact same 7-layer widget hierarchy without duplicating wrapper state.
struct MainTranscriptShell {
    target: Target,
    evictions: u64,
    padding: iced::Padding,
    follow_end: bool,
    aliases: std::rc::Rc<scroll::Aliases>,
    observed_scroll: scroll::Observations,
    scroll_memory: scroll::Memory,
    restoration_pending: bool,
    preparing: HashSet<Cow<'static, str>>,
    find_intent: Option<find_navigation::Intent>,
    history: scroll::History<'static>,
    catalog: Option<Arc<selection::Catalog>>,
    request_context: Option<selection::RequestContext>,
    bookmark: std::rc::Rc<std::cell::RefCell<selection::Bookmark>>,
    menu_link: selection::MenuLink,
}

impl MainTranscriptShell {
    fn wrap<'a>(&self, column: Element<'a, Message>) -> Element<'a, Message> {
        let transcript = widget::container(
            widget::container(column)
                .padding(self.padding)
                .width(Length::Fill)
                .max_width(super::layout::READING_COLUMN),
        )
        .center_x(Length::Fill);
        crate::ui_memory::gate(crate::context_tree::keep(
            (self.target, self.evictions, None::<String>),
            selection::with_menu(
                selection::transcript_virtualized(
                    scroll::transcript_observed_with_aliases(
                        transcript,
                        self.target,
                        None,
                        Vec::new(),
                        self.follow_end,
                        self.aliases.clone(),
                        self.observed_scroll.clone(),
                        self.scroll_memory.clone(),
                        self.restoration_pending,
                        self.preparing.clone(),
                        self.find_intent.clone(),
                        self.history.clone(),
                    ),
                    self.target,
                    None,
                    self.catalog.clone(),
                    self.request_context,
                    self.bookmark.clone(),
                    self.menu_link.clone(),
                ),
                self.target,
                self.bookmark.clone(),
                self.menu_link.clone(),
            ),
        ))
    }
}

fn transcript_theme_hash(
    theme: &cosmic::Theme,
    dark: bool,
    syntax_theme: crate::settings::SyntaxTheme,
    surface_scale: f32,
) -> u64 {
    use std::hash::{Hash, Hasher};
    let cosmic = theme.cosmic();
    let mut hasher = crate::fingerprint::hasher();
    dark.hash(&mut hasher);
    cosmic.is_high_contrast.hash(&mut hasher);
    syntax_theme.hash(&mut hasher);
    surface_scale.to_bits().hash(&mut hasher);
    fn hash_color(c: iced::Color, h: &mut impl Hasher) {
        c.r.to_bits().hash(h);
        c.g.to_bits().hash(h);
        c.b.to_bits().hash(h);
        c.a.to_bits().hash(h);
    }
    hash_color(cosmic.bg_color().into(), &mut hasher);
    hash_color(cosmic.on_bg_color().into(), &mut hasher);
    hash_color(cosmic.primary_container_color().into(), &mut hasher);
    hash_color(cosmic.secondary_container_color().into(), &mut hasher);
    hash_color(cosmic.accent_color().into(), &mut hasher);
    hasher.finish()
}

/// Sets a gap's key apart from the key of the row it precedes.
const GAP_KEY: u64 = 0x9e37_79b9_7f4a_7c15;
/// The rows standing for unloaded history before and after the window.
const HISTORY_BEFORE_KEY: u64 = 0x6869_7374_6f72_7900;
const HISTORY_AFTER_KEY: u64 = 0x6869_7374_6f72_7901;

/// How many of an exchange's rows a notice at item `at` follows, given the
/// first item each row draws, in drawing order: every row up to the last
/// that holds an item at or before it. A notice with no item follows them
/// all.
fn notice_rows_before(firsts: &[usize], at: Option<usize>) -> usize {
    match at {
        None => firsts.len(),
        Some(at) => firsts
            .iter()
            .rposition(|first| *first <= at)
            .map_or(0, |row| row + 1),
    }
}

/// One row an exchange contributes to the transcript.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum TurnPart {
    /// What was asked: the reader's prompt or a message delivered to the
    /// agent, at this index of the transcript's items.
    Prompt(usize),
    /// The line of a finished exchange's fold, beneath its prompt.
    Worked,
    /// The strip that folds the exchange's steps.
    Steps,
    /// A card for each file the exchange's steps edited, after its strip.
    Edits,
    /// A message to, or launch of, another agent, at this position of the
    /// exchange's prose.
    Card(usize),
    /// An answer, a thought, an image or a step the grouping did not
    /// recognize, at this position of the exchange's prose.
    Prose(usize),
    /// Pictures one after another, drawn as one gallery: `len` of them from
    /// position `start` of the exchange's prompt, or of its prose.
    Gallery {
        prompt: bool,
        start: usize,
        len: usize,
    },
    /// Attached files one after another in a prompt, drawn as one wrapping
    /// group of chips: `len` of them from position `start` of the exchange's
    /// prompt.
    AttachedFiles { start: usize, len: usize },
}

/// Where one item of an exchange is drawn.
#[derive(Clone, Copy)]
enum Placement<'a> {
    /// A row of the exchange, with the prepared body it draws from, which a
    /// prompt and the step strip may lack.
    Row(TurnPart, Option<&'a CachedItem>),
    /// An item that draws no row of its own: a delivery or message still
    /// being prepared, or a step shown as a failure rather than on the strip.
    Unplaced(&'a chat::Item),
    /// An item under a closed fold, out of view until the fold's line opens
    /// it: addressed as an unplaced item is, but neither drawn nor selected.
    Folded(&'a chat::Item),
}

/// About how tall a gallery of `pictures` is in a column `content_width`
/// wide, before it is drawn; the reader's own are within their bubble.
fn gallery_height(pictures: &[&chat::Item], content_width: f32, from_reader: bool) -> f32 {
    if from_reader {
        images::tiles::height(
            pictures,
            content_width.min(PROMPT_MEASURE) - 2.0 * step::GAP_M,
        ) + 2.0 * step::GAP_S
    } else {
        images::tiles::height(pictures, content_width)
    }
}

/// The bubble a user's message is drawn in: the accent wash, or an outline
/// for an attachment, held to [`PROMPT_MEASURE`].
///
/// A message long enough to fold takes the whole measure, so showing more or
/// less of it changes only its height; any other sizes to what it holds.
/// Either way the bubble's width is never fluid. A fluid child, such as the
/// fold's full-width disclosure row, would otherwise make the bubble, and the
/// row it sits in, fill the transcript, and the bubble would lose its anchor
/// on the right.
fn user_bubble<'a>(
    body: Element<'a, Message>,
    attachment: bool,
    folds: bool,
) -> Element<'a, Message> {
    widget::container(body)
        .class(design::surface(
            (!attachment).then_some(design::accent_wash),
            [design::RADIUS_M; 4],
            attachment,
        ))
        .padding([step::GAP_S as u16, step::GAP_M as u16])
        .width(if folds {
            Length::Fixed(PROMPT_MEASURE)
        } else {
            Length::Shrink
        })
        .max_width(PROMPT_MEASURE)
        .into()
}

const MESSAGE_ACTION_PADDING: [f32; 2] = [2.0, 6.0];
/// How far beneath a message its pill floats.
const MESSAGE_ACTION_GAP: f32 = 2.0;
/// How far from a message its pill reaches.
const MESSAGE_ACTION_REACH: f32 =
    MESSAGE_ACTION_GAP + 2.0 * MESSAGE_ACTION_PADDING[0] + design::COMPACT_CONTROL_SIZE;
// Beneath an open row's detail, the pill stays within the row's card.
const _: () = assert!(MESSAGE_ACTION_REACH <= step::DETAIL_FOOT);
/// How far within the pill its first icon is drawn.
pub(super) const MESSAGE_ACTION_INSET: f32 = MESSAGE_ACTION_PADDING[1]
    + design::list::glyph_inset(design::COMPACT_CONTROL_SIZE, design::COMPACT_ICON_SIZE);

/// Floating copy & timestamp pill revealed at `place` by a message on
/// hover, keyboard focus, or while `pinned` (e.g. showing copy feedback) —
/// without reserving dead vertical space that would inflate inter-row gaps.
pub(super) fn message_actions<'a>(
    message: Element<'a, Message>,
    actions: Element<'a, Message>,
    place: impl Into<super::hover::Place>,
    pinned: bool,
) -> Element<'a, Message> {
    super::hover::over_under(
        message,
        action_pill(actions),
        pinned,
        place.into(),
        MESSAGE_ACTION_GAP,
    )
}

/// Where the actions of the reader's own message go: before its bubble, or in
/// a narrow pane over the blank middle of the "Show more" line of one that
/// `folds`, and above any other. A step may follow the bubble closely, so with
/// no room above it in view, they take no more than the blank between the two.
fn prompt_actions(folds: bool) -> super::hover::Place {
    use super::hover::{Otherwise, Place};
    Place::Before {
        foot: step::GAP_S,
        otherwise: if folds {
            Otherwise::Corner(step::GAP_M + ROW_CHEVRON_ROOM)
        } else {
            // The inspector toggle is above the end of a chat's first message.
            Otherwise::Above(design::PRIMARY_CONTROL_SIZE + step::GAP_XS)
        },
    }
}
// Above a message of the reader's, the pill stays off what precedes it.
const _: () = assert!(MESSAGE_ACTION_REACH <= step::GAP_L);
/// What the line box of a transcript row leaves blank above its letters.
const LEADING_BLANK: f32 = 4.0;
// Over its lower edge, the pill stays off the words on either side of it.
const _: () =
    assert!(MESSAGE_ACTION_REACH - MESSAGE_ACTION_GAP - step::GAP_S <= step::GAP_M + LEADING_BLANK);

/// What the chevron at the end of a row takes, with the space around it.
const ROW_CHEVRON_ROOM: f32 = 2.0 * step::GAP_S + design::COMPACT_ICON_SIZE as f32;

/// [`message_actions`] for a row of the timeline, which has no room beneath
/// it: at the end of its words, in the `room` its heading has for them. The
/// words fade before them, and its time and chevron stay put.
fn row_actions<'a>(
    row: Element<'a, Message>,
    actions: Element<'a, Message>,
    room: std::rc::Rc<Room>,
    pinned: bool,
) -> Element<'a, Message> {
    let actions = widget::container(action_pill(actions))
        .padding(iced::Padding::from([2.0, 0.0]).left(step::GAP_XS));
    super::hover::over_room(row, actions, room, pinned)
}

fn action_pill(actions: Element<'_, Message>) -> widget::Container<'_, Message, cosmic::Theme> {
    widget::container(actions)
        .padding(MESSAGE_ACTION_PADDING)
        .class(cosmic::theme::Container::custom(|theme| {
            widget::container::Style {
                background: Some(iced::Background::Color(design::floating_fill(theme))),
                border: iced::Border {
                    color: design::hairline(theme),
                    width: design::BORDER_WIDTH,
                    radius: design::RADIUS_S.into(),
                },
                shadow: iced::Shadow {
                    color: iced::Color::from_rgba(0.0, 0.0, 0.0, 0.16),
                    offset: iced::Vector::new(0.0, 2.0),
                    blur_radius: 8.0,
                },
                ..Default::default()
            }
        }))
}

/// Waiting prompts stay within reach without taking over the conversation.
const QUEUE_CEILING: f32 = 180.0;

/// How much of a queue row its words on when the message goes may take,
/// leaving the rest to the message.
const QUEUE_STATUS_SHARE: f32 = 0.45;

/// The padding a status-line control is drawn with.
///
/// The default dropdown padding is sized for a settings page; on a status line
/// it made a caption-height row twice the height of its own text.
pub(super) const CONTROL_PADDING: [f32; 2] = [2.0, 6.0];

/// How far inside the composer's sides the footer row is drawn: where its
/// items' content starts, the composer's glyph inset, less the inset every
/// item carries.
const FOOTER_INSET: f32 = COMPOSER_PADDING - CONTROL_PADDING[1];

/// A status-line item that is not a control, inset as a control's content is.
///
/// Every footer item then starts and ends `CONTROL_PADDING` inside its slot,
/// pressable or not, so the footer can be drawn that much further out and
/// still begin its first glyph beneath the composer's `+`: a picker's hover
/// background takes the inset rather than pushing its glyph inward, and a
/// picker that becomes a plain label once the conversation starts keeps its
/// place.
fn footer_cell<'a>(content: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    widget::container(content).padding(CONTROL_PADDING).into()
}

/// The height of one completion row.
const COMPLETION_ROW: f32 = design::DENSE_ROW_HEIGHT;

/// How tall the completion list is allowed to grow.
///
/// The list sits between the transcript and the composer, so it is bounded:
/// an agent with forty skills must not push the conversation off screen. A
/// whole number of rows before adding the inset that scrolls with them.
const COMPLETION_CEILING: f32 = 7.0 * COMPLETION_ROW;

/// The completion list's inset from its own edge.
const COMPLETION_INSET: f32 = space::XS;
/// The `+` menu's width, which fits a row's name beside a few words of what
/// it does.
const COMPOSER_MENU_WIDTH: f32 = 360.0;
/// The `+` menu's list scrolls past ten rows, where a provider's commands
/// and skills would otherwise cover the conversation.
const COMPOSER_MENU_CEILING: f32 = 10.0 * COMPLETION_ROW;

/// The completion list's scrollable, named so the keyboard can scroll it.
const COMPLETION_LIST: &str = "chat-completion";

/// How tall the pending questions are allowed to grow.
///
/// A question blocks the agent, so it is given room to be read and answered
/// rather than the caption-sized slot it used to share with the composer:
/// past this it scrolls, so three questions at once still leave the
/// transcript and the composer on screen.
pub(super) const REQUEST_CEILING: f32 = 420.0;

/// How tall the material a question refers to is allowed to grow.
///
/// A provider hands over the whole payload it is asking about - a command, a
/// diff, a permission set as JSON - and a screenful of that would bury the
/// answers under it.
const REQUEST_CONTEXT_CEILING: f32 = 160.0;

/// The share of the pane an approval or a plan may take: what it asks about
/// is what the reader is there to read, so it gets most of the pane, and the
/// conversation and the composer keep the rest.
const DECISION_SHARE: f32 = 0.7;

/// The least room an approval or a plan takes, however short the pane: its
/// answers and something of what they are about.
const DECISION_FLOOR: f32 = 320.0;

/// How tall the card of an approval or a plan may grow, in a pane
/// `pane_height` tall. What it asks about scrolls within that, and its
/// answers stay in view.
pub(super) fn request_ceiling(pane_height: f32) -> f32 {
    if pane_height.is_finite() {
        (pane_height * DECISION_SHARE).max(DECISION_FLOOR)
    } else {
        // Measured without a pane, as a test lays a request out.
        600.0
    }
}

/// How close to an end of the transcript counts as having reached it.
///
/// History is asked for by the gesture rather than by a control, so the
/// boundary has to be reachable by a gesture: a wheel notch or a flung scroll
/// settles a few points short of an exact end, and a reader who has plainly
/// arrived at the oldest message they have should not have to nudge the wheel
/// again to be believed.
const PAGE_REACH: f32 = 24.0;
/// The floating jump to the latest activity: its height, and the gap it
/// keeps above the transcript's foot. Together they are the band it covers.
const LATEST_JUMP_HEIGHT: f32 = 28.0;
const LATEST_JUMP_GAP: f32 = space::S;
pub(super) const LATEST_JUMP_BAND: f32 = LATEST_JUMP_HEIGHT + LATEST_JUMP_GAP;
/// The control ID of the floating jump to the latest activity.
pub(super) const LATEST_JUMP: &str = "chat-latest-jump";
/// How many viewport heights before a loaded edge the next page is fetched.
const PREFETCH_SCREENS: f32 = 2.0;

/// The composer editor, drawing no surface of its own.
///
/// The composer is one surface that holds the editor and its controls
/// together, the way a reader sees it. Letting the editor paint its own filled
/// bordered box inside that surface is what produced a box inside a box, which
/// is most of what made the old composer look like stacked slabs.
///
/// Only a high-contrast theme, which marks every focus, rings the draft while
/// it holds keyboard focus, as it rings any text field.
fn composer_editor_style(
    theme: &cosmic::Theme,
    status: iced::widget::text_editor::Status,
) -> iced::widget::text_editor::Style {
    let cosmic = theme.cosmic();
    let focused = matches!(status, iced::widget::text_editor::Status::Focused { .. });
    let border = if focused && cosmic.is_high_contrast {
        iced::Border {
            radius: design::RADIUS_S.into(),
            width: design::BORDER_WIDTH,
            color: design::focused_edge(theme, design::hairline(theme)),
        }
    } else {
        iced::Border::default()
    };
    iced::widget::text_editor::Style {
        background: iced::Background::Color(iced::Color::TRANSPARENT),
        border,
        placeholder: design::field_placeholder_color(theme),
        value: design::field_text_color(theme),
        selection: cosmic.accent.base.into(),
    }
}

/// How much of the footer a chat pane's width affords.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FooterFit {
    /// The account by name and every figure.
    Wide,
    /// A split pane: the account's name is cut first, before the model or
    /// the permission mode, as the pane narrows.
    Narrow,
    /// Narrower still: the account shows as its ring or avatar alone, and the
    /// context ring stands without its figure, which joins the cost in the
    /// ring's tooltip. The model's name takes the room that leaves.
    Tight,
}

impl FooterFit {
    fn for_width(width: f32) -> Self {
        if width >= 600.0 {
            Self::Wide
        } else if width >= 440.0 {
            Self::Narrow
        } else {
            Self::Tight
        }
    }

    /// The most characters a footer name shows before it is cut.
    fn label_limit(self) -> usize {
        match self {
            // The tightest footer names only the model, which is held to the
            // room the rest leave it rather than to a count.
            Self::Wide | Self::Tight => FOOTER_LABEL,
            Self::Narrow => NARROW_FOOTER_LABEL,
        }
    }
}

/// A control in the composer's trailing group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Trailing {
    /// Sends the draft in `mode`, the primary chord's; `alternate` is the
    /// mode the Shift chord reaches instead, if the provider offers one.
    Submit {
        mode: PromptMode,
        alternate: Option<PromptMode>,
    },
    /// Cancels the active turn.
    Stop,
    /// Starts or stops dictating into the draft.
    Dictate,
}

/// The composer's trailing controls, leading edge first.
///
/// A draft gets one submit control, for the first mode on offer: what Enter
/// does. The other mode stays on its chord; a second button beside the first,
/// with its own icon, asked the reader to tell two ways of sending apart
/// before sending anything. With nothing to send there is no submit control,
/// since a disabled Send said nothing a reader could act on.
///
/// Stop shows while the agent works and the draft is empty. Once something is
/// written the draft's own control takes its place: what the reader is about
/// to do is send, and Escape still cancels the turn.
///
/// The microphone holds the very edge because dictation writes into the
/// draft while it listens: Send appears mid-session, and a microphone ahead
/// of it would slide away from a pointer about to stop dictating, leaving
/// Send under it. At the edge it stays put whatever comes and goes beside it.
fn composer_trailing(
    modes: &[PromptMode],
    busy: bool,
    has_draft: bool,
    dictation: bool,
) -> Vec<Trailing> {
    let offered = if has_draft { modes.first() } else { None };
    offered
        .map(|&mode| Trailing::Submit {
            mode,
            alternate: modes.get(1).copied(),
        })
        .into_iter()
        .chain((busy && !has_draft).then_some(Trailing::Stop))
        .chain(dictation.then_some(Trailing::Dictate))
        .collect()
}

/// What sending in [`PromptMode::Queue`] is called: the message goes once the
/// turn is done, or, where that is what the turn is doing, has stopped.
fn queue_verb(stopping: bool) -> &'static str {
    if stopping {
        "Send once it has stopped"
    } else {
        "Send when it's done"
    }
}

/// What an empty composer says it is for, when Enter would send in `mode`
/// and the conversation is `busy` or not, or `stopping`.
fn composer_placeholder(mode: Option<PromptMode>, busy: bool, stopping: bool) -> &'static str {
    match mode {
        // Until the turn a message just sent starts shows, there is no turn
        // in view to steer: what is written next joins it.
        Some(PromptMode::Steer) if busy => "Send while it works",
        Some(PromptMode::Queue) => queue_verb(stopping),
        Some(PromptMode::Send | PromptMode::Steer) | None => "Message",
    }
}

/// What the composer says when it's empty. Nothing can be typed while the
/// conversation changes hands, so it says nothing then. A refused
/// conversation's box, read-only or not, says why it sends nothing, rather
/// than inviting a message that has nowhere to go. Otherwise it names what
/// the field is for.
fn composer_hint(
    transitioning: bool,
    unsendable: Option<blocked_recovery::Unsendable>,
    main_agent: bool,
    mode: Option<PromptMode>,
    busy: bool,
    stopping: bool,
) -> &'static str {
    if transitioning {
        ""
    } else if let Some(unsendable) = unsendable {
        unsendable.placeholder
    } else if main_agent {
        "Message main agent"
    } else {
        composer_placeholder(mode, busy, stopping)
    }
}

/// The key that sends what the composer holds, as `enter_sends` binds it.
fn send_chord(enter_sends: bool) -> String {
    if enter_sends {
        "Enter".to_owned()
    } else {
        format!("{}+Enter", crate::settings::ModifierNames::CURRENT.primary)
    }
}

/// A submit control's icon and its tooltip, whose title is also its name.
///
/// The tooltip shows the chord that presses it, as `enter_sends` binds it,
/// and the Shift chord for `alternate`, the other way to send that has no
/// button of its own. A turn that is `stopping` changes what queueing is
/// called; see [`queue_verb`]. Where pressing it would send nothing, it says why
/// instead (`refusal`), as pressing it does at the composer.
fn submit_control(
    mode: PromptMode,
    alternate: Option<PromptMode>,
    enter_sends: bool,
    stopping: bool,
    refusal: Option<String>,
) -> (Icon, crate::interaction::RichTip<'static>) {
    let command = crate::settings::ModifierNames::CURRENT.primary;
    let primary = send_chord(enter_sends);
    let alternate_chord = format!("{command}+Shift+Enter");
    let verb = match mode {
        PromptMode::Send => "Send message",
        PromptMode::Steer => "Send while it works",
        PromptMode::Queue => queue_verb(stopping),
    };
    let tip = crate::interaction::RichTip::new(verb);
    let tip = match refusal {
        Some(refusal) => tip.note(refusal),
        None => {
            let instead = match alternate {
                Some(PromptMode::Queue) => Some(queue_verb(stopping)),
                Some(PromptMode::Steer) => Some("Send while it works"),
                Some(PromptMode::Send) | None => None,
            };
            let tip = tip.shortcut(primary);
            match instead {
                Some(label) => {
                    tip.row(crate::interaction::TipRow::shortcut(label, alternate_chord))
                }
                None => tip,
            }
        }
    };
    (Icon::Send, tip)
}
/// The submit mode a composer key press asks for, or `None` when the press is
/// ordinary editing.
///
/// `primary` and `alternate` are the modes the send controls accept right now;
/// the chords must reach exactly those and nothing else. The binding is
/// consulted for every key press in the window, so an unfocused composer must
/// not answer for one.
///
/// `enter_sends` decides which key carries the common action. With it on -
/// the default, and what every chat surface a user arrives from does - bare
/// Enter sends and Shift+Enter breaks the line. With it off, Enter and
/// Shift+Enter both break the line and sending moves to the modified chord,
/// which suits composing a long prompt. Either way the modified chord always
/// submits, so a user who learned Ctrl+Enter never loses it, and the
/// alternate mode is reached by adding Shift to that chord rather than by
/// overloading a bare key with two unrelated meanings.
/// `command` is Ctrl everywhere but macOS, where it is Cmd, so a single arm
/// covers both platforms.
/// Whether a key press asks to recall a sent message: `Some(true)` for the
/// older one, `Some(false)` for the newer. Only the bare arrow keys, and only
/// where the caret's line makes the arrow a walk through history rather than
/// through the draft.
fn history_key(
    press: &text_editor::KeyPress,
    recall_older: bool,
    recall_newer: bool,
) -> Option<bool> {
    if !matches!(press.status, text_editor::Status::Focused { .. })
        || press.modifiers.shift()
        || press.modifiers.control()
        || press.modifiers.alt()
        || press.modifiers.command()
    {
        return None;
    }
    match press.key {
        keyboard::Key::Named(keyboard::key::Named::ArrowUp) if recall_older => Some(true),
        keyboard::Key::Named(keyboard::key::Named::ArrowDown) if recall_newer => Some(false),
        _ => None,
    }
}

/// How much of a child's task its row's tooltip says: a task can be a whole
/// prompt.
const TASK_CHARS: usize = 160;
/// How much of a child's name its row and its tooltip say.
pub(super) const CHILD_LABEL_CHARS: usize = 80;
/// How much of a failed child's task, and of its error, a screen reader is
/// told on the control that counts the failures.
const FAILURE_SPOKEN_CHARS: usize = 160;

/// How much of a waiting message is handed to its row to be laid out. One
/// line never shows more, and a hundred entries of sixteen kibibytes each
/// would otherwise be shaped on every layout to draw a line apiece.
const QUEUE_PREVIEW_BYTES: usize = prompt::QUEUE_PREVIEW_BYTES;
/// How much of a waiting message its row shows on hover, and in how many of
/// its lines, so that the tooltip fits on screen.
const QUEUE_HOVER_BYTES: usize = 1200;
const QUEUE_HOVER_LINES: usize = 16;

/// When a waiting message goes to the agent, as its row marks it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QueueTiming {
    NextStep,
    /// At the turn's next step, which waits for the provider to finish
    /// compacting the conversation.
    AfterCompaction,
    /// Already handed to the running turn or provider process, which the agent
    /// reads at its next step; it renders under the unified `"Next step"`
    /// timing label while explaining that it can no longer be taken back.
    WithAgent,
    NextTurn,
    /// Held here while an update waits to be installed.
    AfterUpdate,
    /// Held here until the conversation is on an account with usage.
    WithUsage,
    /// Held here until the conversation is signed in again.
    WithSignIn,
    /// Another's, which the daemon holds until an agent slot is free.
    ForSlot,
    /// Another's, held until the agent's account or model takes work again.
    ForAccess,
    /// Another's, held until the version of cagents that took it is back.
    ForNewer,
    /// Another's, which lets what the reader has queued go first.
    AfterReader,
    /// Held here until the conversation's provider, which stopped, runs
    /// again.
    OnceRunning,
    /// Held here until the conversation's agent has connected.
    OnceConnected,
    /// Held by a stop or a refusal until the reader sends it.
    Held,
    /// Goes by itself once the turn being stopped has.
    AfterStop,
    /// Held for the reader once the turn being stopped has.
    HeldByStop,
    /// Goes in no sooner than a question or approval shown above is answered.
    WaitingForAnswer,
    /// Held until the reader sends or removes it, as the conversation may
    /// already have it.
    Check,
    /// On its way to the agent.
    Leaving,
    /// Asked to go now, a while ago, without the agent taking it.
    Overdue,
    /// On its way back to the composer.
    Returning,
    /// Sent, without the agent confirming it got it.
    Unconfirmed(commands::Standing),
}

impl QueueTiming {
    /// When a message the provider holds goes: as it was queued, unless it
    /// is on its way back, held for the reader, or a Send now under way
    /// says otherwise. That one says it as the queue's heading does: the
    /// message goes at the turn's next step, or is on its way while the
    /// provider has yet to answer or cut the turn short for it. A confirmed
    /// compaction explains why it is still waiting. A stop under way comes
    /// before all of that: `after_stop` says what it leaves the message to.
    fn of_provider_message(
        delivery: chat::QueueDelivery,
        recalling: bool,
        held: bool,
        send_now: Option<chat::SendNow>,
        compacting: bool,
        after_stop: Option<Self>,
    ) -> Self {
        match (delivery, send_now, after_stop) {
            // Already handed to the agent, it goes nowhere else, whatever else is asked.
            (chat::QueueDelivery::WithAgent, _, _) => Self::WithAgent,
            _ if recalling => Self::Returning,
            (_, _, Some(after_stop)) => after_stop,
            (_, Some(send_now), _) if send_now.in_flight() && compacting => Self::AfterCompaction,
            (_, Some(chat::SendNow::Delivering), _) => Self::NextStep,
            (_, Some(chat::SendNow::Requested | chat::SendNow::Stopped), _) => Self::Leaving,
            _ if held => Self::Held,
            (chat::QueueDelivery::NextStep, ..) if compacting => Self::AfterCompaction,
            (chat::QueueDelivery::NextStep, ..) => Self::NextStep,
            (chat::QueueDelivery::NextTurn, ..) => Self::NextTurn,
        }
    }

    /// The glyph a waiting row opens with, or none for one on its way, which
    /// spins, and what it says on hover. A message held for the reader, or
    /// never confirmed, is told apart from one waiting for the turn without
    /// hovering it.
    fn mark(self) -> (Option<Icon>, &'static str) {
        match self {
            Self::NextStep => (Some(Icon::Send), "Goes in at the agent's next step"),
            Self::AfterCompaction => (
                Some(Icon::Send),
                "Waiting for the agent to finish compacting the chat",
            ),
            Self::WithAgent => (
                Some(Icon::Send),
                "With the agent, which reads it at its next step; it can't be taken back",
            ),
            Self::NextTurn => (Some(Icon::Pending), "Sent when this turn ends"),
            Self::AfterUpdate => (
                Some(Icon::Pending),
                "Sent once the update is installed or called off",
            ),
            Self::WithUsage => (
                Some(Icon::Pending),
                "Sent once this chat's account has usage, or it moves to one that has",
            ),
            Self::WithSignIn => (
                Some(Icon::AgentWaiting),
                "Sent once you sign in again, or with Send now",
            ),
            Self::ForSlot => (Some(Icon::Pending), "Sent once an agent slot is free"),
            Self::ForAccess => (
                Some(Icon::Pending),
                "The agent can't take work now. Sent once it can",
            ),
            Self::ForNewer => (
                Some(Icon::Pending),
                "This, or a message ahead of it, needs a newer version of cagents. It's sent once you update.",
            ),
            Self::AfterReader => (
                Some(Icon::Pending),
                "Sent once the messages you queued have gone",
            ),
            Self::OnceRunning => (
                Some(Icon::Pending),
                "Sent once this chat's agent is running again",
            ),
            Self::OnceConnected => (
                Some(Icon::Pending),
                "Sent once this chat's agent has connected",
            ),
            Self::WaitingForAnswer => (
                Some(Icon::AgentWaiting),
                "Sent when this turn ends, after you answer",
            ),
            Self::Held => (
                Some(Icon::AgentWaiting),
                "Waiting for you: send a message, or Send now",
            ),
            Self::AfterStop => (Some(Icon::Pending), "Sent once this turn has stopped"),
            Self::HeldByStop => (
                Some(Icon::AgentWaiting),
                "Goes with your next message, even one you write now, or with Send now once \
                 this turn has stopped",
            ),
            Self::Check => (
                Some(Icon::AgentWaiting),
                "It may already be in this chat. Check, then send it or remove it",
            ),
            Self::Leaving => (None, "On its way to the agent"),
            Self::Overdue => (
                Some(Icon::Pending),
                "Asked to go now, but the agent hasn't taken it",
            ),
            Self::Returning => (None, "On its way back to the composer"),
            Self::Unconfirmed(standing) => (
                matches!(standing, commands::Standing::Unknown(_)).then_some(Icon::Warning),
                unconfirmed_detail(standing),
            ),
        }
    }

    /// When the message goes, in the few words its row ends with.
    fn words(self) -> &'static str {
        match self {
            Self::NextStep | Self::WithAgent => "Next step",
            Self::AfterCompaction => "After compaction",
            Self::NextTurn => "Next turn",
            Self::AfterUpdate => "After the update",
            Self::WithUsage => "Waiting for usage",
            Self::WithSignIn => "Waiting for sign-in",
            Self::ForSlot => "Waiting for an agent slot",
            Self::ForAccess => "Waiting",
            Self::ForNewer => "Waiting for a cagents update",
            Self::AfterReader => "After your messages",
            Self::OnceRunning => "Once the agent runs again",
            Self::OnceConnected => "Once connected",
            Self::WaitingForAnswer => "Waiting for your answer above",
            Self::Held | Self::Check => "Waiting for you",
            Self::AfterStop => "Goes after the stop",
            Self::HeldByStop => "Waits for you after the stop",
            Self::Leaving => "Sending…",
            Self::Overdue => "Not gone yet",
            Self::Returning => "Taking back…",
            Self::Unconfirmed(standing) => unconfirmed_words(standing),
        }
    }

    /// Whether the message has yet to go anywhere, and so has a place in
    /// the order the queue goes.
    fn waits(self) -> bool {
        self.turn().is_some()
    }

    /// Which goes first: a message for this turn, then one for a later.
    /// `None` for one already on its way somewhere, or asked to be.
    fn turn(self) -> Option<u8> {
        match self {
            Self::NextStep | Self::AfterCompaction | Self::WithAgent => Some(0),
            Self::NextTurn
            | Self::AfterUpdate
            | Self::WithUsage
            | Self::WithSignIn
            | Self::ForSlot
            | Self::ForAccess
            | Self::ForNewer
            | Self::AfterReader
            | Self::OnceRunning
            | Self::OnceConnected
            | Self::WaitingForAnswer
            | Self::Held
            | Self::AfterStop
            | Self::HeldByStop
            | Self::Check => Some(1),
            Self::Leaving | Self::Overdue | Self::Returning | Self::Unconfirmed(_) => None,
        }
    }
}

/// What a message of the reader's drawn ahead of the conversation is
/// waiting on, as the line under it says.
enum LocalStatus {
    /// Still on its way, for the reason given.
    Waiting(String),
    /// Held back longer than a load takes, for this reason, with the button
    /// that does something about it.
    Held {
        why: String,
        /// Whether it can end without the reader doing anything.
        passes: bool,
        control: Option<Element<'static, Message>>,
    },
    /// Taken by the agent, which has yet to show it.
    Sent,
    /// Sent without the agent confirming it got it, under this key.
    Unconfirmed(chat::DeliveryKey, commands::Standing),
}

/// What the reader is told of a message nobody can say arrived.
pub(super) const UNCONFIRMED_LABEL: &str = "Not confirmed";

fn unconfirmed_words(standing: commands::Standing) -> &'static str {
    match standing {
        commands::Standing::Checking => "Checking…",
        commands::Standing::Delivering => "Still being delivered…",
        commands::Standing::Unknown(_) => UNCONFIRMED_LABEL,
    }
}

/// Why a message reads as not confirmed, and, where it can go again, what
/// that risks.
fn unconfirmed_detail(standing: commands::Standing) -> &'static str {
    match standing {
        commands::Standing::Checking => "Checking whether the agent got this message",
        commands::Standing::Delivering => {
            "The agent was given this message and hasn't answered yet"
        }
        commands::Standing::Unknown(true) => {
            "This may have reached the agent. Check the chat first: sending it again could deliver it twice."
        }
        commands::Standing::Unknown(false) => {
            "This may have reached the agent. Check the chat before writing it again."
        }
    }
}

/// Something that can be done with a waiting message: a control its row
/// reveals, and an entry of its menu.
struct QueueControl {
    icon: Icon,
    /// What the control says on hover and is named.
    label: &'static str,
    /// Its words in the row's menu.
    entry: &'static str,
    /// Its words beside the glyph, for one a glyph alone would not tell.
    words: Option<&'static str>,
    action: Action,
    enabled: bool,
    /// Why it can't be pressed, where more than the moment stops it.
    disabled_reason: Option<&'static str>,
}

impl QueueControl {
    fn copy(action: Action) -> Self {
        Self {
            icon: Icon::Copy,
            label: "Copy queued message",
            entry: "Copy",
            words: None,
            action,
            enabled: true,
            disabled_reason: None,
        }
    }

    fn view(&self) -> Element<'static, Message> {
        let press = self.enabled.then(|| action(self.action.clone()));
        match self.words {
            Some(words) => {
                let control = crate::ui_controls::button::quiet(words)
                    .compact()
                    .icon(self.icon)
                    .name(self.label)
                    .on_press_maybe(press);
                crate::interaction::tooltip(control, self.label)
            }
            None => {
                let control = crate::ui_controls::icon_button(self.icon, self.label)
                    .compact()
                    .on_press_maybe(press)
                    .tone(crate::design::Tone::Themed(crate::design::muted_icon_color));
                match self.disabled_reason {
                    Some(reason) => control.disabled_reason(reason),
                    None => control,
                }
                .into()
            }
        }
    }
}

/// An entry of a waiting message's menu. The menu's own entries must be
/// `Copy`, so this borrows the action rather than holding it.
#[derive(Clone, Copy)]
struct QueueEntryCommand<'a>(&'a Action);

impl PartialEq for QueueEntryCommand<'_> {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self.0, other.0)
    }
}

impl Eq for QueueEntryCommand<'_> {}

impl widget::menu::Action for QueueEntryCommand<'_> {
    type Message = Message;

    fn message(&self) -> Message {
        action(self.0.clone())
    }
}

/// One waiting message in the queue docked on the composer.
struct QueueRow<'a> {
    /// The message's own identity, which its row's focus and open menu
    /// follow as the messages ahead of it go.
    key: [u8; 32],
    timing: QueueTiming,
    text: Cow<'a, str>,
    /// All of the message's text, of which `text` is the start.
    full: &'a str,
    attachments: &'a [Attachment],
    /// Copies the message, where it has text.
    copy: Option<Action>,
    controls: Vec<QueueControl>,
}

/// The [`QueueRow::key`] of the message `id` names among those of its `kind`.
fn queue_row_key(kind: &str, id: &[u8]) -> [u8; 32] {
    *blake3::Hasher::new()
        .update(kind.as_bytes())
        .update(b"\0")
        .update(id)
        .finalize()
        .as_bytes()
}

impl QueueRow<'_> {
    /// The message's files, named as the composer named them: an image by
    /// its `[Image N]` reference, not the stored copy's file name.
    fn files(&self) -> String {
        self.attachments
            .iter()
            .map(attachment_title)
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// The message on one line. One of files alone is named by them rather
    /// than left blank.
    fn title(&self) -> Cow<'_, str> {
        if self.text.is_empty() {
            self.files().into()
        } else {
            Cow::Borrowed(&self.text)
        }
    }
}

/// `text` as a row's hover shows it, saying where it stops short.
fn queue_hover(text: &str) -> Cow<'_, str> {
    let text = text.trim();
    let start = &text[..text.floor_char_boundary(QUEUE_HOVER_BYTES)];
    let start = start
        .match_indices('\n')
        .nth(QUEUE_HOVER_LINES - 1)
        .map_or(start, |(end, _)| &start[..end]);
    if start.len() == text.len() {
        return text.into();
    }
    format!("{}…", start.trim_end()).into()
}

/// The size of a picture on a queue row, and how many one shows.
const QUEUE_THUMBNAIL: f32 = 20.0;
const QUEUE_ROW_PICTURES: usize = 3;

/// The `attachments` a queue row shows as pictures ahead of its words.
pub(super) fn queue_row_pictures(attachments: &[Attachment]) -> impl Iterator<Item = &Attachment> {
    attachments
        .iter()
        .filter(|attachment| is_image_attachment(attachment))
        .take(QUEUE_ROW_PICTURES)
}

/// What the other `attachments` are called, which a queue row counts at its
/// end.
fn queue_row_files(attachments: &[Attachment]) -> Vec<String> {
    let pictures: Vec<&Attachment> = queue_row_pictures(attachments).collect();
    attachments
        .iter()
        .filter(|attachment| !pictures.contains(attachment))
        .map(attachment_title)
        .collect()
}

/// `text` without the `[Image N]` references it opens with to `pictures`,
/// which stand there themselves.
fn after_pictures<'t>(text: &'t str, pictures: &[&Attachment]) -> &'t str {
    let mut rest = text.trim_start();
    while let Some(after) = pictures.iter().find_map(|picture| {
        let token = picture.reference.as_ref()?.token();
        rest.strip_prefix(token.as_str())
    }) {
        rest = after.trim_start();
    }
    rest
}

/// What a queue row shows beside its message, which depends on the rest of
/// the queue.
struct QueueRowEnds<'a> {
    thumbnails: &'a thumbnails::Cache,
    /// Its place in the order the messages go, instead of its timing's glyph.
    place: Option<usize>,
    /// When it goes, where the row says so.
    status: Option<Cow<'a, str>>,
    /// Why it waits, where there is more to say than its timing does.
    reason: Option<Cow<'a, str>>,
    /// What stays at the row's end whether or not it is hovered.
    action: Option<Element<'a, Message>>,
    /// The width of the queue.
    width: f32,
}

/// `content` on the composer's own columns: `lead` under the `+`, and the
/// rest where the draft's text starts.
fn queue_columns<'a>(
    lead: Element<'a, Message>,
    content: impl Into<Element<'a, Message>>,
) -> widget::Row<'a, Message, cosmic::Theme> {
    widget::row::with_children(vec![
        widget::container(lead)
            .center_x(Length::Fixed(design::PRIMARY_CONTROL_SIZE))
            .into(),
        content.into(),
    ])
    .spacing(step::GAP_XS + space::XS)
    .align_y(Alignment::Center)
}

/// Words on how the queue or a message of it stands, held to a share of
/// `width` so the message keeps the rest.
fn queue_status<'a>(
    words: impl Into<Cow<'a, str>>,
    width: f32,
) -> widget::Container<'a, Message, cosmic::Theme> {
    widget::container(crate::ui_controls::FadeText::caption(words))
        .max_width(width * QUEUE_STATUS_SHARE)
}

/// `status` as a line of its own, rather than after the queue's heading.
fn queue_sentence(status: &str) -> String {
    let mut rest = status.chars();
    rest.next()
        .map(|first| first.to_uppercase().chain(rest).collect())
        .unwrap_or_default()
}

/// One waiting message on one line: what it waits on, what it says, when it
/// goes, and what can be done with it, which shows in place of the timing
/// while the pointer is over the row or one of them has the keyboard. The
/// row keeps its layout either way. More of the message shows on hover, with
/// why it waits, and copying it is in the row's menu.
fn queue_row<'a>(row: QueueRow<'a>, ends: QueueRowEnds<'a>) -> Element<'a, Message> {
    let files = row.files();
    let pictures: Vec<&Attachment> = queue_row_pictures(row.attachments).collect();
    let title = row.title();
    let preview: Cow<'a, str> = match after_pictures(&title, &pictures) {
        // A message of images alone still names them.
        "" => title.into_owned(),
        words => words.to_owned(),
    }
    .into();
    let QueueRow {
        key: _,
        timing,
        text,
        full,
        attachments,
        copy,
        controls,
    } = row;
    let mut whole = crate::interaction::RichTip::new(if full.is_empty() {
        preview.clone()
    } else {
        queue_hover(full)
    });
    if let Some(reason) = &ends.reason {
        whole = whole.note(reason.clone());
    }
    let (glyph, detail) = timing.mark();
    let detail = ends.reason.unwrap_or(Cow::Borrowed(detail));
    // The controls take the place of the words on when it goes and of the
    // files' count, for a screen reader too, so the glyph says them.
    let said: Cow<'_, str> = match &ends.status {
        Some(status) => format!("{status}. {detail}").into(),
        None => detail.clone(),
    };
    let said = match ends.place {
        Some(place) => format!("{place}. {said}").into(),
        None => said,
    };
    // A message of files alone is titled by them.
    let marks_files = !attachments.is_empty() && !text.is_empty();
    let said = if marks_files {
        let count = attachments.len();
        let noun = if count == 1 { "file" } else { "files" };
        // Some of the reasons are whole sentences.
        let said = said.trim_end_matches('.');
        format!("{said}. With {count} {noun}: {files}").into()
    } else {
        said
    };
    // So is one of quotes alone.
    let (quotes, words) = quotes::parts(full);
    let quotes = if words.trim().is_empty() {
        Vec::new()
    } else {
        quotes
    };
    let quoted = quotes
        .iter()
        .map(quotes::Quote::name)
        .collect::<Vec<_>>()
        .join("; ");
    let said = if quotes.is_empty() {
        said
    } else {
        let said = said.trim_end_matches('.');
        format!("{said}. Quotes {quoted}").into()
    };
    let glyph: Element<'_, Message> = match (ends.place, glyph) {
        (Some(place), Some(_)) => design::caption(place.to_string()).into(),
        (_, Some(glyph)) => crate::ui_controls::passive_icon(glyph, design::LEADING_ICON_SIZE),
        (_, None) => crate::ui_controls::activity_spinner(
            f32::from(design::LEADING_ICON_SIZE),
            design::accent_color,
        ),
    };
    let lead = crate::interaction::tooltip(crate::ui_controls::labelled(glyph, said), detail);
    debug_assert!(text.len() <= QUEUE_PREVIEW_BYTES);
    let mut marks: Vec<Element<'_, Message>> = Vec::new();
    let counted = |icon, count: usize, names| {
        crate::interaction::tooltip(
            widget::row::with_children(vec![
                crate::ui_controls::passive_icon(icon, design::COMPACT_ICON_SIZE),
                design::caption(count.to_string()).into(),
            ])
            .spacing(step::GAP_XS)
            .align_y(Alignment::Center),
            names,
        )
    };
    if !quotes.is_empty() {
        marks.push(counted(Icon::Diff, quotes.len(), quoted));
    }
    let others = queue_row_files(attachments);
    if marks_files && !others.is_empty() {
        marks.push(counted(Icon::Attachment, others.len(), others.join(", ")));
    }
    let unconfirmed = matches!(
        timing,
        QueueTiming::Unconfirmed(commands::Standing::Unknown(_))
    );
    if let Some(status) = ends.status {
        marks.push(if unconfirmed {
            widget::container(
                crate::ui_controls::FadeText::caption(status)
                    .class(cosmic::theme::Text::Custom(design::warning_text)),
            )
            .max_width(ends.width * QUEUE_STATUS_SHARE)
            .into()
        } else {
            queue_status(status, ends.width).into()
        });
    }
    // Copying is in the menu, which opens from the keyboard at a control the
    // row holds; a row with no other control to press shows it as one.
    let mut controls = controls;
    if let Some(copy) = copy {
        controls.insert(0, QueueControl::copy(copy));
    }
    let is_copy = |control: &QueueControl| control.icon == Icon::Copy;
    let only_copy = !controls
        .iter()
        .any(|control| control.enabled && !is_copy(control));
    let mut shown: Vec<Element<'_, Message>> = controls
        .iter()
        .filter(|control| only_copy || !is_copy(control))
        .map(QueueControl::view)
        .collect();
    // A message the agent never confirmed waits for the reader to act, so
    // its warning and what to do about it stay in view together.
    if unconfirmed {
        marks.append(&mut shown);
    }
    let region = crate::ui_controls::hover_reveal::Region::new();
    let fill = crate::ui_controls::RowFill {
        ground: design::raised,
        selected: false,
    };
    let title = crate::interaction::tooltip(
        widget::row::with_children(
            pictures
                .iter()
                .map(|picture| {
                    thumbnail_face(ends.thumbnails.handle(&picture.path), QUEUE_THUMBNAIL)
                })
                .chain([crate::ui_controls::fade_text(preview)
                    .width(Length::Fill)
                    .into()])
                .collect::<Vec<_>>(),
        )
        .spacing(step::GAP_XS)
        .align_y(Alignment::Center),
        whole,
    );
    let mut end = crate::ui_controls::row_end(
        title,
        (!marks.is_empty()).then(|| {
            widget::row::with_children(marks)
                .spacing(space::S)
                .align_y(Alignment::Center)
                .into()
        }),
    )
    .gap(step::GAP_S);
    if !shown.is_empty() {
        end = end.actions(
            widget::row::with_children(shown)
                .spacing(step::GAP_XS)
                .align_y(Alignment::Center),
            &region,
            fill,
        );
    }
    let mut line = queue_columns(lead, end);
    if let Some(action) = ends.action {
        line = line.push(action);
    }
    let line = crate::ui_controls::hover_reveal::filled_region(
        widget::container(line)
            .width(Length::Fill)
            .center_y(Length::Fixed(design::ROW_HEIGHT))
            .padding(design::with_vertical_rail(iced::Padding::ZERO)),
        &region,
        fill,
        design::RADIUS_S,
    );
    crate::interaction::context_menu_lazy(line, move || {
        widget::menu::items(
            &HashMap::new(),
            controls
                .iter()
                .map(|control| {
                    let command = QueueEntryCommand(&control.action);
                    let icon = Some(control.icon.handle());
                    if control.enabled {
                        widget::menu::Item::Button(control.entry, icon, command)
                    } else {
                        widget::menu::Item::ButtonDisabled(control.entry, icon, command)
                    }
                })
                .collect(),
        )
    })
}

/// Whether a key press takes the newest waiting message back into the
/// composer.
///
/// Up in an empty composer is the key a reader already reaches for to get a
/// message back, so what is still waiting comes before what was sent. Once
/// there is a draft, bare Up is the caret's, and merging a waiting message
/// into it is not something to do by accident: Alt+Up asks for that.
fn queue_key(press: &text_editor::KeyPress, empty: bool) -> bool {
    matches!(press.status, text_editor::Status::Focused { .. })
        && matches!(
            press.key,
            keyboard::Key::Named(keyboard::key::Named::ArrowUp)
        )
        && !press.modifiers.shift()
        && !press.modifiers.control()
        && !press.modifiers.logo()
        && (press.modifiers.alt() || empty)
}

/// The single rule under the queue.
fn queue_hairline<'a>() -> Element<'a, Message> {
    widget::container(iced::widget::Space::new())
        .width(Length::Fill)
        .height(Length::Fixed(design::BORDER_WIDTH))
        .class(cosmic::theme::Container::custom(|theme| {
            widget::container::Style {
                background: Some(iced::Background::Color(design::hairline(theme))),
                ..Default::default()
            }
        }))
        .into()
}

/// Whether a key press takes every waiting message back into the composer:
/// Ctrl+Up, or Cmd+Up on macOS, where Mission Control has Ctrl+Up. It leaves
/// the draft where it is, after them.
fn queue_all_key(press: &text_editor::KeyPress) -> bool {
    matches!(press.status, text_editor::Status::Focused { .. })
        && matches!(
            press.key,
            keyboard::Key::Named(keyboard::key::Named::ArrowUp)
        )
        && !press.modifiers.shift()
        && crate::settings::primary_alone(
            press.modifiers.control(),
            press.modifiers.alt(),
            press.modifiers.logo(),
        )
}

/// A failure, as an entry of the transcript: what went wrong, set apart the
/// way a system notice is and read in sequence with what it interrupted.
#[cfg(test)]
fn visible_notice_body(body: &str, expanded: bool) -> String {
    if !expanded && (body.lines().count() > NOTICE_LINES || body.chars().count() > NOTICE_CHARS) {
        body.lines()
            .take(NOTICE_LINES)
            .collect::<Vec<_>>()
            .join("\n")
            .chars()
            .take(NOTICE_CHARS)
            .collect()
    } else {
        body.to_owned()
    }
}

#[cfg(test)]
fn notice_identity(anchor: Option<&str>, message: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hash = crate::fingerprint::hasher();
    ("transcript-notice", anchor, message).hash(&mut hash);
    hash.finish()
}

#[cfg(test)]
fn notice_entry(message: &str, target: Target, identity: u64) -> Element<'static, Message> {
    widget::container(
        widget::row::with_children(vec![
            widget::icon(Icon::Warning.handle())
                .size(design::COMPACT_ICON_SIZE)
                .into(),
            widget::container(selectable_prose::logical_text(
                vec![
                    iced::widget::text::Span::new(message.to_owned())
                        .color(design::warning_color(&cosmic::theme::active())),
                ]
                .into(),
                design::text_caption().into(),
                iced::Font::default(),
                target,
                None,
                selectable_prose::Logical::new(identity, 0),
            ))
            .width(Length::Fill)
            .into(),
        ])
        .spacing(step::GAP_S)
        .align_y(Alignment::Start),
    )
    .class(design::surface(
        Some(design::sunken),
        [design::RADIUS_M; 4],
        false,
    ))
    .padding([step::GAP_S as u16, step::GAP_M as u16])
    .max_width(design::READABLE_MEASURE)
    .into()
}

/// What a key press does to an open completion list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CompletionKey {
    /// Moves the highlight down, or up when `false`.
    Move(bool),
    /// Chooses the highlighted row, as Tab always does.
    Choose,
    /// Chooses the highlighted row unless the word is already whole, as
    /// Enter does.
    Confirm,
    Dismiss,
}

/// The completion list as the keyboard sees it: the highlighted choice,
/// and whether Enter chooses it.
#[derive(Debug, Clone)]
struct OpenList {
    choice: completion::Choice,
    enter_chooses: bool,
}

/// What `press` does while the completion list is open, or `None` when it
/// goes on to sending, history and the editor. `send` is what the same press
/// would send the message with; Enter does that, or breaks the line, if the
/// original word is fully spelled by the time it lands.
fn completion_action(
    target: Target,
    press: &text_editor::KeyPress,
    open: &OpenList,
    send: Option<Action>,
) -> Option<Action> {
    Some(match completion_key(press)? {
        CompletionKey::Move(down) => Action::CompletionMove(target, down),
        CompletionKey::Choose => Action::Complete(target, open.choice.clone(), None),
        CompletionKey::Confirm if open.enter_chooses => {
            let otherwise = send.unwrap_or(Action::Composer(
                target,
                text_editor::Action::Edit(text_editor::Edit::Enter),
            ));
            Action::Complete(target, open.choice.clone(), Some(Box::new(otherwise)))
        }
        CompletionKey::Confirm => return None,
        CompletionKey::Dismiss => Action::CompletionDismiss(target),
    })
}

/// The completion key a press is, or `None` for one the editor keeps.
///
/// Only the bare keys: a chord is the reader reaching past the list, and
/// Ctrl+Enter in particular still sends the message.
fn completion_key(press: &text_editor::KeyPress) -> Option<CompletionKey> {
    if !matches!(press.status, text_editor::Status::Focused { .. })
        || press.modifiers.shift()
        || press.modifiers.control()
        || press.modifiers.alt()
        || press.modifiers.logo()
    {
        return None;
    }
    let keyboard::Key::Named(key) = press.key else {
        return None;
    };
    match key {
        keyboard::key::Named::ArrowDown => Some(CompletionKey::Move(true)),
        keyboard::key::Named::ArrowUp => Some(CompletionKey::Move(false)),
        keyboard::key::Named::Tab => Some(CompletionKey::Choose),
        keyboard::key::Named::Enter => Some(CompletionKey::Confirm),
        keyboard::key::Named::Escape => Some(CompletionKey::Dismiss),
        _ => None,
    }
}

fn submit_chord(
    press: &text_editor::KeyPress,
    primary: Option<PromptMode>,
    alternate: Option<PromptMode>,
    enter_sends: bool,
) -> Option<PromptMode> {
    if !matches!(press.status, text_editor::Status::Focused { .. })
        || !matches!(press.key, keyboard::Key::Named(keyboard::key::Named::Enter))
        || press.modifiers.alt()
    {
        return None;
    }
    if press.modifiers.command() {
        return if press.modifiers.shift() {
            alternate
        } else {
            primary
        };
    }
    // An unmodified Enter only submits when the preference asks it to, and
    // Shift+Enter is always the line break so there is one keystroke that
    // means the same thing under either preference.
    if enter_sends && !press.modifiers.shift() {
        primary
    } else {
        None
    }
}

/// `binding`, noting first what it copies or cuts from the composer, with the
/// images its references name, so a paste into another draft brings them along.
fn noting_copy(
    target: Target,
    binding: text_editor::Binding<Message>,
) -> text_editor::Binding<Message> {
    match binding {
        copy @ (text_editor::Binding::Copy | text_editor::Binding::Cut) => {
            text_editor::Binding::Sequence(vec![
                text_editor::Binding::Custom(action(Action::ComposerCopied(target))),
                copy,
            ])
        }
        binding => binding,
    }
}

/// One row of the composer's completion list.
///
/// Commands already start with `/`, and `@` lists only files, so neither
/// repeats its own kind word on every row. When commands and skills share one
/// list, skills carry a quiet `"Skill"` tag so a reader knows which entries
/// become part of a message rather than the whole message.
///
/// It is an option of the list's list box, the selected one when it is
/// highlighted; `id` is its button's, from [`completion_row_ids`].
fn completion_row<'a>(
    row: completion::Candidate<'a>,
    id: widget::Id,
    highlighted: bool,
    show_skill_badge: bool,
    message: Option<Message>,
) -> Element<'a, Message> {
    let kind = completion_kind(row.kind);
    let full_label = row.label();
    // Named as the composer's other lists name a row: a reader moving
    // through the suggestions hears each one's kind and name, then what it
    // does.
    let name = format!("{kind}: {full_label}");
    let (label, label_edge, description, description_edge): (
        Cow<'a, str>,
        crate::ui_controls::FadeEdge,
        Cow<'a, str>,
        crate::ui_controls::FadeEdge,
    ) = if row.kind == completion::Kind::File {
        match full_label.rsplit_once('/') {
            Some((dir, file)) if !dir.is_empty() && !file.is_empty() => (
                Cow::Owned(file.to_owned()),
                crate::ui_controls::FadeEdge::End,
                Cow::Owned(dir.to_owned()),
                crate::ui_controls::FadeEdge::Start,
            ),
            _ => (
                full_label,
                crate::ui_controls::FadeEdge::End,
                Cow::Borrowed(row.description),
                crate::ui_controls::FadeEdge::End,
            ),
        }
    } else {
        (
            full_label,
            crate::ui_controls::FadeEdge::End,
            Cow::Borrowed(row.description),
            crate::ui_controls::FadeEdge::End,
        )
    };
    let badge = (row.kind == completion::Kind::Skill && show_skill_badge).then_some(kind);
    let accessible_description = row.description;
    let mut button = menu_row_with_edges(
        None,
        label,
        label_edge,
        description,
        description_edge,
        badge,
        RowCurrent::Highlighted(highlighted),
    )
    .id(id)
    .name(name)
    .on_press_maybe(message);
    if !accessible_description.is_empty() {
        button = button.description(accessible_description);
    }
    crate::ui_controls::listbox::option(button, highlighted)
}

/// The completion list's list box in `card`'s composer, which the composer
/// names as what it controls.
fn completion_listbox_id(card: CardId) -> widget::Id {
    crate::ui_controls::listbox::option_id(format!("card.{card}.completions"))
}

/// The buttons of `rows` in `card`'s completion list, each the same node in
/// every snapshot: the composer names the highlighted one as its active
/// descendant. A row is known by what it is and inserts; a provider that
/// lists the same one twice gets a node for each, since one node in two
/// places is a tree assistive technology refuses.
fn completion_row_ids(card: CardId, rows: &[completion::Candidate<'_>]) -> Vec<widget::Id> {
    let mut seen = HashMap::<(completion::Kind, &str), usize>::new();
    rows.iter()
        .map(|row| {
            let repeat = seen.entry((row.kind, &row.insertion)).or_default();
            let name = match *repeat {
                0 => format!("card.{card}.completion.{:?}.{}", row.kind, row.insertion),
                repeat => format!(
                    "card.{card}.completion.{:?}.{}#{repeat}",
                    row.kind, row.insertion
                ),
            };
            *repeat += 1;
            crate::ui_controls::listbox::option_id(name)
        })
        .collect()
}

fn completion_kind(kind: completion::Kind) -> &'static str {
    match kind {
        completion::Kind::Command => "Command",
        completion::Kind::Skill => "Skill",
        completion::Kind::File => "File",
    }
}

/// A footer name, said whole on hover where it was cut. Names have no
/// bound, and a footer item does not wrap within itself.
fn bounded<'a>(
    content: Element<'a, Message>,
    name: &str,
    kind: &str,
    limit: usize,
) -> Element<'a, Message> {
    if name.chars().count() > limit {
        crate::interaction::tooltip_above(content, format!("{kind}: {name}"))
    } else {
        content
    }
}

/// The action that asks an agent whose last turn's outcome is unknown to
/// check its work and carry on.
pub(super) const CHECK_AND_CONTINUE_LABEL: &str = "Check and continue";

pub(super) use crate::chat::turn_outcome::TurnOutcome;

/// The glyph a turn's outcome is marked with.
pub(super) trait OutcomeIcon {
    fn icon(self) -> Icon;
}

impl OutcomeIcon for TurnOutcome {
    fn icon(self) -> Icon {
        match self {
            Self::Finished => Icon::Check,
            Self::Stopped => Icon::Ended,
            Self::Unknown => Icon::Unconfirmed,
            Self::FinishedWithError | Self::Failed => Icon::Error,
        }
    }
}

/// Leading glyph for every turn-state row in the transcript.
///
/// Every turn state (working, compacting, stopping, waiting on user or
/// background work, finished, stopped, failed) shares the same 14px leading
/// icon column as tool rows, so no state ever floats as an un-iconed orphan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum TurnStateGlyph {
    /// Active work where this row carries the transcript's single spinner.
    Spinner,
    /// Active work where a live step row above already carries the spinner:
    /// a calm accent dot centred in the same 14px leading slot.
    WorkingDot,
    /// A semantic state icon (Check, Ended, Error, AgentBackground, or an
    /// AttentionState mark) in the 14px leading slot.
    Icon(Icon),
}

fn turn_state_glyph_view<'a>(glyph: TurnStateGlyph) -> Element<'a, Message> {
    match glyph {
        TurnStateGlyph::Spinner => {
            crate::sidebar::status_glyph(Icon::AgentWorking, design::LEADING_ICON_SIZE)
        }
        TurnStateGlyph::WorkingDot => {
            widget::container(disclosure::state_dot(design::accent_color))
                .width(Length::Fixed(f32::from(design::LEADING_ICON_SIZE)))
                .height(Length::Fixed(f32::from(design::LEADING_ICON_SIZE)))
                .align_x(Alignment::Center)
                .align_y(Alignment::Center)
                .into()
        }
        TurnStateGlyph::Icon(icon) => crate::sidebar::status_glyph(icon, design::LEADING_ICON_SIZE),
    }
}

/// One coherent turn-state row matching the transcript timeline row grammar:
/// 14px leading icon/spinner slot, `GAP_S` spacing, `[GAP_XS, TIMELINE_EDGE]`
/// padding, and normal `TEXT_TRANSCRIPT` (14px) typography.
fn turn_state_row<'a>(
    glyph: TurnStateGlyph,
    label: String,
    tooltip: Option<String>,
    elapsed: Option<disclosure::Elapsed>,
    failure: Option<Element<'a, Message>>,
) -> Element<'a, Message> {
    let text_cell = |text: String| -> Element<'a, Message> {
        design::transcript(text.replace(['\n', '\r'], " "))
            .class(cosmic::theme::Text::Custom(design::timeline_text))
            .wrapping(iced::widget::text::Wrapping::None)
            .into()
    };
    let mut parts = Vec::new();
    if !label.is_empty() {
        let cell = text_cell(label);
        parts.push(match tooltip {
            Some(full) => {
                widget::tooltip(cell, design::caption(full), widget::tooltip::Position::Top).into()
            }
            None => cell,
        });
    }
    if let Some(failure) = failure {
        if !parts.is_empty() {
            parts.push(text_cell(" · ".into()));
        }
        parts.push(failure);
    }
    if let Some(elapsed) = elapsed {
        parts.push(
            widget::tooltip(
                widget::container(elapsed.view()).padding(iced::Padding::ZERO.left(step::GAP_S)),
                design::caption("Since the message this work began with"),
                widget::tooltip::Position::Top,
            )
            .into(),
        );
    }
    let status = widget::scrollable(widget::row::with_children(parts).align_y(Alignment::Center))
        .width(Length::Fill)
        .direction(iced::widget::scrollable::Direction::Horizontal(
            iced::widget::scrollable::Scrollbar::hidden(),
        ));
    widget::container(
        widget::row::with_children(vec![
            turn_state_glyph_view(glyph),
            crate::interaction::overflow_fade_x(status),
        ])
        .spacing(step::GAP_S)
        .align_y(Alignment::Center)
        .width(Length::Fill),
    )
    .padding([step::GAP_XS as u16, step::TIMELINE_EDGE as u16])
    .width(Length::Fill)
    .into()
}

/// The row that closes a working transcript; delegates to [`turn_state_row`]
/// so every active state uses the same leading icon slot, typography, and
/// timeline alignment.
fn activity_row<'a>(
    glyph: TurnStateGlyph,
    label: String,
    elapsed: Option<disclosure::Elapsed>,
    failure: Option<Element<'a, Message>>,
) -> Element<'a, Message> {
    turn_state_row(glyph, label, None, elapsed, failure)
}

/// Height of the hairline divider inserted between Actions and Commands/Skills
/// in the `+` menu (`space::XS` above and below + `1px` line).
const COMPOSER_DIVIDER_HEIGHT: f32 = 2.0 * space::XS + design::BORDER_WIDTH;

/// How a [`menu_row`] shows that it is the current row.
#[derive(Clone, Copy)]
enum RowCurrent {
    /// A row of the completion list, which the keyboard never enters while
    /// it types in the draft: the row the arrow keys are on is filled.
    Highlighted(bool),
    /// A row of the `+` menu, which the keyboard moves through: filled
    /// where the keyboard or the pointer is, as every menu's row is.
    Menu,
    /// A row of the `+` menu while the keyboard is in its search: the one the
    /// arrows or the pointer marked for Enter to take is filled as the
    /// command palette's is, and shows the key.
    Searched { enter: bool },
}

/// A one-line row of a composer list: optional leading icon, a name, what it
/// does in muted text cut to the room left, and an optional kind tag / Enter
/// keycap kept uncrushed on the trailing edge.
fn menu_row<'a>(
    icon: Option<Icon>,
    label: impl Into<Cow<'a, str>> + 'a,
    description: impl Into<Cow<'a, str>> + 'a,
    description_edge: crate::ui_controls::FadeEdge,
    kind: Option<&'a str>,
    current: RowCurrent,
) -> widget::button::Button<'a, Message> {
    menu_row_with_edges(
        icon,
        label,
        crate::ui_controls::FadeEdge::End,
        description,
        description_edge,
        kind,
        current,
    )
}

fn menu_row_with_edges<'a>(
    icon: Option<Icon>,
    label: impl Into<Cow<'a, str>> + 'a,
    label_edge: crate::ui_controls::FadeEdge,
    description: impl Into<Cow<'a, str>> + 'a,
    description_edge: crate::ui_controls::FadeEdge,
    kind: Option<&'a str>,
    current: RowCurrent,
) -> widget::button::Button<'a, Message> {
    let description = description.into();
    let mut lead_cells: Vec<Element<'a, Message>> = Vec::with_capacity(3);
    if let Some(icon) = icon {
        lead_cells.push(crate::ui_controls::icon_slot(
            widget::icon(icon.handle()).size(design::COMPACT_ICON_SIZE),
        ));
    }
    lead_cells.push(crate::ui_controls::fade_text(label).edge(label_edge).into());
    if !description.is_empty() {
        lead_cells.push(
            crate::ui_controls::FadeText::caption(description)
                .edge(description_edge)
                .width(Length::Fill)
                .into(),
        );
    }
    let lead = widget::row::with_children(lead_cells)
        .spacing(step::GAP_S)
        .align_y(Alignment::Center)
        .width(Length::Fill);

    let mut trail_cells: Vec<Element<'a, Message>> = Vec::with_capacity(2);
    if let Some(kind) = kind {
        trail_cells.push(
            design::caption(kind)
                .class(cosmic::theme::Text::Custom(design::muted_text))
                .wrapping(iced::widget::text::Wrapping::None)
                .into(),
        );
    }
    if let RowCurrent::Searched { enter: true } = current {
        trail_cells.push(crate::interaction::key_caps(
            &crate::interaction::KeyChord::new("Enter"),
        ));
    }
    let content: Element<'a, Message> = if trail_cells.is_empty() {
        lead.into()
    } else {
        // Measure trailing badge / Enter keycap first so long MCP command or
        // skill names fade cleanly instead of crushing them at narrow widths.
        let trail = widget::row::with_children(trail_cells)
            .spacing(step::GAP_S)
            .align_y(Alignment::Center);
        crate::ui_controls::trailing_apart(lead, trail, step::GAP_S, 0.0)
    };
    widget::button::custom(content)
        .class(match current {
            RowCurrent::Highlighted(current) | RowCurrent::Searched { enter: current } => {
                crate::sidebar::navigation_row_style(current)
            }
            RowCurrent::Menu => crate::sidebar::menu_row_style(),
        })
        .padding(iced::Padding::from([0.0, design::list::INSET]))
        .height(Length::Fixed(COMPLETION_ROW))
        .width(Length::Fill)
}

/// The height of one completion row and of the list showing `count` of them.
///
/// Rows are a fixed height so the keyboard highlight can be scrolled into view
/// by arithmetic rather than by measuring the laid-out list.
pub(super) fn completion_extent(count: usize) -> (f32, f32, f32) {
    (
        COMPLETION_ROW,
        (count as f32 * COMPLETION_ROW).min(COMPLETION_CEILING) + 2.0 * COMPLETION_INSET,
        COMPLETION_INSET,
    )
}

/// Scrolls the completion list to `offset`.
pub(super) fn completion_scroll(target: Target, offset: f32) -> Task<Message> {
    iced::widget::scrollable::scroll_to(
        card_control_id(target.card, COMPLETION_LIST),
        iced::widget::scrollable::AbsoluteOffset {
            x: None,
            y: Some(offset),
        },
    )
}

/// Scrolls the `+` menu's list so its `row` is in view, accounting for the
/// hairline divider between Actions and Commands/Skills when `after_divider`
/// is true.
pub(super) fn reveal_composer_row(
    target: Target,
    row: usize,
    after_divider: bool,
) -> Task<Message> {
    let top = row as f32 * COMPLETION_ROW
        + if after_divider {
            COMPOSER_DIVIDER_HEIGHT
        } else {
            0.0
        };
    struct RevealRow {
        id: widget::Id,
        top: f32,
        height: f32,
    }
    impl<T> iced::advanced::widget::Operation<T> for RevealRow {
        fn traverse(
            &mut self,
            visit: &mut dyn FnMut(&mut dyn iced::advanced::widget::Operation<T>),
        ) {
            visit(self);
        }

        fn scrollable(
            &mut self,
            id: Option<&widget::Id>,
            bounds: iced::Rectangle,
            content: iced::Rectangle,
            translation: iced::Vector,
            state: &mut dyn iced::advanced::widget::operation::Scrollable,
        ) {
            if id != Some(&self.id) {
                return;
            }
            state.scroll_to(
                iced::advanced::widget::operation::scrollable::AbsoluteOffset {
                    x: None,
                    y: Some(crate::interaction::selection_offset(
                        self.top,
                        self.height,
                        bounds.height,
                        content.height,
                        translation.y,
                    )),
                },
            );
        }
    }
    iced::advanced::widget::operate(RevealRow {
        id: card_control_id(target.card, COMPOSER_ROWS),
        top,
        height: COMPLETION_ROW,
    })
}

/// Which end of the loaded window a history request is extending.
///
/// A conversation is paged in both directions - earlier, and back to the
/// newest after the reader has gone back - and the surface says which one it
/// is waiting on at the edge the rows will appear at, so the direction has to
/// travel with the request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Page {
    Earlier,
    Newer,
    Latest,
}

/// The rows and unloaded space whose measurements a scroll report describes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct HistoryLayout {
    pub(super) presentation: u64,
    pub(super) extent: chat::HistoryExtent,
    pub(super) pages: scroll::Pages,
    pub(super) boundaries: u64,
}

impl HistoryLayout {
    /// A remount can change the presentation without changing the loaded page.
    pub(super) fn same_window(self, other: Self) -> bool {
        self.extent == other.extent
            && self.pages == other.pages
            && self.boundaries == other.boundaries
    }
}

/// Where the transcript's viewport sits in the conversation it is scrolling.
///
/// The transcript is anchored to its bottom, because a conversation grows at
/// the newest end. The anchoring wrapper measures the actual top offset and
/// reports it even when the loaded page fits entirely inside the viewport.
///
/// The content can begin and end with [`Unloaded`] space standing for the
/// history outside the loaded window, so the scrollbar spans the whole
/// conversation. The loaded window is what lies between them.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Scroll {
    from_top: f32,
    content: f32,
    window: f32,
    /// What of the window a page keeps, where it was last laid out. Unknown
    /// until the transcript has laid out its rows.
    kept: Option<Kept>,
    /// The space standing for history before and after the loaded window.
    pub(super) unloaded: Unloaded,
    /// Where the rows start, on the far side, that a page for the space on
    /// screen leaves out. Known only while such space is on screen.
    next_drops: Option<f32>,
    /// The primary button is held over the transcript, as while its
    /// scrollbar's thumb is dragged.
    held: bool,
    /// The settled main transcript layout, absent during provisional restoration.
    history_layout: Option<HistoryLayout>,
}

/// Where the halves a page keeps end, in the transcript's laid-out
/// coordinates. A page slides the window around its middle item: an earlier
/// page keeps the items through it, a later page the items from it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Kept {
    /// The top of the highest row holding an item after the middle one:
    /// everything above it survives an earlier page.
    pub older_end: f32,
    /// The bottom of the lowest row holding an item before the middle one:
    /// everything below it survives a later page.
    pub newer_start: f32,
}

/// The heights of the space that stands for unloaded history before and
/// after the loaded window, at an estimated height per item.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Unloaded {
    pub before: f32,
    pub after: f32,
}

/// What a reader in history outside the loaded window is looking at.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Sought {
    /// The item at `index` of the cached conversation, which starts `at`
    /// below the viewport's top.
    Cached { index: u64, at: f32 },
    /// History the provider has still to hand over, a page at a time back
    /// from the newest of it.
    Unfetched,
    /// The conversation's first item, which the reader reads down from its
    /// start, as Home takes them there.
    Start,
    /// The conversation's newest history, which the reader reads up from
    /// its end.
    Latest,
}

/// Where in the unloaded history the reader is looking.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Unseen {
    /// This fraction of the way through the history before the window.
    Before(f32),
    /// This fraction of the way through the history after the window.
    After(f32),
}

/// How many items stand for the history after the loaded window. A window
/// can end inside a message too long for one window, the conversation's
/// newest included, and the rest of that message is still to load: it
/// stands for one item, so the space for later history, which reaching
/// loads it, is there whenever any is.
pub(super) fn later_history(snapshot: &chat::Snapshot) -> u64 {
    snapshot.history.after.max(u64::from(snapshot.has_later))
}

/// Whether the conversation went on after the agent's `message`: with more
/// work, or a message to the agent. What it says next is still that message
/// until it works on. `None` where the window doesn't hold it.
pub(super) fn went_on_since(snapshot: &chat::Snapshot, message: &str) -> Option<bool> {
    let at = snapshot.items.iter().rposition(|item| item.id == message)?;
    Some(snapshot.items[at + 1..].iter().any(|item| match item.role {
        chat::Role::System => false,
        chat::Role::Assistant => !matches!(
            item.content,
            ItemContent::Text {
                thinking: false,
                ..
            }
        ),
        chat::Role::User => true,
    }))
}

/// Whether anything was said or done in the conversation since `seen`.
pub(super) fn arrived_since(snapshot: &chat::Snapshot, seen: &scroll::Seen) -> bool {
    let Some(at) = snapshot.items.iter().rposition(|item| item.id == seen.last) else {
        return true;
    };
    later_history(snapshot) > seen.later
        || ChangeToken::of(&snapshot.items[at].content) != seen.token
        || (snapshot.items[at + 1..].iter()).any(|item| item.role != chat::Role::System)
}

impl Scroll {
    pub(super) fn new(from_top: f32, content: f32, window: f32) -> Self {
        Self {
            from_top,
            content,
            window,
            kept: None,
            unloaded: Unloaded::default(),
            next_drops: None,
            held: false,
            history_layout: None,
        }
    }
    pub(super) fn with_history_layout(self, history_layout: Option<HistoryLayout>) -> Self {
        Self {
            history_layout,
            ..self
        }
    }
    pub(super) fn history_layout(self) -> Option<HistoryLayout> {
        self.history_layout
    }
    pub(super) fn with_kept(self, kept: Option<Kept>) -> Self {
        Self { kept, ..self }
    }
    pub(super) fn with_unloaded(self, unloaded: Unloaded) -> Self {
        Self { unloaded, ..self }
    }
    pub(super) fn with_next_drops(self, next_drops: Option<f32>) -> Self {
        Self { next_drops, ..self }
    }
    pub(super) fn with_held(self, held: bool) -> Self {
        Self { held, ..self }
    }
    /// The same geometry scrolled to `from_top`.
    pub(super) fn at(self, from_top: f32) -> Self {
        Self { from_top, ..self }
    }
    /// How far the transcript can be scrolled.
    fn travel(self) -> f32 {
        (self.content - self.window).max(0.0)
    }

    /// Keep the edge regions separate even when only a few pixels overflow.
    fn page_reach(self) -> f32 {
        PAGE_REACH.min(self.travel() * 0.25)
    }

    /// Whether the reader has reached the oldest message that is loaded.
    ///
    /// A transcript shorter than the pane it is drawn in counts as reached:
    /// no gesture can take the reader any further up it. The explicit history
    /// control remains available without starting a paging loop.
    pub(super) fn at_top(self) -> bool {
        self.travel() <= 0.0 || self.from_top <= self.page_reach()
    }

    /// Whether the reader has reached the newest message that is loaded.
    ///
    /// The newest message a conversation has is not always the newest one
    /// loaded: paging back through history pins the window to an older page,
    /// and reaching the bottom asks for the next cached page toward its live end.
    pub(super) fn at_bottom(self) -> bool {
        self.travel() <= 0.0 || self.from_top >= self.travel() - self.page_reach()
    }

    /// Whether the floating jump to the latest activity may show: the reader
    /// is further from the transcript's end than the band [`LATEST_JUMP_BAND`]
    /// the jump covers at the viewport's foot. Nearer, the end is already in
    /// view, and the jump would cover the very rows it points to.
    pub(super) fn leaves_room_for_jump(self) -> bool {
        !self.at_bottom() && self.travel() - self.from_top > LATEST_JUMP_BAND
    }

    /// The height of the loaded transcript, which is what tells the page the
    /// reader has already asked for from the one they are asking for now.
    pub(super) fn content(self) -> f32 {
        self.content
    }
    pub(super) fn offset_from_top(self) -> f32 {
        self.from_top
    }
    pub(super) fn window_height(self) -> f32 {
        self.window
    }

    pub(super) fn page_height(self) -> f32 {
        (self.window * 0.9).max(1.0)
    }

    /// The loaded window's height, between the unloaded space around it.
    pub(super) fn loaded(self) -> f32 {
        (self.content - self.unloaded.before - self.unloaded.after).max(0.0)
    }

    /// How far the viewport's top is below the loaded window's top.
    fn into_loaded(self) -> f32 {
        self.from_top - self.unloaded.before
    }

    /// How far the viewport's bottom is above the loaded window's bottom.
    fn short_of_loaded_end(self) -> f32 {
        self.content - self.unloaded.after - (self.from_top + self.window)
    }

    /// Whether the next earlier page should be fetched now, ahead of the
    /// reader. Short of the conversation's very top this waits until the
    /// whole viewport is in the half the page keeps, so what is on screen
    /// never leaves the window. Items differ in height and are not drawn in
    /// item order within an exchange, so that half is where its rows were
    /// drawn. Until they have been, only the conversation's top asks.
    pub(super) fn prefetch_earlier(self) -> bool {
        (self.unloaded.before <= 0.0 && self.at_top())
            || self.kept.is_some_and(|kept| {
                self.into_loaded() <= self.prefetch_reach()
                    && self.from_top + self.window <= kept.older_end
            })
    }

    /// Whether the next newer page should be fetched now, the mirror of
    /// [`Self::prefetch_earlier`]. A reader whose viewport has passed the
    /// loaded window's end into the space for what follows it asks too:
    /// they are reading on, as at the end of a window that ends inside a
    /// message too long for one, where that space stands for the rest of it.
    pub(super) fn prefetch_later(self) -> bool {
        (self.unloaded.after <= 0.0 && self.at_bottom())
            || (self.unloaded.after > 0.0 && self.short_of_loaded_end() <= 0.0)
            || self.kept.is_some_and(|kept| {
                self.short_of_loaded_end() <= self.prefetch_reach()
                    && self.from_top >= kept.newer_start
            })
    }

    /// Where the reader is looking when it is at history that is not
    /// loaded, rather than at the window or its edge: the middle of the
    /// viewport is in the space that stands for it. A slide cannot keep
    /// what is on screen, so the window has to move there instead.
    pub(super) fn unseen(self) -> Option<Unseen> {
        let middle = self.from_top + self.window * 0.5;
        let after_top = self.content - self.unloaded.after;
        if self.unloaded.before > 0.0 && middle < self.unloaded.before {
            Some(Unseen::Before(
                (middle / self.unloaded.before).clamp(0.0, 1.0),
            ))
        } else if self.unloaded.after > 0.0 && middle > after_top {
            Some(Unseen::After(
                ((middle - after_top) / self.unloaded.after).clamp(0.0, 1.0),
            ))
        } else {
            None
        }
    }

    /// Whether the reader is at the conversation's newest messages. Space
    /// before the window is only on screen there when what is loaded is too
    /// short for the screen, and nothing is on its way to fill it.
    pub(super) fn at_newest(self) -> bool {
        self.unloaded.after <= 0.0 && self.at_bottom()
    }

    /// Whether any of the space that `page` would fill is on screen.
    pub(super) fn shows_space(self, page: Page) -> bool {
        match page {
            Page::Earlier => self.unloaded.before > 0.0 && self.into_loaded() < 0.0,
            Page::Newer | Page::Latest => {
                self.unloaded.after > 0.0 && self.short_of_loaded_end() < 0.0
            }
        }
    }

    /// The page for the space on screen, the earlier one first.
    pub(super) fn space_shown(self) -> Option<Page> {
        [Page::Earlier, Page::Newer]
            .into_iter()
            .find(|page| self.shows_space(*page))
    }

    /// Whether any loaded row can be on screen.
    pub(super) fn shows_loaded(self) -> bool {
        self.from_top + self.window > self.unloaded.before
            && self.from_top < self.content - self.unloaded.after
    }

    /// The page to load because the space standing for it is on screen,
    /// however the reader came to it.
    ///
    /// There is none where loading it would only take away other rows they
    /// see: at the conversation's newest messages, and where the loaded rows
    /// are too few to cover the screen. Nor is there while they hold the
    /// thumb, whose place in the conversation a page would change.
    pub(super) fn unfilled(self) -> Option<Page> {
        if self.held {
            return None;
        }
        let page = self.space_shown()?;
        let covers = !self.shows_loaded() || self.loaded() >= self.window;
        let keeps = self.next_drops.is_none_or(|drops| match page {
            Page::Earlier => self.from_top + self.window <= drops,
            Page::Newer | Page::Latest => self.from_top >= drops,
        });
        (covers && keeps && !(page == Page::Earlier && self.at_newest())).then_some(page)
    }

    pub(super) fn unfetched_target(self, history: chat::HistoryExtent) -> Option<Sought> {
        let unfetched = history.unfetched.filter(|count| *count > 0)?;
        if self.unloaded.before > 0.0 && self.at_top() {
            return Some(Sought::Start);
        }
        let Some(Unseen::Before(fraction)) = self.unseen() else {
            return None;
        };
        let position = f64::from(fraction) * history.earlier() as f64;
        (position < unfetched as f64).then_some(Sought::Unfetched)
    }

    /// How far from a loaded edge a page is fetched: far enough that wheel
    /// and Page Up reading does not reach the edge before the page arrives.
    fn prefetch_reach(self) -> f32 {
        self.window * PREFETCH_SCREENS
    }

    /// The page halves can affect prefetch only within reach of a loaded edge.
    pub(super) fn within_prefetch_reach(self) -> bool {
        let reach = self.prefetch_reach();
        self.into_loaded() <= reach || self.short_of_loaded_end() <= reach
    }
}

/// The height given to each unloaded item: the average of what the loaded
/// windows measured.
///
/// A window is measured once, when the next one replaces it, or once it has
/// been laid out if it was the first: an estimate that followed every layout
/// would move the scrollbar's thumb while the reader holds still. Averaging
/// every window measured lets each new one move the estimate less, so the
/// space for history far from the reader barely changes as they read on.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct HistoryEstimate {
    /// The window the estimate is for: the items before it, and its length.
    window: Option<(u64, usize)>,
    /// What the windows before it measured, together.
    measured: Sample,
    /// What the window measured, when it is the first and nothing else has.
    early: Option<Sample>,
    /// The estimate for the window is decided.
    settled: bool,
}

/// The height of some laid-out items, and how many they were.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Sample {
    height: f64,
    items: u64,
}

impl Sample {
    fn add(self, other: Option<Self>) -> Self {
        other.map_or(self, |other| Self {
            height: self.height + other.height,
            items: self.items + other.items,
        })
    }
}

impl HistoryEstimate {
    /// About a short answer with its gap, before anything is measured.
    const DEFAULT: f32 = 160.0;
    const MIN: f32 = 40.0;
    const MAX: f32 = 2_000.0;

    /// The estimate for `window`, given that `loaded` is the height of the
    /// window last laid out.
    pub(super) fn update(self, window: (u64, usize), loaded: f32) -> Self {
        let changed = self.window != Some(window);
        if !changed && self.settled {
            return self;
        }
        // The layout observed is that of the window the estimate was taken
        // for, which is the previous one when the window has just changed.
        let sample = self
            .window
            .map(|(_, count)| count)
            .filter(|count| *count > 0 && loaded > 0.0)
            .map(|count| Sample {
                height: f64::from(loaded),
                items: count as u64,
            });
        if !changed {
            return Self {
                early: sample,
                settled: sample.is_some(),
                ..self
            };
        }
        // A window measured early is measured again as it is replaced, and
        // counted once.
        let measured = self.measured.add(sample.or(self.early));
        Self {
            window: Some(window),
            measured,
            early: None,
            settled: measured.items > 0,
        }
    }

    pub(super) fn per_item(self) -> f32 {
        let sample = self.measured.add(self.early);
        if sample.items == 0 {
            return Self::DEFAULT;
        }
        ((sample.height / sample.items as f64) as f32).clamp(Self::MIN, Self::MAX)
    }
}

/// A question, and the material it is about.
///
/// Every provider hands the surface one description string with both in it:
/// the reason it is asking, and whatever the question refers to - a command,
/// a path, a requested permission set, a JSON payload. Drawn as one block
/// that put a shell command in the middle of a sentence. Split, the question
/// can be set as prose and the material as the literal text it is.
///
/// The split is only ever made where the provider put a boundary: a fenced
/// block, or a blank line between paragraphs. A single line break is not a
/// boundary - it is how a sentence wraps - and splitting on one set the
/// second half of a sentence in a monospaced block as though it were an
/// argv. Where the description carries no boundary at all, the whole of it
/// is prose: a payload set as a paragraph is untidy, where a sentence set as
/// a command is a lie about what the provider said. A description with a
/// fence that [`fenced`] doesn't split at is all prose too, whatever blank
/// lines it has, since they may be inside the fence.
///
/// The phone splits at a fence by the same rule (`DescriptionParts` in its
/// `Decision.kt`).
fn question_and_context(description: &str) -> (&str, &str) {
    let text = description.trim();
    match opening_fence(text) {
        Some(start) => fenced(text, start),
        None => paragraphed(text),
    }
    .unwrap_or((text, ""))
}

const FENCE: &str = "```";

/// Where the first fence of `text` is, if it opens a line. Three backticks
/// inside a sentence are being talked about rather than fencing anything.
fn opening_fence(text: &str) -> Option<usize> {
    text.find(FENCE)
        .filter(|&start| start == 0 || text[..start].ends_with('\n'))
}

/// The question and material either side of the fence at `start`.
///
/// A fence is the provider saying in so many words that what follows is not
/// prose, so it is the boundary to prefer where there is one.
fn fenced(text: &str, start: usize) -> Option<(&str, &str)> {
    /// What cagents writes after a fence. Any other word is part of the
    /// text, as in "```rm".
    const LANGUAGES: [&str; 4] = ["", "sh", "text", "diff"];
    let (language, body) = text[start + FENCE.len()..].split_once('\n')?;
    let language = language.trim();
    if !LANGUAGES
        .iter()
        .any(|known| language.eq_ignore_ascii_case(known))
    {
        return None;
    }
    let body = body.trim_end();
    // Only a fence on a line of its own closes the block.
    let (above, last) = body.rsplit_once('\n').unwrap_or(("", body));
    let body = if last.trim() == FENCE { above } else { body };
    // The first line keeps its indentation.
    let body = body.trim_end().trim_start_matches(['\r', '\n']);
    (!body.is_empty()).then(|| (text[..start].trim_end(), body))
}

/// The question and material either side of the first blank line.
fn paragraphed(text: &str) -> Option<(&str, &str)> {
    let mut from = 0;
    while let Some(index) = text[from..].find('\n') {
        let at = from + index;
        // A line holding nothing but whitespace is still a blank line, and a
        // carriage return is not content either.
        let rest = text[at + 1..].trim_start_matches([' ', '\t', '\r']);
        if rest.starts_with('\n') {
            return Some((text[..at].trim_end(), rest.trim()));
        }
        from = at + 1;
    }
    None
}

/// How much an answer commits the reader to.
///
/// This is what orders the answers and decides which of them the keyboard
/// reaches first. The model carries no such flag - a provider hands over a
/// list of ids and labels - so it is read from the vocabulary the providers
/// actually use. Reading one wrong costs an answer its place in the row,
/// never its meaning: every answer the provider offered is still drawn, and
/// still sends exactly the decision it names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Stake {
    /// Agreeing to this one thing.
    Once,
    /// Refusing, which is the answer that cannot cost the reader anything.
    Refuse,
    /// Agreeing to everything like it for the rest of the session.
    Session,
}

/// Whether either half of a choice's identity mentions `needle`.
///
/// Both are searched because a provider naming its decisions
/// `decision-0`,`decision-1` leaves the meaning entirely in the label, while
/// one labelling them from a payload leaves it entirely in the id. Compared
/// without allocating, because this runs for every answer of every pending
/// question on every frame.
fn mentions(choice: &chat::Choice, needle: &str) -> bool {
    let found = |text: &str| {
        text.len() >= needle.len()
            && text
                .as_bytes()
                .windows(needle.len())
                .any(|window| window.eq_ignore_ascii_case(needle.as_bytes()))
    };
    found(&choice.id) || found(&choice.label)
}

fn stake(choice: &chat::Choice) -> Stake {
    const REFUSALS: [&str; 5] = ["deny", "decline", "reject", "cancel", "abort"];
    const BREADTH: [&str; 4] = ["session", "always", "every", "remember"];
    // What follows names the rule, and a command or a host can hold any of
    // the words below.
    if choice.label.starts_with(chat::DENY_AND_REMEMBER) {
        return Stake::Refuse;
    }
    if choice.label.starts_with(chat::ALLOW_AND_REMEMBER) {
        return Stake::Session;
    }
    if REFUSALS.iter().any(|word| mentions(choice, word)) {
        Stake::Refuse
    } else if chat::decides_with_terms(choice)
        || choice.label.ends_with(chat::FOR_THIS_CHAT)
        || BREADTH.iter().any(|word| mentions(choice, word))
    {
        Stake::Session
    } else {
        Stake::Once
    }
}

/// An affirmative question control is visually primary even when skipping is
/// available. What a consent would do, or an approval or a plan that doesn't
/// say it in parts, can't be told from its answers, so none of them is.
fn primary_answer(request: &chat::Request) -> Option<&chat::Choice> {
    match request.kind {
        chat::RequestKind::Question => request
            .actions
            .iter()
            .find(|choice| stake(choice) == Stake::Once),
        chat::RequestKind::Approval | chat::RequestKind::Plan | chat::RequestKind::Consent => None,
    }
}

/// The answer that sends the note a refusal can carry.
fn noted_refusal(request: &chat::Request) -> Option<&chat::Choice> {
    request
        .actions
        .iter()
        .find(|choice| choice.id == chat::DENY && request.takes_denial_note())
}

/// Whether the reader has written the note only a refusal sends.
pub(super) fn denial_noted(request: &chat::Request, answers: &Answers) -> bool {
    answers
        .get(&(request.id.clone(), chat::DENIAL_NOTE.to_owned()))
        .is_some_and(|value| !value.typed.trim().is_empty())
}

/// The box a refusal's note is written in.
pub(super) fn denial_note_id(target: Target, request: &str) -> widget::Id {
    card_control_id(target.card, &format!("chat-denial-note-{request}"))
}

/// Enter submits a question form, never a permission, consent, plan, or
/// fieldless yes/no confirmation. The latter has no edited answer to submit
/// deliberately.
fn submit_answer(request: &chat::Request) -> Option<&chat::Choice> {
    if request.fields.is_empty() || request.kind == chat::RequestKind::Plan {
        return None;
    }
    primary_answer(request)
}

/// Whether `request` asks questions that its provider rejects with any blank
/// answer (Claude's `AskUserQuestion` and Codex's `requestUserInput`). Other
/// question forms, such as ACP elicitations, can have optional fields that are
/// valid to leave blank.
fn requires_all_answers(request: &chat::Request) -> bool {
    request.kind == chat::RequestKind::Question
        && !request.fields.is_empty()
        && chat::QUESTION_WAITING.contains(&request.description.as_str())
}

/// Whether a question's current answers satisfy its provider's required fields
/// so submitting will not immediately fail with an empty-answer error.
fn question_submittable(request: &chat::Request, answers: &Answers) -> bool {
    !requires_all_answers(request)
        || request.fields.iter().all(|field| {
            answers
                .get(&(request.id.clone(), field.id.clone()))
                .is_some_and(|value| {
                    let sent = value.sent(field);
                    !sent.is_empty() && sent.iter().all(|entry| !entry.trim().is_empty())
                })
        })
}

/// Why a question's submit button cannot be pressed before every required
/// field has an answer.
fn incomplete_answer_reason(request: &chat::Request) -> &'static str {
    if request.fields.len() == 1 {
        let field = &request.fields[0];
        if field.choices.is_empty() {
            "Type an answer first"
        } else if !field_value::takes_typed(field) {
            "Choose an answer first"
        } else {
            "Choose or type an answer first"
        }
    } else {
        "Answer every question first"
    }
}

/// The models `query` names, in the order the provider offered them.
///
/// The match is a case-insensitive substring of the whole identifier,
/// including its provider prefix, because that is how a reader recalls a
/// model: they remember `sonnet` or `4-5`, not whether the provider spelled
/// it `anthropic/claude-sonnet-4-5` or `Claude Sonnet 4.5`. Both the
/// identifier and the label are searched, so typing what the row shows finds
/// the row.
fn model_hits<'a>(models: &'a [chat::Model], query: &str) -> Vec<&'a chat::Model> {
    let query = query.trim().to_lowercase();
    models
        .iter()
        .filter(|model| {
            query.is_empty()
                || model.id.to_lowercase().contains(&query)
                || model_choice_label(model).to_lowercase().contains(&query)
        })
        .collect()
}

impl Cagents {
    /// What `card`'s pane says it is in the middle of, naming the account
    /// a conversation is moving to.
    fn chat_view_transition(&self, card: CardId) -> ViewTransition<'_> {
        let phase = self.chat_ui.phases.get(&card);
        if self.chat_opens_to_page(card)
            && let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card)
        {
            let sends = runtime.send_waits_for_provider();
            let attaching = self.holds_start(card).then(|| {
                if runtime.choosing_attachments() {
                    Attaching::Choice
                } else {
                    Attaching::Loading
                }
            });
            return ViewTransition::ConnectingToPage {
                provider: runtime.session.launch.provider,
                sends,
                attaching,
                long: runtime.snapshot.has_earlier,
                quiet: !sends && attaching.is_none() && runtime.page_is_quiet(),
            };
        }
        match ViewTransition::from(phase) {
            ViewTransition::FirstStart
                if self
                    .chat_ui
                    .draft_checkpoints
                    .get(&card)
                    .is_some_and(|pending| pending.automatic_account) =>
            {
                ViewTransition::PreparingAutomaticDraft
            }
            ViewTransition::Idle
                if matches!(self.cards.get(&card), Some(CardRuntime::Chat(runtime))
                    if runtime.draft_permission.checking_start.is_some()) =>
            {
                ViewTransition::PreparingAutomaticDraft
            }
            ViewTransition::MovingAccount { send, .. } => ViewTransition::MovingAccount {
                account: match phase {
                    Some(Phase::Starting(attempt)) => self.chat_account_name(
                        attempt.session.launch.provider,
                        &attempt.session.launch.recipe,
                    ),
                    _ => None,
                },
                send,
            },
            ViewTransition::Idle
                if matches!(
                    self.cards.get(&card),
                    Some(CardRuntime::Chat(runtime)) if self.chat_ui.routing_sends.contains_key(&runtime.target)
                ) =>
            {
                ViewTransition::CheckingAccountUsage
            }
            ViewTransition::Idle
                if matches!(
                    self.cards.get(&card),
                    Some(CardRuntime::Chat(runtime)) if self.chat_ui.capacity_routes.contains_key(&runtime.target)
                ) =>
            {
                ViewTransition::ChoosingAccount
            }
            transition => transition,
        }
    }

    /// What `card`'s pane shows it is in the middle of, including a change
    /// held until the shared workspace can record it.
    fn chat_pane_transition(&self, card: CardId) -> ViewTransition<'_> {
        if self.waiting_workspace_chat_transition(card) {
            ViewTransition::WaitingForWorkspace
        } else if self.first_send_held(card) {
            // A first message waiting for its channel or project to load has
            // begun the first start: its draft is fixed until it goes, and
            // the message says what it waits on.
            ViewTransition::FirstStart
        } else if self.chat_rejoins_quietly(card) || self.start_carries_message(card) {
            ViewTransition::Idle
        } else if self.waits_for_chat_return(card) {
            // One thing to read, whether or not an attempt is out right now.
            ViewTransition::Connecting { writes: false }
        } else {
            match self.chat_view_transition(card) {
                ViewTransition::FirstStart | ViewTransition::Connecting { .. }
                    if self.start_keeps_draft(card) =>
                {
                    ViewTransition::Connecting { writes: true }
                }
                transition => transition,
            }
        }
    }

    /// What the rows of `card`'s `+` menu can be pressed by, as its pane draws
    /// them: whether the chat is in the middle of a change, and whether its
    /// projects are still loading.
    pub(super) fn composer_menu_waits(&self, card: CardId) -> (bool, bool) {
        (
            self.chat_pane_transition(card).holds_pane(),
            self.workspace_holds_chat_start(card),
        )
    }

    /// Whether `card`'s composer is drawn read-only now.
    pub(in crate::app) fn chat_composer_read_only(&self, card: CardId) -> bool {
        matches!(self.cards.get(&card), Some(CardRuntime::Chat(_)))
            && self.chat_pane_transition(card).holds_draft()
    }

    /// What Enter and Send say while `card`'s pane is in the middle of a
    /// change that takes no message, as its status line names the change.
    /// A draft's first start says its own, which knows whether a first
    /// message is already on its way.
    pub(super) fn chat_transition_refusal(
        &self,
        card: CardId,
        runtime: &Runtime,
    ) -> Option<(SendRefusal, String)> {
        let provider = runtime.session.launch.provider.label();
        let phase = self.chat_ui.phases.get(&card);
        let transition = self.chat_pane_transition(card);
        let reason = match transition {
            ViewTransition::WaitingForWorkspace => SendRefusal::WaitingForWorkspace,
            ViewTransition::FirstStart
            | ViewTransition::Resuming
            | ViewTransition::Connecting { .. }
            | ViewTransition::ConnectingToPage { .. } => SendRefusal::Starting,
            ViewTransition::Closing => SendRefusal::PaneClosing,
            _ => SendRefusal::ConversationTransition,
        };
        let note = match transition {
            ViewTransition::Idle | ViewTransition::ConnectingToPage { sends: false, .. } => {
                return None;
            }
            // The line above the box says when it goes.
            ViewTransition::ConnectingToPage { sends: true, .. } => {
                "Press Cancel to change your message before it's sent.".to_owned()
            }
            ViewTransition::PreparingAutomaticDraft => {
                "Preparing to send on another account. You can still cancel.".into()
            }
            ViewTransition::CheckingAccountUsage => {
                "Checking usage on other accounts. Cancel to keep editing your message.".into()
            }
            ViewTransition::ChoosingAccount => {
                "Choosing an account for this chat. Cancel to keep editing your message."
                    .into()
            }
            ViewTransition::WaitingForWorkspace => {
                "This chat is waiting for your projects to load. Try sending in a moment; your message is kept."
                    .into()
            }
            // The composer still holds the message being sent.
            ViewTransition::FirstStart if matches!(phase, Some(Phase::SavingDraft { .. })) => {
                "Your message is being sent.".into()
            }
            ViewTransition::FirstStart if runtime.is_draft() => return None,
            ViewTransition::FirstStart => {
                "Starting this chat. Try sending in a moment; your message is kept.".into()
            }
            ViewTransition::Resuming => format!(
                "{provider} is starting again on this chat. Try sending in a moment; your message is kept."
            ),
            ViewTransition::MovingAccount {
                account,
                send: Some(PendingSend::Waiting),
            } => format!(
                "This message is sent once the chat has moved to {}. To change it first, press Cancel.",
                account.unwrap_or("another account")
            ),
            ViewTransition::MovingAccount {
                send: Some(PendingSend::Cancelling),
                ..
            } => "Cancelling sending this message. Edit it once that is done.".into(),
            ViewTransition::MovingAccount {
                account,
                send: None,
            } => format!(
                "This chat is moving to {}. Try sending once it has moved; your message is kept.",
                account.unwrap_or("another account")
            ),
            ViewTransition::Connecting { .. } => {
                "Connecting to this chat. Try sending in a moment; your message is kept."
                    .into()
            }
            ViewTransition::Returning => {
                "This chat is opening in a terminal, so it can't take messages here. Your message is kept for when you open it in chat again."
                    .into()
            }
            // Start a new conversation closes this one and takes the draft
            // along.
            ViewTransition::Closing
                if matches!(phase, Some(Phase::Closing { restart: Some(_), .. })) =>
            {
                "A new chat is starting with your message. Send it once it is ready."
                    .into()
            }
            // Closing a chat that couldn't open discards what was written, as
            // the reader confirmed, and one its provider never named can't be
            // opened again.
            ViewTransition::Closing
                if self.blocked_draft_discard(card).is_some()
                    || runtime.return_session().launch.session_id.is_none() =>
            {
                "This chat is closing, so it can't take messages.".into()
            }
            ViewTransition::Closing => {
                "This chat is closing, so it can't take messages. Your message is kept for when you open it again."
                    .into()
            }
            ViewTransition::SessionChange => {
                "This chat is being updated. Try sending in a moment; your message is kept."
                    .into()
            }
        };
        Some((reason, note))
    }

    /// Where the conversation works, and its current worktree branch when the
    /// user chooses to display it in the composer status bar.
    fn chat_place(&self, runtime: &Runtime) -> Place {
        let card = runtime.target.card;
        let directory = &runtime.session.launch.recipe.working_directory;
        Place {
            scope: self.new_chat_scope(runtime),
            fitted: self.is_boxed_draft(card),
            works_in: if self.page_boxes.card(card).is_some() {
                self.page_box_works_in(card)
            } else {
                self.card_chrome
                    .get(&card)
                    .and_then(|chrome| chrome.works_in.clone())
            },
            branch: self
                .settings
                .composer_status_bar
                .branch
                .then(|| self.listed_worktree_holding(directory))
                .flatten()
                .and_then(|(_, worktree)| worktree.branch.clone()),
        }
    }

    /// The models of `provider` that `runtime`'s model picker lists, and the
    /// default it tags: those of the account the conversation runs on, or of
    /// the one a draft moved to `provider` would start on.
    pub(super) fn offered_catalog(
        &self,
        runtime: &Runtime,
        provider: Provider,
    ) -> Option<&crate::account::cache::Catalog> {
        let recipe = &runtime.session.launch.recipe;
        let account = if provider == runtime.session.launch.provider {
            self.chat_account(provider, recipe)
        } else {
            // Only an open picker shows another provider's models.
            runtime.model_picker.as_ref().map(|_| {
                self.default_account_for_directory(provider, &recipe.working_directory)
                    .id()
            })
        };
        self.account_ui
            .catalog_for(provider, account.as_ref())
            .map(|listed| &listed.catalog)
    }

    /// The accounts the composer of `runtime`'s chat shows. Its ring makes
    /// way while the line above the composer says the account is out.
    pub(super) fn composer_accounts(&self, runtime: &Runtime) -> Option<ChatAccounts<'_>> {
        let launch = &runtime.session.launch;
        let model = runtime
            .shown_model()
            .id
            .or_else(|| crate::chat::fresh::claude_option(&launch.recipe.arguments, "--model"));
        let mut accounts =
            self.chat_accounts_for_model(launch.provider, runtime.next_recipe(), model)?;
        accounts.leaves = runtime
            .next_account
            .as_ref()
            .and_then(|_| self.chat_account_name(launch.provider, &launch.recipe));
        accounts.movable = self.can_pick_next_account(runtime);
        if runtime.said_out_of_usage().is_some() && accounts.leaves.is_none() {
            accounts.gauge = accounts.gauge.filter(|gauge| !gauge.out);
        }
        Some(accounts)
    }

    /// Whether the line that tells of a usage limit is in sight above the
    /// composer of the chat in `card`.
    pub(in crate::app) fn limit_line_shown(&self, card: CardId) -> bool {
        self.workspace.visibility(card) == Some(VisibilityClass::Visible)
            && matches!(
                self.cards.get(&card),
                Some(CardRuntime::Chat(runtime)) if runtime.limit_line_in_view()
            )
    }

    /// Whether the composer of the chat in `card` is sure to name its
    /// account. A split pane's draws the name only in the room its other
    /// controls leave (see [`FOOTER_NAME_LEAST`]), so it doesn't count.
    pub(in crate::app) fn composer_names_account(&self, card: CardId) -> bool {
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) else {
            return false;
        };
        self.settings.composer_status_bar.account
            && !runtime.awaiting_admission()
            && !runtime.closed_elsewhere
            && FooterFit::for_width(self.chat_width(card)) == FooterFit::Wide
            && self.composer_accounts(runtime).is_some()
    }

    /// The width the chat in `card` is drawn at.
    fn chat_width(&self, card: CardId) -> f32 {
        if self.quick_chat.card(card).is_some() {
            return self.quick_chat_width();
        }
        // A page's box is as wide as the page.
        let card = self.hosting_pane(card);
        self.presented_pane_width(card)
            .min(super::layout::READING_COLUMN)
    }

    pub(in crate::app) fn chat_view(&self, card: CardId) -> Element<'_, Message> {
        let in_box = self.is_boxed_draft(card);
        // The conversation starts clear of the inspector toggle, and scrolls
        // beneath it and the split-view controls, so its messages keep to the
        // composer's edge. The bars over it (Find bar, Image viewer toolbar)
        // end beside both, so their buttons remain clickable.
        let (trailing_clearance, transient_bar_clearance) = if in_box {
            (0.0, 0.0)
        } else {
            (
                self.inspector_toggle_clearance(card, super::layout::READING_COLUMN),
                self.pane_corner_clearance(card),
            )
        };
        if let Some(done) = self.unnamed_agent_view(card) {
            return done;
        }
        match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) if runtime.awaiting_admission() => {
                runtime.pending_admission_view(trailing_clearance, self.pending_pane(card))
            }
            Some(CardRuntime::Chat(runtime)) => {
                let active_clearance = if runtime.find.is_some() || runtime.image_viewer.is_some() {
                    transient_bar_clearance
                } else {
                    0.0
                };
                runtime.under_toggle.set(trailing_clearance);
                let place = self.chat_place(runtime);
                let accounts = self.composer_accounts(runtime);
                // A draft chooses among every provider it could start on,
                // its own first; a started conversation only among its own
                // provider's models.
                let current = runtime.session.launch.provider;
                let offers = if runtime.is_draft() {
                    std::iter::once(current)
                        .chain(MODEL_FAMILIES.into_iter().filter(|provider| {
                            *provider != current
                                && provider.has_native_chat()
                                && self.account_ui.offers(*provider)
                        }))
                        .map(|provider| {
                            let catalog = self.offered_catalog(runtime, provider);
                            Offer {
                                provider,
                                models: catalog
                                    .map_or(&[][..], |catalog| catalog.models.as_slice()),
                                catalog,
                            }
                        })
                        .collect()
                } else {
                    vec![Offer {
                        provider: current,
                        models: &runtime.snapshot.models,
                        catalog: self.offered_catalog(runtime, current),
                    }]
                };
                runtime.show_agents_beside(self.inspector_lists_agents(card));
                runtime
                    .model_catalogs
                    .replace(self.account_ui.model_catalogs());
                runtime.limit_ways.replace(self.limit_ways(runtime));
                runtime
                    .continuing
                    .set(self.chat_ui.continuing_on.contains_key(&card));
                runtime
                    .read_only_is_default
                    .set(self.read_only_is_default(runtime));
                let in_use = self.card_holds_keyboard(card);
                runtime.has_keyboard.set(in_use);
                runtime.called.replace(
                    self.card_state(card)
                        .filter(|_| !in_use)
                        .map(|state| self.card_display_title(state).to_owned()),
                );
                runtime.starter.replace(self.starter(runtime));
                runtime.unalerted.set(self.unalerted_ends(card));
                runtime.left_unfinished(
                    self.left_unfinished(&runtime.session),
                    self.waits_after_cut(&runtime.session),
                );
                let reset_controls = self.chat_reset_controls(
                    runtime.session.launch.provider,
                    &runtime.session.launch.recipe,
                );
                let limit_wait = runtime.limit_wait_view(reset_controls.as_ref());
                if runtime.may_show_patches() {
                    runtime.show_patches_of(
                        self.worktree_scope_for(runtime.working_directory()),
                        self.takes_messages(card),
                    );
                }
                let view = runtime.view_with_resets(
                    self.chat_auth_recovery(runtime),
                    self.chat_pane_transition(card),
                    self.settings.chat_enter_sends,
                    self.settings.context_usage_display,
                    self.settings.composer_status_bar,
                    &self.settings.keyboard_shortcuts,
                    self.chat_width(card),
                    if self.page_boxes.card(card).is_some() {
                        self.page_box_height()
                    } else if in_box {
                        self.quick_chat_height()
                    } else {
                        self.body_height()
                    },
                    active_clearance,
                    place,
                    !self.composer_covered(card),
                    accounts,
                    offers,
                    self.default_footer(runtime),
                    reset_controls,
                    self.chat_offers_fresh_conversation(card),
                    self.draft_provider_note(card),
                    self.missing_cli_action(current),
                    self.antigravity_account_recovery_required(card),
                    self.workspace_holds_chat_start(card),
                    self.composer_send_refusal(runtime.target),
                    self.chat_provider_available(current),
                    self.prompt_answering_for(runtime.session.id),
                    self.project_trust_card(runtime)
                        .into_iter()
                        .chain(self.automation_request_cards(card))
                        .collect(),
                    limit_wait,
                    effective_surface_scale(
                        self.window_geometry.scale_factor,
                        self.settings.ui_scale,
                    ),
                    self.message_about(card),
                );
                match self
                    .account_recovery_controls(card)
                    .filter(|_| !runtime.closed_elsewhere)
                {
                    Some(recovery) => widget::column::with_children(vec![recovery, view]).into(),
                    None => view,
                }
            }
            _ => widget::row::with_children(vec![
                crate::ui_controls::activity_spinner(
                    f32::from(design::ROW_ICON_SIZE),
                    design::accent_color,
                ),
                design::body("Connecting to chat…").into(),
            ])
            .spacing(step::GAP_S)
            .align_y(Alignment::Center)
            .padding(iced::Padding::new(step::GAP_M).right(step::GAP_M.max(trailing_clearance)))
            .into(),
        }
    }
}

/// Prefer concrete activity from the newest assistant item when available.
pub(super) fn activity_label(snapshot: &chat::Snapshot) -> &'static str {
    if snapshot.has_later {
        return "Working";
    }
    items_activity(&snapshot.items)
}

/// What the newest of `items` says an agent is doing.
pub(super) fn items_activity(items: &[Arc<chat::Item>]) -> &'static str {
    match items
        .last()
        .filter(|item| item.role == chat::Role::Assistant)
        .map(|item| &item.content)
    {
        Some(ItemContent::Text { thinking: true, .. }) => "Thinking",
        Some(ItemContent::Text { .. }) => "Responding",
        Some(ItemContent::Command {
            status: chat::ToolStatus::Running,
            ..
        }) => "Running command",
        _ => "Working",
    }
}

/// Each item belongs to this transcript's stream; advancing it ends the thought.
/// `index` is the thought's place in `items`, which every caller already
/// holds, so asking costs nothing however long the transcript is.
fn reasoning_finished(items: &[Arc<chat::Item>], busy: bool, index: usize) -> bool {
    !busy || index + 1 < items.len()
}

/// The thought's own timestamps describe its work. Older providers without an
/// end can use the next observation in this same stream, or its recorded end.
/// `index` is the thought's place in `items`.
fn reasoning_elapsed(
    items: &[Arc<chat::Item>],
    index: usize,
    finished: bool,
    finished_at: Option<u64>,
) -> Option<String> {
    if !finished {
        return None;
    }
    let item = items.get(index)?;
    let start = item.started_at?;
    let end = item
        .at
        .or_else(|| {
            items
                .get(index + 1)
                .and_then(|next| next.started_at.or(next.at))
        })
        .or_else(|| finished_at.filter(|_| index + 1 == items.len()))?;
    // Under a second reads as "0s", which says nothing.
    let millis = end.saturating_sub(start);
    (millis >= 1_000).then(|| disclosure::duration(millis))
}

/// The providers a draft offers, in the order its picker lists them after
/// its own.
/// A provider without native chat is never offered.
pub(super) const MODEL_FAMILIES: [Provider; Provider::MODEL_FAMILY_ORDER.len()] =
    Provider::MODEL_FAMILY_ORDER;

/// One provider's models, as a draft's picker offers them.
struct Offer<'a> {
    provider: Provider,
    /// What the provider listed last, under its default model. Empty where
    /// it never has, and then the picker offers the default alone.
    models: &'a [chat::Model],
    catalog: Option<&'a crate::account::cache::Catalog>,
}

/// What a provider is called where its models are listed.
pub(super) fn family_label(provider: Provider) -> &'static str {
    provider.family_label()
}

/// Where a conversation runs, as its footer names it.
#[derive(Clone, Default)]
struct Place {
    /// "Works in api · main", for a pane shown in another project.
    works_in: Option<String>,
    /// Current worktree branch, shown when enabled in composer status bar settings.
    branch: Option<String>,
    /// The project and device a new chat can still change.
    scope: Option<super::new_chat_scope::NewChatScope>,
    /// Whether a new chat takes only the room its composer needs, shown over
    /// something else rather than in a pane.
    fitted: bool,
}

/// How much of a command an agent waits on its row shows before the rest
/// fades. The caption shares its row with the agent's name, which comes
/// first.
const BACKGROUND_WORK_CHARS: usize = 24;

/// How a caption naming one command an agent waits on starts.
const WAITING_ON: &str = "Waiting on ";

/// The most of an agent's caption its row shows: one naming the command it
/// waits on, as far as [`BACKGROUND_WORK_CHARS`] of it and a character more
/// that the fade dims. `WAITING_ON` is ASCII, so its length in bytes is its
/// length in characters.
pub(super) const AGENT_CAPTION_CHARS: usize = WAITING_ON.len() + BACKGROUND_WORK_CHARS + 1;
const _: () = assert!(WAITING_ON.is_ascii());

/// Whether a delivery draws its message actions: while its detail shows,
/// or always when it cannot be opened, so a message that is only its row
/// still offers its copy and its time on hover.
fn delivery_actions(has_body: bool, monitor: bool, long: bool, expanded: bool) -> bool {
    let shown = (expanded || monitor) && has_body;
    shown || !delivery_opens(has_body, monitor, long)
}

/// Whether a delivery's row opens its detail: it has one, and it is not a
/// monitor event short enough to be shown whole.
fn delivery_opens(has_body: bool, monitor: bool, long: bool) -> bool {
    has_body && (!monitor || long)
}

/// A monitor's event, whose body is shown without being opened.
fn delivery_monitor(kind: chat::DeliveryKind, summary: &str) -> bool {
    kind == chat::DeliveryKind::Notice && summary.starts_with("Monitor event: ")
}

/// Whether a delivery has more to show than its heading's first line: a
/// prepared notice's body, or a message's body or the rest of its heading.
/// Its sender's address is not something to show: the heading names it.
fn delivery_has_body(
    notice: Option<&literal_content::NoticeData>,
    body: &str,
    remainder: &str,
) -> bool {
    notice.map_or_else(
        || !body.is_empty() || !remainder.is_empty(),
        |notice| !notice.body.full.is_empty(),
    )
}

/// A delivery's heading as its first line, which its row shows, and the lines
/// after it, which wait for its detail.
fn delivery_heading_lines(heading: &str) -> (&str, &str) {
    heading
        .split_once(['\r', '\n'])
        .map_or((heading, ""), |(first, rest)| {
            (first, rest.trim_start_matches(['\r', '\n']))
        })
}

/// How much of a heading's first line its row carries.
const DELIVERY_TITLE_CHARS: usize = 1024;

/// What an opened delivery draws of its heading above its body, in the order
/// drawn: the later lines, then a first line longer than its row carries.
/// Each comes with where in the message a selection finds it.
fn delivery_heading_detail<'a>(
    first: &'a str,
    remainder: &'a str,
) -> impl Iterator<Item = ([u32; 2], &'a str)> {
    let overlong = first.chars().nth(DELIVERY_TITLE_CHARS).is_some();
    [
        (!remainder.is_empty()).then_some(([3, 0], remainder)),
        overlong.then_some(([3, 1], first)),
    ]
    .into_iter()
    .flatten()
}

/// The agent a report's title names, as `Agent "NAME"` or `Agent NAME`
/// say it.
fn delivery_agent_name(title: &str) -> Option<&str> {
    let name = title.strip_prefix("Agent ")?;
    let name = name
        .strip_prefix('"')
        .and_then(|name| name.strip_suffix('"'))
        .unwrap_or(name);
    (!name.trim().is_empty()).then_some(name)
}

/// A message's or a report's row, where its sender gave no summary: whom it
/// is from, then `preview`, the start of what it says, as a sent message's
/// row reads, so the conversation can be followed without opening each one.
/// A narrow row keeps whom it is from, its name shortened as a sent
/// message's row shortens whom it went to.
fn delivery_message_line(
    kind: chat::DeliveryKind,
    title: &str,
    summary: &str,
    body: &str,
    preview: Option<&str>,
) -> Option<disclosure::Headline> {
    let summarized = !summary.trim().is_empty() && summary.trim() != body.trim();
    // A report the provider headed with how its agent ended, as `Agent
    // "Review" finished`, is told by its outcome instead.
    let headed = kind == chat::DeliveryKind::Report && !title.starts_with(kind.verb());
    if kind == chat::DeliveryKind::Notice || summarized || headed {
        return None;
    }
    let preview = preview?;
    let kept = match title.strip_prefix(kind.verb()).map(str::trim_start) {
        Some(name) if !name.is_empty() => {
            format!("{} {}", kind.verb(), super::coordination::kept_name(name))
        }
        _ => title.to_owned(),
    };
    Some(disclosure::Headline::Line {
        text: format!("{title}: {preview}"),
        kept,
    })
}

/// When a permission request came, by the clock: `09:12`, and the day too once
/// it isn't today.
fn request_time(item: &chat::Item) -> Option<disclosure::Elapsed> {
    let at = crate::ui_controls::timestamp_ms(item.started_at.or(item.at)?)?;
    let time = crate::ui_controls::Calendar::now().clock(at);
    Some(time.strip_prefix("today ").unwrap_or(&time).into())
}

/// The session a message came from, where its row can open it: a cagents
/// message names its sender by the first eight hex digits of the session's
/// ID, followed by the computer it is on when that is another, which this
/// one cannot open. A provider's own teammate or subagent IDs are not
/// sessions.
fn delivery_sender_session(kind: chat::DeliveryKind, sender: &str) -> Option<&str> {
    (kind == chat::DeliveryKind::Message
        && sender.len() == 8
        && sender
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)))
    .then_some(sender)
}

/// The name in an agent's report headline, also used in its accessible heading.
/// The provider's report and its copy action keep the original wording.
fn delivery_report_name(title: &str, heading: &mut String) -> Option<String> {
    let name = delivery_agent_name(title)?;
    let plain = reasoning::one_line(name);
    if plain != name && heading.starts_with(title) {
        let start = if title.starts_with("Agent \"") && title.ends_with('"') {
            "Agent \"".len()
        } else {
            "Agent ".len()
        };
        heading.replace_range(start..start + name.len(), &plain);
    }
    Some(plain.chars().take(1024).collect())
}

fn delivery_command_failed(heading: &str) -> bool {
    turn::command_outcome(heading).is_some_and(|(_, outcome)| outcome.starts_with("failed"))
}

/// `text` as it reads after other words: a badge continues its row's title.
fn lowercase_initial(text: &str) -> String {
    let mut chars = text.chars();
    chars
        .next()
        .map(|initial| initial.to_lowercase().chain(chars).collect())
        .unwrap_or_default()
}

/// Whether a delivery may be an agent's report, which says how the agent
/// its sender names stands now: what [`delivery_report_outcome`] reads.
pub(super) fn delivery_names_agent(from: &str, sender: &str, summary: &str) -> bool {
    from.is_empty()
        && !sender.is_empty()
        && ["Agent ", "Workflow "]
            .iter()
            .any(|prefix| summary.trim_start().starts_with(prefix))
}

fn delivery_report_outcome<'a>(from: &str, heading: &'a str) -> Option<(&'a str, &'a str)> {
    if !from.is_empty()
        || !["Agent ", "Workflow "]
            .iter()
            .any(|prefix| heading.starts_with(prefix))
    {
        return None;
    }
    [" was stopped", " finished", " failed"]
        .into_iter()
        .find_map(|outcome| {
            heading
                .strip_suffix(outcome)
                .map(|title| (title, outcome.trim()))
        })
}

/// How `agent` stands, given what it waits on if it waits on work of its
/// own that its transcript names; see [`Runtime::native_child_status`].
fn agent_caption<'a>(agent: &chat::Subagent, work: Option<&'a str>) -> &'a str {
    if let Some(unloaded) = agent.unloaded() {
        return unloaded;
    }
    match agent.status {
        chat::ToolStatus::Running if agent.waiting => "Waiting",
        chat::ToolStatus::Waiting => work.unwrap_or("Waiting on background work"),
        chat::ToolStatus::Running => "Working",
        chat::ToolStatus::Succeeded => "Finished",
        chat::ToolStatus::Failed => "Failed",
        chat::ToolStatus::Denied => "Denied",
        chat::ToolStatus::Stopped => "Stopped",
        chat::ToolStatus::Ended => "Ended",
    }
}

/// How `agent` stands, as a row's trailing column marks it, with the words
/// of what it waits on where its transcript names that. A failure has no
/// mark there: the row's leading glyph tells it.
pub(super) fn agent_mark(
    agent: &chat::Subagent,
    work: Option<&str>,
) -> (Option<disclosure::Mark>, Option<String>) {
    use disclosure::Mark;
    if let Some(unloaded) = agent.unloaded() {
        return (None, Some(unloaded.into()));
    }
    let mark = match agent.status {
        chat::ToolStatus::Running if agent.waiting => {
            Mark::Waiting(crate::sidebar::AttentionState::Waiting)
        }
        chat::ToolStatus::Running => Mark::Working,
        chat::ToolStatus::Waiting => {
            return (
                Some(Mark::WaitingOnBackgroundWork),
                work.map(lowercase_initial),
            );
        }
        chat::ToolStatus::Succeeded => Mark::Finished,
        chat::ToolStatus::Failed => return (None, None),
        chat::ToolStatus::Denied => Mark::Denied,
        chat::ToolStatus::Stopped | chat::ToolStatus::Ended => Mark::Stopped,
    };
    (Some(mark), None)
}

/// When `agent` began working, or `None` where its transcript is unloaded or
/// carries no times.
fn agent_start_ms(agent: &chat::Subagent) -> Option<u64> {
    if agent.unloaded().is_some() {
        return None;
    }
    let first = agent.items.first()?;
    first.started_at.or(first.at)
}

/// How long `agent` has worked: from its first step to its last, or to now
/// while it has yet to end. `None` where its transcript carries no times.
pub(super) fn agent_elapsed_ms(agent: &chat::Subagent, now: Option<u64>) -> Option<u64> {
    let start = agent_start_ms(agent)?;
    let end = if agent.is_live() {
        now?
    } else {
        agent
            .items
            .iter()
            .rev()
            .find_map(|item| item.at.or(item.started_at))?
    };
    Some(end.saturating_sub(start))
}

/// Trailing elapsed time for `agent`: live while it works or waits, fixed once
/// it has settled.
pub(super) fn agent_elapsed(
    agent: &chat::Subagent,
    clock: &disclosure::SharedSourceClock,
) -> Option<disclosure::Elapsed> {
    if agent.is_live() {
        agent_start_ms(agent).map(|start_ms| disclosure::Elapsed::live(start_ms, clock.clone()))
    } else {
        agent_elapsed_ms(agent, None)
            .and_then(disclosure::shown_duration)
            .map(disclosure::Elapsed::Static)
    }
}

/// How a background command's notice marks its outcome: a failure by the
/// row's leading glyph, with its exit status, where it gave one, as words.
fn command_mark(outcome: &str) -> (Option<disclosure::Mark>, Option<String>) {
    match outcome {
        "finished" => (Some(disclosure::Mark::Finished), None),
        "stopped" => (Some(disclosure::Mark::Stopped), None),
        failed => (
            None,
            failed
                .strip_prefix("failed (")
                .and_then(|status| status.strip_suffix(')'))
                .map(str::to_owned),
        ),
    }
}

/// What each listed agent waiting on its own background work waits on, as
/// its caption says it, named once per installed publication so that
/// drawing and fingerprinting only look it up.
#[derive(Default)]
pub(super) struct AgentWork(HashMap<String, Box<str>>);

impl AgentWork {
    pub(super) fn observe(&mut self, agents: &[chat::Subagent]) {
        self.0.clear();
        for agent in agents {
            if let Some(caption) = Runtime::background_work(agent) {
                self.0.insert(agent.id.clone(), caption.into_boxed_str());
            }
        }
    }

    pub(super) fn get(&self, id: &str) -> Option<&str> {
        self.0.get(id).map(|caption| &**caption)
    }

    /// How `agent` stands, as [`Runtime::native_child_status`] says it.
    pub(super) fn caption<'a>(&'a self, agent: &chat::Subagent) -> &'a str {
        agent_caption(agent, self.get(&agent.id))
    }
}

/// How a delivery's one line reads; see [`Runtime::delivery_outcome`].
#[derive(Debug, PartialEq)]
struct DeliveryOutcome<'a> {
    title: &'a str,
    outcome: Option<Cow<'a, str>>,
    failed: bool,
    glyph: Icon,
    /// How the outcome is marked beside the row's time, and any words it
    /// still needs there.
    mark: Option<disclosure::Mark>,
    detail: Option<String>,
    heading: String,
    /// Whether it is an agent's report, whose row names the agent.
    report: bool,
}

/// The inputs of one scope's selection catalog; see [`Runtime::selection_key`].
#[derive(Clone, PartialEq, Eq)]
pub(super) struct SelectionKey {
    scope: Option<String>,
    presentation: u64,
    turns: revised::Stamp,
    busy: bool,
    /// The selected scope's item disclosures; a child with none has no set.
    expanded: Option<revised::Stamp>,
    opened: revised::Stamp,
    kept_previews: revised::Stamp,
    tool_groups_expanded: bool,
    failures: (u64, revised::Stamp, revised::Stamp),
    queued: Option<(u64, u64)>,
    /// The parts unfolded within items, such as a message's quotes.
    unfolded: Option<revised::Stamp>,
    /// The same disclosures, of rows whose items share an ID.
    rows: [revised::Stamp; 4],
    open_local_quote: Option<(u64, usize)>,
}

pub(super) struct ScrollAliases {
    scope: Option<String>,
    item_count: usize,
    turns: revised::Stamp,
    snapshot: std::sync::Weak<Snapshot>,
    item_ids: Option<revised::Stamp>,
    aliases: std::rc::Rc<scroll::Aliases>,
}

/// The selected scope's copy and selection catalog, built when something
/// reads it rather than whenever its text changes.
///
/// A streamed chunk changes the exposed text, but nothing reads the catalog
/// unless text is selected, a press starts a selection, or Find or Copy runs.
/// The document still changes as soon as a view presents new text, so Find's
/// document epoch moves exactly when it did while every view built it.
#[derive(Default)]
pub(super) struct SelectionDocument {
    /// The inputs the transcript last presented.
    presented: Option<SelectionKey>,
    /// The last catalog built, which may be older than `presented`.
    built: Option<(SelectionKey, Arc<selection::Catalog>)>,
    /// Keep one job per pane even while publications replace its inputs.
    building: Option<SelectionBuild>,
}

struct SelectionBuild {
    job: u64,
    key: SelectionKey,
    copy: Option<selection::CopyRequest>,
    /// What a middle click is to paste, which displaces no copy.
    primary: Option<selection::CopyRequest>,
}

impl SelectionDocument {
    /// Whether this holds neither a presented document nor a catalog.
    pub(super) fn is_empty(&self) -> bool {
        self.presented.is_none() && self.built.is_none()
    }
    /// Forget the document and release its catalog.
    pub(super) fn clear(&mut self) {
        self.presented = None;
        self.built = None;
    }
    /// A worker replies to the runtime's old target after a lifetime move.
    pub(super) fn retarget(&mut self) {
        self.building = None;
    }
    /// Present `catalog` as the document for `key`.
    #[cfg(test)]
    pub(super) fn install(&mut self, key: SelectionKey, catalog: Arc<selection::Catalog>) {
        self.presented = Some(key.clone());
        self.built = Some((key, catalog));
    }
}

/// What heads an Antigravity subagent's transcript: Antigravity reports only
/// some of a subagent's steps, so the reader knows the rest are not lost here.
pub(super) const ANTIGRAVITY_CHILD_STEPS: &str =
    "Antigravity shows only some of a subagent's steps, such as those that need your approval.";

/// What a subagent's transcript says in place of rows it has none of yet.
/// Thoughts with nothing to read draw no row, so a subagent with only those
/// has shown nothing yet and says so as one with no items does. The line
/// closing the transcript, `closing`, already says a running child is at
/// work: one fact, said once, rather than a wait above a spinning "Working".
/// One that ended without its record, such as an older agent of a large
/// team or one whose file is gone, says so, however it ended: that it failed
/// tells nothing of what it did.
fn child_placeholder(agent: &chat::Subagent, closing: bool) -> Option<&'static str> {
    let shown = agent
        .items
        .iter()
        .any(|item| !reasoning::contentless(&item.content));
    if shown {
        return None;
    }
    match (agent.is_running(), closing) {
        (true, true) => None,
        (true, false) => Some("Nothing from this subagent yet."),
        // Its provider has more of it than was read.
        (false, _) if agent.unloaded().is_some() => {
            Some("No recent subagent activity is available here.")
        }
        (false, _) => Some("No record of this subagent's work can be read here."),
    }
}

/// A stretch of thinking with nothing to read, as an open strip lists it
/// among its steps: a finished thought's line, which only its time names.
/// It keeps a step row's height and the air above it, so the strip's pitch
/// is unchanged.
fn pause_row<'a>(id: &str, millis: u64) -> virtualized::Row<'a, Message> {
    virtualized::Row::once(
        selection::logical_identity(id, &[9]),
        millis,
        step::GAP_XS + timeline_row(),
        None,
        move || pause_line(millis),
    )
}

/// A finished thought with nothing to read: a muted line that only its time
/// names, of a step row's height, without leading air (used inside a spaced
/// flat column).
fn pause_text_line(millis: u64) -> Element<'static, Message> {
    let label = format!("Thought for {}", disclosure::duration(millis));
    let name = format!("Reasoning: {label}");
    let line = disclosure::row(label, name, Icon::Reasoning, None, None, None, None);
    widget::container(line)
        .width(Length::Fill)
        .class(cosmic::theme::Container::custom(|theme| {
            widget::container::Style {
                text_color: Some(design::timeline_color(theme)),
                ..Default::default()
            }
        }))
        .into()
}

/// A finished thought with nothing to read, plus the air above it for rows
/// inside an open strip's virtualized column.
fn pause_line(millis: u64) -> Element<'static, Message> {
    widget::container(pause_text_line(millis))
        .width(Length::Fill)
        .padding(iced::Padding::ZERO.top(step::GAP_XS))
        .into()
}

/// What sits at the start of the loaded window while the provider still
/// holds earlier history and cannot say how much.
///
/// Gestures toward this edge request a page. The control also gives fitting
/// transcripts and failed requests an explicit way to navigate. The loading
/// state stays at the edge where the requested rows will appear.
fn earlier_history_view(target: Target, loading: bool, blocked: bool) -> Element<'static, Message> {
    let row = vec![
        widget::container(if loading {
            crate::ui_controls::activity_spinner(
                f32::from(design::COMPACT_ICON_SIZE),
                design::muted_color,
            )
        } else {
            widget::Space::new().into()
        })
        .center(Length::Fixed(f32::from(design::COMPACT_ICON_SIZE)))
        .into(),
        design::caption("Load earlier history")
            .class(cosmic::theme::Text::Custom(design::muted_text))
            .into(),
    ];
    widget::container(
        widget::button::custom(
            widget::row::with_children(row)
                .spacing(step::GAP_XS)
                .align_y(Alignment::Center),
        )
        .class(crate::ui_controls::control_style(false, None))
        .on_press_maybe((!blocked).then(|| action(Action::Command(target, Command::LoadEarlier)))),
    )
    .center_x(Length::Fill)
    .padding(step::GAP_S)
    .into()
}

/// What a reader has typed or picked so far, keyed by request and field.
pub(super) type Answers = HashMap<(String, String), FieldValue>;

/// One thing a question asks for: its own prompt, the answers the
/// provider offered for it, and a box for an answer of the reader's own
/// where the provider takes one.
///
/// A field's label is a header and its description is the question
/// itself, so they are drawn as those two things rather than as two
/// captions of equal weight. A field with choices keeps its text input
/// unless it is [`choices_only`](chat::Field::choices_only), because a
/// provider that offers options may still accept an answer that is not
/// one of them, and dropping the box would discard an answer it supports.
///
/// The field is the one at `index` in the request.
fn field_view<'a>(
    target: Target,
    context: &AnswerContext,
    request: &'a chat::Request,
    index: usize,
    answers: &'a Answers,
    available: bool,
    with_keys: bool,
) -> Element<'a, Message> {
    let field = &request.fields[index];
    let answer = answers.get(&(request.id.clone(), field.id.clone()));
    let mut rows: Vec<Element<'a, Message>> = Vec::new();
    if !field.label.is_empty() {
        rows.push(
            design::caption(field.label.as_str())
                .class(cosmic::theme::Text::Custom(design::muted_text))
                .into(),
        );
    }
    if !field.description.is_empty() {
        rows.push(
            widget::container(body(field.description.as_str()))
                .max_width(design::READABLE_MEASURE)
                .into(),
        );
    }
    if field.multiple && !field.choices.is_empty() {
        // Whether one answer or several are wanted is something only the
        // field knows, and a reader cannot tell it from a column of
        // identical rows.
        rows.push(
            design::caption("Choose any that apply.")
                .class(cosmic::theme::Text::Custom(design::muted_text))
                .into(),
        );
    }
    let mut offers: Vec<Element<'a, Message>> = Vec::with_capacity(field.choices.len());
    for (offered, choice) in field.choices.iter().enumerate() {
        let selected = answer.is_some_and(|answer| answer.chosen.contains(&choice.id));
        let mut label: Vec<Element<'a, Message>> = vec![
            design::body(choice.label.as_str())
                .width(Length::Fill)
                .into(),
        ];
        if !choice.description.is_empty() {
            // A choice's own explanation belongs inside the control it
            // explains. On a row of its own it read as one more answer.
            label.push(
                design::caption(choice.description.as_str())
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .width(Length::Fill)
                    .into(),
            );
        }
        let mut control = widget::button::custom(
            widget::row::with_children(vec![
                // A mark on every answer, chosen or not: it says that the
                // row is an answer, and by its shape whether one or
                // several can be chosen.
                crate::ui_controls::option_mark(selected, field.multiple),
                widget::column::with_children(label)
                    .spacing(step::GAP_XS)
                    .width(Length::Fill)
                    .into(),
            ])
            .spacing(step::GAP_S)
            .align_y(Alignment::Center),
        )
        .name(choice.label.as_str())
        .class(crate::ui_controls::control_style(selected, None))
        .selected(selected)
        .padding(iced::Padding::from([step::GAP_XS, step::GAP_S]))
        .width(Length::Fill)
        .on_press_maybe(available.then_some(action(Action::Choice(
            target,
            request.id.clone(),
            field.id.clone(),
            choice.id.clone(),
        ))));
        if !choice.description.is_empty() {
            control = control.description(choice.description.as_str());
        }
        // The permissions popover may draw the field at the same time, and an
        // ID names one control in the window.
        if with_keys {
            control = control.id(question_choice_id(target, request, index, offered));
        }
        offers.push(if field.multiple {
            crate::interaction::pressed(control, selected)
        } else {
            crate::interaction::radio(control, selected)
        });
    }
    if !offers.is_empty() {
        // The question isn't a stop for Tab, so its answers say it.
        let question = if field.description.is_empty() {
            field.label.as_str()
        } else {
            field.description.as_str()
        };
        let offers = widget::column::with_children(offers)
            .spacing(step::GAP_S)
            .width(Length::Fill);
        rows.push(if question.is_empty() {
            offers.into()
        } else {
            crate::ui_controls::named_group(
                offers,
                question,
                if field.multiple {
                    crate::ui_controls::Answers::Several
                } else {
                    crate::ui_controls::Answers::One
                },
            )
        });
    }
    if field_value::takes_typed(field) {
        let typed = answer.map_or("", |answer| answer.typed.as_str());
        let request_id = request.id.clone();
        let field_id = field.id.clone();
        // Claude uses the whole question as the field ID and the label as a
        // short heading. Name its answer box after the question.
        let claude_prompt =
            chat::is_claude_question_waiting(&request.description) && field.description == field.id;
        let name = if field.label.is_empty() || claude_prompt {
            field.description.as_str()
        } else {
            field.label.as_str()
        };
        rows.push(
            crate::ui_controls::field::text(
                if !field.choices.is_empty() {
                    "Or type an answer"
                } else if field.label.is_empty() {
                    "Your answer"
                } else {
                    field.label.as_str()
                },
                typed,
            )
            .id(question_text_id(target, request, index))
            .name(name)
            .secure(field.secret)
            .size(design::text_body())
            .on_input_maybe(available.then_some(move |value| {
                action(Action::Field(
                    target,
                    request_id.clone(),
                    field_id.clone(),
                    value,
                ))
            }))
            // Enter submits an available question form once required answers
            // are filled; permissions and consent require an explicit choice.
            .on_submit_maybe(
                submit_answer(request)
                    .filter(|_| available && question_submittable(request, answers))
                    .map(|choice| {
                        let answer = action(Action::Answer(Box::new(AnswerSubmission {
                            target,
                            host: context.host.clone(),
                            session: context.session,
                            request: Arc::new(request.clone()),
                            action: choice.id.clone(),
                        })));
                        move |_: String| answer.clone()
                    }),
            )
            .into(),
        );
    }
    widget::column::with_children(rows)
        .spacing(step::GAP_S)
        .width(Length::Fill)
        .into()
}

fn fast_mode_tooltip(mode: &crate::chat::FastMode) -> String {
    if let Some(reason) = mode.unavailable_reason() {
        return reason;
    }
    if mode.disabled_reason.is_some() {
        "Enable faster responses for subsequent turns. This can use more of your usage limit or cost more."
            .into()
    } else if mode.state == crate::chat::FastModeState::Cooldown {
        "Fast mode is temporarily cooling down. The agent will resume it when available; click to turn it off.".into()
    } else {
        "Use the agent's faster mode for subsequent turns. It can use more of your usage limit or cost more."
            .into()
    }
}

/// Visual urgency of the conversation's context ring. Healthy context stays
/// in the neutral accent shared by every gauge; warning and critical tones
/// match [`design::BUDGET_WARNING`] and [`design::BUDGET_CRITICAL`] so the
/// context ring speaks the same visual language as the account ring beside it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContextTone {
    Normal,
    Warning,
    Critical,
}

impl ContextTone {
    fn of_used(used: f32) -> Self {
        if used > design::BUDGET_CRITICAL {
            Self::Critical
        } else if used > design::BUDGET_WARNING {
            Self::Warning
        } else {
            Self::Normal
        }
    }

    fn ring_tone(self) -> Option<design::Tone> {
        match self {
            Self::Normal => None,
            Self::Warning => Some(design::Tone::Themed(design::warning_color)),
            Self::Critical => Some(design::Tone::Themed(design::destructive_color)),
        }
    }
}

/// What a conversation's context ring says, measured against the point where
/// the provider compacts it on its own: 262k tokens of a 1M window that
/// compacts at 300k is 87% of the way there, not 26%. Where it does not
/// compact early, against the whole window.
///
/// The usage display setting decides what every part states - the figure,
/// the ring's fill and the words - so a reader who chose Left sees the room
/// left in all three, as account rings show it.
#[derive(Debug, Clone, PartialEq)]
struct ContextMeter {
    /// The ring's fill.
    fraction: f32,
    /// The ring's semantic urgency, based on how full the context budget is
    /// regardless of whether the label shows used or left.
    tone: ContextTone,
    /// The caption beside the ring: `13% left` or `87% used`.
    figure: String,
    /// The tooltip: the figure in words, the counts behind it, and the
    /// conversation's input and output.
    detail: String,
    /// It is from when the chat last ran, and not from its agent now.
    past: bool,
}

impl ContextMeter {
    /// The meter for `usage`, or `None` while there is no budget to measure
    /// against.
    fn of(
        usage: &crate::chat::Usage,
        display: crate::settings::AccountUsageDisplay,
    ) -> Option<Self> {
        use crate::settings::AccountUsageDisplay;

        let budget = usage.context_budget();
        if budget == 0 {
            return None;
        }
        let used = (usage.context_tokens as f64 / budget as f64).clamp(0.0, 1.0);
        // Rounded as a reader expects, except that a figure never claims the
        // budget untouched or spent while it is neither.
        let used_percent = match (used * 100.0).round() as u32 {
            0 if used > 0.0 => 1,
            100 if used < 1.0 => 99,
            percent => percent,
        };
        let (percent, fraction, suffix) = match display {
            AccountUsageDisplay::Left => (100 - used_percent, 1.0 - used as f32, "left"),
            AccountUsageDisplay::Used => (used_percent, used as f32, "used"),
        };
        let tone = ContextTone::of_used(used as f32);
        let figure = format!("{percent}% {suffix}");
        let counts = format!(
            "{} of {} tokens",
            token_count(usage.context_tokens),
            token_count(budget)
        );
        let headline = if usage.compacts_early() {
            let window = if usage.context_limit > 0 {
                format!(" ({} window)", token_count(usage.context_limit))
            } else {
                String::new()
            };
            match display {
                AccountUsageDisplay::Left => {
                    format!("{figure} before auto-compact · {counts}{window}")
                }
                AccountUsageDisplay::Used => {
                    format!("{percent}% of the way to auto-compact · {counts}{window}")
                }
            }
        } else {
            format!("{percent}% of context {suffix} · {counts}")
        };
        Some(Self {
            fraction,
            tone,
            figure,
            detail: format!(
                "{headline} · {} in · {} out",
                token_count(usage.input_tokens),
                token_count(usage.output_tokens)
            ),
            past: false,
        })
    }

    /// The same, for what was used when the chat last ran.
    fn from_last_run(self) -> Self {
        Self {
            detail: format!("When this chat last ran here: {}", self.detail),
            past: true,
            ..self
        }
    }
}

/// A token count as a reader takes it in at a glance: `950`, `1.5k`,
/// `262k`, `1M`.
fn token_count(tokens: u64) -> String {
    // From 999.5k up the count rounds to a million, so it reads as one.
    let (scaled, unit) = match tokens {
        999_500.. => (tokens as f64 / 1_000_000.0, "M"),
        1_000.. => (tokens as f64 / 1_000.0, "k"),
        _ => return tokens.to_string(),
    };
    let digits = if scaled < 10.0 {
        format!("{scaled:.1}")
    } else {
        format!("{scaled:.0}")
    };
    format!("{}{unit}", digits.strip_suffix(".0").unwrap_or(&digits))
}

/// An amount in whole cents. A spend too small to round to one cent is
/// still a spend, so it never reads as `$0.00`.
fn dollars(microusd: u64) -> String {
    if microusd > 0 && microusd < 10_000 {
        "<$0.01".to_owned()
    } else {
        format!("${:.2}", microusd as f64 / 1_000_000.0)
    }
}

fn cost_estimate_label(estimate: crate::chat::pricing::CostEstimate) -> (String, String) {
    let amount = dollars(estimate.microusd);
    let label = format!("{amount} est.");
    let mut tooltip = format!(
        "What this chat's tokens cost at API prices, as of {}, without tool fees. A ChatGPT plan isn't billed by the token.",
        crate::chat::pricing::RATES_CHECKED
    );
    if estimate.partial {
        tooltip.push_str(
            " Some of its usage couldn't be priced exactly, so the real total may differ.",
        );
    }
    (label, tooltip)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FooterMenuAction {
    Toggle(crate::settings::ComposerStatusBarItem, bool),
    Reset,
}

impl widget::menu::Action for FooterMenuAction {
    type Message = Message;

    fn message(&self) -> Message {
        match *self {
            Self::Toggle(item, shown) => Message::SettingsChanged {
                field: crate::app::SettingsField::ComposerStatusBar(item),
                value: shown.to_string(),
            },
            Self::Reset => Message::SettingsChanged {
                field: crate::app::SettingsField::ResetComposerStatusBar,
                value: String::new(),
            },
        }
    }
}

/// Right-click context menu for customizing which items appear in the composer
/// status bar without spending horizontal width on a permanent trigger.
fn composer_status_bar_menu(
    status_bar: crate::settings::ComposerStatusBar,
) -> Vec<widget::menu::Tree<Message>> {
    use crate::settings::{ComposerStatusBar, ComposerStatusBarItem};
    use widget::menu::Item;

    let mut entries: Vec<Item<FooterMenuAction, String>> = ComposerStatusBarItem::ALL
        .into_iter()
        .map(|item| {
            let shown = status_bar.shows(item);
            Item::CheckBox(
                item.label().to_owned(),
                None,
                shown,
                FooterMenuAction::Toggle(item, !shown),
            )
        })
        .collect();
    if status_bar != ComposerStatusBar::default() {
        entries.push(Item::Divider);
        entries.push(Item::Button(
            "Reset to defaults".to_owned(),
            None,
            FooterMenuAction::Reset,
        ));
    }
    widget::menu::items(&std::collections::HashMap::new(), entries)
}

/// The answers in the order the reader meets them: the narrowest yes, the no
/// beside it, then what covers more.
pub(super) fn ordered_answers(request: &chat::Request) -> Vec<&chat::Choice> {
    if let Some(ordered) = request.answers_in_order() {
        return ordered;
    }
    let mut answers: Vec<_> = request.actions.iter().collect();
    // A stable sort keeps equal-stake answers in the provider's order. A
    // plan, like a question, keeps that order: approving it comes first.
    if !matches!(
        request.kind,
        chat::RequestKind::Question | chat::RequestKind::Plan
    ) {
        answers.sort_by_key(|choice| stake(choice));
    }
    answers
}

/// The answer `choice` of the request on `card`. A named control keeps its
/// focus and its press for as long as something has its name, so the name
/// belongs to the card: a request that replaces another has answers of its
/// own.
pub(super) fn card_answer_id(target: Target, card: u64, choice: &str) -> widget::Id {
    card_control_id(target.card, &format!("chat-card-answer-{card}-{choice}"))
}

/// The chevron on the card `card` that shows the other answers that go with
/// `answered`.
pub(super) fn others_id(target: Target, card: u64, answered: Answered) -> widget::Id {
    card_control_id(
        target.card,
        &format!("chat-card-others-{card}-{answered:?}"),
    )
}

/// The offered answer `choice` of a question's `field`.
fn question_choice_id(
    target: Target,
    request: &chat::Request,
    field: usize,
    choice: usize,
) -> widget::Id {
    card_control_id(
        target.card,
        &format!("chat-question-{}-{field}-{choice}", request.id),
    )
}

/// The box for an answer of the reader's own to a question's `field`.
pub(super) fn question_text_id(
    target: Target,
    request: &chat::Request,
    field: usize,
) -> widget::Id {
    widget::Id::new(format!("chat.{}.{}.{field}", target.card, request.id))
}

/// Where the keyboard starts on a question: in its first field, on the answer
/// chosen there or else the first one offered, or in the box where none is.
pub(super) fn question_start_id(
    target: Target,
    request: &chat::Request,
    answers: &Answers,
) -> Option<widget::Id> {
    let (index, field) = request
        .fields
        .iter()
        .enumerate()
        .find(|(_, field)| field.id != chat::DENIAL_NOTE)?;
    let answer = answers.get(&(request.id.clone(), field.id.clone()));
    let choice = field
        .choices
        .iter()
        .position(|choice| answer.is_some_and(|answer| answer.chosen.contains(&choice.id)))
        .or_else(|| (!field.choices.is_empty()).then_some(0));
    Some(match choice {
        Some(choice) => question_choice_id(target, request, index, choice),
        None => question_text_id(target, request, index),
    })
}

/// What opens the note a refusal can carry, on the conversation's card `card`.
pub(super) fn note_opener_id(target: Target, card: u64) -> widget::Id {
    card_control_id(target.card, &format!("chat-card-note-{card}"))
}

#[cfg(test)]
mod frame_cost;
#[cfg(test)]
mod history_space_tests;
#[cfg(test)]
mod issue1506_tests;
#[cfg(test)]
mod keyboard_tests;

#[cfg(test)]
mod gallery_tests;
#[cfg(test)]
mod user_image_preview_tests;

#[cfg(test)]
mod image_viewer_tests;

#[cfg(test)]
mod figure_tests;

#[cfg(test)]
mod page_preview_tests;

#[cfg(test)]
mod hidden_thinking_tests;

#[cfg(test)]
mod live_preview_tests;

#[cfg(test)]
mod worked_fold_tests;

#[cfg(test)]
mod message_actions_tests;

#[cfg(test)]
mod user_bubble_tests;

#[cfg(test)]
mod provider_context_tests;

#[cfg(test)]
pub(super) fn prepared_runtime_for_test(items: &[chat::Item]) -> (Runtime, Arc<ClientHandle>) {
    frame_cost::live_runtime(items)
}

/// A prepared live chat whose `turns` answers each link to three pull
/// requests, from #1000 up in `acme/widgets`.
#[cfg(all(test, feature = "measurements"))]
pub(super) fn linked_runtime_for_test(turns: usize) -> Runtime {
    frame_cost::live_runtime(&frame_cost::measurements::linked_transcript(turns)).0
}

/// A live chat for `session`, hidden and with nothing parsed, on a transcript
/// of `turns` exchanges, the last still being answered if `busy`, and the
/// connection that publishes to it.
#[cfg(all(test, feature = "measurements"))]
pub(super) fn long_runtime_for_test(
    target: Target,
    session: chat::Session,
    turns: usize,
    busy: bool,
) -> (Runtime, Arc<ClientHandle>) {
    frame_cost::runtime_on(target, session, &frame_cost::transcript(turns), busy, false)
}

#[cfg(test)]
pub(in crate::app) mod tests;

#[cfg(test)]
mod prepared_disclosure_tests {
    use super::*;

    #[test]
    fn prose_disclosure_keeps_prepared_source_and_palette_owners() {
        let item = chat::Item {
            id: "prepared-thought".into(),
            role: chat::Role::Assistant,
            content: ItemContent::Text {
                text: format!(
                    "Long **thought** {}\n\n```rust\nlet answer = 42;\n```",
                    "ordinary words ".repeat(10_000)
                ),
                thinking: true,
                phase: chat::Phase::Commentary,
            },
            at: None,
            started_at: None,
        };
        let (mut live, _handle) = frame_cost::live_runtime(&[item]);
        let mut app = crate::app::tests::context_inspector_test_app(true);
        let mut target = live.target;
        target.card = app.workspace.focused().unwrap();
        live.target = target;
        let cached = &live.cache["prepared-thought"];
        let revision = cached.revision;
        let item = cached.item.clone().expect("prepared item owner");
        let palettes = [cached.fences.palette(false), cached.fences.palette(true)];
        app.cards
            .insert(target.card, CardRuntime::Chat(Box::new(live)));
        for expanded in [true, false, true] {
            drop(app.handle_chat_ui(Action::Toggle(target, "prepared-thought".into())));
            let CardRuntime::Chat(runtime) = &app.cards[&target.card] else {
                panic!("mounted chat")
            };
            assert_eq!(runtime.expanded.contains("prepared-thought"), expanded);
            let cached = &runtime.cache["prepared-thought"];
            assert_eq!(
                cached.revision, revision,
                "disclosure must not rebuild prepared prose"
            );
            assert!(Arc::ptr_eq(cached.item.as_ref().unwrap(), &item));
            assert!(cached.fences.palette(false).ptr_eq(&palettes[0]));
            assert!(cached.fences.palette(true).ptr_eq(&palettes[1]));
        }
    }
}
