use super::coordination::Coordinated;
use super::*;
use iced_accessibility::accesskit::Live;

mod composer_view;
mod runtime_view;
mod schedule;
mod transcript_memo;
mod turn_view;
pub(super) use schedule::{ScheduleStop, stop_prompt};
pub(in crate::app) use schedule::{
    changes_at as schedule_changes_at, row_headline as schedule_row_headline,
};
pub(super) use transcript_memo::{DirtyTranscript, TranscriptMemo};

#[derive(Clone, Copy)]
enum ViewTransition<'a> {
    Idle,
    FirstStart,
    /// A new provider is starting on the conversation of one that stopped.
    Resuming,
    CheckingAccountUsage,
    PreparingAutomaticDraft,
    /// The conversation is moving to another account, named where known.
    MovingAccount {
        account: Option<&'a str>,
        /// The message in the composer that asked for the move, which is
        /// sent once it is done.
        send: Option<PendingSend>,
    },
    /// Attaching to the conversation again.
    Connecting,
    /// The conversation is going back to its terminal.
    Returning,
    Closing,
    WaitingForWorkspace,
    SessionChange,
}

/// A message waiting for its conversation to move to another account.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PendingSend {
    Waiting,
    /// The person cancelled it; the move may still answer that it went ahead.
    Cancelling,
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
            Some(Phase::Starting(_)) => Self::Connecting,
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

/// What a pane in the middle of `transition` says it is doing. A message
/// waiting for its conversation to move to another account can be taken
/// back until the move is done.
fn transition_status(transition: ViewTransition<'_>, card: CardId) -> Element<'static, Message> {
    let text = match transition {
        ViewTransition::CheckingAccountUsage => "Checking usage on other accounts…".into(),
        ViewTransition::FirstStart => "Starting this conversation…".into(),
        ViewTransition::PreparingAutomaticDraft => "Preparing to send on another account…".into(),
        ViewTransition::MovingAccount {
            send: Some(PendingSend::Cancelling),
            ..
        } => "Cancelling…".into(),
        ViewTransition::MovingAccount { account, send } => format!(
            "Moving this conversation to {}{}…",
            account.unwrap_or("another account"),
            if send.is_some() {
                " before sending your message"
            } else {
                ""
            },
        ),
        ViewTransition::Connecting => "Connecting to this conversation…".into(),
        ViewTransition::Resuming => "Resuming conversation…".into(),
        ViewTransition::Returning => "Returning this conversation to its terminal…".into(),
        ViewTransition::Closing => "Closing this conversation…".into(),
        ViewTransition::WaitingForWorkspace => WAITING_FOR_WORKSPACE.into(),
        _ => "Updating this conversation…".into(),
    };
    let send = match transition {
        ViewTransition::CheckingAccountUsage | ViewTransition::PreparingAutomaticDraft => {
            PendingSend::Waiting
        }
        ViewTransition::MovingAccount {
            send: Some(send), ..
        } => send,
        _ => return body(text),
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
    if send == PendingSend::Waiting {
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
    widget::selectable_text(text)
        .size(design::TEXT_BODY)
        .width(Length::Fill)
        .into()
}

fn transcript_body(text: impl Into<String>, target: Target) -> Element<'static, Message> {
    widget::container(selectable_prose::plain(
        text,
        design::TEXT_TRANSCRIPT,
        iced::Font::default(),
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
/// fixed, so the two constants have to agree with what the editor draws.
/// iced's default line height, 1.4 em, at the editor's prose size.
const COMPOSER_LINE_HEIGHT: f32 = design::TEXT_PROSE * 1.4;
/// Where the composer's glyphs and captions start: the `+` glyph, and the
/// suggestion hint and footer aligned beneath it.
const COMPOSER_PADDING: f32 =
    COMPOSER_TOOLBAR_PADDING + (design::PRIMARY_CONTROL_SIZE - design::ROW_ICON_SIZE as f32) / 2.0;
/// The controls' inset from the composer's sides, the same as from its foot,
/// so the hover square of `+` or send sits evenly in the composer's corner,
/// concentric with it.
const COMPOSER_TOOLBAR_PADDING: f32 = COMPOSER_CONTROL_INSET;
/// The editor's vertical inset in the composer row.
///
/// A single line of text is then as tall as a control with a small margin on
/// either side, so the row is no taller than its buttons need.
const COMPOSER_INSET_Y: f32 =
    (design::PRIMARY_CONTROL_SIZE + 2.0 * space::XS - COMPOSER_LINE_HEIGHT) / 2.0;
/// How far a scrolled draft runs on into the editor's vertical inset (#2824):
/// up to the composer's border, never over it.
const COMPOSER_TEXT_REACH: f32 = COMPOSER_INSET_Y - design::BORDER_WIDTH;
/// The height of an attachment's chip, an image's or a file's.
const ATTACHMENT_CHIP: f32 = 40.0;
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

/// Where an image came from, under its reference: the file it was attached
/// from, or "Pasted image". Nothing where that is already its title.
fn attachment_source(attachment: &Attachment) -> Option<&str> {
    attachment
        .reference
        .as_ref()
        .map(|reference| reference.name.as_str())
        .filter(|name| !name.is_empty())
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
    let size = Length::Fixed(ATTACHMENT_THUMBNAIL);
    let radius = (design::RADIUS_S - ATTACHMENT_THUMBNAIL_INSET / 2.0).max(2.0);
    let picture: Element<'static, Message> = match thumbnail {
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
    };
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
            crate::ui_controls::focus_ring(
                widget::button::Style {
                    background: hovered
                        .then(|| iced::Background::Color(design::soft_lift_pressed(theme))),
                    icon_color: Some(if hovered {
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
                    icon_color: Some(iced::Color::WHITE),
                    text_color: Some(iced::Color::WHITE),
                    border_radius: (ATTACHMENT_CLOSE / 2.0).into(),
                    ..design::button_style()
                },
                focused,
                theme,
            )
        }
    };
    let control = widget::button::custom(
        widget::container(widget::icon(Icon::Close.handle()).size(10))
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
    design::with_vertical_rail(iced::Padding::from([COMPOSER_INSET_Y, space::XS]))
}
/// How far a composer control sits above the row's foot: centered on a single
/// line of text, and beside the last line of a longer one.
const COMPOSER_CONTROL_INSET: f32 =
    COMPOSER_INSET_Y + (COMPOSER_LINE_HEIGHT - design::PRIMARY_CONTROL_SIZE) / 2.0;

/// The widest a user's message is drawn.
///
/// Narrower than the measure prose is held to, because a prompt is an aside
/// in the conversation rather than the body of it: keeping it clearly short
/// of the full column is what makes the alternation of asking and answering
/// visible while scrolling.
const PROMPT_MEASURE: f32 = 560.0;

/// The preview height of messages inside coordinating tool cards.
pub(super) const DELIVERY_FOLDED_HEIGHT: f32 = 180.0;
/// The lines of a notice's event shown before it is opened.
pub(super) const NOTICE_LINES: usize = 3;
/// The characters of a notice's event shown before it is opened, so a single
/// line too long to read at a glance cannot wrap down the transcript either.
pub(super) const NOTICE_CHARS: usize = 480;

#[cfg(test)]
const MESSAGE_ACTION_HEIGHT: f32 = 24.0;
/// The most characters a footer name shows before it is cut.
const FOOTER_LABEL: usize = 32;
/// The same, in a split pane.
const NARROW_FOOTER_LABEL: usize = 20;
/// The same where the model is named only on hover, for the text drawn in
/// its place while the session switches.
const TIGHT_FOOTER_LABEL: usize = 14;
/// The least room a split pane's footer draws the account's name in: about
/// four characters of a caption, enough to tell one account from another.
const ACCOUNT_NAME_LEAST: f32 = 28.0;
const MESSAGE_ACTION_FOOTER: f32 = 0.0;
/// What one row of the timeline draws: its line box and the padding above
/// and below it. Rows are [`step::GAP_XS`] apart, so this plus that gap is
/// the timeline's pitch.
pub(super) const TIMELINE_ROW: f32 = design::LINE_TRANSCRIPT + 2.0 * step::GAP_XS;

/// How tall a row is taken to be until it is first measured, so a long
/// transcript scrolls without the rows below a mounted one jumping: one
/// timeline row for a line of the timeline, and otherwise its prose, as
/// many lines as its length would fill at `width`, set as answers are.
/// Either way with the room its actions reserve beneath it.
fn row_estimate(item: &chat::Item, rhythm: Rhythm, footer: f32, width: f32) -> f32 {
    let drawn = match (rhythm, CachedItem::prose(&item.content)) {
        (Rhythm::Line, _) | (_, None) => TIMELINE_ROW,
        (_, Some(body)) => {
            // About half an em a character, on average, at the prose size.
            let per_line = (width / (design::TEXT_TRANSCRIPT / 2.0)).max(20.0);
            let line = iced::widget::text::LineHeight::default()
                .to_absolute(design::TEXT_TRANSCRIPT.into())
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
    /// Something read as a whole: an answer, narration, an image.
    Block,
    /// The next group of paragraphs in the same logical message.
    Continuation(logical_prose::Seam),
    /// What sets itself apart: the message that opens an exchange, or a part
    /// of the transcript of its own, such as a failure or the closing line.
    Opening,
}

impl Rhythm {
    /// The space between a row of this kind and a row of `next` drawn
    /// beneath it.
    fn gap(self, next: Rhythm) -> f32 {
        match (self, next) {
            (_, Rhythm::Opening) => step::GAP_L,
            (Rhythm::Line, Rhythm::Line) => step::GAP_XS,
            (Rhythm::Block | Rhythm::Continuation(_), Rhythm::Continuation(seam)) => match seam {
                logical_prose::Seam::Paragraph => space::S,
                logical_prose::Seam::Forced => 0.0,
            },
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
            (content, _) if step::is_compaction_notice(content) => Self::Block,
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
            virtualized::Row::once(0, 0, TIMELINE_ROW, None, move || row),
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
    follow_end: bool,
    aliases: RcIdentity<scroll::Aliases>,
    restoration_pending: bool,
    preparing_hash: u64,
    find_intent_epoch: u64,
    history_pages: scroll::Pages,
    history_pivot: Option<scroll::Pivot>,
    history_unloaded: (u32, u32),
    history_landing: Option<String>,
    history_earlier_failure: Option<crate::chat::HistoryExtent>,
    history_window_layout: Option<HistoryLayout>,
    history_awaiting_navigation: bool,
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
            (self.target, None::<String>),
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

/// Floating copy & timestamp pill revealed directly beneath a message on
/// hover, keyboard focus, or while `pinned` (e.g. showing copy feedback) —
/// without reserving dead vertical space that would inflate inter-row gaps.
pub(super) fn message_actions<'a>(
    message: Element<'a, Message>,
    actions: Element<'a, Message>,
    alignment: Alignment,
    pinned: bool,
) -> Element<'a, Message> {
    let floating =
        widget::container(actions)
            .padding([2.0, 6.0])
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
            }));
    super::hover::over_under(message, floating, pinned, alignment, 2.0)
}

/// How tall the pinned plan is allowed to grow.
///
/// The plan sits above the transcript, so it stays a reference a reader
/// glances at rather than becoming the pane: past this height it scrolls, and
/// a twenty-step plan therefore costs the conversation no more room than a
/// three-step one.
const PLAN_CEILING: f32 = 176.0;

/// Waiting prompts stay within reach without taking over the conversation.
const QUEUE_CEILING: f32 = 180.0;

/// The line a waiting message's preview is set on.
const QUEUE_LINE_HEIGHT: f32 = 18.0;

/// The height of the count beside the queue's heading.
const QUEUE_BADGE: f32 = 18.0;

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
const COMPOSER_MENU_WIDTH: f32 = 340.0;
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
const REQUEST_CEILING: f32 = 420.0;

/// How tall the material a question refers to is allowed to grow.
///
/// A provider hands over the whole payload it is asking about - a command, a
/// diff, a permission set as JSON - and a screenful of that would bury the
/// answers under it.
const REQUEST_CONTEXT_CEILING: f32 = 160.0;

/// The share of the pane the pending questions may take while one is a
/// plan: the plan is what the reader is there to read, so it gets most of
/// the pane, and the conversation and the composer keep the rest.
const PLAN_REQUEST_SHARE: f32 = 0.7;

/// The least room a plan's questions take, however short the pane.
const PLAN_REQUEST_FLOOR: f32 = 320.0;

/// About how tall a plan's request is around the plan: its heading, what
/// should change, and its answers, which stay in reach below the plan.
const PLAN_CONTROLS: f32 = 280.0;

/// The least of a plan shown before it scrolls within its request.
const PROPOSED_PLAN_FLOOR: f32 = 120.0;

/// How tall the pending questions may grow while one is a plan, and the plan
/// within them, in a pane `pane_height` tall.
pub(super) fn plan_ceilings(pane_height: f32) -> (f32, f32) {
    let request = if pane_height.is_finite() {
        (pane_height * PLAN_REQUEST_SHARE).max(PLAN_REQUEST_FLOOR)
    } else {
        // Measured without a pane, as a test lays a request out.
        600.0
    };
    (request, (request - PLAN_CONTROLS).max(PROPOSED_PLAN_FLOOR))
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
fn composer_editor_style(
    theme: &cosmic::Theme,
    _status: iced::widget::text_editor::Status,
) -> iced::widget::text_editor::Style {
    let cosmic = theme.cosmic();
    iced::widget::text_editor::Style {
        background: iced::Background::Color(iced::Color::TRANSPARENT),
        border: iced::Border::default(),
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
    /// Narrower still: the account shows as its ring or avatar alone, the
    /// model as its provider's icon, and the context ring stands without its
    /// figure, which joins the cost in the ring's tooltip.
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
            Self::Wide => FOOTER_LABEL,
            Self::Narrow => NARROW_FOOTER_LABEL,
            Self::Tight => TIGHT_FOOTER_LABEL,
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

/// What an empty composer says it is for, when Enter would send in `mode`
/// and the conversation is `busy` or not.
fn composer_placeholder(mode: Option<PromptMode>, busy: bool) -> &'static str {
    match mode {
        // Until the turn a message just sent starts shows, there is no turn
        // in view to steer: what is written next joins it.
        Some(PromptMode::Steer) if busy => "Steer this turn",
        Some(PromptMode::Queue) => "Queue for the next turn",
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
) -> &'static str {
    if transitioning {
        ""
    } else if let Some(unsendable) = unsendable {
        unsendable.placeholder
    } else if main_agent {
        "Message main agent"
    } else {
        composer_placeholder(mode, busy)
    }
}

/// A submit control's icon and its tooltip, whose title is also its name.
///
/// The tooltip shows the chord that presses it, as `enter_sends` binds it,
/// and the Shift chord for `alternate`, the other way to send that has no
/// button of its own. Where pressing it would send nothing, it says why
/// instead (`refusal`), as pressing it does at the composer.
fn submit_control(
    mode: PromptMode,
    alternate: Option<PromptMode>,
    enter_sends: bool,
    refusal: Option<String>,
) -> (Icon, crate::interaction::RichTip<'static>) {
    let command = crate::settings::ModifierNames::CURRENT.primary;
    let primary = if enter_sends {
        "Enter".to_owned()
    } else {
        format!("{command}+Enter")
    };
    let alternate_chord = format!("{command}+Shift+Enter");
    let verb = match mode {
        PromptMode::Send => "Send message",
        PromptMode::Steer => "Steer the active turn",
        PromptMode::Queue => "Queue for the next turn",
    };
    let tip = crate::interaction::RichTip::new(verb);
    let tip = match refusal {
        Some(refusal) => tip.note(refusal),
        None => {
            let instead = match alternate {
                Some(PromptMode::Queue) => Some("Queue for the next turn"),
                Some(PromptMode::Steer) => Some("Steer the active turn"),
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

/// The lines of a waiting message its row shows.
const QUEUE_PREVIEW_LINES: usize = 2;
/// How much of a child's task its row's tooltip says: a task can be a whole
/// prompt.
const TASK_CHARS: usize = 160;
/// How much of a child's name its row and its tooltip say.
pub(super) const CHILD_LABEL_CHARS: usize = 80;

/// How much of a waiting message is handed to its row to be laid out. Two
/// lines never show more, and a hundred entries of sixteen kibibytes each
/// would otherwise be shaped on every layout to draw two lines apiece.
const QUEUE_PREVIEW_BYTES: usize = prompt::QUEUE_PREVIEW_BYTES;

/// When a waiting message goes to the agent, as its row marks it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QueueTiming {
    NextStep,
    /// At the turn's next step, which waits for the provider to finish
    /// compacting the conversation.
    AfterCompaction,
    /// Sent into the running turn, which the agent reads at its next step;
    /// it can no longer be taken back.
    WithAgent,
    NextTurn,
    /// Held by a stop or a refusal until the reader sends it.
    Held,
    /// On its way to the agent, or back to the composer.
    Leaving,
    /// Sent, without the agent confirming it got it, and whether it can be
    /// sent again.
    Unconfirmed(bool),
}

impl QueueTiming {
    /// When a message the provider holds goes: as it was queued, unless it
    /// is on its way back, held for the reader, or a Send now under way
    /// says otherwise. That one says it as the queue's heading does: the
    /// message goes at the turn's next step, or is on its way while the
    /// provider has yet to answer or cut the turn short for it. A confirmed
    /// compaction explains why it is still waiting.
    fn of_provider_message(
        delivery: chat::QueueDelivery,
        recalling: bool,
        held: bool,
        send_now: Option<chat::SendNow>,
        compacting: bool,
    ) -> Self {
        match (delivery, send_now) {
            // Already sent, it goes nowhere else, whatever else is asked.
            (chat::QueueDelivery::WithAgent, _) => Self::WithAgent,
            _ if recalling => Self::Leaving,
            (_, Some(send_now)) if send_now.in_flight() && compacting => Self::AfterCompaction,
            (_, Some(chat::SendNow::Delivering)) => Self::NextStep,
            (_, Some(chat::SendNow::Requested | chat::SendNow::Stopped)) => Self::Leaving,
            _ if held => Self::Held,
            (chat::QueueDelivery::NextStep, _) if compacting => Self::AfterCompaction,
            (chat::QueueDelivery::NextStep, _) => Self::NextStep,
            (chat::QueueDelivery::NextTurn, _) => Self::NextTurn,
        }
    }
    /// The glyph a waiting row ends with where it is marked, and what it
    /// says on hover, or none for one on its way, which spins. Each timing
    /// has its own glyph, so a message held for the reader is told apart
    /// from one waiting for the turn without hovering it.
    fn mark(self) -> Option<(Icon, &'static str)> {
        Some(match self {
            Self::NextStep => (Icon::Send, "Goes in at the agent's next step"),
            Self::AfterCompaction => (
                Icon::Send,
                "Waiting for the agent to finish compacting the conversation",
            ),
            Self::WithAgent => (
                Icon::Send,
                "With the agent, which reads it at its next step; it can't be taken back",
            ),
            Self::NextTurn => (Icon::Last, "Sent when this turn ends"),
            Self::Held => (
                Icon::AgentWaiting,
                "Waiting for you: send a message, or Send now",
            ),
            Self::Leaving => return None,
            Self::Unconfirmed(retry) => (Icon::Warning, unconfirmed_detail(retry)),
        })
    }
}

/// What a message of the reader's drawn ahead of the conversation is
/// waiting on, as the line under it says.
enum LocalStatus {
    /// Still on its way, for the reason given.
    Waiting(String),
    /// Taken by the agent, which has yet to show it.
    Sent,
    /// Sent without the agent confirming it got it, under this key, and
    /// whether it can be sent again.
    Unconfirmed(chat::DeliveryKey, bool),
}

/// What the reader is told of a message the agent never confirmed.
pub(super) const UNCONFIRMED_LABEL: &str = "Not confirmed yet";
/// Why a message reads as not confirmed, and, where it can go again,
/// that it still goes once.
fn unconfirmed_detail(retry: bool) -> &'static str {
    if retry {
        "The agent hasn't confirmed it got this message, so it may still arrive. Sending it again won't deliver it twice."
    } else {
        "The agent hasn't confirmed it got this message, so it may still arrive."
    }
}

/// One waiting message in the queue docked on the composer.
struct QueueRow<'a> {
    timing: QueueTiming,
    text: Cow<'a, str>,
    attachments: &'a [Attachment],
    controls: Vec<Element<'a, Message>>,
}

impl QueueTiming {
    /// Whether a row says when it goes with a glyph. Waiting for the next
    /// step or the next turn is what a queue is, so a row says it only where
    /// the queue holds both kinds; anything else, such as one held for the
    /// reader, on its way, or unconfirmed, is always marked.
    fn marked(self, mixed: bool) -> bool {
        !matches!(self, Self::NextStep | Self::NextTurn) || mixed
    }
}

/// One waiting message: what it says, what it is waiting on where that is
/// worth saying (`marked`), and what can be done with it, which shows over
/// its end while the pointer is over the row or one of them has the
/// keyboard. The row keeps its layout either way.
fn queue_row(row: QueueRow<'_>, marked: bool) -> Element<'_, Message> {
    let QueueRow {
        timing,
        text,
        attachments,
        controls,
    } = row;
    let marker = marked.then(|| match timing.mark() {
        Some((glyph, tip)) => crate::interaction::tooltip(
            crate::ui_controls::passive_icon(glyph, design::COMPACT_ICON_SIZE),
            tip,
        ),
        None => crate::ui_controls::activity_spinner(
            f32::from(design::COMPACT_ICON_SIZE),
            design::accent_color,
        ),
    });
    // Named as the composer named them: an image by its `[Image N]`
    // reference, not the stored copy's file name.
    let names = || {
        attachments
            .iter()
            .map(attachment_title)
            .collect::<Vec<_>>()
            .join(", ")
    };
    // A message of files alone is named by them rather than left blank.
    debug_assert!(text.len() <= QUEUE_PREVIEW_BYTES);
    let has_text = !text.is_empty();
    let preview: Cow<'_, str> = if has_text { text } else { names().into() };
    let mut marks: Vec<Element<'_, Message>> = Vec::new();
    if !attachments.is_empty() && has_text {
        marks.push(crate::interaction::tooltip(
            widget::row::with_children(vec![
                crate::ui_controls::passive_icon(Icon::Attachment, design::COMPACT_ICON_SIZE),
                design::caption(attachments.len().to_string()).into(),
            ])
            .spacing(step::GAP_XS)
            .align_y(Alignment::Center),
            names(),
        ));
    }
    marks.extend(marker);
    let preview = widget::container(
        crate::ui_controls::fade_text(preview)
            .lines(QUEUE_PREVIEW_LINES)
            .width(Length::Fill),
    )
    .width(Length::Fill)
    .max_height(QUEUE_LINE_HEIGHT * QUEUE_PREVIEW_LINES as f32)
    .clip(true);
    let region = crate::ui_controls::hover_reveal::Region::new();
    let fill = crate::ui_controls::RowFill {
        ground: design::raised,
        selected: false,
    };
    let mut end = crate::ui_controls::row_end(
        preview,
        (!marks.is_empty()).then(|| {
            widget::row::with_children(marks)
                .spacing(space::S)
                .align_y(Alignment::Center)
                .into()
        }),
    )
    .gap(step::GAP_S);
    if !controls.is_empty() {
        end = end.actions(
            widget::row::with_children(controls).align_y(Alignment::Center),
            &region,
            fill,
        );
    }
    crate::ui_controls::hover_reveal::filled_region(
        widget::container(end)
            .width(Length::Fill)
            .padding([step::GAP_S, step::GAP_S]),
        &region,
        fill,
        design::RADIUS_S,
    )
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

/// How many messages wait, beside the queue's heading.
fn queue_count_badge<'a>(count: usize) -> Element<'a, Message> {
    widget::container(
        design::caption(count.to_string()).wrapping(iced::widget::text::Wrapping::None),
    )
    .padding([0.0, step::GAP_XS + space::XXS])
    .center_y(Length::Fixed(QUEUE_BADGE))
    .class(design::surface(
        Some(design::soft_lift),
        [QUEUE_BADGE / 2.0; 4],
        false,
    ))
    .into()
}

/// The single rule between two waiting messages, and under the queue.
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
/// Ctrl+Up, which leaves the draft where it is, after them.
fn queue_all_key(press: &text_editor::KeyPress) -> bool {
    matches!(press.status, text_editor::Status::Focused { .. })
        && matches!(
            press.key,
            keyboard::Key::Named(keyboard::key::Named::ArrowUp)
        )
        && press.modifiers.control()
        && !press.modifiers.shift()
        && !press.modifiers.alt()
        && !press.modifiers.logo()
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
                design::TEXT_CAPTION.into(),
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

/// What the composer says of the skills a draft names that `reach` leaves
/// unloaded, or `None` when it loads them all.
fn unloaded_hint(unloaded: &[&str], reach: chat::SkillReach) -> Option<String> {
    let rule = match reach {
        _ if unloaded.is_empty() => return None,
        chat::SkillReach::Leading => "only a skill that starts the message is loaded with it",
        chat::SkillReach::First => "only the first skill a message names is loaded with it",
        chat::SkillReach::Anywhere => return None,
    };
    let verb = if unloaded.len() == 1 { "goes" } else { "go" };
    Some(format!(
        "{} {verb} as plain text: {rule}",
        unloaded.join(", ")
    ))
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

/// The editing binding for a word-wise delete chord, or `None` for any other
/// press.
///
/// The default bindings map Ctrl+Backspace (Option+Backspace on macOS) to
/// deleting one character, so the chord every other text field on the
/// desktop uses to remove a word silently did the same thing as Backspace
/// alone. Selecting the word first and then deleting the selection is how the
/// editor already removes a range, so this needs no new editing primitive.
/// Delete is included because the two directions are one habit, and on macOS
/// Command deletes to the line's edge, as it does in every Mac text field.
fn word_delete(press: &text_editor::KeyPress) -> Option<text_editor::Binding<Message>> {
    if !matches!(press.status, text_editor::Status::Focused { .. }) {
        return None;
    }
    let motion =
        crate::repository_widget::text_editor::deletion_motion(press.modifiers, &press.key)?;
    Some(text_editor::Binding::Sequence(vec![
        text_editor::Binding::Select(motion),
        text_editor::Binding::Backspace,
    ]))
}

/// One row of the composer's completion list.
///
/// A row shows a short skill name, says what it does, and says whether it is a
/// command or a skill: a command is the whole
/// message and a skill is part of one, and a reader deciding where to type
/// next needs to know which they just added.
///
/// It is an option of the list's list box, the selected one when it is
/// highlighted; `id` is its button's, from [`completion_row_id`].
fn completion_row<'a>(
    row: completion::Candidate<'a>,
    id: widget::Id,
    highlighted: bool,
    message: Option<Message>,
) -> Element<'a, Message> {
    let kind = completion_kind(row.kind);
    // Named as the composer's other lists name a row: a reader moving
    // through the suggestions hears each one's kind and name, then what it
    // does.
    let name = format!("{kind}: {}", row.label());
    let mut button = menu_row(
        MenuLead::None,
        row.label(),
        row.description,
        Some(kind),
        RowCurrent::Highlighted(highlighted),
    )
    .id(id)
    .name(name)
    .on_press_maybe(message);
    if !row.description.is_empty() {
        button = button.description(row.description);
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
    failure: Option<Element<'a, Message>>,
) -> Element<'a, Message> {
    let ink = if glyph == TurnStateGlyph::Icon(Icon::Error) {
        design::destructive_text
    } else {
        design::timeline_text
    };
    let text_cell = |text: String| -> Element<'a, Message> {
        design::transcript(text.replace(['\n', '\r'], " "))
            .class(cosmic::theme::Text::Custom(ink))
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
    failure: Option<Element<'a, Message>>,
) -> Element<'a, Message> {
    turn_state_row(glyph, label, None, failure)
}

/// What leads a [`menu_row`]: nothing, in a list without icons, or the list
/// grid's icon column, holding an icon or kept empty so that a row without
/// one starts its name where the rows with one do.
enum MenuLead {
    None,
    Column(Option<Icon>),
}

/// How a [`menu_row`] shows that it is the current row.
#[derive(Clone, Copy)]
enum RowCurrent {
    /// A row of the completion list, which the keyboard never enters while
    /// it types in the draft: the row the arrow keys are on is filled.
    Highlighted(bool),
    /// A row of the `+` menu, which the keyboard moves through: filled
    /// where the keyboard or the pointer is, as every menu's row is. `enter`
    /// shows the key on the row Enter in the menu's search takes, as the
    /// model and account pickers do, so the search's answer is not drawn as
    /// a second current row.
    Menu { enter: bool },
}

/// A one-line row of a composer list: what leads it, a name, what it does in
/// muted text cut to the room left, and what kind of thing it is.
fn menu_row<'a>(
    lead: MenuLead,
    label: impl Into<Cow<'a, str>> + 'a,
    description: impl Into<Cow<'a, str>> + 'a,
    kind: Option<&'a str>,
    current: RowCurrent,
) -> widget::button::Button<'a, Message> {
    let mut cells: Vec<Element<'a, Message>> = Vec::new();
    if let MenuLead::Column(icon) = lead {
        cells.push(
            icon.map_or_else(crate::ui_controls::empty_icon_slot, |icon| {
                crate::ui_controls::icon_slot(
                    widget::icon(icon.handle()).size(design::COMPACT_ICON_SIZE),
                )
            }),
        );
    }
    cells.push(
        design::body(label)
            .wrapping(iced::widget::text::Wrapping::None)
            .into(),
    );
    cells.push(
        crate::ui_controls::FadeText::caption(description)
            .width(Length::Fill)
            .into(),
    );
    cells.extend(kind.map(|kind| {
        design::caption(kind)
            .class(cosmic::theme::Text::Custom(design::muted_text))
            .into()
    }));
    if let RowCurrent::Menu { enter: true } = current {
        cells.push(crate::interaction::key_caps(
            &crate::interaction::KeyChord::new("Enter"),
        ));
    }
    widget::button::custom(
        widget::row::with_children(cells)
            .spacing(step::GAP_S)
            .align_y(Alignment::Center),
    )
    .class(match current {
        // The control surface rings keyboard focus, so a row Tab reached
        // does not read as the highlighted one.
        RowCurrent::Highlighted(highlighted) => {
            crate::ui_controls::control_style(highlighted, None)
        }
        RowCurrent::Menu { .. } => crate::sidebar::menu_row_style(),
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
/// Which end of the loaded window a history request is extending.
///
/// A conversation is paged in both directions - earlier, and back to the
/// newest after the reader has gone back - and the surface says which one it
/// is waiting on at the edge the rows will appear at, so the direction has to
/// travel with the request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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
    unloaded: Unloaded,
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

impl Scroll {
    pub(super) fn new(from_top: f32, content: f32, window: f32) -> Self {
        Self {
            from_top,
            content,
            window,
            kept: None,
            unloaded: Unloaded::default(),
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
/// a command is a lie about what the provider said.
fn question_and_context(description: &str) -> (&str, &str) {
    let text = description.trim();
    fenced(text)
        .or_else(|| paragraphed(text))
        .unwrap_or((text, ""))
}

/// The question and material either side of the first fenced block.
///
/// A fence is the provider saying in so many words that what follows is not
/// prose, so it is the boundary to prefer where there is one.
fn fenced(text: &str) -> Option<(&str, &str)> {
    const FENCE: &str = "```";
    let start = text.find(FENCE)?;
    // Only a fence that opens a line opens a block. Three backticks inside a
    // sentence are being talked about rather than fencing anything.
    if start != 0 && !text[..start].ends_with('\n') {
        return None;
    }
    // The rest of the opening fence names a language, which is markup rather
    // than material, so the block starts at the line after it.
    let (_, body) = text[start + FENCE.len()..].split_once('\n')?;
    let body = body.trim_end();
    let body = body.strip_suffix(FENCE).unwrap_or(body);
    Some((text[..start].trim_end(), body.trim()))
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
    /// Refusing, which is the answer that cannot cost the reader anything.
    Refuse,
    /// Agreeing to this one thing.
    Once,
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
    // Codex's "Allow and remember" keeps a rule past the session.
    const BREADTH: [&str; 4] = ["session", "always", "every", "remember"];
    if REFUSALS.iter().any(|word| mentions(choice, word)) {
        Stake::Refuse
    } else if BREADTH.iter().any(|word| mentions(choice, word)) {
        Stake::Session
    } else {
        Stake::Once
    }
}

/// An affirmative question control is visually primary even when skipping is
/// available. Approval and consent decisions remain explicit secondary controls.
///
/// A plan's primary answer approves it, in the first mode the provider
/// offered, as its own dialog does.
fn primary_answer(request: &chat::Request) -> Option<&chat::Choice> {
    match request.kind {
        chat::RequestKind::Question => request
            .actions
            .iter()
            .find(|choice| stake(choice) == Stake::Once),
        chat::RequestKind::Plan => request
            .actions
            .iter()
            .find(|choice| chat::plan_approval_mode(&choice.id).is_some()),
        chat::RequestKind::Approval | chat::RequestKind::Consent => None,
    }
}

/// Whether the reader has said what a plan should change, which only
/// keeping it planning sends: approving it then would drop what they wrote.
fn plan_revised(request: &chat::Request, answers: &Answers) -> bool {
    request.kind == chat::RequestKind::Plan
        && request.fields.iter().any(|field| {
            answers
                .get(&(request.id.clone(), field.id.clone()))
                .is_some_and(|values| values.iter().any(|value| !value.trim().is_empty()))
        })
}

/// The answer that keeps a plan in planning.
fn keep_planning(request: &chat::Request) -> Option<&chat::Choice> {
    request
        .actions
        .iter()
        .find(|choice| stake(choice) == Stake::Refuse)
}

/// Enter submits a question form, never a permission, consent, or fieldless
/// yes/no confirmation. The latter has no edited answer to submit deliberately.
///
/// Enter in a plan's feedback keeps it planning with what was typed there.
fn submit_answer(request: &chat::Request) -> Option<&chat::Choice> {
    if request.fields.is_empty() {
        return None;
    }
    match request.kind {
        chat::RequestKind::Plan => keep_planning(request),
        _ => primary_answer(request),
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
        } else {
            self.chat_view_transition(card)
        }
    }

    /// Whether `card`'s composer is drawn read-only now.
    #[cfg(test)]
    pub(in crate::app) fn chat_composer_read_only(&self, card: CardId) -> bool {
        let transitioning = !matches!(self.chat_pane_transition(card), ViewTransition::Idle);
        matches!(
            self.cards.get(&card),
            Some(CardRuntime::Chat(runtime)) if runtime.composer_read_only(transitioning)
        )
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
            ViewTransition::FirstStart | ViewTransition::Resuming | ViewTransition::Connecting => {
                SendRefusal::Starting
            }
            ViewTransition::Closing => SendRefusal::PaneClosing,
            _ => SendRefusal::ConversationTransition,
        };
        let note = match transition {
            ViewTransition::Idle => return None,
            ViewTransition::PreparingAutomaticDraft => {
                "Preparing to send on another account. You can still cancel.".into()
            }
            ViewTransition::CheckingAccountUsage => {
                "Checking usage on other accounts. Cancel to keep editing your message.".into()
            }
            ViewTransition::WaitingForWorkspace => {
                "This conversation is waiting for the shared workspace. Try sending in a moment; your message is kept."
                    .into()
            }
            // The composer still holds the message being sent.
            ViewTransition::FirstStart if matches!(phase, Some(Phase::SavingDraft { .. })) => {
                "Your message is being sent.".into()
            }
            ViewTransition::FirstStart if runtime.is_draft() => return None,
            ViewTransition::FirstStart => {
                "Starting this conversation. Try sending in a moment; your message is kept.".into()
            }
            ViewTransition::Resuming => format!(
                "{provider} is starting again on this conversation. Try sending in a moment; your message is kept."
            ),
            ViewTransition::MovingAccount {
                account,
                send: Some(PendingSend::Waiting),
            } => format!(
                "This message is sent once the conversation has moved to {}. To change it first, press Cancel.",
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
                "This conversation is moving to {}. Try sending once it has moved; your message is kept.",
                account.unwrap_or("another account")
            ),
            ViewTransition::Connecting => {
                "Connecting to this conversation. Try sending in a moment; your message is kept."
                    .into()
            }
            ViewTransition::Returning => {
                "This conversation is going back to its terminal, so it can't take messages here. Your message is kept for when you open it in chat again."
                    .into()
            }
            // Start a new conversation closes this one and takes the draft
            // along.
            ViewTransition::Closing
                if matches!(phase, Some(Phase::Closing { restart: Some(_), .. })) =>
            {
                "A new conversation is starting with your message. Send it once it is ready."
                    .into()
            }
            ViewTransition::Closing => {
                "This conversation is closing, so it can't take messages.".into()
            }
            ViewTransition::SessionChange => {
                "This conversation is being updated. Try sending in a moment; your message is kept."
                    .into()
            }
        };
        Some((reason, note))
    }

    /// Where the conversation works, and its current worktree branch when the
    /// user chooses to display it in the composer status bar.
    fn chat_place(&self, card: CardId, directory: &std::path::Path) -> Place {
        Place {
            works_in: self
                .card_chrome
                .get(&card)
                .and_then(|chrome| chrome.works_in.clone()),
            branch: self
                .sidebar_model
                .projects
                .iter()
                .flat_map(|project| project.worktrees.iter())
                .filter(|worktree| directory.starts_with(&worktree.path))
                .max_by_key(|worktree| worktree.path.components().count())
                .and_then(|worktree| worktree.branch.clone()),
        }
    }

    pub(in crate::app) fn chat_view(&self, card: CardId) -> Element<'_, Message> {
        let trailing_clearance = if self.pane_shows_inspector_toggle(card) {
            crate::app::pane_inspector::TOGGLE_CLEARANCE
        } else {
            0.0
        };
        if let Some(done) = self.unnamed_agent_view(card) {
            return done;
        }
        match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) if runtime.awaiting_admission() => {
                runtime.pending_admission_view(trailing_clearance, self.pending_pane(card))
            }
            Some(CardRuntime::Chat(runtime)) => {
                let place = self.chat_place(card, &runtime.session.launch.recipe.working_directory);
                let accounts = self.chat_accounts(
                    runtime.session.launch.provider,
                    &runtime.session.launch.recipe,
                );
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
                            let catalog = self.account_ui.catalog(provider);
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
                        catalog: self.account_ui.catalog(current),
                    }]
                };
                runtime.show_agents_beside(self.inspector_lists_agents(card));
                let view = runtime.view_with_resets(
                    self.chat_auth_recovery(runtime),
                    self.chat_pane_transition(card),
                    self.settings.chat_enter_sends,
                    self.settings.context_usage_display,
                    self.settings.composer_status_bar,
                    &self.settings.keyboard_shortcuts,
                    self.workspace
                        .presentation_geometry()
                        .card(card)
                        .map_or(self.workspace.viewport_width(), |card| card.width())
                        .min(super::layout::READING_COLUMN),
                    self.body_height(),
                    trailing_clearance,
                    place,
                    !self.workspace_inputs_blocked(),
                    accounts,
                    offers,
                    self.chat_reset_controls(
                        runtime.session.launch.provider,
                        &runtime.session.launch.recipe,
                    ),
                    self.chat_offers_fresh_conversation(card),
                    self.draft_provider_note(card),
                    self.antigravity_account_recovery_required(card),
                    self.workspace_holds_chat_start(card),
                    self.composer_send_refusal(runtime.target),
                    self.chat_provider_available(current),
                    self.card_state(card)
                        .map(|state| self.card_display_title(state)),
                    self.prompt_answering_for(runtime.session.id),
                    self.automation_request_cards(card),
                    effective_surface_scale(self.window_scale_factor, self.settings.ui_scale),
                );
                if !runtime.closed_elsewhere
                    && let Some(recovery) = self.account_recovery_controls(card)
                {
                    widget::column::with_children(vec![recovery, view]).into()
                } else {
                    view
                }
            }
            _ => widget::row::with_children(vec![
                crate::ui_controls::activity_spinner(
                    f32::from(design::ROW_ICON_SIZE),
                    design::accent_color,
                ),
                design::body("Connecting to native chat…").into(),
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
fn items_activity(items: &[Arc<chat::Item>]) -> &'static str {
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
pub(super) const MODEL_FAMILIES: [Provider; 5] = [
    Provider::Codex,
    Provider::Claude,
    Provider::Antigravity,
    Provider::Muse,
    Provider::Omp,
];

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
    match provider {
        Provider::Codex => "ChatGPT",
        Provider::Claude => "Claude",
        Provider::Omp => "Other models",
        Provider::Antigravity => "Antigravity",
        Provider::Muse => "Muse",
    }
}

/// Whether a provider's conversation `title` reads as the pane header's
/// `shown` name, as it does once it has become the channel's name.
fn names_same_pane(title: &str, shown: &str) -> bool {
    title.trim() == shown.trim()
        || crate::workspace_model::channel_title(title).is_some_and(|named| named == shown)
}

/// Where a conversation runs, as its footer names it.
#[derive(Clone, Default)]
struct Place {
    /// "Works in api · main", for a pane shown in another project's channel.
    works_in: Option<String>,
    /// Current worktree branch, shown when enabled in composer status bar settings.
    branch: Option<String>,
}

/// How much of a command an agent waits on its caption names. The caption
/// shares its row with the agent's name, which comes first.
const BACKGROUND_WORK_CHARS: usize = 24;

/// How a caption naming one command an agent waits on starts.
const WAITING_ON: &str = "Waiting on ";

/// The longest an agent's caption runs: one naming the command it waits on,
/// with the ellipsis a cut command ends with. A row holds its status to
/// this, so it says what the agent's tab says. `WAITING_ON` is ASCII, so its
/// length in bytes is its length in characters.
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

/// A message's row, where its sender gave no summary: whom it is from, then
/// `preview`, the start of what it says, as a sent message's row reads, so
/// the conversation can be followed without opening each one. A narrow row
/// keeps whom it is from, its name shortened as a sent message's row
/// shortens whom it went to.
fn delivery_message_line(
    kind: chat::DeliveryKind,
    title: &str,
    summary: &str,
    body: &str,
    preview: Option<&str>,
) -> Option<disclosure::Headline> {
    let summarized = !summary.trim().is_empty() && summary.trim() != body.trim();
    if kind != chat::DeliveryKind::Message || summarized {
        return None;
    }
    let preview = preview?;
    let kept = match title.strip_prefix(kind.verb()).map(str::trim_start) {
        Some(name) if !name.is_empty() => format!(
            "{} {}",
            kind.verb(),
            Runtime::short_description(name, super::coordination::LABEL_CHARS)
        ),
        _ => title.to_owned(),
    };
    Some(disclosure::Headline::Line {
        text: format!("{title}: {preview}"),
        kept,
    })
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
    tool_groups_expanded: bool,
    failures: (u64, revised::Stamp, revised::Stamp),
    queued: Option<(u64, u64)>,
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
/// has shown nothing yet and says so as one with no items does. A failure
/// with its own detail says it instead, and so does the line closing the
/// transcript, `closing`, which already says a running child is at work:
/// one fact, said once, rather than a wait above a spinning "Working".
fn child_placeholder(agent: &chat::Subagent, closing: bool) -> Option<&'static str> {
    let shown = agent
        .items
        .iter()
        .any(|item| !reasoning::contentless(&item.content));
    let failure = agent.status == chat::ToolStatus::Failed && !agent.detail.trim().is_empty();
    if shown || failure {
        return None;
    }
    match (agent.is_running(), closing) {
        (true, true) => None,
        (true, false) => Some("Nothing from this subagent yet."),
        (false, _) => Some("No recent subagent activity is available here."),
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
        step::GAP_XS + TIMELINE_ROW,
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
pub(super) type Answers = HashMap<(String, String), Vec<String>>;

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
#[derive(Clone, Copy)]
pub(super) enum RequestSurface {
    Transcript,
    Permissions,
}

pub(super) fn request_view<'a>(
    target: Target,
    request: &'a chat::Request,
    answers: &'a Answers,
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
        RequestSurface::Transcript => Live::Polite,
        RequestSurface::Permissions => Live::Off,
    };
    let mut rows: Vec<Element<'a, Message>> = vec![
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
    ];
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
    // The note a denial can carry is written on the phone and by agents; this
    // view denies without one, so it offers no box for it.
    for field in request
        .fields
        .iter()
        .filter(|field| field.id != chat::DENIAL_NOTE)
    {
        rows.push(match &plan {
            Some(plan) if request.kind == chat::RequestKind::Plan => {
                feedback_view(target, request, field, plan, answers, available)
            }
            _ => field_view(target, request, field, answers, available),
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
    rows.push(answers_view(target, request, answers, available, surface));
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
fn prompt_answering_view<'a>(
    target: Target,
    note: crate::prompt_answering_ui::PromptNote,
) -> Element<'a, Message> {
    use crate::prompt_answering_ui::PromptReview;
    let name = &note.name;
    let (note_text, switch, enabled) = match note.review {
        PromptReview::Answers => (
            format!("{name} is deciding this; after a minute it stays for you"),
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
        Some(error) => widget::column::with_children(vec![
            row.into(),
            design::caption(error)
                .class(cosmic::theme::Text::Custom(design::destructive_text))
                .into(),
        ])
        .spacing(step::GAP_XS)
        .into(),
        None => row.into(),
    }
}

/// What a pending plan's request draws beside the request itself.
pub(super) struct PlanView<'a> {
    /// The plan's Markdown, parsed when it arrived.
    pub(super) items: &'a [cosmic::widget::markdown::Item],
    /// The plan's fences, highlighted when it was parsed.
    pub(super) fences: &'a crate::code_fence::Fences,
    /// What the reader is writing should change.
    pub(super) feedback: &'a text_editor::Content,
    /// How tall the plan may grow before it scrolls.
    pub(super) ceiling: f32,
    /// Whether Enter alone sends, as it does from the composer.
    pub(super) enter_sends: bool,
}

/// The plan a request asks the reader to approve, set as its Markdown, in a
/// scroll of its own, so the answers below it stay in reach however long it
/// runs.
fn plan_view<'a>(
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
const PLAN_MARKER: f32 = design::LEADING_ICON_SIZE as f32;

/// A step of a plan reads in at most this many lines; past them it ends in
/// an ellipsis, so one long step does not push the rest out of the card.
const PLAN_STEP_LINES: usize = 2;

/// Whether `snapshot`'s plan, last changed in turn `plan_turn` (as
/// `turn_generation` counts turns), is pinned over the conversation, and if so
/// whether the agent is at work on its step in hand.
///
/// The plan is pinned through the turn that last changed it. Only that turn
/// is at work on its step in hand: a later one may be about anything else
/// until it changes the plan again. A finished plan is put away once a later
/// turn starts; an unfinished one stays while the next turn runs, which may
/// take it up again, and is put away once a turn has ended without touching
/// it.
pub(super) fn pinned_plan(snapshot: &chat::Snapshot, plan_turn: u64) -> Option<bool> {
    let plan = snapshot.plan.as_slice();
    if plan.is_empty() {
        return None;
    }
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
fn works_on_plan(snapshot: &chat::Snapshot) -> bool {
    snapshot.busy
        && !snapshot.waiting
        && snapshot.requests.is_empty()
        && snapshot.detail != chat::WAITING_ON_BACKGROUND_WORK
}

/// What stands before a plan step's text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlanMarker {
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
    fn of(status: chat::PlanState, working: bool) -> Self {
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
fn plan_card<'a>(plan: &'a [chat::PlanStep], working: bool) -> Element<'a, Message> {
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
    let heading = widget::row::with_children(vec![
        tinted(Icon::Plan, design::muted_icon_color),
        design::body("Plan")
            .font(design::transcript_name_font())
            .width(Length::Fill)
            .into(),
        design::caption(format!("{done} of {}", plan.len())).into(),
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

/// What should change about a plan: a box several lines tall, since what a
/// reader asks of a plan is often a list. Enter sends it with Keep planning
/// as it sends a message from the composer, under the same preference, and
/// Shift+Enter starts a new line.
fn feedback_view<'a>(
    target: Target,
    request: &'a chat::Request,
    field: &'a chat::Field,
    plan: &PlanView<'a>,
    answers: &'a Answers,
    available: bool,
) -> Element<'a, Message> {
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
    let keep = keep_planning(request)
        .filter(|_| available && plan_revised(request, answers))
        .map(|choice| {
            action(Action::Answer(
                target,
                request.id.clone(),
                choice.id.clone(),
            ))
        });
    let enter_sends = plan.enter_sends;
    let lines = plan.feedback.line_count().clamp(2, 6) as f32;
    let mut editor = crate::ui_controls::field::editor(
        if field.label.is_empty() {
            "What should change"
        } else {
            field.label.as_str()
        },
        plan.feedback,
    )
    .placeholder("Write what Claude should revise")
    .id(widget::Id::new(format!(
        "chat.{}.{}.{}",
        target.card, request.id, field.id
    )))
    .height(Length::Fixed(lines * design::TEXT_BODY * 1.3 + 16.0))
    .size(design::TEXT_BODY)
    .key_binding(move |press| {
        if !matches!(press.status, text_editor::Status::Focused { .. }) {
            return None;
        }
        if feedback_sends(&press, enter_sends) {
            // Enter with nothing written does nothing rather than a line
            // break: approving is a choice of its own.
            return keep.clone().map(text_editor::Binding::Custom);
        }
        word_delete(&press).or_else(|| text_editor::Binding::from_key_press(press))
    });
    if available {
        let (request_id, field_id) = (request.id.clone(), field.id.clone());
        editor = editor.on_action(move |edit| {
            action(Action::PlanFeedback(
                target,
                request_id.clone(),
                field_id.clone(),
                edit,
            ))
        });
    }
    rows.push(editor.into());
    widget::column::with_children(rows)
        .spacing(step::GAP_S)
        .width(Length::Fill)
        .into()
}

/// Whether `press` sends what should change about a plan: as Enter sends
/// from the composer, Ctrl+Enter always and Enter alone when `enter_sends`;
/// Shift+Enter is always a new line.
fn feedback_sends(press: &text_editor::KeyPress, enter_sends: bool) -> bool {
    matches!(press.key, keyboard::Key::Named(keyboard::key::Named::Enter))
        && !press.modifiers.alt()
        && !press.modifiers.shift()
        && (press.modifiers.command() || enter_sends)
}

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
fn field_view<'a>(
    target: Target,
    request: &'a chat::Request,
    field: &'a chat::Field,
    answers: &'a Answers,
    available: bool,
) -> Element<'a, Message> {
    let values = answers.get(&(request.id.clone(), field.id.clone()));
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
    for choice in &field.choices {
        let selected = values.is_some_and(|values| values.contains(&choice.id));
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
        rows.push(
            widget::button::custom(
                widget::row::with_children(vec![
                    // The mark keeps its column whether or not this row
                    // carries it, so a list of answers reads as a list
                    // rather than stepping in and out at its left edge.
                    if selected {
                        widget::icon(Icon::Check.handle())
                            .size(design::COMPACT_ICON_SIZE)
                            .into()
                    } else {
                        iced::widget::Space::new()
                            .width(f32::from(design::COMPACT_ICON_SIZE))
                            .into()
                    },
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
            ))))
            .into(),
        );
    }
    // A field that takes one of its answers and nothing else gets no box to
    // type in: it would only collect an answer the agent refuses.
    if !field.choices_only || field.choices.is_empty() {
        let typed = values
            .and_then(|values| {
                values
                    .iter()
                    .find(|value| !field.choices.iter().any(|choice| &choice.id == *value))
            })
            .map(String::as_str)
            .unwrap_or("");
        let request_id = request.id.clone();
        let field_id = field.id.clone();
        // Claude uses the whole question as the field ID and the label as a
        // short heading. Name its answer box after the question.
        let claude_prompt =
            request.description == chat::CLAUDE_QUESTION_WAITING && field.description == field.id;
        let name = if field.label.is_empty() || claude_prompt {
            field.description.as_str()
        } else {
            field.label.as_str()
        };
        rows.push(
            crate::ui_controls::field::text(
                if !field.choices.is_empty() {
                    "Or type an answer"
                } else if request.kind == chat::RequestKind::Plan {
                    // The plan's field is already named above it.
                    "Write what Claude should revise"
                } else if field.label.is_empty() {
                    "Your answer"
                } else {
                    field.label.as_str()
                },
                typed,
            )
            .id(widget::Id::new(format!(
                "chat.{}.{}.{}",
                target.card, request.id, field.id
            )))
            .name(name)
            .secure(field.secret)
            .size(design::TEXT_BODY)
            .on_input_maybe(available.then_some(move |value| {
                action(Action::Field(
                    target,
                    request_id.clone(),
                    field_id.clone(),
                    value,
                ))
            }))
            // Enter submits an available question form, and keeps a plan
            // planning with what was typed; permissions and consent require
            // an explicit choice.
            .on_submit_maybe(
                submit_answer(request)
                    .filter(|_| {
                        available
                            && (request.kind != chat::RequestKind::Plan || !typed.trim().is_empty())
                    })
                    .map(|choice| {
                        let answer = action(Action::Answer(
                            target,
                            request.id.clone(),
                            choice.id.clone(),
                        ));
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
        "Enable faster responses for subsequent turns. This can use more allowance or cost more."
            .into()
    } else if mode.state == crate::chat::FastModeState::Cooldown {
        "Fast mode is temporarily cooling down. The provider will resume it when available; click to turn it off.".into()
    } else {
        "Use the provider's faster mode for subsequent turns. It can use more allowance or cost more.".into()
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
    /// The caption beside the ring: `13% left` or `87% used`.
    figure: String,
    /// The tooltip: the figure in words, the counts behind it, and the
    /// conversation's input and output.
    detail: String,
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
            figure,
            detail: format!(
                "{headline} · {} in · {} out",
                token_count(usage.input_tokens),
                token_count(usage.output_tokens)
            ),
        })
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
    let label = format!(
        "{amount} est.{}",
        if estimate.partial { " · observed" } else { "" }
    );
    let mut tooltip = "API-equivalent text token estimate using the model, cached input, and service tier reported for observed requests. Rates checked 2026-10-12. ChatGPT plan usage is not billed per token; tool fees and regional premiums are excluded.".to_owned();
    if estimate.partial {
        tooltip.push_str(" Some usage could not be fully priced or reconciled, including unobserved earlier requests. This is a partial estimate, not a complete conversation total.");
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

/// The decisions the provider offered, in the order a reader should meet
/// them.
///
/// Questions put submitting answers first, even when skipping is offered.
/// Approval and consent requests put refusal first and require an explicit
/// choice; a broader session approval follows the one-time approval.
fn answers_view<'a>(
    target: Target,
    request: &'a chat::Request,
    answers: &Answers,
    available: bool,
    surface: RequestSurface,
) -> Element<'a, Message> {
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
    // Once the reader says what a plan should change, keeping it planning
    // is what sends that, and approving it would drop it.
    let revised = plan_revised(request, answers);
    let primary = if revised {
        keep_planning(request)
    } else {
        primary_answer(request)
    }
    .map(|choice| &choice.id);
    widget::row::with_children(
        ordered_answers(request)
            .into_iter()
            .map(|choice| {
                let dropped = revised && chat::plan_approval_mode(&choice.id).is_some();
                let message = (available && !dropped).then_some(action(Action::Answer(
                    target,
                    request.id.clone(),
                    choice.id.clone(),
                )));
                let control = if primary == Some(&choice.id) {
                    crate::ui_controls::button::primary(choice.label.as_str())
                } else {
                    crate::ui_controls::button::secondary(choice.label.as_str())
                }
                .on_press_maybe(message);
                // Custom IDs retain state globally in iced. The transcript
                // and popup render the same answers simultaneously, so only
                // the popup copy receives its keyboard-navigation ID.
                let control: Element<'a, Message> = match surface {
                    RequestSurface::Permissions => control
                        .id(answer_control_id(target, request, choice))
                        .into(),
                    RequestSurface::Transcript => control.into(),
                };
                if choice.description.is_empty() {
                    control
                } else {
                    // Providers put the whole payload a decision sends in
                    // its description, which is a paragraph of JSON on a
                    // button. Held here it stays available to a reader who
                    // wants it without being in the way of one who does
                    // not.
                    crate::interaction::tooltip(control, choice.description.as_str())
                }
            })
            .collect::<Vec<_>>(),
    )
    .spacing(step::GAP_S)
    .align_y(Alignment::Center)
    // Answers wrap rather than run off the edge of a narrow pane: an
    // answer a reader cannot see is an answer they do not have.
    .wrap()
    .into()
}

pub(super) fn ordered_answers(request: &chat::Request) -> Vec<&chat::Choice> {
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

pub(super) fn answer_control_id(
    target: Target,
    request: &chat::Request,
    choice: &chat::Choice,
) -> widget::Id {
    card_control_id(
        target.card,
        &format!("chat-answer-{}-{}", request.id, choice.id),
    )
}

/// Keep the provider's alias as a choice while naming the model it resolves to.
fn model_choice_label(model: &chat::Model) -> Cow<'_, str> {
    if model.id == "default" {
        default_choice_label(Some(&model.label), "Default model")
    } else {
        model.label.as_str().into()
    }
}

/// How a provider's default reads wherever it can be chosen or is shown:
/// "Default" with what it resolves to, `resolved`, where the provider has
/// said, and `unknown` where it has not. Every provider's default reads
/// this one way, whether it lists the default as an alias of its own, as
/// Claude's `default` is, or only marks one of its models as the default.
fn default_choice_label<'a>(resolved: Option<&'a str>, unknown: &'a str) -> Cow<'a, str> {
    match resolved {
        // A provider's own name for its default already says so.
        Some(label) if label.to_lowercase().starts_with("default") => label.into(),
        Some(label) => format!("Default ({label})").into(),
        None => unknown.into(),
    }
}

/// The model a provider advertises as its default, where it has, by the
/// name it lists it under: Codex marks one model of its list, and an ACP
/// agent reports the model it is configured with. `models` is what the
/// conversation itself lists; the catalog's own list stands in for it.
fn advertised_default<'a>(
    models: &'a [chat::Model],
    catalog: Option<&'a crate::account::cache::Catalog>,
) -> Option<&'a chat::Model> {
    let catalog = catalog?;
    let id = catalog.default_model.as_deref()?;
    models
        .iter()
        .chain(&catalog.models)
        .find(|model| model.id == id)
}

/// Provider identifiers stay in the protocol; people see these names everywhere.
fn effort_label(effort: &str) -> Cow<'_, str> {
    match effort {
        "low" => "Low".into(),
        "medium" => "Medium".into(),
        "high" => "High".into(),
        "xhigh" => "Extra high".into(),
        "max" => "Max".into(),
        "minimal" => "Minimal".into(),
        "none" => "None".into(),
        _ => effort.into(),
    }
}

fn reasoning_rows<'a>(
    model: &'a chat::Model,
    default: Option<&str>,
) -> Vec<(Option<&'a str>, Cow<'a, str>)> {
    let title = default.map_or_else(
        || Cow::Borrowed("Default"),
        |effort| Cow::Owned(format!("Default ({})", effort_label(effort))),
    );
    std::iter::once((None, title))
        .chain(
            model
                .reasoning
                .iter()
                .map(|effort| (Some(effort.as_str()), effort_label(effort))),
        )
        .collect()
}

fn model_matches_active(model: &chat::Model, active: &chat::ActiveModel) -> bool {
    model.id == active.id || active.aliases.contains(&model.id)
}

fn reasoning_default<'a>(
    snapshot: &'a chat::Snapshot,
    model: &chat::Model,
    catalog: Option<&'a crate::account::cache::Catalog>,
) -> Option<&'a str> {
    snapshot
        .active_model
        .as_ref()
        .filter(|active| model_matches_active(model, active))
        .and_then(|active| active.default_reasoning.as_deref())
        .or_else(|| catalog.and_then(|catalog| catalog.default_effort(Some(&model.id))))
}

fn staged_model_choice(snapshot: &chat::Snapshot, chosen: ChosenModel<'_>) -> Option<String> {
    let active = snapshot.active_model.as_ref()?;
    let model = chosen.model(snapshot);
    let selected = model.map(|model| model.id.as_str()).or(chosen.id);
    let model_changed = selected.is_some_and(|id| id != active.id)
        && !model.is_some_and(|model| model_matches_active(model, active));
    let default = active.default_reasoning.as_deref();
    let effort_changed = chosen.reasoning.or(default) != active.reasoning.as_deref().or(default);
    let mut choices = Vec::new();
    if model_changed {
        choices.push(model.map_or_else(
            || selected.unwrap_or("Default").to_owned(),
            |model| model_choice_label(model).into_owned(),
        ));
    }
    if effort_changed {
        let label = chosen.reasoning.map_or_else(
            || "Default".to_owned(),
            |effort| effort_label(effort).into_owned(),
        );
        choices.push(format!("{label} effort"));
    }
    (!choices.is_empty()).then(|| choices.join(" · "))
}

fn footer_model_label<'a>(
    snapshot: &'a chat::Snapshot,
    chosen: ChosenModel<'a>,
    draft: bool,
    provider: Provider,
    fit: FooterFit,
    advertised: Option<&'a chat::Model>,
    draft_default_effort: Option<&str>,
) -> Cow<'a, str> {
    let selected = chosen.model(snapshot);
    let active = (!draft).then_some(snapshot.active_model.as_ref()).flatten();
    let label = if let Some(active) = active {
        active.label.as_str().into()
    } else {
        match selected {
            Some(model) if provider == Provider::Omp && !draft => model.label.as_str().into(),
            Some(model) => model_choice_label(model),
            None => match (chosen.id, advertised) {
                (Some(id), _) => id.into(),
                // Named, it says which provider it is, as Claude's does.
                (None, Some(model)) => default_choice_label(Some(&model.label), "Default model"),
                (None, None) if fit != FooterFit::Wide => "Default model".into(),
                (None, None) => format!("{} · Default model", family_label(provider)).into(),
            },
        }
    };
    // A level the chosen model doesn't offer is not one it will run at: the
    // conversation drops it when it switches to that model. An ACP agent's
    // list names each model's levels as far as the agent has said, so a
    // model listing none is not known to offer the level; other providers'
    // lists can be missing.
    let offered = |effort: &&str| {
        selected.is_none_or(|model| {
            if model.reasoning.is_empty() {
                provider.acp().is_none()
            } else {
                model.reasoning.iter().any(|level| level == effort)
            }
        })
    };
    let chosen = (active.is_none() || provider == Provider::Omp)
        .then_some(chosen.reasoning)
        .flatten()
        .filter(offered)
        .filter(|effort| Some(*effort) != draft_default_effort);
    let effort = active.map_or(chosen, |active| {
        active
            .reasoning
            .as_deref()
            .filter(|effort| Some(*effort) != active.default_reasoning.as_deref())
    });
    match effort.filter(|effort| !effort.is_empty()) {
        Some(effort) => format!("{label} · {}", effort_label(effort)).into(),
        None => label,
    }
}

/// One row of the model list: a model, or a provider's default where it has
/// not listed any.
struct ModelRow<'a> {
    provider: Provider,
    model: Option<&'a chat::Model>,
}

impl ModelRow<'_> {
    /// What choosing the row does: a draft is pointed at it, and a started
    /// conversation asked to switch to it.
    fn choose(&self, target: Target, draft: bool) -> Message {
        let id = self.model.map(|model| model.id.clone());
        match id {
            Some(id) if !draft => action(Action::Model(target, id)),
            id => action(Action::DraftModel(target, self.provider, id)),
        }
    }
}

/// The rows `query` names in each of `offers`, grouped by provider.
///
/// A query naming a provider names every model it offers, so "claude" lists
/// Claude's models whatever they are called. A draft can also start on a
/// provider's default model, which heads its group, and is all a provider
/// that has never listed its models offers; a started conversation can only
/// switch to a model it names.
fn model_rows<'a>(
    offers: &[Offer<'a>],
    query: &str,
    draft: bool,
) -> Vec<(Provider, Vec<ModelRow<'a>>)> {
    let needle = query.trim().to_lowercase();
    offers
        .iter()
        .filter_map(|offer| {
            // A letter alone begins too many names to mean one provider.
            let named = needle.chars().count() > 1 && names_provider(offer.provider, &needle);
            let by_name = needle.is_empty() || named || "default".starts_with(&needle);
            // The default is also found by the model it resolves to, as a
            // listed `default` alias is by its label.
            let resolves = || {
                advertised_default(offer.models, offer.catalog)
                    .is_some_and(|model| !model_hits(std::slice::from_ref(model), query).is_empty())
            };
            let default = ((draft && !offer.models.iter().any(|model| model.id == "default"))
                || offer.models.is_empty())
                && (by_name || resolves());
            let (mut rows, defaults): (Vec<ModelRow<'a>>, Vec<ModelRow<'a>>) = default
                .then_some(ModelRow {
                    provider: offer.provider,
                    model: None,
                })
                .into_iter()
                .chain(
                    model_hits(offer.models, if named { "" } else { query })
                        .into_iter()
                        .map(|model| ModelRow {
                            provider: offer.provider,
                            model: Some(model),
                        }),
                )
                // A search that names a model rather than the default puts
                // that model first, so Enter takes the model it named: the
                // default follows the provider's setting wherever it goes.
                .partition(|row| by_name || row.model.is_some_and(|model| model.id != "default"));
            rows.extend(defaults);
            (!rows.is_empty()).then_some((offer.provider, rows))
        })
        .collect()
}

/// Whether `needle`, lowercased, begins a word the reader could know
/// `provider` by: what its models are listed under, or the agent that runs
/// them.
fn names_provider(provider: Provider, needle: &str) -> bool {
    let names: &[&str] = match provider {
        Provider::Codex => &["chatgpt", "codex", "openai"],
        Provider::Claude => &["claude", "anthropic"],
        Provider::Omp => &["other models", "omp"],
        Provider::Antigravity => &["antigravity", "agy", "gemini", "google"],
        Provider::Muse => &["muse", "meta"],
    };
    names.iter().any(|name| {
        name.starts_with(needle) || name.split(' ').any(|word| word.starts_with(needle))
    })
}

fn picker_section_header<'a>(content: Element<'a, Message>, top: f32) -> Element<'a, Message> {
    widget::container(content)
        .padding(iced::Padding::from([step::GAP_XS, step::GAP_S]).top(top))
        .into()
}

fn picker_choice_row<'a>(
    title: Cow<'a, str>,
    detail: Option<Cow<'a, str>>,
    tag: Option<Cow<'a, str>>,
    submits: bool,
    name: Cow<'a, str>,
    id: widget::Id,
    selected: bool,
    message: Message,
) -> Element<'a, Message> {
    crate::ui_controls::option_row(title)
        .description_maybe(detail)
        .tag_maybe(tag)
        .trailing_maybe(
            submits
                .then(|| crate::interaction::key_caps(&crate::interaction::KeyChord::new("Enter"))),
        )
        .name(name)
        .id(id)
        .selected(selected)
        .on_press(message)
        .into()
}

/// Whether a model's raw identifier repeats information already obvious from its
/// human-readable title (for example, `opus` under `Opus 5.5` or
/// `claude-fable-5-1` under `Fable 5.1`), so printing it as a subtitle would
/// add visual clutter without helping disambiguate the model.
fn redundant_model_id(title: &str, id: &str) -> bool {
    if id == "default" || id.eq_ignore_ascii_case(title) {
        return true;
    }
    let tokenize = |text: &str| -> Vec<String> {
        text.split(|ch: char| !ch.is_ascii_alphanumeric())
            .filter(|part| !part.is_empty())
            .map(|part| part.to_ascii_lowercase())
            .collect()
    };
    let title_parts = tokenize(title);
    let id_parts: Vec<String> = tokenize(id)
        .into_iter()
        .filter(|part| !matches!(part.as_str(), "claude" | "anthropic" | "openai"))
        .collect();
    !id_parts.is_empty()
        && id_parts
            .iter()
            .all(|part| title_parts.iter().any(|t| t == part))
}

/// Splits `"Default (Opus 5.5)"` into `("Opus 5.5", Some("Default"))` so the
/// default model renders cleanly with a subtle inline `Default` tag instead of
/// repeating `Default (Opus 5.5)` above `Opus 5.5`.
fn default_display_parts(title: &str) -> Option<&str> {
    title
        .strip_prefix("Default (")
        .and_then(|rest| rest.strip_suffix(')'))
        .map(str::trim)
        .filter(|inner| !inner.is_empty())
}

/// The model picker's scrolling list, which starts at its top whenever what
/// it lists changes.
pub(super) const MODEL_LIST: &str = "chat-model-list";
/// The model picker's list box, which its search controls.
const MODEL_OPTIONS: &str = "chat-model-options";
/// How wide a provider's tile on the model picker's rail is, and tall.
const MODEL_RAIL_TILE: f32 = design::ROW_HEIGHT;
/// The dot on a provider with models matching a search.
const MODEL_RAIL_DOT: f32 = 6.0;
/// How far a provider without matches recedes while searching.
const MODEL_RAIL_DIMMED: f32 = 0.35;

/// The model picker's provider rail: one icon per provider in `offers`,
/// `browsing` marked as the one listed.
///
/// While searching, `matches` names the providers with models that match:
/// each carries a dot and the rest recede, and none is marked, because the
/// list beside the rail then holds every provider's matches.
fn model_rail<'a>(
    target: Target,
    offers: &[Offer<'a>],
    browsing: Provider,
    matches: Option<&[Provider]>,
) -> Element<'a, Message> {
    // The rail keeps one order whichever provider the conversation is on,
    // so an icon is found where it was last time.
    let mut providers: Vec<Provider> = offers.iter().map(|offer| offer.provider).collect();
    providers.sort_by_key(|provider| MODEL_FAMILIES.iter().position(|family| family == provider));
    // A single provider has nothing to switch to; its tile only says whose
    // models these are.
    let switchable = providers.len() > 1;
    let tiles = providers.into_iter().map(|provider| {
        let selected = matches.is_none() && provider == browsing;
        let found = matches.map(|matches| matches.contains(&provider));
        let label = family_label(provider);
        let glyph: Element<'a, Message> = widget::container(
            widget::icon(crate::ui_controls::provider_icon(provider))
                .size(design::ROW_ICON_SIZE)
                .opacity(if found == Some(false) {
                    MODEL_RAIL_DIMMED
                } else {
                    1.0
                }),
        )
        .center(Length::Fill)
        .into();
        // The dot is part of the tile, so the tile stays one control that
        // assistive technology names and the pointer hovers as a whole.
        let glyph = if found == Some(true) {
            // The tile's name says what the dot marks.
            crate::ui_controls::decorative(
                iced::widget::stack![
                    glyph,
                    widget::container(
                        widget::container(
                            iced::widget::Space::new()
                                .width(MODEL_RAIL_DOT)
                                .height(MODEL_RAIL_DOT)
                        )
                        .class(cosmic::theme::Container::custom(|theme| {
                            widget::container::Style {
                                background: Some(iced::Background::Color(design::accent_color(
                                    theme,
                                ))),
                                border: iced::Border {
                                    radius: (MODEL_RAIL_DOT / 2.0).into(),
                                    ..Default::default()
                                },
                                ..Default::default()
                            }
                        }))
                    )
                    .align_right(Length::Fill)
                    .align_bottom(Length::Fill)
                    .padding(space::XS),
                ]
                .width(Length::Fill)
                .height(Length::Fill),
            )
        } else {
            glyph
        };
        let tile = widget::button::custom(glyph)
            .name(label)
            .id(card_control_id(
                target.card,
                &format!("chat-model-rail-{provider:?}"),
            ))
            .selected(selected)
            .class(crate::ui_controls::option_row_style(selected))
            .padding(0)
            .width(MODEL_RAIL_TILE)
            .height(MODEL_RAIL_TILE)
            .on_press_maybe(switchable.then(|| action(Action::ModelRail(target, provider))));
        let tile = match found {
            Some(true) => tile.description("Has matching models"),
            Some(false) => tile.description("No matching models"),
            None if selected => tile.description("Showing its models"),
            None => tile,
        };
        crate::interaction::tooltip_beside(tile, label)
    });
    crate::ui_controls::pointer_moves_focus(
        widget::column::with_children(tiles.collect::<Vec<_>>()).spacing(space::XS),
    )
}

/// What a level of reasoning effort is called on its segment, where six of
/// them share the picker's width. Its full name is [`effort_label`].
fn effort_segment_label(effort: &str) -> Cow<'_, str> {
    match effort {
        "minimal" => "Min".into(),
        "low" => "Low".into(),
        "medium" => "Med".into(),
        "high" => "High".into(),
        "xhigh" => "XHigh".into(),
        "max" => "Max".into(),
        _ => effort_label(effort),
    }
}

/// The reasoning effort `model` offers, as one row of segments: the
/// provider's default, then each level. `chosen` is selected.
fn reasoning_control<'a>(
    target: Target,
    model: &'a chat::Model,
    default: Option<&str>,
    chosen: Option<&str>,
) -> Element<'a, Message> {
    let segments = reasoning_rows(model, default)
        .into_iter()
        .enumerate()
        .map(|(index, (effort, title))| {
            let selected = effort == chosen;
            let label = effort.map_or(Cow::Borrowed("Default"), effort_segment_label);
            let mut segment = crate::ui_controls::Segment::new(label, selected)
                .name(title.clone())
                .id(card_control_id(
                    target.card,
                    &match effort {
                        None => "chat-reasoning-choice-default".into(),
                        Some(_) => format!("chat-reasoning-choice-{}", index - 1),
                    },
                ))
                .on_press(action(Action::Reasoning(
                    target,
                    model.id.clone(),
                    effort.map(str::to_owned),
                )));
            if selected {
                segment = segment.description("Selected");
            }
            // The default's segment is too narrow to say which level it is.
            if effort.is_none() && default.is_some() {
                segment = segment.tooltip(title);
            }
            segment
        })
        .collect();
    crate::ui_controls::segmented_full_width(segments, true)
}

/// The search field and the models `query` names among `offers`, under a
/// heading for each provider where there is more than one to choose from,
/// and the providers with a match.
///
/// An empty query lists `browsing`'s models alone, as the rail picked them;
/// a search spans every provider.
///
/// `current` is the provider and model the conversation is on. It stays in
/// the list and stays marked, because the first thing a reader opening this
/// wants to know is which one they are already using.
fn model_list<'a>(
    target: Target,
    offers: &[Offer<'a>],
    draft: bool,
    current: (Provider, Option<&str>),
    query: &'a str,
    browsing: Provider,
) -> (Element<'a, Message>, Vec<Provider>) {
    let searching = !query.trim().is_empty();
    let listed_offers = if searching {
        offers
    } else {
        offers
            .iter()
            .position(|offer| offer.provider == browsing)
            .map_or(offers, |index| &offers[index..=index])
    };
    let groups = model_rows(listed_offers, query, draft);
    let matches = groups.iter().map(|(provider, _)| *provider).collect();
    // Only a search has a best match; Enter on an empty one would move the
    // conversation to whatever happens to be listed first.
    let top = groups
        .first()
        .and_then(|(_, rows)| rows.first())
        .filter(|_| searching)
        .map(|row| row.choose(target, draft));
    let headed = draft && offers.len() > 1;
    let mut enter = top.is_some();
    let mut answer = None;
    let mut seen = HashMap::<String, usize>::new();
    let mut rows: Vec<Element<'a, Message>> = Vec::new();
    if groups.is_empty() {
        rows.push(
            design::caption("No model matches that.")
                .class(cosmic::theme::Text::Custom(design::muted_text))
                .into(),
        );
    }
    for (index, (provider, models)) in groups.into_iter().enumerate() {
        if headed {
            rows.push(picker_section_header(
                widget::row::with_children(vec![
                    widget::icon(crate::ui_controls::provider_icon(provider))
                        .size(design::COMPACT_ICON_SIZE)
                        .into(),
                    design::caption(family_label(provider))
                        .class(cosmic::theme::Text::Custom(design::muted_text))
                        .into(),
                ])
                .spacing(step::GAP_XS)
                .align_y(Alignment::Center)
                .into(),
                if index == 0 {
                    step::GAP_XS
                } else {
                    step::GAP_M
                },
            ));
        }
        let offer = offers.iter().find(|offer| offer.provider == provider);
        let advertised = offer.and_then(|offer| advertised_default(offer.models, offer.catalog));
        let listed = offer.is_some_and(|offer| !offer.models.is_empty());
        // Track the model label already represented by a `Default (Opus 5.5)`
        // row so we do not immediately print a duplicate `Opus 5.5` row below
        // it while browsing (unless the conversation is explicitly pinned to
        // that non-default id or the user is actively searching).
        let default_resolved_label: Option<String> = (!searching)
            .then(|| {
                models.iter().find_map(|row| match row.model {
                    Some(model) if model.id == "default" => {
                        default_display_parts(model_choice_label(model).as_ref()).map(str::to_owned)
                    }
                    None => advertised.map(|model| model.label.clone()),
                    _ => None,
                })
            })
            .flatten();
        let explicit_default_selected = default_resolved_label.as_deref().is_some_and(|resolved| {
            models.iter().any(|row| {
                let row_selected =
                    provider == current.0 && row.model.map(|model| model.id.as_str()) == current.1;
                row_selected
                    && row.model.is_some_and(|model| {
                        model.id != "default"
                            && model_choice_label(model)
                                .as_ref()
                                .eq_ignore_ascii_case(resolved)
                    })
            })
        });
        for row in models {
            let selected =
                provider == current.0 && row.model.map(|model| model.id.as_str()) == current.1;
            let (raw_title, id) = match row.model {
                Some(model) => (model_choice_label(model), Some(model.id.as_str())),
                None => (
                    default_choice_label(
                        advertised.map(|model| model.label.as_str()),
                        "Default model",
                    ),
                    None,
                ),
            };
            let is_default_alias = matches!(id, None | Some("default"));
            if explicit_default_selected && is_default_alias && !selected {
                continue;
            }
            if !selected
                && !is_default_alias
                && default_resolved_label
                    .as_deref()
                    .is_some_and(|resolved| resolved.eq_ignore_ascii_case(raw_title.as_ref()))
            {
                continue;
            }
            let (title, tag) = match (is_default_alias, default_display_parts(raw_title.as_ref())) {
                (true, Some(resolved)) => (
                    Cow::Owned(resolved.to_owned()),
                    Some(Cow::Borrowed("Default")),
                ),
                (false, _)
                    if explicit_default_selected
                        && selected
                        && default_resolved_label.as_deref().is_some_and(|resolved| {
                            resolved.eq_ignore_ascii_case(raw_title.as_ref())
                        }) =>
                {
                    (raw_title.clone(), Some(Cow::Borrowed("Default")))
                }
                _ => (raw_title.clone(), None),
            };
            // Under a heading for each provider the default's own name
            // doesn't say whose it is; a model's name does.
            let name = match id {
                None | Some("default") if headed => {
                    Cow::Owned(format!("{} {raw_title}", family_label(provider)))
                }
                _ => raw_title.clone(),
            };
            // Show the raw model identifier only when it adds genuinely useful
            // disambiguation beyond the display title (e.g. a dated snapshot),
            // never redundant slugs like `opus` under `Opus 5.5`.
            let detail = match id {
                Some("default") => None,
                Some(id) if !redundant_model_id(title.as_ref(), id) => Some(Cow::Borrowed(id)),
                Some(_) => None,
                None if advertised.is_some() => None,
                // The agent's own settings decide, and haven't said.
                None if listed => Some(Cow::Borrowed("Whichever its settings choose")),
                None => Some(Cow::Borrowed("Its models are listed once it has run")),
            };
            // The row Enter takes shows its key, as the search's answer.
            let submits = std::mem::take(&mut enter);
            // The same node in every snapshot: the search names the row
            // Enter takes as its active descendant.
            let key = match id {
                Some(id) => format!("chat-model-choice-{provider:?}-named-{id}"),
                None => format!("chat-model-choice-{provider:?}-default"),
            };
            // A provider that lists a model twice gets a node for each row,
            // since one node in two places is a tree assistive technology
            // refuses.
            let repeat = seen.entry(key.clone()).or_insert(0);
            let control = card_option_id(
                target.card,
                &match *repeat {
                    0 => key,
                    repeat => format!("{key}#{repeat}"),
                },
            );
            *repeat += 1;
            if submits {
                answer = Some(control.clone());
            }
            // An option of the models' list box, selected when it is the
            // model the conversation is on.
            rows.push(crate::ui_controls::listbox::option(
                picker_choice_row(
                    title,
                    detail,
                    tag,
                    submits,
                    name,
                    control,
                    selected,
                    row.choose(target, draft),
                ),
                selected,
            ));
        }
    }
    let list = widget::column::with_children(vec![
        crate::ui_controls::field::search(
            if headed {
                "Search all models"
            } else {
                "Search models"
            },
            query,
        )
        .id(card_control_id(target.card, "chat-model-search"))
        .width(Length::Fill)
        .on_input(move |query| action(Action::ModelQuery(target, query)))
        // The keyboard stays in the search while it narrows the models, so
        // the search names the one Enter takes to a screen reader.
        .combobox(card_option_id(target.card, MODEL_OPTIONS), answer)
        // Enter takes the top match, which is what makes three keystrokes
        // enough to change model.
        .on_submit_maybe(top.map(|choice| move |_: String| choice.clone()))
        // The popover owns dismissal. Unfocusing on mouse-down inside a
        // model row must not remove that row before its mouse-up selects it.
        .into(),
        // Fade into the actual opaque `floating_fill` surface so scrolling
        // items disappear cleanly instead of clipping mid-glyph into the
        // footer divider.
        widget::container(crate::interaction::overflow_fade_y(
            widget::scrollable(crate::interaction::type_to_search(
                crate::ui_controls::listbox::listbox(
                    crate::ui_controls::pointer_moves_focus(
                        widget::column::with_children(rows)
                            .spacing(design::POPOVER_ROW_GAP)
                            .padding(design::with_vertical_rail(
                                iced::Padding::ZERO.bottom(space::XS),
                            )),
                    ),
                    card_option_id(target.card, MODEL_OPTIONS),
                    "Models",
                ),
                move |text| action(Action::SearchType(target, super::SearchPicker::Model, text)),
            ))
            .id(card_control_id(target.card, MODEL_LIST))
            .direction(iced::widget::scrollable::Direction::Vertical(
                design::scrollbar(),
            ))
            .height(Length::Shrink),
            design::floating_fill,
        ))
        .max_height(design::MODEL_POPUP_CEILING)
        .clip(true)
        .into(),
    ])
    .spacing(space::XS + space::XXS)
    .width(Length::Fill)
    .into();
    (list, matches)
}

#[cfg(test)]
mod frame_cost;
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

#[cfg(test)]
mod tests;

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

#[cfg(test)]
mod pane_heading_tests {
    use super::names_same_pane;

    #[test]
    fn a_conversation_named_like_its_pane_is_not_repeated() {
        assert!(names_same_pane(
            "Take Over Claude Lead",
            "Take Over Claude Lead"
        ));
        assert!(names_same_pane(
            "  Take Over Claude Lead\n",
            "Take Over Claude Lead"
        ));
    }

    #[test]
    fn a_renamed_pane_keeps_the_conversation_heading() {
        assert!(!names_same_pane("Take Over Claude Lead", "Release review"));
        assert!(!names_same_pane("Take Over Claude Lead", "Claude"));
    }
}
