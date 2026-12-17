use super::coordination::Coordinated;
use super::*;
use iced_accessibility::accesskit::Live;

mod schedule;
mod transcript_memo;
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

impl Runtime {
    /// The space standing for the main transcript's history outside the
    /// loaded window, so its scrollbar spans the whole conversation.
    ///
    /// That includes the history the provider has not handed over, when it
    /// says how much there is, so the scrollbar stands for the conversation
    /// from when it is opened.
    pub(super) fn unloaded_history(&self) -> Unloaded {
        let history = self.snapshot.history;
        let (before, after) = (history.earlier(), later_history(&self.snapshot));
        if before == 0 && after == 0 {
            return Unloaded::default();
        }
        let estimate = self.history_estimate.get().update(
            (history.before, self.window_items().count()),
            self.parent_scroll().loaded(),
        );
        self.history_estimate.set(estimate);
        Unloaded {
            before: super::unloaded::height(before, estimate.per_item()),
            after: super::unloaded::height(after, estimate.per_item()),
        }
    }

    pub(super) fn history_layout(&self) -> HistoryLayout {
        use std::hash::{Hash, Hasher};
        // Projection joins byte ranges of one answer under a single row ID.
        // The page still belongs to the actual parts the daemon loaded.
        let items = self
            .logical_prose
            .raw_items()
            .unwrap_or(&self.snapshot.items);
        let mut boundary = crate::fingerprint::hasher();
        (
            items.first().map(|item| item.id.as_str()),
            items.last().map(|item| item.id.as_str()),
            items.len(),
        )
            .hash(&mut boundary);
        HistoryLayout {
            presentation: self.presentation_revision,
            extent: self.snapshot.history,
            pages: scroll::Pages {
                earlier: self.snapshot.has_earlier,
                later: self.snapshot.has_later,
            },
            boundaries: boundary.finish(),
        }
    }

    /// Where `scroll` has the reader in history outside the loaded window.
    ///
    /// At either end of the conversation that is its first or newest item,
    /// where the reader reads on from it, rather than the item an estimate
    /// puts beside the middle of the viewport. That holds however little
    /// history the space at that end stands for, even when the middle of
    /// the viewport is past it among the loaded rows.
    pub(super) fn history_index(&self, scroll: Scroll) -> Option<Sought> {
        let history = self.snapshot.history;
        let unfetched = history.unfetched.unwrap_or(0);
        if scroll.unloaded.before > 0.0 && history.earlier() > 0 && scroll.at_top() {
            return Some(Sought::Start);
        }
        let after = later_history(&self.snapshot);
        if scroll.unloaded.after > 0.0 && after > 0 && scroll.at_bottom() {
            return Some(Sought::Latest);
        }
        let unseen = scroll.unseen()?;
        let window_items = self.window_items().count();
        let (first, count, fraction) = match unseen {
            Unseen::Before(fraction) => (0, history.earlier(), fraction),
            Unseen::After(fraction) => (
                unfetched + history.before + window_items as u64,
                after,
                fraction,
            ),
        };
        if count == 0 {
            return None;
        }
        let position = f64::from(fraction) * count as f64;
        let offset = (position.floor() as u64).min(count - 1);
        // The oldest history is the provider's, before what is cached.
        let Some(index) = (first + offset).checked_sub(unfetched) else {
            return Some(Sought::Unfetched);
        };
        // Past the newest cached item is the rest of the newest message,
        // which the window ends inside of, and which the newest window shows.
        if index >= history.total(window_items) {
            return Some(Sought::Latest);
        }
        let within = (position - offset as f64) as f32 * self.history_estimate.get().per_item();
        Some(Sought::Cached {
            index,
            at: scroll.window_height() * 0.5 - within,
        })
    }

    /// The conversation's first item, which is the provider's when it has
    /// history still to hand over.
    pub(super) fn history_start(&self) -> Sought {
        if self.snapshot.history.unfetched.unwrap_or(0) > 0 {
            Sought::Unfetched
        } else {
            Sought::Cached { index: 0, at: 0.0 }
        }
    }

    pub(super) fn failed_history_seek(&self) -> Option<Sought> {
        if !self.earlier_page_failed
            || self.selected_subagent.is_some()
            || !self.snapshot.has_earlier
        {
            return None;
        }
        self.parent_scroll().unfetched_target(self.snapshot.history)
    }

    pub(super) fn can_retry_history_seek(&self) -> bool {
        !self.disconnected
            && self.queued.is_none()
            && self.commands.is_idle()
            && self.paging().is_none()
    }

    /// The loaded item the reader asked to land on in history that was not
    /// loaded, once the window holds it.
    pub(super) fn landing_item(&self) -> Option<&str> {
        let index = self.scroll_memory.landing()?;
        let offset = index.checked_sub(self.snapshot.history.before)?;
        let row = self.window_items().nth(usize::try_from(offset).ok()?)?;
        Some(self.snapshot.items[row].id.as_str())
    }

    /// The row each of the window's items starts at. History counts a long
    /// message once, where the window has a row for each of its parts; the
    /// first row stands for its item even when it is a later part.
    pub(super) fn window_items(&self) -> impl Iterator<Item = usize> + '_ {
        // The item the rows so far belong to; a part of it continues it.
        let mut current = None;
        self.snapshot
            .items
            .iter()
            .enumerate()
            .filter_map(move |(row, item)| {
                let part = chat::TranscriptPart::parse(&item.id);
                if part.as_ref().is_some_and(|part| current == Some(part.item)) {
                    return None;
                }
                current = Some(part.map_or(item.id.as_str(), |part| part.item));
                Some(row)
            })
    }

    pub(super) fn document_link_origin(&self) -> Option<PathBuf> {
        self.selected_subagent
            .is_none()
            .then(|| self.session.launch.recipe.working_directory.join(".chat"))
    }

    // Provider descriptions can contain a whole prompt. Keep status controls
    // compact while the full transcript remains available on selection.
    pub(super) fn short_description(raw: &str, limit: usize) -> String {
        let mut chars = raw.chars();
        let text: String = chars.by_ref().take(limit).collect();
        if chars.next().is_some() {
            format!("{}…", text.trim_end())
        } else {
            text
        }
    }

    /// What the agent goes by: the name its provider reports for it, else
    /// the first line of the task it was given, which tells apart agents of
    /// one type better than the type does. Claude and OMP report a name, then
    /// a short description, then the type; Codex reports only a nickname.
    pub(super) fn native_child_name_source(agent: &chat::Subagent) -> &str {
        Some(agent.kind.trim())
            .filter(|name| !name.is_empty())
            .or_else(|| Self::native_child_task_source(agent))
            .unwrap_or("Subagent")
    }

    /// How `agent` stands now, in the words every row, tab and notice about
    /// it uses, so that none of them contradicts another. What a waiting
    /// agent waits on was named when its publication was installed.
    pub(super) fn native_child_status<'a>(&'a self, agent: &chat::Subagent) -> &'a str {
        self.agent_work.caption(agent)
    }

    /// What an agent left waiting on its own background work is waiting on,
    /// where its transcript shows it: the command still running, as its row
    /// names it, or how many are. Its turn has ended, so any command of its
    /// own still running is one it left in the background.
    ///
    /// This walks the agent's transcript, so it runs once per installed
    /// publication, through [`AgentWork::observe`], and never while drawing.
    fn background_work(agent: &chat::Subagent) -> Option<String> {
        if agent.status != chat::ToolStatus::Waiting {
            return None;
        }
        let mut running = agent.items.iter().filter_map(|item| match &item.content {
            content @ ItemContent::Command {
                action: chat::CommandAction::Run,
                status: chat::ToolStatus::Running,
                ..
            } => Some(super::turn::step_label(content)),
            _ => None,
        });
        let first = running.next()?;
        // Several are counted: a list would be cut where the row runs short,
        // and the count is what the reader needs from it.
        Some(match running.count() {
            0 => format!(
                "{WAITING_ON}{}",
                Self::short_description(first.trim(), BACKGROUND_WORK_CHARS)
            ),
            more => format!("Waiting on {} commands", more + 1),
        })
    }

    /// The provider error a running child reported last, while nothing newer
    /// from it has arrived. Its run may still recover, so this is the child's
    /// own state, said on its row, not a question for the person.
    pub(super) fn child_error<'a>(&self, agent: &'a chat::Subagent) -> Option<&'a str> {
        let detail = agent.detail.trim();
        (agent.is_running()
            && !detail.is_empty()
            && agent.items.last().is_some_and(|item| {
                chat::failure::provider_error_text(self.session.launch.provider, item).is_some()
            }))
        .then_some(detail)
    }

    /// How a child that is no longer going ended, for the stamp closing its
    /// transcript: `Finished after 3m 12s`, or its state alone.
    ///
    /// A child's transcript times its own steps, not when it was ended, so a
    /// duration is given only where its last step is its end: its report, or
    /// the error it failed on. One stopped, or failed from outside, after a
    /// quiet spell would otherwise read as having lasted only until its last
    /// step.
    pub(super) fn child_outcome(&self, agent: &chat::Subagent) -> String {
        let status = self.native_child_status(agent);
        let ended_by_its_last_step = match agent.status {
            chat::ToolStatus::Succeeded => true,
            chat::ToolStatus::Failed => agent.items.last().is_some_and(|item| {
                chat::failure::provider_error_text(self.session.launch.provider, item).is_some()
            }),
            _ => false,
        };
        let elapsed = ended_by_its_last_step
            .then(|| agent_elapsed_ms(agent, None))
            .flatten()
            .and_then(disclosure::shown_duration);
        match elapsed {
            Some(time) => format!("{status} after {time}"),
            None => status.to_owned(),
        }
    }

    /// The model a child runs on, as its provider reports it. An unreported
    /// model is left out rather than said to be missing; the provider is the
    /// conversation's own, so it goes unsaid.
    fn child_model(agent: &chat::Subagent) -> Option<String> {
        agent
            .model
            .as_deref()
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .map(|model| format!("Model: {}", Self::short_description(model, 80)))
    }

    /// What a child's tab says beyond its name, as its tooltip and its
    /// accessible name: its state, its model and the task it was given.
    /// `label` is its name as listed, already cut short and numbered by
    /// [`Self::child_label`], so it is used whole: cutting it again would drop
    /// the number that tells two tabs of one name apart.
    pub(super) fn child_description(&self, agent: &chat::Subagent, label: &str) -> String {
        let mut identity = format!("{label} · {}", self.native_child_status(agent));
        if let Some(model) = Self::child_model(agent) {
            identity.push_str(" · ");
            identity.push_str(&model);
        }
        // A blocked or failed child's provider error keeps its raw diagnostic
        // for copying; the tab says what it means. A finished child's detail
        // is its own report, whose prose may merely mention such words.
        let detail = agent.detail.trim();
        if !detail.is_empty() && agent.unloaded().is_none() {
            identity.push_str(" · ");
            let failure = (agent.waiting
                || agent.status == chat::ToolStatus::Failed
                || self.child_error(agent).is_some())
            .then(|| chat::failure::Failure::parse(self.session.launch.provider, detail))
            .flatten();
            match failure {
                Some(failure) => identity.push_str(&failure.summary),
                None => identity.push_str(&Self::short_description(detail, 120)),
            }
        }
        // A child named by its task says it whole here only where its name
        // was cut.
        if let Some(task) = Self::native_child_task(agent).filter(|task| {
            self.child_name(agent) != *task || task.chars().nth(CHILD_LABEL_CHARS).is_some()
        }) {
            identity.push_str(" · Task: ");
            identity.push_str(&Self::short_description(&task, TASK_CHARS));
        }
        identity
    }

    /// The first line of the task a child was given, which can be a whole
    /// prompt, in plain words: it is shown on one line, where the markdown
    /// it is written in would show its markers. It describes a child's tab,
    /// and names one only that its provider gave no name.
    pub(super) fn native_child_task(agent: &chat::Subagent) -> Option<Cow<'_, str>> {
        Self::native_child_task_source(agent).map(reasoning::one_line)
    }

    /// The first line of the task a child was given, as its provider gave
    /// it. Search reads it whole; anything shown reads
    /// [`Self::native_child_task`].
    pub(super) fn native_child_task_source(agent: &chat::Subagent) -> Option<&str> {
        agent
            .description
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
    }

    /// What a one-line notice of a failed child calls it, as its provider
    /// gave it: its task's first line, else its name. Show it through
    /// [`reasoning::one_line`].
    pub(super) fn agent_failure_source(agent: &chat::Subagent) -> &str {
        Self::native_child_task_source(agent)
            .unwrap_or_else(|| Self::native_child_name_source(agent))
    }

    pub(super) fn agent_failure_task(agent: &chat::Subagent) -> Cow<'_, str> {
        reasoning::one_line(Self::agent_failure_source(agent))
    }

    fn agent_failure_label(failed: &[&chat::Subagent]) -> String {
        match failed {
            [agent] => format!("1 failed: {}", Self::agent_failure_task(agent)),
            _ => format!("{} failed", failed.len()),
        }
    }

    /// The failed-subagents control's ID, which names the failures it
    /// counts so that a new set of them is a new control.
    pub(super) fn agent_failures_id(target: Target, failed: &[&chat::Subagent]) -> widget::Id {
        use std::hash::{Hash, Hasher};
        let mut identity = crate::fingerprint::hasher();
        for agent in failed {
            agent.id.hash(&mut identity);
        }
        card_control_id(
            target.card,
            &format!("chat-agent-failures-{:x}", identity.finish()),
        )
    }

    fn agent_failure_control(&self) -> Option<Element<'static, Message>> {
        let failed = self.snapshot.subagent_activity().failed;
        if failed.is_empty() {
            return None;
        }
        let (name, on_press) = match failed.as_slice() {
            [agent] => (
                format!("Open failed subagent: {}", Self::agent_failure_task(agent)),
                Action::SelectSubagent(self.target, Some(agent.id.clone())),
            ),
            _ => (
                format!("Show {} failed subagents in the inspector", failed.len()),
                Action::ShowInInspector(self.target, crate::app::context_sections::Section::Agents),
            ),
        };
        let tooltip = failed
            .iter()
            .map(|agent| {
                let task = Self::agent_failure_task(agent);
                if agent.detail.trim().is_empty() {
                    task.into_owned()
                } else {
                    format!("{task}: {}", agent.detail.trim())
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        let button = widget::button::custom(
            design::caption(Self::agent_failure_label(&failed))
                .wrapping(iced::widget::text::Wrapping::None),
        )
        .name(name)
        .id(Self::agent_failures_id(self.target, &failed))
        .padding(0)
        .class(crate::ui_controls::control_style(false, None))
        .on_press(action(on_press));
        Some(crate::interaction::tooltip_above(button, tooltip))
    }

    /// What the agent is doing now, for the row that closes the transcript:
    /// the parent's work and its subagents', or the selected subagent's own.
    /// `None` once nothing runs, so the row settles into the finished stamp,
    /// and wherever the transcript already says what is happening: a first
    /// message starting shows it on the message, and switching, closing, a
    /// lost connection or a stopped agent each say so with their controls.
    pub(in crate::app) fn timeline_activity(
        &self,
        transitioning: bool,
        selected: Option<&chat::Subagent>,
    ) -> Option<(Icon, String)> {
        self.activity_beside(transitioning, selected, false)
    }

    /// [`Self::timeline_activity`], saying nothing of the subagents where
    /// `helpers_shown`, as rows or a list beside it already do.
    fn activity_beside(
        &self,
        transitioning: bool,
        selected: Option<&chat::Subagent>,
        helpers_shown: bool,
    ) -> Option<(Icon, String)> {
        let snapshot = &self.snapshot;
        // A message drawn in the transcript as on its way says so itself.
        if self.closed_elsewhere
            || transitioning
            || self.queued.is_some()
            || self
                .commands
                .outgoing()
                .any(|outgoing| outgoing.in_transcript())
            || self.choosing_attachments()
            || self.disconnected
            || self.provider_stopped()
        {
            return None;
        }
        if let Some(agent) = selected {
            if agent.status == chat::ToolStatus::Waiting {
                return Some((
                    Icon::AgentBackground,
                    self.native_child_status(agent).to_owned(),
                ));
            }
            return (agent.is_running()).then(|| {
                if agent.waiting {
                    (Icon::AgentWaiting, "Waiting".to_owned())
                } else if let Some(error) = self.child_error(agent) {
                    (
                        Icon::AgentWorking,
                        chat::failure::summary(self.session.launch.provider, error).into_owned(),
                    )
                } else {
                    let activity = items_activity(&agent.items);
                    let label = if activity == "Working" && !agent.detail.trim().is_empty() {
                        agent.detail.trim().to_owned()
                    } else {
                        activity.to_owned()
                    };
                    (Icon::AgentWorking, label)
                }
            });
        }
        // Newer turns are not shown, so the end of this page is not now.
        if snapshot.has_later {
            return None;
        }
        let (glyph, label) = if helpers_shown {
            self.lead_status(transitioning)
        } else {
            self.conversation_status(transitioning)
        };
        let children = if helpers_shown {
            status::Children::default()
        } else {
            self.status_children()
        };
        match glyph {
            Some(glyph)
                if glyph == Icon::AgentWorking
                    || crate::sidebar::AttentionState::of_glyph(glyph)
                        .is_some_and(crate::sidebar::AttentionState::waits_on_user) =>
            {
                Some((glyph, label))
            }
            // The turn stays open on its background commands alone.
            Some(Icon::AgentBackground) if snapshot.busy => Some((Icon::AgentBackground, label)),
            // A recent failed task stays actionable even after the lead finishes.
            Some(Icon::Error) if children.failed > 0 => Some((Icon::Error, label)),
            // Nothing is asked of the reader, but the finished stamp alone
            // would read as everything being done.
            _ if children.on_background_work > 0 => Some((Icon::AgentBackground, label)),
            _ => None,
        }
    }

    /// Whether the newest row of the shown transcript shows, with a spinner
    /// of its own, the work under way: a thought still streaming, or a step
    /// still running. The transcript shows one activity indicator, and it
    /// belongs there; otherwise the closing line carries it. A coordination
    /// card states its own runs in words, so the closing line spins for it.
    fn work_shown(&self, selected: Option<&chat::Subagent>) -> bool {
        match selected {
            Some(agent) => agent
                .items
                .last()
                .is_some_and(|item| Self::row_live(&self.child_cache, item, agent.is_running())),
            None => {
                let snapshot = &self.snapshot;
                snapshot.busy
                    && !snapshot.has_later
                    && !self.says_sending()
                    && snapshot
                        .items
                        .last()
                        .is_some_and(|item| Self::row_live(&self.cache, item, true))
            }
        }
    }

    /// Whether `item` shows, with a spinner of its own, work still under
    /// way: a running step, or a thought still streaming while its agent
    /// works. Callers pass the newest item, the only one whose thought can be
    /// live, and the cache its transcript is drawn from.
    fn row_live(cache: &HashMap<String, CachedItem>, item: &chat::Item, working: bool) -> bool {
        let card = cache
            .get(&item.id)
            .and_then(|cached| cached.coordination.as_deref())
            .is_some_and(Coordinated::is_card);
        !card
            && (item.content.status() == Some(chat::ToolStatus::Running)
                || working
                    && matches!(item.content, ItemContent::Text { thinking: true, .. })
                    && !reasoning::contentless(&item.content))
    }

    /// The jump to the latest activity, floating centred over the foot of
    /// the conversation's own transcript while something new arrived below
    /// where the reader is. A subagent's transcript has none.
    fn latest_jump<'a>(&self, child_shown: bool) -> Option<Element<'a, Message>> {
        if child_shown || !self.unseen_activity || !self.active_scroll().leaves_room_for_jump() {
            return None;
        }
        let target = self.target;
        Some(
            widget::container(
                widget::button::custom(
                    widget::container(design::caption("↓ New activity")).center_y(Length::Fill),
                )
                .id(card_control_id(target.card, LATEST_JUMP))
                .name("New activity: jump to the latest")
                .height(LATEST_JUMP_HEIGHT)
                .padding([0.0, space::M])
                .class(crate::ui_controls::floating_control_style())
                .on_press_maybe((!self.disconnected).then(|| action(Action::Latest(target)))),
            )
            .width(Length::Fill)
            .height(Length::Fill)
            .padding(iced::Padding::ZERO.bottom(LATEST_JUMP_GAP))
            .align_x(iced::alignment::Horizontal::Center)
            .align_y(iced::alignment::Vertical::Bottom)
            .into(),
        )
    }

    /// The row that closes the transcript above the composer: what
    /// [`Self::timeline_activity`] says, except a message the queue docked
    /// on the composer already says is on its way, which is said there once.
    pub(super) fn closing_activity(
        &self,
        transitioning: bool,
        selected: Option<&chat::Subagent>,
    ) -> Option<(Icon, String)> {
        if selected.is_none() && self.queue_sending() && !self.status_is_working() {
            return None;
        }
        self.activity_beside(
            transitioning,
            selected,
            selected.is_none() && self.helpers_shown(),
        )
    }

    /// Whether the subagents the closing line would count are shown already:
    /// listed by the inspector beside the transcript, or each by the row in
    /// it that started it, which says how it stands and opens it. One the
    /// transcript holds no row for, such as one started before its loaded
    /// pages, leaves the closing line to count them.
    pub(super) fn helpers_shown(&self) -> bool {
        if self.agents_beside.get() {
            return true;
        }
        let stamp = self.turns.stamp();
        let mut memo = self.helper_rows.borrow_mut();
        if let Some((source, at, shown)) = memo.as_ref()
            && *at == stamp
            && source.as_ptr() == Arc::as_ptr(&self.snapshot)
        {
            return *shown;
        }
        let rows: HashSet<&str> = self
            .turns
            .iter()
            .flat_map(|turn| &turn.helpers)
            .map(String::as_str)
            .collect();
        let shown = self
            .snapshot
            .subagents
            .iter()
            .filter(|agent| super::status::counted(agent))
            .all(|agent| rows.contains(agent.id.as_str()));
        *memo = Some((Arc::downgrade(&self.snapshot), stamp, shown));
        shown
    }

    /// Whether the lead's closing line spins, as it does while subagents
    /// work after the lead has finished, or while a message is sent.
    fn closing_spins(&self) -> bool {
        self.closing_activity(false, None)
            .is_some_and(|(glyph, _)| glyph == Icon::AgentWorking)
    }

    /// What a step strip draws for its status. While the lead works, a
    /// running strip carries the activity indicator only when it holds the
    /// newest row; otherwise a newer row or the closing line does. When the
    /// lead is idle, the group with the newest running step, such as a
    /// background command, carries it unless the closing line already
    /// spins. A strip that does not is marked as working by a still dot,
    /// beside its counting time.
    pub(super) fn strip_status(&self, turn: &turn::Turn) -> Option<disclosure::Status> {
        let status = turn.glyph();
        if status != Some(chat::ToolStatus::Running.into()) {
            return status;
        }
        let snapshot = &self.snapshot;
        let carries = if snapshot.busy && !snapshot.has_later {
            // A thought listed last among the steps spins on its own row
            // where the strip is open, and on the strip where it is not.
            self.work_shown(None)
                && turn.steps.last().is_some_and(|step| {
                    step.index + 1 == snapshot.items.len()
                        && (step.slot != turn::Slot::Thinking || !self.steps_shown(turn))
                })
        } else {
            turn.newest_running && !self.closing_spins()
        };
        Some(if carries {
            chat::ToolStatus::Running.into()
        } else {
            disclosure::Status::Working
        })
    }

    /// The glyph and words of the line that closes a working transcript.
    ///
    /// Where the newest row already shows the live work with a spinner, the
    /// closing row drops redundant generic working words (including generic
    /// provider details such as `"Claude is working"`). If nothing distinct
    /// remains — no subagents working, no compaction/stopping state, no
    /// failure — returns `None` so no phantom blank row or awkward gap
    /// appears above the composer. When distinct state remains, it keeps a
    /// calm working dot in the 14px leading slot so it aligns with every
    /// other turn-state row.
    fn closing_line(
        &self,
        glyph: Icon,
        label: String,
        failure: bool,
        selected: Option<&chat::Subagent>,
    ) -> Option<(TurnStateGlyph, String)> {
        if glyph != Icon::AgentWorking || !self.work_shown(selected) {
            let lead = if glyph == Icon::AgentWorking {
                TurnStateGlyph::Spinner
            } else {
                TurnStateGlyph::Icon(glyph)
            };
            return Some((lead, label));
        }
        let plain = match selected {
            Some(agent) => items_activity(&agent.items),
            None => activity_label(&self.snapshot),
        };
        // A generic provider detail like "Claude is working" (or a child's
        // generic detail) is redundant while a running step row directly above
        // already carries the spinner. Meaningful states like Compacting,
        // Stopping, or Waiting on background work stay visible.
        let generic_detail = match selected {
            Some(agent) if plain == "Working" && !agent.detail.trim().is_empty() => {
                Some(agent.detail.trim())
            }
            None if plain == "Working"
                && !self.snapshot.compacting
                && !self.snapshot.stopping()
                && self.snapshot.detail != chat::WAITING_ON_BACKGROUND_WORK
                && !self.snapshot.detail.is_empty() =>
            {
                Some(self.snapshot.detail.as_str())
            }
            _ => None,
        };
        let strip = |prefix: &str| -> Option<&str> {
            if label == prefix {
                Some("")
            } else {
                label
                    .strip_prefix(prefix)
                    .and_then(|rest| rest.strip_prefix(" · "))
            }
        };
        let rest = strip(plain)
            .or_else(|| generic_detail.and_then(strip))
            .unwrap_or(&label);
        if rest.is_empty() && !failure {
            return None;
        }
        Some((TurnStateGlyph::WorkingDot, rest.to_owned()))
    }

    /// The line that closes a working transcript, as [`Self::closing_line`]
    /// words it. Returns `None` when a running step row already carries the
    /// live state and nothing extra needs to be said.
    fn closing_row<'a>(
        &self,
        glyph: Icon,
        label: String,
        failure: Option<Element<'a, Message>>,
        selected: Option<&chat::Subagent>,
    ) -> Option<Element<'a, Message>> {
        let (shown, words) =
            self.closing_line(glyph, label.clone(), failure.is_some(), selected)?;
        let named = failure.is_none() && words != label;
        let row = activity_row(shown, words, failure);
        Some(if named {
            crate::ui_controls::labelled(row, label)
        } else {
            row
        })
    }

    /// The settled turn-state row closing an idle transcript (e.g.
    /// `"Finished 10 min ago"`), rendered one row below the final message at
    /// normal transcript font size with its outcome icon in the 14px leading
    /// slot. When the turn ended on an assistant answer, hovering the row
    /// reveals a quiet Copy control beside the outcome without showing a
    /// persistent always-on copy icon at rest.
    pub(super) fn settled_turn_row(
        &self,
        caption: String,
        full: String,
    ) -> Element<'static, Message> {
        let outcome = self.finished_outcome();
        let base = turn_state_row(
            TurnStateGlyph::Icon(outcome.icon()),
            caption,
            Some(full),
            None,
        );
        let Some(answer_id) = self.closing_answer() else {
            return base;
        };
        let Some(item) = self
            .snapshot
            .items
            .iter()
            .rev()
            .find(|item| item.id == answer_id)
        else {
            return base;
        };
        let state = self.row_copy_state(item, None);
        let copy_action = if item.logical_copy_body().is_some()
            && !self
                .coordination_for(item)
                .is_some_and(|card| card.is_card())
        {
            Action::CopyMessage(
                self.target,
                self.row_target(item),
                self.message_copy_source(item),
            )
        } else if let Some(source) = self.excerpted_output_source(item) {
            Action::CopyStep(self.target, self.row_target(item), CopyPart::Text, source)
        } else {
            Action::Copy(self.target, self.row_target(item), CopyPart::Text)
        };
        let mut controls = Vec::new();
        if let Some(said) = state.said() {
            controls.push(said);
        }
        controls.push(small_icon(
            state.icon(),
            state.label("Copy this message"),
            copy_action,
        ));
        let trailing = widget::container(
            widget::row::with_children(controls)
                .spacing(step::GAP_XS)
                .align_y(Alignment::Center),
        )
        .width(Length::Fill)
        .height(Length::Fill)
        .padding(iced::Padding::ZERO.right(step::TIMELINE_EDGE))
        .align_x(Alignment::End)
        .align_y(Alignment::Center);
        super::hover::over_pinned(base, trailing, state.is_telling())
    }

    /// Whether the queue docked on the composer says a message is on its way:
    /// one joining the provider's queue or steering the turn, or held
    /// follow-ups being sent. The conversation's status then says what the
    /// agent is doing rather than saying "Sending" a second time.
    pub(super) fn queue_sending(&self) -> bool {
        self.followups_sending()
            || self
                .commands
                .unsent()
                .any(|outgoing| !outgoing.in_transcript())
    }

    /// How many waiting messages Send now would hand to the running turn:
    /// those the provider holds, where it can take them early, and not on
    /// their way back to the composer. Messages this app still holds, such
    /// as follow-ups for a provider without a queue, cannot go early.
    pub(super) fn send_now_count(&self) -> usize {
        if !self.snapshot.queue_can_go_early() {
            return 0;
        }
        self.snapshot
            .queued_messages
            .iter()
            .filter(|queued| {
                !self.queue_taken_back(&queued.id)
                    && !self.is_recalling(&queued.id)
                    && queued.delivery != chat::QueueDelivery::WithAgent
            })
            .count()
    }

    /// Whether the provider holds what is queued for the reader, as a stop
    /// or a refusal leaves it: no turn is running to send it when it ends.
    pub(super) fn queue_held(&self) -> bool {
        self.snapshot.capabilities.queue_holds && !self.snapshot.busy && self.send_now_count() > 0
    }

    /// Whether Send now can be asked for this moment: one already on its way
    /// is not asked for twice, one Claude declined is not asked again until
    /// the queue changes, and a turn being stopped takes nothing until it
    /// has.
    pub(super) fn can_send_now(&self) -> bool {
        self.send_now_offered() && self.snapshot.send_now_askable()
    }

    /// Whether the conversation can take what is queued at all: it is
    /// connected, running and writable, and has something to send.
    fn send_now_offered(&self) -> bool {
        self.send_now_count() > 0
            && !self.disconnected
            && !self.provider_stopped()
            && self.snapshot.read_only_reason.is_none()
    }

    pub(super) fn provider_compacting(&self) -> bool {
        self.snapshot.compacting && self.connected() && !self.provider_stopped()
    }

    fn waiting_for_compaction(&self) -> bool {
        self.provider_compacting() && !self.snapshot.stopping()
    }

    /// How a Send now asked for stands, while something is left for it to
    /// send.
    fn send_now_standing(&self) -> Option<chat::SendNow> {
        self.snapshot.send_now.filter(|_| self.send_now_count() > 0)
    }

    /// The queue's heading: how many wait, and how a Send now stands.
    ///
    /// Send now is disabled while one is under way, so the heading says when
    /// the messages go. Once the provider has said that the turn takes them
    /// in without being stopped, they go at its next step, which may be a
    /// while: a turn compacting the conversation takes nothing until it has
    /// finished, which the heading says when the provider reports it. A stop
    /// under way comes first, since it decides what happens to them.
    pub(super) fn queue_title(&self, count: usize) -> String {
        match self.queue_heading(count) {
            (label, Some(status)) => format!("{label} · {count} · {status}"),
            (label, None) => format!("{label} · {count}"),
        }
    }

    /// [`Self::queue_title`] in its parts: whether the messages are queued or
    /// sent, and what is happening to them, if anything.
    pub(super) fn queue_heading(&self, count: usize) -> (&'static str, Option<String>) {
        let send_now = self.send_now_count();
        let provider = self.session.launch.provider.label();
        let queued = |status: &str| ("Queued", Some(status.to_owned()));
        match self.snapshot.send_now {
            _ if self.snapshot.stopping() && send_now > 0 => queued("waiting for the turn to stop"),
            Some(standing)
                if standing.in_flight() && self.waiting_for_compaction() && send_now > 0 =>
            {
                queued("waiting for compaction")
            }
            Some(chat::SendNow::Requested) if send_now > 0 => queued("sending now…"),
            Some(chat::SendNow::Delivering) if send_now > 0 => {
                ("Queued", Some(format!("goes in at {provider}'s next step")))
            }
            Some(chat::SendNow::Stopped) if send_now > 0 => queued("reply cut short, sending now…"),
            Some(chat::SendNow::Declined) if send_now > 0 => queued("couldn't send early"),
            _ if self.update_holds && !self.followups.is_empty() => queued("held for the update"),
            _ if self.queue_held() => queued("waiting for you"),
            // Everything listed has gone to the agent, which has yet to read it.
            _ if self
                .snapshot
                .queued_messages
                .iter()
                .filter(|queued| queued.delivery == chat::QueueDelivery::WithAgent)
                .count()
                == count =>
            {
                (
                    "Sent",
                    Some(format!(
                        "{provider} reads {} at its next step",
                        if count == 1 { "it" } else { "them" }
                    )),
                )
            }
            _ => ("Queued", None),
        }
    }

    /// Send now, beside the queue's heading while the turn could take what
    /// the provider holds. It names how many go, since it sends them all.
    fn send_now_control(&self, transitioning: bool) -> Option<Element<'_, Message>> {
        let count = self.send_now_count();
        // Nothing to send, or a conversation that can take nothing now
        // (disconnected, ended or read-only), offers no Send now; one asked
        // for or declined, or waiting for a stop to finish, stays, saying how
        // it stands.
        if count == 0 || (self.snapshot.send_now.is_none() && !self.send_now_offered()) {
            return None;
        }
        let (label, name): (Cow<'_, str>, Cow<'_, str>) = if count == 1 {
            ("Send now".into(), "Send the queued message now".into())
        } else {
            (
                format!("Send {count} now").into(),
                format!("Send the {count} queued messages now").into(),
            )
        };
        // Enabled, it says how it differs from Stop, the other way to reach
        // a working turn; disabled, it says why, as the heading does: the
        // turn is still stopping, a request is on its way, or the provider
        // found nothing it could take early, which holds until the queue
        // changes.
        let (it, they) = if count == 1 {
            ("it", "it waits")
        } else {
            ("them", "they wait")
        };
        let provider = self.session.launch.provider.label();
        let tooltip: Cow<'_, str> = match self.snapshot.send_now {
            _ if transitioning => {
                "Wait for the conversation to finish changing before sending queued messages."
                    .into()
            }
            _ if self.snapshot.stopping() => {
                format!("{provider} is stopping this turn; send {it} once it has stopped.").into()
            }
            Some(standing) if standing.in_flight() && self.waiting_for_compaction() => format!(
                "{} for {provider} to finish compacting the conversation.",
                if count == 1 { "It waits" } else { "They wait" }
            )
            .into(),
            Some(chat::SendNow::Declined) => format!(
                "{provider} couldn't take {it} early, so {they} in the queue. You can try again \
                 once the queue changes."
            )
            .into(),
            Some(chat::SendNow::Requested) => format!("Asking {provider} to take {it} now…").into(),
            Some(chat::SendNow::Delivering) => format!(
                "{} in at {provider}'s next step, which can wait for work already under way, \
                 such as compacting the conversation.",
                if count == 1 { "It goes" } else { "They go" }
            )
            .into(),
            Some(chat::SendNow::Stopped) => format!(
                "{provider} cut its reply short; {} the next turn.",
                if count == 1 {
                    "it starts"
                } else {
                    "they start"
                }
            )
            .into(),
            None if self.queue_held() => format!(
                "Send {it} to {provider} now, starting the next turn. A message you send goes \
                 after {it}."
            )
            .into(),
            None => {
                // Where Stop also ends background work, say so: that
                // is the difference that makes Send now worth choosing.
                let stop = if self.snapshot.capabilities.interrupt_stops_background {
                    " Stop cancels the turn and its background work."
                } else {
                    ""
                };
                format!(
                    "Send {it} to {provider} now. Subagents and background work keep running; the \
                     reply being written may be cut short.{stop}"
                )
                .into()
            }
        };
        let enabled = self.can_send_now() && !transitioning;
        let control = crate::ui_controls::button::soft(label)
            .icon(Icon::Send)
            .id(card_control_id(self.target.card, "chat-send-now"))
            .name(name)
            .description(tooltip.clone())
            .on_press_maybe(enabled.then(|| action(Action::SendQueuedNow(self.target))));
        // Disabled, it still says why on hover, as the heading does.
        Some(if enabled {
            crate::interaction::tooltip(control, tooltip)
        } else {
            crate::interaction::disabled_tooltip(control, tooltip)
        })
    }

    /// Whether the conversation's status reads "Sending": a message is on
    /// its way, and the queue is not already saying so above a working agent.
    fn says_sending(&self) -> bool {
        self.on_its_way() && !(self.queue_sending() && self.status_is_working())
    }

    /// Whether a message has yet to be taken by the provider. One it took
    /// is sent, whatever the conversation has shown of it so far.
    pub(super) fn on_its_way(&self) -> bool {
        self.commands.unsent().next().is_some()
            || self
                .commands
                .iter()
                .any(|pending| pending.sent.is_some() || !pending.sent_attachments.is_empty())
    }

    /// Whether a message is on its way to the provider. Other commands -
    /// choosing a model or permissions, paging history, answering, stopping -
    /// leave what the conversation is doing as it was until it says otherwise.
    pub(super) fn sending(&self) -> bool {
        self.commands.outgoing().next().is_some()
            || self
                .commands
                .iter()
                .any(|pending| pending.sent.is_some() || !pending.sent_attachments.is_empty())
    }

    /// The caption that closes a settled transcript, as "Finished 5 min
    /// ago" (and "· runs again at 01:30" while work is scheduled), and the
    /// full time for its tooltip.
    pub(super) fn closing_caption(&self) -> Option<(String, String)> {
        let snapshot = &self.snapshot;
        let idle = snapshot.activity() == crate::agent::ActivityState::Idle
            || (self.silently_parked()
                && !snapshot.busy
                && !snapshot.waiting
                && snapshot.requests.is_empty()
                && !snapshot.is_working());
        if snapshot.has_later
            || !idle
            || !snapshot.queued_messages.is_empty()
            || self.queued.is_some()
            || !self.followups.is_empty()
            || self.sending()
        {
            return None;
        }
        let stamp = self.finished_stamp.as_ref()?;
        let mut caption = self.finished_outcome().caption(&stamp.when);
        // A chat the provider will run again by itself is not done.
        if let Some(again) = schedule::again(&snapshot.schedule, chat::now_ms().unwrap_or_default())
        {
            caption = format!("{caption} · {again}");
        }
        Some((caption, stamp.full.clone()))
    }

    /// The answer the transcript ends on, when it is the agent's own text
    /// and is shown with its footer, so the closing caption can stand in
    /// that footer instead of on a line of its own.
    pub(super) fn closing_answer(&self) -> Option<&str> {
        if self.selected_subagent.is_some() {
            return None;
        }
        // The last row drawn, not the last item: an answer stopped before
        // its first word draws nothing, and nor does empty reasoning.
        let last = self
            .snapshot
            .items
            .iter()
            .rev()
            .find(|item| turn::renders(&item.content))?;
        // A notice about the last turn is drawn after it, and the close
        // follows that notice on a line of its own.
        let noticed = self
            .turns
            .iter()
            .last()
            .is_some_and(|turn| self.turn_notices(turn).next().is_some());
        (!noticed
            && last.role == chat::Role::Assistant
            && matches!(
                last.content,
                ItemContent::Text {
                    thinking: false,
                    ..
                }
            ))
        .then_some(last.id.as_str())
    }

    /// What closes a settled transcript whose last turn ended without its
    /// provider saying how: when it ended, that its work may or may not be
    /// done, and a way to have the agent look before it goes on. Sending its
    /// own words from the composer is the reader's other way on, so the
    /// action is offered only while there is no draft it would set aside.
    fn unknown_outcome_notice(&self) -> Option<Element<'static, Message>> {
        if self.finished_outcome() != TurnOutcome::Unknown {
            return None;
        }
        let (_, full) = self.closing_caption()?;
        let when = &self.finished_stamp.as_ref()?.when;
        let severity = crate::app::NoticeSeverity::Warning;
        let own_stop = self.snapshot.unknown_turn_stopped_by_reader;
        let body = widget::tooltip(
            crate::app::notice_body(self.unknown_outcome_text(when)),
            design::caption(full),
            widget::tooltip::Position::Top,
        );
        let check = self.composer_is_untouched().then(|| {
            let id = card_control_id(self.target.card, "check-and-continue");
            let message = action(Action::CheckAndContinue(self.target));
            let name = "Ask the agent to check its work, then carry on";
            // After the reader's own Stop, carrying on is the lesser choice.
            if own_stop {
                crate::app::notice_surface_quiet_action(
                    severity,
                    CHECK_AND_CONTINUE_LABEL,
                    name,
                    id,
                    message,
                )
            } else {
                crate::app::notice_surface_action(
                    severity,
                    CHECK_AND_CONTINUE_LABEL,
                    name,
                    id,
                    message,
                )
            }
        });
        Some(
            widget::container(crate::app::notice_surface(
                severity,
                body.into(),
                check,
                false,
            ))
            .max_width(super::layout::READING_COLUMN)
            .into(),
        )
    }

    /// What the unknown-outcome notice says. After the reader's own Stop it
    /// says so first, and the way on is offered as the lesser choice, so it
    /// doesn't read as a push to resume what they just stopped.
    pub(super) fn unknown_outcome_text(&self, when: &str) -> String {
        let mut text = if self.snapshot.unknown_turn_stopped_by_reader {
            format!(
                "Stopped {when}. Some of its work may have finished first, so check what it did before relying on it."
            )
        } else {
            format!(
                "This turn ended {when} without reporting whether its work finished. Check what it did before relying on it."
            )
        };
        // A chat the provider will run again by itself is not done, and may
        // find out for itself.
        if let Some(again) =
            schedule::again(&self.snapshot.schedule, chat::now_ms().unwrap_or_default())
        {
            text = format!("{text} This chat {again}.");
        }
        text
    }

    /// How the last turn ended, for the stamp that closes a settled
    /// transcript. The turn's own outcome is kept from when it finished, so a
    /// later notice does not rewrite it; an error standing now is still said,
    /// since a reader may have nowhere else to learn of it.
    pub(super) fn finished_outcome(&self) -> TurnOutcome {
        self.finished_stamp
            .as_ref()
            .filter(|stamp| Some(stamp.at) == self.snapshot.finished_at)
            .map_or_else(|| TurnOutcome::of(&self.snapshot), |stamp| stamp.outcome)
            // The closing of a card moved elsewhere is not the agent's error;
            // the closed card says what happened.
            .with_error(
                self.reported_errors()
                    .any(|error| !self.expected_remote_close_error(error)),
            )
    }

    /// The errors this conversation reports as its state: its own and its
    /// provider's, leaving out notices of things the agent carried on past.
    pub(super) fn reported_errors(&self) -> impl Iterator<Item = &str> {
        self.own_error()
            .into_iter()
            .chain(self.snapshot.error.as_deref())
            .filter(|message| !chat::failure::is_notice(message))
    }

    /// What the logical copy/selection catalog is built from, as revisions
    /// compared by value. Building it costs a lookup of the selected child
    /// and never reads a transcript, a disclosure set or a diagnostic's text.
    ///
    /// Cache preparation advances `presentation_revision` for every presented
    /// text or ordering edit, including the item list of the selected child,
    /// and only for those: metadata-only heartbeats and hidden-child streams
    /// leave it alone. The parent's grouping into turns is stamped on its own,
    /// because a regroup with unchanged items does not advance that epoch.
    /// Which failure incidents exist and where they anchor is their content
    /// revision. Together with the selected scope these cover everything an
    /// incident's exposure reads.
    pub(super) fn selection_key(&self) -> SelectionKey {
        let selected = self
            .selected_subagent
            .as_ref()
            .and_then(|id| self.snapshot.subagents.iter().find(|agent| &agent.id == id));
        SelectionKey {
            scope: self.selected_subagent.clone(),
            presentation: self.presentation_revision,
            turns: self.turns.stamp(),
            busy: selected.map_or(self.snapshot.busy, |agent| agent.is_running()),
            expanded: match &self.selected_subagent {
                Some(child) => self.child_expanded.get(child).map(Revised::stamp),
                None => Some(self.expanded.stamp()),
            },
            opened: self.opened.stamp(),
            tool_groups_expanded: self.tool_groups_expanded,
            failures: self.failure_ui.exposure(),
            queued: self
                .local_prompt()
                .map(|local| (local.source.id, local.presentation.revision)),
        }
    }

    fn scroll_aliases(&self, child: Option<&chat::Subagent>) -> std::rc::Rc<scroll::Aliases> {
        let scope = child.map(|agent| agent.id.as_str());
        let items = &self.snapshot.items;
        let presented = child.map_or(items.as_slice(), |child| child.items.as_slice());
        let turns = self.turns.stamp();
        let mut memo = self.scroll_aliases.borrow_mut();
        let parent_ids_unchanged = scope.is_none()
            && self.snapshot_synced.borrow().as_ptr() == Arc::as_ptr(&self.snapshot);
        // The visible transcript's IDs and the parent's step grouping name
        // the anchors. A streamed edit to a row's text changes neither.
        if let Some(memo) = memo.as_ref().filter(|memo| {
            memo.scope.as_deref() == scope
                && memo.turns == turns
                && memo.item_count == presented.len()
                && (memo.snapshot.as_ptr() == Arc::as_ptr(&self.snapshot)
                    || (parent_ids_unchanged && memo.item_ids == Some(self.parent_item_ids_stamp))
                    || memo
                        .aliases
                        .item_names()
                        .take(memo.item_count)
                        .eq(presented.iter().map(|item| item.id.as_str())))
        }) {
            return memo.aliases.clone();
        }
        let aliases = std::rc::Rc::new(scroll::Aliases::new(
            presented
                .iter()
                .map(|item| (scroll::item_id(&item.id), item.id.as_str()))
                .chain(self.turns.iter().flat_map(|turn| {
                    let key = turn
                        .steps
                        .iter()
                        .filter_map(|step| items.get(step.index))
                        .find(|item| !turn::is_carded_edit(item));
                    turn.steps.iter().filter_map(move |step| {
                        let key = key?;
                        let item = items.get(step.index)?;
                        (!turn::is_carded_edit(item))
                            .then(|| (scroll::steps_id(&key.id), item.id.as_str()))
                    })
                })),
        ));
        *memo = Some(ScrollAliases {
            scope: scope.map(str::to_owned),
            item_count: presented.len(),
            turns,
            snapshot: Arc::downgrade(&self.snapshot),
            item_ids: scope.is_none().then_some(self.parent_item_ids_stamp),
            aliases: aliases.clone(),
        });
        aliases
    }

    /// Note the inputs the transcript presents now. When they changed, the
    /// selection document changed, though its catalog is built only once
    /// something reads it.
    pub(super) fn observe_selection_document(&self) {
        let key = self.selection_key();
        self.observe_selection_key(&mut self.selection_document.borrow_mut(), key);
    }

    fn observe_selection_key(&self, document: &mut SelectionDocument, key: SelectionKey) {
        if document.presented.as_ref() != Some(&key) {
            document.presented = Some(key);
            self.find_navigation.changed_document();
        }
    }

    /// The selected scope's selection, kept across views and scopes.
    pub(super) fn selection_bookmark(
        &self,
    ) -> std::rc::Rc<std::cell::RefCell<selection::Bookmark>> {
        self.selection_bookmarks
            .borrow_mut()
            .entry(self.selected_subagent.clone())
            .or_default()
            .clone()
    }

    pub(super) fn ready_selection_catalog(&self) -> Option<Arc<selection::Catalog>> {
        let key = self.selection_key();
        let mut document = self.selection_document.borrow_mut();
        self.observe_selection_key(&mut document, key);
        document
            .built
            .as_ref()
            .filter(|(key, _)| document.presented.as_ref() == Some(key))
            .map(|(_, catalog)| Arc::clone(catalog))
    }

    pub(super) fn start_selection_catalog(&self) -> Task<Message> {
        let mut document = self.selection_document.borrow_mut();
        let key = self.selection_key();
        self.observe_selection_key(&mut document, key.clone());
        if document.building.is_some()
            || document
                .built
                .as_ref()
                .is_some_and(|(built, _)| *built == key)
        {
            return Task::none();
        }

        static NEXT_JOB: AtomicU64 = AtomicU64::new(0);
        let job = NEXT_JOB.fetch_add(1, Ordering::Relaxed);
        document.building = Some(SelectionBuild {
            job,
            key,
            copy: None,
        });
        let previous = document.built.as_ref().map(|(_, catalog)| catalog.clone());
        let source = self.selection_source();
        let target = self.target;
        cosmic::task::future(async move {
            let catalog = tokio::task::spawn_blocking(move || source.build(previous.as_deref()))
                .await
                .ok();
            action(Action::SelectionPrepared(
                target,
                selection::Prepared { job, catalog },
            ))
        })
    }

    pub(super) fn request_selection_copy(&self, request: selection::CopyRequest) -> Task<Message> {
        let catalog = self.ready_selection_catalog();
        if request.document != self.find_navigation.document_epoch() || !request.intent.is_current()
        {
            return Task::none();
        }
        if let Some(catalog) = catalog {
            return request.copy(move || catalog);
        }

        let key = self.selection_key();
        let task = self.start_selection_catalog();
        let mut document = self.selection_document.borrow_mut();
        let build = document.building.as_mut().expect("cold catalog worker");
        if build.key == key {
            build.copy = Some(request);
            return task;
        }

        // A previous revision is still being built. This explicit copy owns
        // the current immutable source, even if the view changes again while
        // it waits for the clipboard.
        let source = self.selection_source();
        request.copy(move || source.build(None))
    }

    pub(super) fn accept_selection_catalog(
        &self,
        ready: selection::Prepared,
    ) -> Option<Task<Message>> {
        let mut document = self.selection_document.borrow_mut();
        if document.building.as_ref()?.job != ready.job {
            return None;
        }
        let build = document.building.take().expect("matching catalog worker");
        let key = self.selection_key();
        self.observe_selection_key(&mut document, key.clone());
        let Some(catalog) = ready.catalog else {
            return Some(Task::none());
        };
        if self.visible.load(Ordering::Relaxed) && build.key == key {
            document.built = Some((build.key, catalog.clone()));
        }
        Some(
            build
                .copy
                .map_or_else(Task::none, |request| request.copy(move || catalog)),
        )
    }

    #[cfg(test)]
    pub(super) fn selection_document(
        &self,
    ) -> (
        Arc<selection::Catalog>,
        std::rc::Rc<std::cell::RefCell<selection::Bookmark>>,
    ) {
        let catalog = self.ready_selection_catalog().unwrap_or_else(|| {
            let mut document = self.selection_document.borrow_mut();
            let catalog = self
                .selection_source()
                .build(document.built.as_ref().map(|(_, catalog)| catalog.as_ref()));
            document.built = Some((self.selection_key(), catalog.clone()));
            catalog
        });
        (catalog, self.selection_bookmark())
    }

    fn selection_source(&self) -> selection::Source {
        let selected = self
            .selected_subagent
            .as_ref()
            .and_then(|id| self.snapshot.subagents.iter().find(|agent| &agent.id == id));
        let items = selected.map_or(self.snapshot.items.as_slice(), |agent| {
            agent.items.as_slice()
        });
        let mut builder = selection::Source::default();
        if let Some(agent) = selected {
            for item in items {
                if let Some((incident, first)) = self.failure_ui.child_item(&agent.id, &item.id) {
                    if first {
                        self.selection_failure(&mut builder, incident);
                    }
                    continue;
                }
                self.selection_item(&mut builder, item, turn::slot_of(item), true);
            }
            // After the subagent's work, as its transcript draws them.
            for incident in self.failure_ui.incidents.iter().filter(|incident| {
                self.incident_has_child_detail(incident, &agent.id)
                    && !agent.items.iter().any(|item| {
                        self.failure_ui
                            .child_item(&agent.id, &item.id)
                            .is_some_and(|(found, _)| found.key == incident.key)
                    })
            }) {
                self.selection_failure(&mut builder, incident);
            }
        } else {
            for incident in self.failure_ui.incidents.iter().filter(|incident| {
                !incident.active_recovery
                    && incident.child_scope.is_none()
                    && incident.anchor.is_none()
            }) {
                self.selection_failure(&mut builder, incident);
            }
            for turn in &self.turns {
                // What the exchange draws, row by row as the transcript
                // draws it, with its notices among the rows as they are
                // placed there. A closed strip of steps selects none.
                let steps_shown = self.steps_shown(turn);
                let notices = self.placed_turn_notices(turn);
                let select_notices = |builder: &mut selection::Source, rows| {
                    for (_, incident) in notices.iter().filter(|(before, _)| *before == rows) {
                        self.selection_failure(builder, incident);
                    }
                };
                select_notices(&mut builder, 0);
                let mut rows = 0;
                self.for_each_turn_part(turn, |placement| match placement {
                    // An item with no row yet, such as one still being
                    // prepared, is selected as its part of the exchange
                    // is: a prompt or prose always, a step only while the
                    // steps are open.
                    Placement::Unplaced(item) => {
                        let is = |index: usize| items.get(index).is_some_and(|it| it.id == item.id);
                        let slot = if turn.prompt.iter().any(|index| is(*index)) {
                            Some(turn::Slot::Prose)
                        } else if let Some(placed) =
                            turn.prose.iter().find(|placed| is(placed.index))
                        {
                            Some(placed.slot)
                        } else {
                            steps_shown.then(|| turn::slot_of(item))
                        };
                        if let Some(slot) = slot {
                            self.selection_item(&mut builder, item, slot, true);
                        }
                    }
                    Placement::Row(part, _) => {
                        for (index, slot) in self.turn_part_items(turn, part, steps_shown) {
                            if let Some(item) = items.get(index) {
                                self.selection_item(&mut builder, item, slot, true);
                            }
                        }
                        rows += 1;
                        select_notices(&mut builder, rows);
                    }
                });
            }
            if let Some(local) = self.local_prompt()
                && let Some(prepared) = &local.presentation.prepared
            {
                builder.indexed(
                    "queued-prompt",
                    &[2],
                    prepared.full.plain(),
                    prepared.full.plain_prefixes(),
                );
            }
        }
        builder
    }

    fn selection_failure_preview<'a>(
        &'a self,
        incident: &failure::Incident,
    ) -> Option<(u64, &'a str)> {
        self.failure_ui
            .expanded
            .contains(&incident.key)
            .then_some(())?;
        let (preview, _) = self.failure_preview(&incident.key)?;
        Some((failure::diagnostic_preview_identity(&incident.key), preview))
    }

    fn selection_failure(&self, builder: &mut selection::Source, incident: &failure::Incident) {
        if let Some((identity, preview)) = self.selection_failure_preview(incident) {
            builder.logical(identity, Arc::from(preview));
        }
    }

    fn selection_item(
        &self,
        builder: &mut selection::Source,
        item: &chat::Item,
        slot: turn::Slot,
        detail: bool,
    ) {
        if item.role == chat::Role::User && !matches!(item.content, ItemContent::Delivery { .. }) {
            if matches!(item.content, ItemContent::Text { .. }) {
                if let Some(prompt) = self.prepared_prompt(item) {
                    let text = prompt.shown(self.row_expanded(item));
                    builder.indexed(&item.id, &[2], text.plain(), text.plain_prefixes());
                }
            } else if matches!(item.content, ItemContent::Image { .. }) {
                if let Some(text) = self
                    .prepared_literal(item)
                    .and_then(literal_content::Content::image_prompt)
                {
                    builder.indexed(&item.id, &[2], text.plain(), text.plain_prefixes());
                }
            } else {
                let (text, _, _) = self.prompt_text(item);
                builder.plain(&item.id, &[2], text.into());
            }
            return;
        }
        let Some(cached) = self.presentation_cache().get(self.cache_key(item)) else {
            return;
        };
        if cached.placeholder {
            return;
        }
        if let Some(literal) = self.prepared_literal(item) {
            // Monitor previews are visible; other notices disclose their body.
            if matches!(
                item.content,
                ItemContent::Delivery {
                    kind: chat::DeliveryKind::Notice,
                    ..
                }
            ) && !self.row_expanded(item)
                && !matches!(&item.content, ItemContent::Delivery { summary, .. } if summary.starts_with("Monitor event: "))
            {
                return;
            }
            literal.catalog(builder, item, self.row_expanded(item));
            return;
        }
        if literal_content::Prepared::required(&item.content) {
            return;
        }
        if slot == turn::Slot::Thinking && !self.row_expanded(item) {
            return;
        }
        if matches!(item.content, ItemContent::Delivery { .. }) && !self.row_expanded(item) {
            return;
        }
        if matches!(
            item.content,
            ItemContent::Text { .. } | ItemContent::Delivery { .. }
        ) {
            if let ItemContent::Delivery {
                kind: chat::DeliveryKind::Notice,
                body,
                ..
            } = &item.content
            {
                let _ = body; // Literal Notice is indexed only from its exact accepted DTO above.
            } else {
                builder.markdown(&item.id, &[0], cached.markdown.snapshot_items());
            }
        }
        // What a coordinating step said and collected is drawn only in its
        // open detail: a card's, under each step's row that is open, its
        // call only where that is unfolded too.
        let card = cached
            .coordination
            .as_deref()
            .filter(|coordinated| coordinated.is_card());
        let open = card.map(|coordinated| self.card_disclosure(item, coordinated));
        if let Some(coordinated) = &cached.coordination
            && detail
        {
            let mut index = 0;
            for (place, step) in coordinated.steps().iter().enumerate() {
                let shown = match &open {
                    Some(open) => open[place],
                    None => self.row_expanded(item),
                };
                for content in step.contents() {
                    if shown {
                        builder.markdown(&item.id, &[1, index as u32], content.snapshot_items());
                    }
                    index += 1;
                }
            }
            // What its agent reported, drawn there from the report's own
            // document once that is parsed.
            if self.row_expanded(item)
                && let Some((report, reported)) = self.folded_report(item)
                && reported.document.is_some()
                && !reported.placeholder
            {
                builder.markdown(&report.id, &[0], reported.markdown.snapshot_items());
            }
        }
        let raw = match &open {
            Some(open) => open.last().copied().unwrap_or(false),
            None => self.row_expanded(item),
        };
        if detail && raw {
            if let Some(input) = &cached.tool_input {
                builder.indexed(
                    &item.id,
                    &[4],
                    input.text.clone(),
                    input.reader_source.prefixes(),
                );
            }
            if let Some(output) = &cached.tool_output
                && !output.text.is_empty()
            {
                builder.indexed(
                    &item.id,
                    &[5],
                    output.text.clone(),
                    output.reader_source.prefixes(),
                );
            }
            for (index, patch) in cached.patches.iter().enumerate() {
                if !patch.text.is_empty() {
                    builder.indexed(
                        &item.id,
                        &[6, index as u32],
                        patch.text.clone(),
                        patch.reader_source.prefixes(),
                    );
                }
            }
        }
    }

    fn child_item_revision(
        &self,
        agent: &chat::Subagent,
        index: usize,
        item: &chat::Item,
        cached: &CachedItem,
        dark: bool,
    ) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut revision = crate::fingerprint::hasher();
        (
            self.row_owners.identity(item),
            cached.revision,
            cached.stamp.as_ref().map(|(_, label, full)| (label, full)),
            self.row_expanded(item),
            self.child_find_revision(),
            dark,
            cached.shows_figures().then(|| self.figures.version()),
        )
            .hash(&mut revision);
        if let Some(coordinated) = &cached.coordination {
            for page in coordinated.shown_pages() {
                self.page_previews.revisions(page.id).hash(&mut revision);
            }
        }
        // A change's cards are drawn again as their patches are read and
        // styled in the background.
        if !cached.edits.is_empty() {
            (self.syntax_theme, cached.edit_previews(self.syntax_theme)).hash(&mut revision);
        }
        // A picture is drawn again as its pixels are read, or given up on.
        if matches!(item.content, ItemContent::Image { .. }) {
            (
                cached.image.as_ref().map(iced::widget::image::Handle::id),
                cached.image_source.is_some(),
                cached.image_wait.is_some(),
                cached.image_unavailable,
                cached.image_unreadable,
                self.preview_requested(item),
            )
                .hash(&mut revision);
        }
        if item.content.is_step() {
            disclosure::item_duration_fingerprint(item).hash(&mut revision);
            agent
                .items
                .last()
                .is_some_and(|last| last.id == item.id)
                .hash(&mut revision);
        }
        if matches!(item.content, ItemContent::Text { thinking: true, .. }) {
            let finished = reasoning_finished(&agent.items, agent.is_running(), index);
            (
                finished,
                reasoning_elapsed(&agent.items, index, finished, None),
            )
                .hash(&mut revision);
        }
        self.row_copy_feedback(item)
            .map(|feedback| (&feedback.key, feedback.refusal.as_deref()))
            .hash(&mut revision);
        if let Some(coordinated) = cached.coordination.as_deref() {
            let mut unfolded: Vec<_> = self.row_unfolded_parts(item).collect();
            unfolded.sort_unstable();
            unfolded.hash(&mut revision);
            self.card_disclosure(item, coordinated).hash(&mut revision);
        }
        revision.finish()
    }

    fn child_find_revision(&self) -> Option<(u64, u64)> {
        self.find.as_ref().map(|_| {
            (
                self.find_navigation.search_epoch(),
                find_navigation::render_revision(self.target),
            )
        })
    }

    #[cfg(test)]
    fn view<'a>(
        &'a self,
        recovery: Option<auth_recovery::Recovery>,
        transition: impl Into<ViewTransition<'a>>,
        enter_sends: bool,
        shortcuts: &crate::settings::KeyboardShortcuts,
        content_width: f32,
        transcript_clearance: f32,
        place: Place,
        accepting_drops: bool,
        accounts: Option<ChatAccounts<'a>>,
        offers: Vec<Offer<'a>>,
        fresh_available: bool,
    ) -> Element<'a, Message> {
        self.view_with_resets(
            recovery,
            transition,
            enter_sends,
            crate::settings::default_context_usage_display(),
            crate::settings::ComposerStatusBar::default(),
            shortcuts,
            content_width,
            f32::INFINITY,
            transcript_clearance,
            place,
            accepting_drops,
            accounts,
            offers,
            None,
            fresh_available,
            None,
            false,
            false,
            self.send_refusal(fresh_available).map(|(_, note)| note),
            true,
            None,
            None,
            Vec::new(),
            1.0,
        )
    }

    fn view_with_resets<'a>(
        &'a self,
        recovery: Option<auth_recovery::Recovery>,
        transition: impl Into<ViewTransition<'a>>,
        enter_sends: bool,
        context_display: crate::settings::AccountUsageDisplay,
        status_bar: crate::settings::ComposerStatusBar,
        shortcuts: &crate::settings::KeyboardShortcuts,
        content_width: f32,
        pane_height: f32,
        transcript_clearance: f32,
        place: Place,
        accepting_drops: bool,
        accounts: Option<ChatAccounts<'a>>,
        offers: Vec<Offer<'a>>,
        reset_controls: Option<crate::app::account_ui::resets::Controls>,
        fresh_available: bool,
        provider_note: Option<String>,
        waiting_for_account_home: bool,
        waiting_for_workspace: bool,
        send_refusal: Option<String>,
        provider_available: bool,
        pane_title: Option<&str>,
        prompt_answering: Option<crate::prompt_answering_ui::SessionReview>,
        // Requests this conversation's agent made of the person outside its
        // provider's prompts, such as for scheduled work, drawn by the
        // application beside the provider's own.
        app_requests: Vec<Element<'a, Message>>,
        surface_scale: f32,
    ) -> Element<'a, Message> {
        let transition = transition.into();
        let transitioning = !matches!(transition, ViewTransition::Idle);
        if self.awaiting_admission() {
            return self.pending_admission_view(
                transcript_clearance,
                super::pending_admission::PendingPane::Waiting {
                    held: None,
                    retry: false,
                },
            );
        }
        let target = self.target;
        // Nothing is sent past a first message still waiting to go.
        let available = self.composer_available(transitioning);
        // A new chat can't be made while the shared workspace is held.
        let can_copy_draft = available && provider_available && !waiting_for_workspace;
        let snapshot = &self.snapshot;
        // One theme lookup and one settings value per frame, rather than one
        // per rendered message.
        // Answers are read at a size above the shell's own captions and
        // controls, and code inside them at the body size rather than the
        // three quarters of it iced defaults to, which put a code span at
        // ten pixels.
        let dark = cosmic::theme::is_dark();
        let active_theme = cosmic::theme::active();
        let markdown_settings = design::markdown_settings(&active_theme, design::TEXT_TRANSCRIPT);
        let selected = self
            .selected_subagent
            .as_ref()
            .and_then(|id| snapshot.subagents.iter().find(|agent| &agent.id == id));
        // Overscan can still build a pane after its transcript was hidden.
        let show_transcript = self.is_visible();
        let transcript_part = crate::performance::ui_trace::part(
            crate::performance::ui_trace::Phase::View,
            "transcript",
        );
        let unloaded = if selected.is_none() {
            self.unloaded_history()
        } else {
            Unloaded::default()
        };
        let mut transcript = VirtualRows::new();
        let mut main_transcript = None;
        let child_has_activity = selected
            .is_some_and(|agent| self.closing_activity(transitioning, Some(agent)).is_some());
        if let Some(agent) = selected.filter(|_| show_transcript) {
            // Antigravity streams a subagent's steps that need approval, and
            // may leave out its reads, its messages and its report, so a short
            // transcript is not a broken one.
            if self.session.launch.provider == Provider::Antigravity {
                transcript.push(
                    design::caption(ANTIGRAVITY_CHILD_STEPS)
                        .class(cosmic::theme::Text::Custom(design::muted_text))
                        .into(),
                );
            }
            if let Some(placeholder) = child_placeholder(agent, child_has_activity) {
                transcript.push(transcript_body(placeholder, target));
            }
            let mut gallery_rest = 0;
            for (index, item) in agent.items.iter().enumerate() {
                // Drawn already, as a tile of the gallery before it.
                if gallery_rest > 0 {
                    gallery_rest -= 1;
                    continue;
                }
                if let Some((incident, first)) = self.failure_ui.child_item(&agent.id, &item.id) {
                    if first {
                        let anchor = self.find_anchor(&item.id);
                        self.push_notice_row(
                            &mut transcript,
                            incident,
                            reset_controls.as_ref(),
                            anchor,
                        );
                    }
                    continue;
                }
                let Some(cached) = self.child_cache.get(self.cache_key(item)) else {
                    continue;
                };
                // As in the lead's transcript, a thought with nothing to
                // read is working time, not a row.
                if reasoning::contentless(&item.content) {
                    continue;
                }
                let run = images::tiles::run_length(
                    agent.items[index..]
                        .iter()
                        .map(|next| self.tiled_from(next, item.role)),
                );
                if run > 1 {
                    use std::hash::{Hash, Hasher};
                    let pictures: Vec<&chat::Item> = agent.items[index..index + run]
                        .iter()
                        .map(|item| &**item)
                        .collect();
                    let from_reader = item.role == chat::Role::User;
                    let mut key = std::hash::DefaultHasher::new();
                    ("selected-child-gallery", &item.id).hash(&mut key);
                    let mut revision = std::hash::DefaultHasher::new();
                    let mut aliases = Vec::with_capacity(2 * run);
                    for (offset, picture) in pictures.iter().enumerate() {
                        picture.id.hash(&mut revision);
                        if let Some(cached) = self.child_cache.get(self.cache_key(picture)) {
                            self.child_item_revision(agent, index + offset, picture, cached, dark)
                                .hash(&mut revision);
                        }
                        aliases.push(scroll::item_id(&picture.id));
                        aliases.push(self.find_anchor(&picture.id));
                    }
                    transcript.lazy(
                        key.finish(),
                        revision.finish(),
                        gallery_height(&pictures, content_width, from_reader),
                        aliases,
                        // The reader's pictures open an exchange, as their
                        // message would; the subagent's are blocks of its work.
                        Some(if from_reader {
                            Rhythm::Opening
                        } else {
                            Rhythm::Block
                        }),
                        0.0,
                        move || {
                            scroll::item(
                                &item.id,
                                widget::container(self.gallery_view(&pictures, from_reader))
                                    .id(self.find_anchor(&item.id))
                                    .width(Length::Fill),
                            )
                        },
                    );
                    gallery_rest = run - 1;
                    continue;
                }
                // Drawn by delivery_view, as in the main transcript.
                let delivery = item.role == chat::Role::User
                    && matches!(item.content, ItemContent::Delivery { .. });
                let footer = if delivery {
                    if self.delivery_carries_actions(item) {
                        MESSAGE_ACTION_FOOTER
                    } else {
                        0.0
                    }
                } else if (item.role == chat::Role::User && !item.content.is_step())
                    || matches!(item.content, ItemContent::Text { .. })
                {
                    MESSAGE_ACTION_FOOTER
                } else {
                    0.0
                };
                use std::hash::{Hash, Hasher};
                let mut key = crate::fingerprint::hasher();
                ("selected-child-item", &item.id).hash(&mut key);
                if self.colliding_row_ids.contains(&item.id) {
                    index.hash(&mut key);
                }
                let revision = self.child_item_revision(agent, index, item, cached, dark);
                // The subagent's own messages to it open its exchanges; the
                // rest of its work keeps the main transcript's rhythm.
                let rhythm = if delivery {
                    if step::is_compaction_notice(&item.content) {
                        Rhythm::Block
                    } else {
                        Rhythm::Line
                    }
                } else if item.role == chat::Role::User && !item.content.is_step() {
                    Rhythm::Opening
                } else if turn::is_carded_edit(item) {
                    Rhythm::Block
                } else {
                    let card = cached
                        .coordination
                        .as_deref()
                        .is_some_and(|coordinated| coordinated.is_card());
                    Rhythm::of(item, turn::slot_of(item), card)
                };
                let estimate = row_estimate(item, rhythm, footer, content_width);
                let row_index = transcript.lazy(
                    key.finish(),
                    revision,
                    estimate,
                    vec![scroll::item_id(&item.id), self.find_anchor(&item.id)],
                    Some(rhythm),
                    footer,
                    move || {
                        scroll::item(
                            &item.id,
                            widget::container(
                                if item.role == chat::Role::User && !item.content.is_step() {
                                    if matches!(item.content, ItemContent::Delivery { .. }) {
                                        self.delivery_view(item, cached, markdown_settings)
                                    } else {
                                        self.prompt_view(item)
                                    }
                                } else if let Some(coordinated) = cached
                                    .coordination
                                    .as_deref()
                                    .filter(|coordinated| coordinated.is_card())
                                {
                                    // Other child rows build their content for each
                                    // view. Keep this card's head and geometry
                                    // when only another page's preview arrives.
                                    let page_heads = coordinated
                                        .steps()
                                        .iter()
                                        .map(|step| {
                                            step.shown_page().map(|shown| {
                                                retained::kept(revision, move || {
                                                    self.artifact_view(item, shown, step.place)
                                                })
                                            })
                                        })
                                        .collect();
                                    self.coordination_card_with_page_head(
                                        item,
                                        cached,
                                        coordinated,
                                        markdown_settings,
                                        page_heads,
                                    )
                                } else {
                                    match &item.content {
                                        ItemContent::Text { .. } => self.kept_child_prose(
                                            index,
                                            item,
                                            cached,
                                            revision,
                                            markdown_settings,
                                        ),
                                        ItemContent::Image { .. } => {
                                            self.image_preview(item, cached)
                                        }
                                        _ if turn::is_carded_edit(item) => {
                                            self.changes_cards_view(item, cached)
                                        }
                                        _ => self.step_view(item, cached, markdown_settings),
                                    }
                                },
                            )
                            .id(self.find_anchor(&item.id))
                            .width(Length::Fill),
                        )
                    },
                );
                let _ = row_index; // Virtual placeholder bounds supply item anchors.
            }
            // How the subagent itself ended, when no item of its own carries
            // it: after the work it did, where it happened.
            for incident in self
                .failure_ui
                .incidents
                .iter()
                .filter(|incident| self.incident_has_child_detail(incident, &agent.id))
            {
                let has_item = agent.items.iter().any(|item| {
                    self.failure_ui
                        .child_item(&agent.id, &item.id)
                        .is_some_and(|(found, _)| found.key == incident.key)
                });
                if !has_item {
                    self.push_notice(&mut transcript, incident, reset_controls.as_ref());
                }
            }
            // While it works, the closing line says what it is doing; once it
            // has ended, its transcript closes with how, as the lead's closes
            // with its finished stamp, rather than leaving that to its tab.
            if !child_has_activity && !agent.is_live() {
                let icon = match agent.status {
                    chat::ToolStatus::Failed => Icon::Error,
                    chat::ToolStatus::Stopped | chat::ToolStatus::Ended => Icon::Ended,
                    _ => Icon::Check,
                };
                transcript.push_line(turn_state_row(
                    TurnStateGlyph::Icon(icon),
                    self.child_outcome(agent),
                    None,
                    None,
                ));
            }
            if let Some((glyph, label)) = self.closing_activity(transitioning, Some(agent))
                && let Some(row) = self.closing_row(glyph, label, None, Some(agent))
            {
                transcript.push_line(row);
            }
        } else if show_transcript {
            main_transcript = Some(self.main_transcript_descriptors(
                content_width,
                markdown_settings,
                dark,
                unloaded,
                transitioning,
                reset_controls.as_ref(),
            ));
        }
        // A chat's heading is the conversation's own name or nothing at all.
        //
        // It used to be followed by the newest system item's first line,
        // pinned on every frame. That row was status narration of the kind
        // this surface has been shedding: it cost the transcript a row
        // whatever the provider had put in it, a reader could not act on it,
        // and a genuine failure reaches them through the error surface
        // further down. Notices are prose in the transcript now, beside the
        // rest of what the session said.
        //
        // The pane's header names the pane, and a provider's name for its
        // conversation becomes that name, so repeating it here stacked the
        // same words twice. The heading stays only where it says something
        // the header doesn't: a pane the user renamed, or the primary chat of
        // a channel the user named.
        let mut content: Vec<Element<'_, Message>> = snapshot
            .title
            .iter()
            .filter(|title| !pane_title.is_some_and(|shown| names_same_pane(title, shown)))
            .map(|title| -> Element<'_, Message> { design::heading(title.as_str()).into() })
            .collect();
        if self.changes.open {
            content.push(self.changes_view(content_width));
        }
        // A plan is consulted rather than read, so it is pinned above the
        // transcript that scrolls under it. Inside the transcript it went out
        // of reach with the first thing the agent did after publishing it,
        // which is precisely when a reader starts asking what is left.
        // A failure is part of the conversation's record, so it is the last
        // entry in the transcript rather than a line pinned above the
        // composer: it scrolls away with what it was about instead of
        // staying on screen until the next command happens to clear it.
        content.extend(self.plan_view());
        if let Some(error) = self.preparation.error() {
            content.push(
                widget::row::with_children(vec![
                    design::caption(error.to_owned()).width(Length::Fill).into(),
                    crate::ui_controls::button::secondary("Retry loading")
                        .on_press(action(Action::RetryMarkdown(target)))
                        .into(),
                ])
                .spacing(step::GAP_S)
                .width(Length::Fill)
                .into(),
            );
        }
        if let Some(query) = &self.find {
            content.push(
                widget::row::with_children(vec![
                    // Enter and Escape are answered by the field that holds
                    // the keyboard, however it got there: a click, Ctrl+F or
                    // the Previous and Next buttons handing it back.
                    crate::interaction::focused_key(
                        crate::ui_controls::field::search("Find in conversation", query)
                            .id(card_control_id(target.card, "chat-find"))
                            .on_input(move |query| action(Action::Find(target, query)))
                            .width(Length::Fill),
                        move |event| {
                            let keyboard::Event::KeyPressed {
                                key: keyboard::Key::Named(key),
                                modifiers,
                                ..
                            } = event
                            else {
                                return None;
                            };
                            match key {
                                keyboard::key::Named::Escape => {
                                    Some(action(Action::CloseFind(target)))
                                }
                                keyboard::key::Named::Enter
                                    if !modifiers.control()
                                        && !modifiers.alt()
                                        && !modifiers.logo() =>
                                {
                                    Some(action(Action::FindNext(target, !modifiers.shift())))
                                }
                                _ => None,
                            }
                        },
                    ),
                    design::caption(if let Some(error) = self.find_error() {
                        error.to_owned()
                    } else if self.find_searching() {
                        "Searching…".to_owned()
                    } else if self.find_matches.is_empty() {
                        "0 matches".to_owned()
                    } else {
                        format!(
                            "{} of {} {}",
                            self.find_index + 1,
                            self.find_matches.len(),
                            if selected.is_some() { "items" } else { "turns" }
                        )
                    })
                    .into(),
                    small_icon(
                        Icon::ChevronUp,
                        crate::interaction::find_tips::previous(),
                        Action::FindNext(target, false),
                    ),
                    small_icon(
                        Icon::ChevronDown,
                        crate::interaction::find_tips::next(),
                        Action::FindNext(target, true),
                    ),
                    small_icon(
                        Icon::Close,
                        crate::interaction::find_tips::close(),
                        Action::CloseFind(target),
                    ),
                ])
                .align_y(Alignment::Center)
                .spacing(step::GAP_S)
                .into(),
            );
            if self.find_error().is_some() {
                content.push(
                    crate::ui_controls::button::secondary("Retry search")
                        .on_press(action(Action::FindRetry(target)))
                        .into(),
                );
            }
        }
        // The scroll viewport spans the pane, so its scrollbar follows the
        // pane edge, while the rows keep the reading column the composer
        // shares and its leading inset. The trailing side keeps extra
        // clearance for the pane toggle, which also protects a row scrolled
        // beneath that fixed control. The viewport runs right up to whatever
        // is pinned above and below it, the composer included, so a line
        // scrolling past either edge meets that surface rather than a strip
        // of pane laid over it. The gap the pane keeps between its blocks
        // moves inside the viewport instead: it is the room the first and
        // last rows rest at, and scrolled content passes through it.
        let above = content;
        let has_above = !above.is_empty();
        let mut content: Vec<Element<'_, Message>> = Vec::new();
        #[cfg(test)]
        TRANSCRIPT_ROWS.with(|rows| {
            let count = main_transcript
                .as_ref()
                .map_or(transcript.children.len(), |built| built.descriptors.len());
            rows.set(rows.get() + count);
        });
        let transcript_layer = if show_transcript {
            let padding = iced::Padding::new(step::GAP_M)
                .top(step::GAP_M + if has_above { space::S } else { 0.0 })
                .bottom(step::GAP_M + step::GAP_S)
                .right(step::GAP_M.max(transcript_clearance));
            let catalog = self.ready_selection_catalog();
            let bookmark = self.selection_bookmark();
            let follow_end = selected.is_some() || (!snapshot.has_later && self.paging().is_none());
            let aliases = self.scroll_aliases(selected);
            let restoration_pending =
                if let Some(edge) = self.scroll_memory.edge(self.selected_subagent.as_deref()) {
                    self.presentation_evicted
                        || (edge == scroll::Edge::Latest
                            && self.selected_subagent.is_none()
                            && (snapshot.has_later
                                || snapshot.history_loading
                                || self.paging() == Some(Page::Latest)
                                || self.deferred_page == Some(HistoryNavigation::Latest)))
                        || {
                            let items = selected
                                .map_or(snapshot.items.as_slice(), |agent| agent.items.as_slice());
                            match edge {
                                scroll::Edge::Start => items.first(),
                                scroll::Edge::End | scroll::Edge::Latest => items.last(),
                            }
                            .is_some_and(|item| {
                                self.presentation_cache()
                                    .get(self.cache_key(item))
                                    .is_none_or(|cached| cached.placeholder)
                            })
                        }
                } else {
                    self.scroll_memory.restoration_pending(
                        self.selected_subagent.as_deref(),
                        self.presentation_evicted,
                        |id| {
                            self.active_item(id).is_some()
                                && self
                                    .presentation_cache()
                                    .get(id)
                                    .is_none_or(|cached| cached.placeholder)
                        },
                    )
                };
            let request_context = Some(selection::RequestContext {
                document: self.find_navigation.document_epoch(),
                building: self.selection_document.borrow().building.is_some(),
            });
            match main_transcript {
                Some(built) => {
                    let preparing_owned: HashSet<Cow<'static, str>> =
                        if self.scroll_memory.preserve_arrived(None) {
                            snapshot
                                .items
                                .iter()
                                .filter(|item| {
                                    self.presentation_cache()
                                        .get(self.cache_key(item))
                                        .is_none_or(|cached| cached.placeholder)
                                })
                                .map(|item| Cow::Owned(item.id.clone()))
                                .collect()
                        } else {
                            Default::default()
                        };
                    let preparing_hash = if preparing_owned.is_empty() {
                        0
                    } else {
                        use std::hash::{Hash, Hasher};
                        let mut ids: Vec<&str> = preparing_owned.iter().map(Cow::as_ref).collect();
                        ids.sort_unstable();
                        let mut hasher = crate::fingerprint::hasher();
                        ids.hash(&mut hasher);
                        hasher.finish()
                    };
                    let history_pages = scroll::Pages {
                        earlier: snapshot.has_earlier,
                        later: snapshot.has_later,
                    };
                    // A presented row may span several of the store's parts.
                    // Prefetch around the row containing its pivot.
                    let history_pivot = (!snapshot.items.is_empty()).then(|| scroll::Pivot {
                        index: self.prose_layout.middle.unwrap_or(snapshot.items.len() / 2),
                        items: snapshot.items.len(),
                    });
                    let history_landing = self.landing_item().map(str::to_owned);
                    let history_earlier_failure =
                        self.earlier_page_failed.then_some(snapshot.history);
                    let history_window_layout = Some(self.history_layout());
                    let history_awaiting_navigation = self.awaits_history_viewport();
                    let find_intent_epoch = self.find_navigation.intent_epoch();
                    let scroll_memory_revision = self.scroll_memory.revision();
                    let theme_hash = transcript_theme_hash(
                        &active_theme,
                        dark,
                        self.syntax_theme,
                        surface_scale,
                    );
                    let key = TranscriptSubtreeKey::Main(Box::new(MainTranscriptKey {
                        target,
                        stamp: built.stamp,
                        descriptors: RcIdentity(std::rc::Rc::clone(&built.descriptors)),
                        theme_hash,
                        has_header_above: has_above,
                        transcript_clearance_bits: transcript_clearance.to_bits(),
                        follow_end,
                        aliases: RcIdentity(std::rc::Rc::clone(&aliases)),
                        restoration_pending,
                        preparing_hash,
                        find_intent_epoch,
                        history_pages,
                        history_pivot,
                        history_unloaded: (unloaded.before.to_bits(), unloaded.after.to_bits()),
                        history_landing: history_landing.clone(),
                        history_earlier_failure,
                        history_window_layout,
                        history_awaiting_navigation,
                        scroll_memory_revision,
                        selection_catalog: catalog.as_ref().map(|cat| ArcIdentity(Arc::clone(cat))),
                        selection_document: self.find_navigation.document_epoch(),
                        selection_building: self.selection_document.borrow().building.is_some(),
                        selection_bookmark: RcIdentity(std::rc::Rc::clone(&bookmark)),
                        transitioning,
                    }));
                    let descriptors = built.descriptors;
                    let descriptors_for_layout = std::rc::Rc::clone(&descriptors);
                    let builds = built.builds;
                    let stamp = built.stamp;
                    let shell = std::rc::Rc::new(MainTranscriptShell {
                        target,
                        padding,
                        follow_end,
                        aliases,
                        observed_scroll: self.observed_scroll.clone(),
                        scroll_memory: self.scroll_memory.clone(),
                        restoration_pending,
                        preparing: preparing_owned,
                        find_intent: Some(self.find_navigation.guard()),
                        history: scroll::History {
                            pages: history_pages,
                            pivot: history_pivot,
                            unloaded,
                            landing: history_landing.map(Cow::Owned),
                            earlier_failure: history_earlier_failure,
                            window_layout: history_window_layout,
                            awaiting_navigation: history_awaiting_navigation,
                        },
                        catalog,
                        request_context,
                        bookmark,
                    });
                    let shell_for_layout = std::rc::Rc::clone(&shell);
                    let reset_controls_for_layout = std::rc::Rc::new(reset_controls);
                    // Switching to a subagent and back puts the transcript's own
                    // tree back instead of rebuilding every row of it (#7496).
                    cagents_ui_kit::retained_subtree::view_with_layout(
                        key,
                        move || {
                            #[cfg(test)]
                            TRANSCRIPT_SUBTREE_RETAINED_BUILDS
                                .with(|count| count.set(count.get() + 1));
                            let column = self.observe_page_cards_passive_shared(
                                descriptors.clone(),
                                stamp,
                                Default::default(),
                            );
                            shell.wrap(column)
                        },
                        move || {
                            #[cfg(test)]
                            TRANSCRIPT_SUBTREE_LAYOUT_BUILDS
                                .with(|count| count.set(count.get() + 1));
                            let builds = builds.clone();
                            let reset_controls = reset_controls_for_layout.clone();
                            let column = self.observe_page_cards_retained_shared(
                                descriptors_for_layout.clone(),
                                stamp,
                                Default::default(),
                                move |index, revision| {
                                    self.build_transcript_row_built(
                                        &builds[index],
                                        revision,
                                        markdown_settings,
                                        transitioning,
                                        reset_controls.as_ref().as_ref(),
                                    )
                                },
                            );
                            shell_for_layout.wrap(column)
                        },
                    )
                }
                None => {
                    let column = self.observe_page_cards(transcript.children, Default::default());
                    let transcript = widget::container(
                        widget::container(column)
                            .padding(padding)
                            .width(Length::Fill)
                            .max_width(super::layout::READING_COLUMN),
                    )
                    .center_x(Length::Fill);
                    let preparing: HashSet<Cow<'_, str>> = if self
                        .scroll_memory
                        .preserve_arrived(self.selected_subagent.as_deref())
                    {
                        selected
                            .map_or(snapshot.items.as_slice(), |agent| agent.items.as_slice())
                            .iter()
                            .filter(|item| {
                                self.presentation_cache()
                                    .get(self.cache_key(item))
                                    .is_none_or(|cached| cached.placeholder)
                            })
                            .map(|item| Cow::Borrowed(item.id.as_str()))
                            .collect()
                    } else {
                        Default::default()
                    };
                    cagents_ui_kit::retained_subtree::live::<TranscriptSubtreeKey, Message>(
                        crate::ui_memory::gate(crate::context_tree::keep(
                            (target, self.selected_subagent.clone()),
                            selection::transcript_virtualized(
                                scroll::transcript_observed_with_aliases(
                                    transcript,
                                    target,
                                    self.selected_subagent.as_deref().map(Cow::Borrowed),
                                    Vec::new(),
                                    follow_end,
                                    aliases,
                                    self.observed_scroll.clone(),
                                    self.scroll_memory.clone(),
                                    restoration_pending,
                                    preparing,
                                    Some(self.find_navigation.guard()),
                                    scroll::History::default(),
                                ),
                                target,
                                self.selected_subagent.as_deref().map(Cow::Borrowed),
                                catalog,
                                request_context,
                                bookmark,
                            ),
                        )),
                    )
                }
            }
        } else {
            // Overscan cards can remain mounted after model dehydration.
            // Diff to a cheap child so no old retained paragraph survives.
            let make_hidden = || {
                crate::ui_memory::gate(
                    widget::Space::new()
                        .width(Length::Fill)
                        .height(Length::Fill),
                )
            };
            cagents_ui_kit::retained_subtree::view_with_layout(
                TranscriptSubtreeKey::Hidden,
                make_hidden,
                make_hidden,
            )
        };
        drop(transcript_part);
        let transcript_layer = crate::performance::ui_trace::region("transcript", transcript_layer);
        let transcript_layer = crate::interaction::layer(
            transcript_layer,
            self.history_retry_view(transitioning)
                .unwrap_or_else(|| widget::Space::new().into()),
        );
        // The jump to new activity floats over the transcript's foot rather
        // than taking a row of its own, so neither the transcript nor the
        // strip below it moves when it comes and goes. Its slot is always
        // there, empty while it is not, so the transcript's tree never moves.
        let transcript_layer = crate::interaction::layer(
            transcript_layer,
            self.latest_jump(selected.is_some())
                .unwrap_or_else(|| widget::Space::new().into()),
        );
        // Keep the transcript mounted in its original layer slot while the
        // image viewer covers it, preserving its native scroll and selection
        // state, and what arrives meanwhile, such as a message sent while
        // looking at an image. The viewer holds the slot's extent, so the
        // composer below doesn't move as it opens or closes.
        let transcript_layer = crate::interaction::exclusive_layer(
            transcript_layer,
            self.image_viewer
                .as_ref()
                .map(|gallery| gallery.pane_view(target, transcript_clearance)),
        );
        // A subagent's transcript says whose it is, above it, and leads back
        // to the conversation's. The header has a slot of its own in the
        // transcript's, empty while the conversation's transcript is shown,
        // so going to a subagent and back never moves the transcripts' trees
        // and nothing kept in them is built again.
        let header: Element<'_, Message> = match self.subagent_header(content_width, available) {
            Some(header) => {
                let first = !has_above;
                widget::container(
                    widget::container(header)
                        .padding(
                            iced::Padding::from([0.0, step::GAP_M])
                                .top(if first { step::GAP_M } else { space::S })
                                .right(if first {
                                    step::GAP_M.max(transcript_clearance)
                                } else {
                                    step::GAP_M
                                }),
                        )
                        .width(Length::Fill)
                        .max_width(super::layout::READING_COLUMN),
                )
                .center_x(Length::Fill)
                .into()
            }
            None => widget::Space::new().into(),
        };
        // Keep the retained transcript subtree pinned at fixed sibling slot 1
        // so opening or closing optional chrome above it (Find, Changes, Plan,
        // Title, or Markdown errors) never shifts its tree index and wipes its
        // scroll, selection, or measured row heights.
        let transcript_slot: Element<'_, Message> = widget::column![header, transcript_layer]
            .height(Length::Fill)
            .into();
        // A draft starting for its first message says so on the message
        // itself.
        // An explicit resume says so on its own stopped control, whereas a
        // silently parked conversation wakes with a subtle inline status.
        if transitioning
            && self.queued.is_none()
            && (!matches!(transition, ViewTransition::Resuming) || self.silently_parked())
        {
            content.push(transition_status(transition, target.card));
        }
        if let Some(refusal) = self.close_refusal_view() {
            content.push(refusal);
        }
        if self.closed_elsewhere {
            content.push(self.closed_draft_controls(transitioning));
        } else if waiting_for_workspace && (self.view_refused.is_some() || self.capacity_refused())
        {
            content.push(design::caption(WAITING_FOR_WORKSPACE).into());
        } else if self.view_refused.is_some() {
            let enabled = !transitioning
                && self.commands.is_idle()
                && !self.choosing_attachments()
                && (!self.composer.text().trim().is_empty() || !self.attachments.is_empty());
            content.push(
                crate::ui_controls::button::primary("Retry")
                    .on_press_maybe(enabled.then(|| action(Action::RetryRefusedView(target))))
                    .into(),
            );
        } else if self.capacity_refused() {
            let enabled = !transitioning
                && self.commands.is_idle()
                && !self.choosing_attachments()
                && (!self.is_draft()
                    || !self.composer.text().trim().is_empty()
                    || !self.attachments.is_empty());
            // The refusal's notice above says what to do; Retry follows it.
            content.push(
                crate::ui_controls::button::primary("Retry")
                    .on_press_maybe(enabled.then(|| {
                        action(if self.is_draft() {
                            self.submit_action(PromptMode::Send, false)
                        } else {
                            Action::Reconnect(target)
                        })
                    }))
                    .into(),
            );
        } else if !waiting_for_account_home
            && (self.start_blocked.is_some()
                || ((self.disconnected || (self.provider_stopped() && !self.silently_parked()))
                    && self.auth_error().is_none()))
        {
            content.push(self.stopped_controls(
                transitioning,
                matches!(transition, ViewTransition::Resuming),
                fresh_available,
                waiting_for_workspace,
            ));
        }
        if let Some((url, instructions)) = &snapshot.open_url {
            content.push(
                widget::column::with_children(vec![
                    body(instructions.as_str()),
                    widget::button::custom(design::body("Open authorization page"))
                        .class(crate::ui_controls::control_style(false, None))
                        .on_press(action(Action::OpenUrl(url.clone())))
                        .into(),
                ])
                .spacing(step::GAP_XS)
                .into(),
            );
        }
        if !self.closed_elsewhere && !waiting_for_account_home && self.auth_error().is_some() {
            content.push(auth_recovery::view(
                self,
                recovery,
                !transitioning,
                waiting_for_workspace,
            ));
        }
        // A question stays on this surface until the reader resolves it: no
        // answer is synthesized from a default, a timeout, or a closing pane.
        //
        // It is pinned here, between the conversation and the composer, which
        // is where the reader is already looking and where their hands
        // already are. It is deliberately not a modal over the pane: a
        // provider may ask an optional question and carry on working while it
        // waits, and nothing in the model tells that apart from a blocking
        // one, so taking the composer away from a reader who could still be
        // typing would cost more than the question being missable.
        if !snapshot.requests.is_empty() {
            let (plan_request_ceiling, plan_ceiling) = plan_ceilings(pane_height);
            content.push(
                widget::container(crate::interaction::overflow_fade_y(
                    widget::scrollable(
                        widget::column::with_children(
                            snapshot
                                .requests
                                .iter()
                                .map(|request| {
                                    // Requests belong to the parent even while
                                    // its child transcript is being inspected.
                                    let document = Some(
                                        self.session.launch.recipe.working_directory.join(".chat"),
                                    );
                                    request_view(
                                        self.target,
                                        request,
                                        &self.answers,
                                        self.plans.get(&request.id).map(|plan| PlanView {
                                            items: &plan.items,
                                            fences: &plan.fences,
                                            feedback: &plan.feedback,
                                            ceiling: plan_ceiling,
                                            enter_sends,
                                        }),
                                        available,
                                        RequestSurface::Transcript,
                                        prompt_answering
                                            .as_ref()
                                            .map(|review| review.note(&request.id)),
                                    )
                                    .map(move |message| {
                                        capture_document_link(message, target, &document)
                                    })
                                })
                                .collect::<Vec<_>>(),
                        )
                        .spacing(step::GAP_M)
                        .padding(design::with_vertical_rail(iced::Padding::ZERO)),
                    )
                    .direction(iced::widget::scrollable::Direction::Vertical(
                        design::scrollbar(),
                    ))
                    .height(Length::Shrink),
                    design::base,
                ))
                .max_height(
                    if snapshot
                        .requests
                        .iter()
                        .any(|request| request.kind == chat::RequestKind::Plan)
                    {
                        plan_request_ceiling
                    } else {
                        REQUEST_CEILING
                    },
                )
                .into(),
            );
        }
        // The agent's requests of the application wait in the same place as
        // its provider's: between the conversation and the composer, and
        // past the same height they scroll.
        if !app_requests.is_empty() {
            content.push(
                widget::container(crate::interaction::overflow_fade_y(
                    widget::scrollable(
                        widget::column::with_children(app_requests)
                            .spacing(step::GAP_M)
                            .padding(design::with_vertical_rail(iced::Padding::ZERO)),
                    )
                    .direction(iced::widget::scrollable::Direction::Vertical(
                        design::scrollbar(),
                    ))
                    .height(Length::Shrink),
                    design::base,
                ))
                .max_height(REQUEST_CEILING)
                .into(),
            );
        }
        // The draft is copied out only where its text is shown or searched:
        // `text()` allocates the whole draft, and this runs on every frame.
        if let Some(provided) = &snapshot.composer
            && !provided.trim().is_empty()
            && !self.composer.text().contains(provided.as_str())
        {
            content.push(
                widget::button::custom(design::body("Append provider's suggested draft"))
                    .class(crate::ui_controls::control_style(false, None))
                    .on_press_maybe(
                        (!transitioning).then_some(action(Action::AppendProviderDraft(target))),
                    )
                    .into(),
            );
        }
        // What Tab chooses while the completion list is open, and whether
        // Enter does too. A list whose rows cannot be chosen, while the chat
        // is changing hands, leaves the keys to the editor.
        let mut open = None;
        let mut suggestions = None;
        let mut file_failure = None;
        let completion_panel: Option<Element<'_, Message>> = if let Some((token, rows)) =
            self.completion()
        {
            let source = (!transitioning).then(|| {
                Arc::new(completion::Source {
                    revision: self.revision,
                    token,
                })
            });
            let highlighted = self.completion.highlighted.min(rows.len() - 1);
            let row = &rows[highlighted];
            let choice = |source: &Arc<completion::Source>, row: &completion::Candidate<'_>| {
                completion::Choice {
                    source: Arc::clone(source),
                    insertion: row.insertion.to_string(),
                }
            };
            open = source.as_ref().map(|source| OpenList {
                choice: choice(source, row),
                enter_chooses: self.completion.enter_chooses(
                    &source.token,
                    row,
                    &self.snapshot.skills,
                ),
            });
            let (_, viewport, _) = completion_extent(rows.len());
            // While its keys move the highlight, the composer keeps focus and
            // names the highlighted row to a screen reader.
            let ids = completion_row_ids(target.card, &rows);
            suggestions = source.is_some().then(|| ids[highlighted].clone());
            let rows = rows
                .into_iter()
                .zip(ids)
                .enumerate()
                .map(|(index, (row, id))| {
                    let message = source
                        .as_ref()
                        .map(|source| action(Action::Complete(target, choice(source, &row), None)));
                    completion_row(row, id, index == highlighted, message)
                })
                .collect::<Vec<_>>();
            Some(crate::interaction::overflow_fade_y(
                crate::interaction::track_scroll_y(
                    widget::scrollable(crate::ui_controls::listbox::listbox(
                        widget::column::with_children(rows).padding(design::with_vertical_rail(
                            iced::Padding::new(COMPLETION_INSET),
                        )),
                        completion_listbox_id(target.card),
                        "Suggestions",
                    ))
                    .id(card_control_id(target.card, COMPLETION_LIST))
                    .direction(iced::widget::scrollable::Direction::Vertical(
                        design::scrollbar(),
                    ))
                    .height(Length::Fixed(viewport)),
                    self.completion.offset_cell(),
                ),
                design::raised,
            ))
        } else {
            file_failure = self
                .file_suggestion_failure()
                .filter(|_| self.file_completion_word().is_some());
            file_failure.clone().map(|reason| {
                widget::container(
                    design::caption(reason).class(cosmic::theme::Text::Custom(design::muted_text)),
                )
                .padding([space::S, step::GAP_M])
                .into()
            })
        };
        if let Some(panel) = completion_panel {
            content.push(
                widget::container(panel)
                    .class(design::surface(
                        Some(design::raised),
                        [design::RADIUS_M; 4],
                        true,
                    ))
                    .into(),
            );
        }
        // A skill the provider will not load reaches the agent as words; the
        // draft says so rather than let the name pass for one that runs.
        let reach = snapshot.capabilities.skill_reach;
        let unloaded = if reach == chat::SkillReach::Anywhere || snapshot.skills.is_empty() {
            Vec::new()
        } else {
            completion::unloaded(&self.composer.text(), &snapshot.skills, reach)
        };
        if let Some(hint) = unloaded_hint(&unloaded, reach) {
            content.push(
                design::caption(hint)
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .into(),
            );
        }
        let attachment_tray = self.attachment_tray(target, transitioning);
        if let Some(caption) = self.attachment_loading_caption() {
            content.push(
                design::caption(caption)
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .into(),
            );
        }
        // Keep the named composer and retained transcript in fixed sibling
        // slots as above-transcript chrome, provider controls, requests, and
        // attachments arrive. The pinned Iced child reconciler finds named
        // siblings but does not move their trees to new indices.
        // Only the transcript layer spans the pane; everything around it
        // keeps the reading column.
        let transcript_last = content.is_empty();
        let above_slot: Element<'_, Message> =
            widget::column::with_children(above.into_iter().enumerate().map(|(index, child)| {
                let mut padding = iced::Padding::from([0.0, step::GAP_M]).top(if index == 0 {
                    step::GAP_M
                } else {
                    space::S
                });
                // The first block sits beside the pane toggle.
                if index == 0 {
                    padding = padding.right(step::GAP_M.max(transcript_clearance));
                }
                widget::container(child)
                    .padding(padding)
                    .width(Length::Fill)
                    .max_width(super::layout::READING_COLUMN)
                    .into()
            }))
            .align_x(Alignment::Center)
            .width(Length::Fill)
            .into();
        let below_slot: Element<'_, Message> =
            widget::column::with_children(content.into_iter().enumerate().map(|(index, child)| {
                widget::container(child)
                    .padding(iced::Padding::from([0.0, step::GAP_M]).top(if index == 0 {
                        // Against the transcript's edge: its own
                        // padding keeps the rows clear of this.
                        0.0
                    } else {
                        space::S
                    }))
                    .width(Length::Fill)
                    .max_width(super::layout::READING_COLUMN)
                    .into()
            }))
            .align_x(Alignment::Center)
            .width(Length::Fill)
            .into();
        let mut content = vec![
            widget::column![above_slot, transcript_slot, below_slot]
                .align_x(Alignment::Center)
                .height(Length::Fill)
                .into(),
        ];
        let has_draft = self.composer_has_draft();
        let modes = self.submit_modes();
        // The placeholder names what the field is for. Spelling out both
        // chords on it meant the one piece of text in an empty composer was
        // keyboard documentation, repeated on every pane, and it went stale
        // the moment the preference changed. The steering and queueing modes
        // still say so, because there the mode is not what a reader expects
        // Enter to do.
        let submission_waits = self.workspace_holds_submission(waiting_for_workspace);
        let unsendable = submission_waits
            .then_some(blocked_recovery::Unsendable {
                placeholder: WAITING_FOR_WORKSPACE,
            })
            .or_else(|| {
                waiting_for_account_home.then_some(blocked_recovery::Unsendable {
                    placeholder: "Relink to send",
                })
            })
            .or_else(|| {
                self.start_blocked
                    .map(|reopen| reopen.unsendable(fresh_available))
            });
        let placeholder = composer_hint(
            transitioning,
            unsendable,
            selected.is_some(),
            modes.first().copied(),
            self.turn_running(),
        );
        // Key bindings must remain available while the editor changes its own
        // contents. The action handler checks the current draft before sending;
        // tying the binding to a view-time draft snapshot can leave Enter
        // inserting a newline until another pointer event redraws the pane.
        // A composer that can't send now keeps the binding too: Enter then
        // says why at the composer, rather than break the line of a draft
        // that is waiting, or do nothing.
        let key_submit = (modes.first().copied(), modes.get(1).copied());
        // The composer grows with the draft rather than holding a fixed pane:
        // a one-line message should not reserve six lines of the transcript,
        // and a long one should not be read three lines at a time through a
        // scrollbar. `Shrink` measures the editor's wrapped extent, so a
        // single long line that wraps counts as the rows it actually draws,
        // which counting newlines could not see. The ceiling keeps a very
        // long paste from squeezing the transcript out, past which the editor
        // scrolls as before.
        let composer_ceiling = 12.0 * COMPOSER_LINE_HEIGHT + 2.0 * COMPOSER_INSET_Y;
        let suggestion = if available && !transitioning {
            self.prompt_suggestion()
        } else {
            None
        };
        let key_suggestion = suggestion.cloned();
        let placeholder = suggestion.map_or(placeholder, |suggestion| suggestion.text.as_str());
        let suggestion_hint: Element<'_, Message> = if suggestion.is_some() {
            widget::container(crate::interaction::key_hints([(
                &["Tab"][..],
                "use suggestion",
            )]))
            .padding(iced::Padding::from([0.0, COMPOSER_PADDING]).bottom(space::XS))
            .into()
        } else {
            iced::widget::Space::new().height(0).into()
        };
        // The editor grows with the draft up to the ceiling, then scrolls.
        // The vertical rail stays reserved so the text keeps its measure.
        // A scrolled draft runs on through the editor's vertical inset to
        // the composer's border, fading into the composer there rather than
        // being sliced at the inset (#2824).
        let composer_fill = if self.drop_hover {
            design::accent_wash
        } else {
            design::raised
        };
        let read_only = self.composer_read_only(transitioning);
        let editor = crate::ui_controls::field::editor("Message", &self.composer)
            .id(card_control_id(target.card, "chat-composer"))
            .placeholder(placeholder)
            .size(design::TEXT_PROSE)
            .height(Length::Shrink)
            .max_height(composer_ceiling)
            .padding(composer_editor_padding())
            .fade_into_surface(COMPOSER_TEXT_REACH, COMPOSER_TEXT_REACH, composer_fill)
            .class(cosmic::theme::iced::TextEditor::Custom(Box::new(
                composer_editor_style,
            )))
            .inline_chips(self.inline_chips(target, transitioning));
        // A composer that takes no typing doesn't move the highlight either.
        let editor = match suggestions.filter(|_| !read_only) {
            Some(active) => editor.suggestions(completion_listbox_id(target.card), Some(active)),
            None => editor,
        };
        let editor: Element<'_, Message> = if read_only && self.composer.is_empty() {
            // An empty box that takes no typing has nothing to select or
            // copy, so it takes no focus either: a caret there would invite
            // typing that goes nowhere (#3478).
            editor.read_only().into()
        } else if read_only {
            // While the conversation changes hands the draft stays in place
            // and can still be scrolled, selected and copied, but not edited.
            // It is the same editor rather than a text copy of the draft,
            // which would shape all of a long draft at once on the UI thread
            // (#2973).
            // Escape takes back a message waiting for its conversation to
            // move to another account, as the Cancel beside that wait does.
            let cancels_send = matches!(
                transition,
                ViewTransition::CheckingAccountUsage
                    | ViewTransition::PreparingAutomaticDraft
                    | ViewTransition::MovingAccount {
                        send: Some(PendingSend::Waiting),
                        ..
                    }
            );
            editor
                .read_only()
                .on_action(move |event| action(Action::ReadComposer(target, event)))
                .key_binding(move |press| {
                    if cancels_send
                        && matches!(completion_key(&press), Some(CompletionKey::Dismiss))
                    {
                        return Some(text_editor::Binding::Custom(action(
                            Action::CancelAutomaticSend(target.card),
                        )));
                    }
                    // Enter says at the composer why the draft can't go yet,
                    // as it does in a box that takes typing.
                    if let Some(mode) =
                        submit_chord(&press, key_submit.0, key_submit.1, enter_sends)
                    {
                        return Some(text_editor::Binding::Custom(action(Action::Submit(
                            target, mode,
                        ))));
                    }
                    text_editor::Binding::from_key_press(press)
                })
                .into()
        } else {
            // Up first asks the native editor to resolve its rendered rows.
            // While browsing, both arrows walk whole history entries so a
            // multiline recalled prompt cannot trap the original draft.
            let (recall_older, recall_newer) = self.history_navigation();
            // What is still waiting comes back before what was already sent,
            // but a walk through sent messages that has begun keeps the keys.
            // A press while one is already on its way back is still about
            // the queue, and is not left to fall through to that walk.
            let take_back =
                !recall_newer && (self.newest_take_back().is_some() || !self.recalling.is_empty());
            let take_back_all = self.take_back_all_answers();
            let viewing = self.image_viewer.is_some();
            let side_question = self.side_question.is_some();
            let subagent_shown = self.selected_subagent.is_some();
            // Finishing counts too: an Escape pressed again while the last
            // words arrive must not fall through and interrupt the turn.
            let dictating = self
                .dictation
                .as_ref()
                .is_some_and(dictation::Pane::is_session);
            editor
                .on_action(move |event| action(Action::Composer(target, event)))
                .on_cursor(move |cursor| action(Action::ComposerCursor(target, cursor)))
                .key_binding(move |press| {
                    // The transcript is under the viewer, so Ctrl+End stays
                    // in the draft rather than scroll what can't be seen.
                    if !viewing
                        && press.modifiers.command()
                        && matches!(press.key, keyboard::Key::Named(keyboard::key::Named::End))
                    {
                        return Some(text_editor::Binding::Custom(action(Action::Latest(target))));
                    }
                    // The message has its own undo history, which takes these
                    // chords ahead of the workspace's while it has a step that
                    // way. Without one the chord falls through, so Ctrl+Shift+Z
                    // still reopens a closed pane from a message with nothing
                    // to redo.
                    if let Some(command) =
                        crate::repository_widget::text_editor::history_command(&press)
                    {
                        let redo =
                            command == crate::repository_widget::text_editor::HistoryCommand::Redo;
                        return self
                            .composer_history(target, redo)
                            .map(text_editor::Binding::Custom);
                    }
                    if !press.modifiers.shift()
                        && !press.modifiers.control()
                        && !press.modifiers.alt()
                        && !press.modifiers.logo()
                        && matches!(
                            press.key,
                            keyboard::Key::Named(
                                keyboard::key::Named::PageUp | keyboard::key::Named::PageDown
                            )
                        )
                    {
                        return None;
                    }
                    if (self.composer_actions || self.branch_picker)
                        && matches!(completion_key(&press), Some(CompletionKey::Dismiss))
                    {
                        return Some(text_editor::Binding::Custom(action(
                            Action::ComposerActions(target, false),
                        )));
                    }
                    // An open completion list has the keys a reader uses to
                    // pick from it ahead of sending and history.
                    if let Some(open) = &open
                        && let Some(choice) = completion_action(
                            target,
                            &press,
                            open,
                            submit_chord(&press, key_submit.0, key_submit.1, enter_sends)
                                .map(|mode| self.submit_action(mode, false)),
                        )
                    {
                        return Some(text_editor::Binding::Custom(action(choice)));
                    }
                    if file_failure.is_some()
                        && !transitioning
                        && matches!(completion_key(&press), Some(CompletionKey::Dismiss))
                    {
                        return Some(text_editor::Binding::Custom(action(
                            Action::CompletionDismiss(target),
                        )));
                    }
                    if let Some(suggestion) = &key_suggestion
                        && matches!(completion_key(&press), Some(CompletionKey::Choose))
                    {
                        return Some(text_editor::Binding::Custom(action(
                            Action::AcceptSuggestion(target, suggestion.clone()),
                        )));
                    }
                    let picking = self.model_picker.is_some()
                        || self.account_picker
                        || self.permission_picker;
                    // While dictating, Escape stops listening and keeps what
                    // was said, ahead of closing an image or interrupting
                    // the turn; once it has stopped, Escape does nothing
                    // until the last words are in. Sending waits for them.
                    if dictating
                        && !picking
                        && matches!(completion_key(&press), Some(CompletionKey::Dismiss))
                    {
                        return Some(text_editor::Binding::Custom(action(Action::DictationStop(
                            target,
                        ))));
                    }
                    // Escape closes the topmost layer first: an open image
                    // above the draft goes before a running turn, which the
                    // next Escape interrupts.
                    if viewing
                        && !picking
                        && matches!(completion_key(&press), Some(CompletionKey::Dismiss))
                    {
                        return Some(text_editor::Binding::Custom(action(Action::CloseImage(
                            images::ViewerHost::Pane(target),
                        ))));
                    }
                    // A side question's card is above the draft too, and
                    // goes before the turn it was asked beside.
                    if side_question
                        && !picking
                        && matches!(completion_key(&press), Some(CompletionKey::Dismiss))
                    {
                        return Some(text_editor::Binding::Custom(action(
                            Action::DismissSideQuestion(target),
                        )));
                    }
                    // A subagent's transcript is shown in the conversation's
                    // place, and goes back to it before the turn is
                    // interrupted, as its header's way back does.
                    if subagent_shown
                        && !picking
                        && matches!(completion_key(&press), Some(CompletionKey::Dismiss))
                    {
                        return Some(text_editor::Binding::Custom(action(
                            Action::SelectSubagent(target, None),
                        )));
                    }
                    if snapshot.busy
                        && available
                        && !picking
                        && matches!(completion_key(&press), Some(CompletionKey::Dismiss))
                    {
                        return Some(text_editor::Binding::Custom(action(Action::Interrupt(
                            target,
                        ))));
                    }
                    if let Some(mode) =
                        submit_chord(&press, key_submit.0, key_submit.1, enter_sends)
                    {
                        let submit =
                            text_editor::Binding::Custom(action(self.submit_action(mode, false)));
                        // Once the question about the image is sent, the
                        // keyboard goes back to the image, so the next Escape
                        // closes it rather than interrupt the reply. Typing
                        // still reaches the composer.
                        return Some(if viewing {
                            text_editor::Binding::Sequence(vec![
                                submit,
                                text_editor::Binding::Custom(action(Action::FocusImage(target))),
                            ])
                        } else {
                            submit
                        });
                    }
                    // Ctrl+Up takes them all back, whatever the draft holds.
                    if take_back_all && queue_all_key(&press) {
                        return Some(text_editor::Binding::Custom(action(
                            Action::TakeBackAllQueued(target),
                        )));
                    }
                    if take_back && queue_key(&press, self.composer.is_empty()) {
                        return Some(text_editor::Binding::Custom(action(
                            Action::TakeBackQueued(target, None),
                        )));
                    }
                    if let Some(older) = history_key(&press, recall_older, recall_newer) {
                        return Some(text_editor::Binding::Custom(action(if older {
                            Action::ComposerUp(target)
                        } else {
                            Action::HistoryNewer(target)
                        })));
                    }
                    let binding =
                        word_delete(&press).or_else(|| text_editor::Binding::from_key_press(press));
                    match binding {
                        Some(text_editor::Binding::Paste) => {
                            Some(text_editor::Binding::Custom(action(Action::Paste(target))))
                        }
                        // What is copied is noted first, with the images its
                        // references name, so a paste into another draft
                        // brings them along.
                        Some(copy @ (text_editor::Binding::Copy | text_editor::Binding::Cut)) => {
                            Some(text_editor::Binding::Sequence(vec![
                                text_editor::Binding::Custom(action(Action::ComposerCopied(
                                    target,
                                ))),
                                copy,
                            ]))
                        }
                        binding => binding,
                    }
                })
                .into()
        };
        // Commands are reached by typing `/`, which is how every agent surface
        // a user arrives from works and what the composer already answers to.
        // A dropdown listing them duplicated that path in a control that was
        // permanently present for something used occasionally.
        // Stop is there whenever the conversation works, turn or not: it is
        // the way out of a turn that is slow to begin.
        let trailing_controls: Vec<Element<'_, Message>> = composer_trailing(
            modes,
            snapshot.busy,
            has_draft,
            crate::dictation::available(),
        )
        .into_iter()
        .filter_map(|control| {
            Some(match control {
                Trailing::Submit { mode, alternate } => {
                    let shown = match mode {
                        PromptMode::Steer if !self.turn_running() => PromptMode::Send,
                        mode => mode,
                    };
                    // Pressed where nothing can be sent, it says why at the
                    // composer, as Enter does; it is not then drawn as the
                    // way on, which the pane's recovery is.
                    let sends = send_refusal.is_none();
                    let (name, tooltip) =
                        submit_control(shown, alternate, enter_sends, send_refusal.clone());
                    let control = crate::ui_controls::icon_button(name, tooltip)
                        .id(card_control_id(target.card, "chat-submit-0"))
                        .on_press(action(if read_only {
                            // Only ever refused, which a plain submit says.
                            Action::Submit(target, mode)
                        } else {
                            self.submit_action(mode, true)
                        }));
                    if sends {
                        control
                            .soft()
                            .tone(crate::design::Tone::Themed(design::accent_color))
                            .into()
                    } else {
                        control.into()
                    }
                }
                Trailing::Stop => self.stop_control(available),
                Trailing::Dictate => self.dictation_control(shortcuts, !read_only)?,
            })
        })
        .collect();
        // One row: `+`, the draft, then what sends or stops it and the
        // microphone. The controls hold the row's foot, so a draft that grows
        // keeps them beside its last line, and the inset centers them on a
        // single line of text.
        let control = |control: Element<'a, Message>| -> Element<'a, Message> {
            widget::container(control)
                .padding(iced::Padding::ZERO.bottom(COMPOSER_CONTROL_INSET))
                .into()
        };
        let (plus, menu) = match self.composer_actions(transitioning, waiting_for_workspace) {
            Some((plus, menu)) => (Some(plus), menu),
            None => (None, None),
        };
        let mut row: Vec<Element<'_, Message>> = Vec::new();
        row.extend(plus.map(control));
        row.push(editor);
        row.extend(trailing_controls.into_iter().map(control));
        // The editor and its controls are one object: a single raised
        // surface, so the composer reads as one place to type rather than a
        // field with a toolbar bolted under it. The `+` menu opens above it,
        // over the timeline, leaving the composer where it is.
        content.push(crate::interaction::composer_popover(
            widget::container(
                widget::column::with_children(vec![
                    widget::column::with_children(
                        self.queue_view(transitioning)
                            .into_iter()
                            .chain(self.restored_waiting_notice())
                            .chain(self.dictation_view())
                            .chain(self.side_question_view())
                            .chain(
                                submission_waits
                                    .then(|| design::caption(WAITING_FOR_WORKSPACE).into()),
                            )
                            .chain(self.composer_note_view(provider_note, can_copy_draft))
                            // Above the draft, so the row with Stop keeps
                            // its place for the second press.
                            .chain(self.stop_confirmation())
                            .chain(attachment_tray),
                    )
                    .spacing(step::GAP_XS)
                    .into(),
                    widget::row::with_children(row)
                        .spacing(step::GAP_XS)
                        .align_y(Alignment::End)
                        .padding([0.0, COMPOSER_TOOLBAR_PADDING])
                        .into(),
                    suggestion_hint,
                ])
                .width(Length::Fill),
            )
            .id(card_control_id(target.card, "chat-composer-surface"))
            .class(design::surface(
                Some(composer_fill),
                [design::RADIUS_M; 4],
                true,
            ))
            .width(Length::Fill),
            menu,
            action(Action::ComposerActions(target, false)),
        ));
        let usage = &snapshot.usage;
        // Model and permissions share the trailing group with usage at every
        // footer width. Branch and cost are off by default and every item can
        // be toggled in Settings or from the bar's context menu.
        let fit = FooterFit::for_width(content_width);
        let mut status: Vec<Element<'_, Message>> = Vec::new();
        // Where a pane shown in another project's channel works, at every
        // width: it says which files the conversation edits.
        if let Some(works_in) = &place.works_in {
            status.push(crate::interaction::tooltip_above(
                footer_cell(
                    widget::row::with_children(vec![
                        crate::ui_controls::passive_icon(Icon::Folder.handle(), 12),
                        crate::ui_controls::FadeText::caption(works_in.clone())
                            .limit(FOOTER_LABEL)
                            .into(),
                    ])
                    .spacing(step::GAP_XS)
                    .align_y(Alignment::Center),
                ),
                format!(
                    "{works_in}\nShown in this channel; its files and branch stay where it works"
                ),
            ));
        } else if status_bar.branch
            && fit != FooterFit::Tight
            && let Some(branch) = &place.branch
        {
            let label =
                crate::ui_controls::FadeText::caption(branch.clone()).limit(fit.label_limit());
            let label = if fit == FooterFit::Narrow {
                label.least(ACCOUNT_NAME_LEAST)
            } else {
                label
            };
            let cell = footer_cell(
                widget::row::with_children(vec![
                    crate::ui_controls::passive_icon(crate::sidebar::worktree_icon(), 12),
                    label.into(),
                ])
                .spacing(step::GAP_XS)
                .align_y(Alignment::Center),
            );
            status.push(if fit == FooterFit::Wide {
                bounded(cell, branch, "Branch", fit.label_limit())
            } else {
                crate::interaction::tooltip_above(cell, format!("Branch: {branch}"))
            });
        }
        let mut engine = Vec::new();
        if !self.closed_elsewhere {
            let (context, controls) =
                self.session_controls(transitioning, accounts, offers, shortcuts, fit, status_bar);
            status.extend(context);
            engine = controls;
        }
        let approval_pending = snapshot
            .requests
            .iter()
            .any(|request| request.kind == chat::RequestKind::Approval);
        let notice = permissions::notice(snapshot).map(|notice| {
            // A narrow footer shows the mark alone, so the tooltip says what
            // it is waiting on.
            let tip = if fit == FooterFit::Wide {
                crate::interaction::TipBody::from("Resolve blocked permissions")
            } else {
                crate::interaction::RichTip::new("Resolve blocked permissions")
                    .note(notice.clone())
                    .into()
            };
            let control = widget::button::custom(
                widget::row::with_children(
                    // A pending approval is the permission wait every other
                    // surface marks; a blocked tool stays a caution.
                    std::iter::once(if approval_pending {
                        crate::sidebar::attention_mark(
                            crate::sidebar::AttentionState::Approval,
                            design::COMPACT_ICON_SIZE,
                        )
                    } else {
                        crate::ui_controls::passive_icon(Icon::Warning, design::COMPACT_ICON_SIZE)
                    })
                    .chain((fit == FooterFit::Wide).then(|| {
                        design::caption(notice)
                            .class(cosmic::theme::Text::Custom(design::warning_text))
                            .wrapping(iced::widget::text::Wrapping::None)
                            .into()
                    })),
                )
                .spacing(step::GAP_XS)
                .align_y(Alignment::Center),
            )
            .name("Resolve blocked permissions")
            .id(card_control_id(
                target.card,
                super::PERMISSION_RESOLVE_CONTROL,
            ))
            .class(crate::ui_controls::control_style(
                self.permission_picker,
                None,
            ))
            .padding(CONTROL_PADDING)
            .on_press(action(Action::ResolvePermissions(target)));
            crate::interaction::tooltip_above(control, tip)
        });
        // Money a reader is spending: two decimals, because four decimals of
        // a dollar is a number nobody reads. Hidden by default; opt-in via
        // composer status bar customization.
        let cost = status_bar
            .cost
            .then(|| {
                usage
                    .cost_microusd
                    .map(|cost| {
                        let cost = dollars(cost);
                        (cost.clone(), cost)
                    })
                    .or_else(|| usage.cost_estimate.map(cost_estimate_label))
            })
            .flatten();
        // Keep budget and cost together when the footer wraps.
        let mut spend: Vec<Element<'_, Message>> = Vec::new();
        let mut cost_shown = false;
        if status_bar.context {
            if let Some(meter) = ContextMeter::of(usage, context_display) {
                // A context budget is a quantity a reader acts on - compact now,
                // or lose the thread - so it is drawn as a ring with its figure
                // beside it. The linear capsule this replaces spent the width of a
                // whole caption saying what the percentage already said.
                //
                // The raw counts are checked once, if ever, so they are held
                // here rather than spending a permanent run of status-line
                // width: the ring and its percentage are what a reader acts on.
                // The tightest pane says the cost here too, rather than drop it,
                // when cost is enabled.
                let mut detail = meter.detail;
                if fit == FooterFit::Tight
                    && let Some((label, _)) = &cost
                {
                    detail.push_str(" · ");
                    detail.push_str(label);
                    cost_shown = true;
                }
                // The ring is a glyph; a screen reader hears what its tooltip
                // says, which in the tightest pane is also the only figure.
                let ring = crate::ui_controls::labelled(
                    crate::ui_controls::budget_radial(meter.fraction),
                    detail.clone(),
                );
                spend.push(crate::interaction::tooltip_above(
                    widget::row::with_children(std::iter::once(ring).chain(
                        (fit != FooterFit::Tight).then(|| {
                            design::caption(meter.figure)
                                .wrapping(iced::widget::text::Wrapping::None)
                                .into()
                        }),
                    ))
                    .spacing(step::GAP_XS)
                    .align_y(Alignment::Center),
                    detail,
                ));
            } else if usage.input_tokens + usage.output_tokens > 0 {
                // Without a context window there is no proportion to draw, so the
                // figures the provider does report stay legible as text.
                spend.push(
                    design::caption(format!(
                        "{} in · {} out",
                        usage.input_tokens, usage.output_tokens
                    ))
                    .wrapping(iced::widget::text::Wrapping::None)
                    .into(),
                );
            }
        }
        if !cost_shown && let Some((label, tooltip)) = cost {
            let caption =
                design::caption(label.clone()).wrapping(iced::widget::text::Wrapping::None);
            spend.push(if label == tooltip {
                caption.into()
            } else {
                crate::interaction::tooltip_above(caption, tooltip)
            });
        }
        // A footer with nothing spent yet, as a fresh draft's is, ends on its
        // last picker rather than on an empty cell's inset.
        if !spend.is_empty() {
            engine.push(footer_cell(
                widget::row::with_children(spend)
                    .spacing(step::GAP_S)
                    .align_y(Alignment::Center),
            ));
        }
        // What the reader acts on: a blocked permission and the schedule.
        let mut actions: Vec<Element<'_, Message>> = notice.into_iter().collect();
        actions.extend(self.schedule_controls(fit));
        // Every item carries `CONTROL_PADDING` on each side, so the items
        // themselves sit only `GAP_XS` apart, as the composer's controls do.
        let trailing: Element<'_, Message> = widget::row::with_children(engine)
            .spacing(step::GAP_XS)
            .align_y(Alignment::Center)
            .into();
        let footer_row: Element<'_, Message> = if fit == FooterFit::Wide {
            // The leading group wraps when the place is long; the trailing
            // one holds the footer's far edge. The flex row stays shrink-wide
            // inside a filling container: a filling flex row hands its width
            // to every item as a minimum, setting each on a line of its own.
            let mut leading = status;
            leading.extend(actions);
            widget::row::with_children(vec![
                widget::container(
                    widget::flex_row(leading)
                        .spacing(step::GAP_XS as u16)
                        .align_items(Alignment::Center),
                )
                .width(Length::Fill)
                .into(),
                trailing,
            ])
            .spacing(step::GAP_S)
            .align_y(Alignment::Center)
            .width(Length::Fill)
            .into()
        } else {
            // The trailing controls keep their width while the account
            // group gives up the remaining space, its name first, before what
            // the reader acts on: a blocked permission and the schedule.
            // The filling container holds the trailing group at the far
            // edge, as in a wide pane, while the shrinkable inside it keeps
            // the leading group at its natural width.
            let status = widget::row::with_children(status)
                .spacing(step::GAP_XS)
                .align_y(Alignment::Center);
            let leading: Element<'_, Message> = if actions.is_empty() {
                status.into()
            } else {
                crate::ui_controls::trailing(
                    status,
                    widget::row::with_children(actions)
                        .spacing(step::GAP_XS)
                        .align_y(Alignment::Center),
                    step::GAP_XS,
                )
            };
            widget::row::with_children(vec![
                widget::container(crate::ui_controls::shrinkable(leading))
                    .width(Length::Fill)
                    .into(),
                trailing,
            ])
            .spacing(step::GAP_S)
            .align_y(Alignment::Center)
            .width(Length::Fill)
            .into()
        };
        let footer = crate::ui_controls::scrolling_popover(
            footer_row,
            self.permission_picker.then(|| {
                self.permissions_view(available, content_width - 32.0, prompt_answering.clone())
            }),
            widget::popover::Position::Top,
            // The footer only places the picker above itself: a press on it,
            // such as on its spend or status, is outside the picker, but for
            // one on the chip or the blocked notice, which toggle it.
            self.picker_close(
                super::PERMISSION_PICKER_CONTROL,
                Action::PermissionPicker(target, false),
            )
            .placed_by_anchor(
                [
                    super::PERMISSION_PICKER_CONTROL,
                    super::PERMISSION_RESOLVE_CONTROL,
                ]
                .map(|control| card_control_id(target.card, control)),
            ),
        );
        let pane = widget::container(super::layout::pane(
            // The first block holds the transcript, which runs on down to
            // the next block when it ends that one: see `transcript` above.
            widget::column::with_children(content.into_iter().enumerate().map(|(index, child)| {
                if index == 0 {
                    child
                } else {
                    widget::container(child)
                        .padding(iced::Padding::from([0.0, step::GAP_M]).top(
                            if index == 1 && transcript_last {
                                0.0
                            } else {
                                step::GAP_S
                            },
                        ))
                        .width(Length::Fill)
                        .max_width(super::layout::READING_COLUMN)
                        .into()
                }
            }))
            .align_x(Alignment::Center)
            .height(Length::Fill)
            .width(Length::Fill)
            .into(),
            // Drawn a control's inset further out than the composer's glyphs,
            // which every footer item then restores: see `footer_cell`.
            // Right-clicking anywhere on the status bar opens its customization
            // menu without taking horizontal space from the row.
            crate::interaction::context_menu_lazy(
                widget::container(footer)
                    .id(card_control_id(target.card, "chat-footer"))
                    .padding(
                        iced::Padding::from([0.0, step::GAP_M + FOOTER_INSET]).bottom(step::GAP_M),
                    ),
                move || composer_status_bar_menu(status_bar),
            ),
        ))
        .width(Length::Fill)
        .height(Length::Fill);
        let pane = widget::container(pane)
            .center_x(Length::Fill)
            .height(Length::Fill);
        // The whole pane takes a drop, not just the composer: the transcript
        // is most of what a reader aims at, and a drop lands in the draft
        // wherever it was aimed.
        let document = self.document_link_origin();
        crate::file_drop::target_with_hover(
            pane,
            ("chat", target.card),
            accepting_drops && !transitioning,
            move |payload| action(Action::Dropped(target, payload)),
            move |hovering| action(Action::DropHover(target, hovering)),
        )
        .map(move |message| capture_document_link(message, target, &document))
    }

    /// The page of history this conversation is waiting on, if any.
    fn paging(&self) -> Option<Page> {
        if self.disconnected {
            return None;
        }
        self.commands
            .iter()
            .find_map(|pending| pending.page)
            .or(self.page_request.map(|(page, _)| page))
            .or(self.snapshot.history_loading.then_some(Page::Earlier))
    }

    fn history_retry_view(&self, transitioning: bool) -> Option<Element<'_, Message>> {
        self.failed_history_seek()?;
        let severity = crate::app::NoticeSeverity::Error;
        let retry = widget::button::text("Retry")
            .id(card_control_id(self.target.card, "retry-earlier-history"))
            .name("Retry loading earlier history")
            .class(crate::app::notice_surface_button(severity))
            .on_press_maybe(
                (!transitioning && self.can_retry_history_seek())
                    .then(|| action(Action::RetryEarlierHistory(self.target))),
            );
        Some(
            widget::container(
                widget::container(crate::app::notice_surface(
                    severity,
                    crate::app::notice_body("Could not load earlier history"),
                    Some(retry.into()),
                    false,
                ))
                .max_width(super::layout::READING_COLUMN),
            )
            .padding(step::GAP_M)
            .center(Length::Fill)
            .into(),
        )
    }

    /// The plan the conversation is working to, or nothing where the provider
    /// has published none.
    ///
    /// Only the newest plan is drawn, and only as its steps' current state:
    /// the point of a pinned plan is what is left, not the document the agent
    /// wrote about it. It is a card of its own, headed by how far along it is;
    /// its steps scroll under that heading past [`PLAN_CEILING`], so a plan
    /// cannot take the pane from the conversation it is about.
    ///
    /// The plan is the lead's, so a subagent's transcript doesn't show it;
    /// [`pinned_plan`] says for how long it is shown.
    fn plan_view(&self) -> Option<Element<'_, Message>> {
        let working = self.plan_shown()?;
        Some(plan_card(&self.snapshot.plan, working))
    }

    /// Whether the pinned plan is drawn, and if so whether the agent is at
    /// work on its step in hand; see [`Self::plan_view`].
    pub(super) fn plan_shown(&self) -> Option<bool> {
        if self.selected_subagent.is_some() {
            return None;
        }
        pinned_plan(&self.snapshot, self.plan_turn)
    }

    /// The submit modes the send controls expose, in the order the keyboard
    /// reaches them: the first is Ctrl+Enter, the second Ctrl+Shift+Enter.
    /// A message just sent is about to start a turn, so what is written
    /// after it steers or waits as it would once the turn shows.
    pub(super) fn submit_modes(&self) -> &'static [PromptMode] {
        if self.turn_under_way() {
            // A turn being stopped takes nothing steered into it; what is
            // written meanwhile waits for it to stop.
            match self.snapshot.capabilities.steer && !self.snapshot.stopping() {
                // A message taken back from the queue goes back the way it
                // was queued unless the other chord says otherwise.
                true if self.resend == Some(PromptMode::Queue) => {
                    &[PromptMode::Queue, PromptMode::Steer]
                }
                true => &[PromptMode::Steer, PromptMode::Queue],
                false => &[PromptMode::Queue],
            }
        } else {
            &[PromptMode::Send]
        }
    }

    /// The control that cancels the active turn.
    ///
    /// A provider whose interrupt does not spare background subagents takes
    /// them down with the turn. Saying so on the control is not enough for
    /// Esc, which is pressed without reading it, so such a cancel waits for a
    /// second press, and [`Self::stop_confirmation`] names what it stops.
    /// The control keeps its size and place while it waits, so the draft
    /// beside it doesn't rewrap and the second press lands where the first
    /// did.
    fn stop_control(&self, available: bool) -> Element<'_, Message> {
        let target = self.target;
        let at_stake = self.interrupt_casualties();
        let subagents = if at_stake == 1 {
            "subagent"
        } else {
            "subagents"
        };
        let armed = self.interrupt_armed.is_some() && at_stake > 0;
        // Send now reaches the turn without cancelling it, so while it is on
        // offer Stop points there.
        let instead = match (self.can_send_now(), at_stake > 0) {
            (true, true) => Some(
                "Send now delivers queued messages without stopping the turn or its subagents.",
            ),
            (true, false) => Some("Send now delivers queued messages without cancelling the turn."),
            (false, _) => None,
        };
        // A Stop on its way is not asked for twice: the control says it is
        // under way until the provider has taken it.
        let stopping = self.commands.stopping();
        let tooltip = if stopping {
            crate::interaction::RichTip::new("Stopping…")
        } else if armed {
            crate::interaction::RichTip::new(format!(
                "Confirm: cancel the active turn and stop {at_stake} background {subagents}"
            ))
        } else if at_stake > 0 {
            crate::interaction::RichTip::new(format!(
                "Cancel active turn and its {at_stake} background {subagents}"
            ))
        } else if self.turn_running() {
            crate::interaction::RichTip::new("Cancel active turn")
        } else {
            crate::interaction::RichTip::new("Stop before the turn begins")
                .note("Unsent messages return to the composer.")
        }
        .shortcut("Escape");
        let tooltip = match instead {
            Some(instead) if !stopping => tooltip.note(instead),
            _ => tooltip,
        };
        // Stop stands where Send does once there is a draft, so it wears the
        // same soft body: a filled square on the composer's lift, not a bare
        // glyph beside the microphone.
        let mut control = crate::ui_controls::icon_button(Icon::Stop, tooltip)
            .soft()
            .id(card_control_id(target.card, "chat-stop"))
            .on_press_maybe((available && !stopping).then(|| action(Action::Interrupt(target))));
        if armed {
            control = control
                .selected(true)
                .tone(crate::design::Tone::Themed(design::destructive_color));
        }
        // Disabled while the stop is on its way, it still says so on hover.
        if stopping {
            let provider = self.session.launch.provider.label();
            return crate::interaction::disabled_tooltip(
                control,
                format!("{provider} is stopping this turn."),
            );
        }
        control.into()
    }

    /// Whether the composer is empty and nothing is on its way into it, so
    /// a message written for the reader would displace nothing of theirs.
    pub(super) fn composer_is_untouched(&self) -> bool {
        !self.composer_has_draft()
            && self.attachment_inserts.count() == 0
            && !self.choosing_attachments()
    }

    /// Whether the composer holds something to send: words or attachments.
    pub(super) fn composer_has_draft(&self) -> bool {
        !self.attachments.is_empty()
            || self
                .composer
                .lines()
                .any(|line| !line.text.trim().is_empty())
    }

    /// While a cancel that also stops background subagents waits for its
    /// second press, what that press stops.
    fn stop_confirmation(&self) -> Option<Element<'_, Message>> {
        let at_stake = self.interrupt_casualties();
        (self.interrupt_armed.is_some() && at_stake > 0).then(|| {
            // A draft takes Stop's place, leaving Escape the only way to
            // confirm; naming a button that isn't there sends the reader
            // looking for it.
            let again = if self.composer_has_draft() {
                "Esc"
            } else {
                "Stop or Esc"
            };
            let subagents = if at_stake == 1 {
                "subagent"
            } else {
                "subagents"
            };
            widget::container(
                widget::text(format!(
                    "Press {again} again to cancel the turn and stop {at_stake} background {subagents}"
                ))
                .size(design::TEXT_CAPTION)
                .class(cosmic::theme::Text::Custom(design::destructive_text)),
            )
            .padding(iced::Padding::from([space::XS, COMPOSER_PADDING]))
            .into()
        })
    }

    /// How many times the draft's text names `attachment`, an image whose
    /// chip then stands there, or `None` for one the tray shows instead: a
    /// file, an image without a reference of cagents' own, or any image
    /// while the draft's references are not counted, so that none goes
    /// unshown.
    pub(super) fn inline_occurrences(&self, attachment: &Attachment) -> Option<usize> {
        let reference = attachment.reference.as_ref()?;
        let count = self.reference_counts.as_ref()?.count(reference.number);
        (count > 0).then_some(count)
    }

    /// The draft's images as chips at their references in the text,
    /// numbered from 1 in the order the text first names each. The keyboard
    /// and assistive tools take them grouped by image in that order, every
    /// chip of one image before the next image's, rather than strictly by
    /// position when an image is named twice. The number is the message's
    /// own; the reference, and the image it names, are unchanged.
    pub(super) fn inline_chips(
        &self,
        target: Target,
        transitioning: bool,
    ) -> Vec<crate::ui_controls::field::InlineChip<'_, Message>> {
        let fixed = self.composer_read_only(transitioning);
        let (undo, redo) = if fixed {
            (None, None)
        } else {
            (
                self.composer_history(target, false),
                self.composer_history(target, true),
            )
        };
        let mut chips = Vec::new();
        let Some(counts) = &self.reference_counts else {
            return chips;
        };
        let named = counts.order().iter().filter_map(|named| {
            self.attachments.iter().enumerate().find(|(_, attachment)| {
                attachment
                    .reference
                    .as_ref()
                    .is_some_and(|reference| reference.number == *named)
            })
        });
        for ((index, attachment), number) in named.zip(1..) {
            let Some(occurrences) = self.inline_occurrences(attachment) else {
                continue;
            };
            let Some(reference) = &attachment.reference else {
                continue;
            };
            let token = reference.token();
            let source =
                attachment_source(attachment).filter(|source| *source != reference.label());
            let name = match source {
                Some(source) => format!("Image {number}, {source}"),
                None => format!("Image {number}"),
            };
            let width = inline_chip_width(number, !fixed);
            let marked = self.caret_reference == Some(reference.id);
            // As in the tray, Delete on a focused chip keeps the keyboard on
            // the images, while its × hands it back to the message.
            let removal =
                |how| (!fixed).then(|| action(Action::RemoveAttachment(target, index, how)));
            for occurrence in 0..occurrences {
                let tile = attachment_tile::tile(
                    inline_chip_id(target.card, reference.number, occurrence),
                    inline_chip_face(self.thumbnails.handle(&attachment.path), number, !fixed),
                    inline_chip_close(removal(Removal::Pointer)),
                    name.clone(),
                    removal(Removal::Key),
                )
                .inline()
                .marked(marked)
                .on_open((!transitioning).then(|| action(Action::OpenAttachment(target, index))))
                .on_history(undo.clone(), redo.clone());
                // Only a chip that opens its image says so.
                let element = if transitioning {
                    tile.into()
                } else {
                    crate::interaction::tooltip_above(tile, "Preview")
                };
                chips.push(crate::ui_controls::field::InlineChip {
                    token: token.clone(),
                    width,
                    element,
                });
            }
        }
        chips
    }

    /// The attachments the text does not name, as one compact strip above
    /// the message: a tile per image without a reference, with its
    /// thumbnail, and per file, wrapping onto more rows in a narrow pane
    /// rather than hiding any off its edge.
    fn attachment_tray(&self, target: Target, transitioning: bool) -> Option<Element<'_, Message>> {
        let tiles: Vec<_> = self
            .attachments
            .iter()
            .enumerate()
            .filter(|(_, attachment)| self.inline_occurrences(attachment).is_none())
            .map(|(index, attachment)| {
                self.attachment_tile(target, index, attachment, transitioning)
            })
            .collect();
        if tiles.is_empty() {
            return None;
        }
        let tiles = tiles.into_iter();
        Some(
            widget::row::with_children(tiles.collect::<Vec<_>>())
                .spacing(step::GAP_S)
                .align_y(Alignment::Center)
                .padding([step::GAP_XS, step::GAP_M])
                .wrap()
                .vertical_spacing(step::GAP_S)
                .into(),
        )
    }

    /// Whether the draft is fixed: while the provider starts or changes
    /// session, and in a saved conversation the update refused, which takes
    /// no message in this pane until it reopens (#2905), so the box would
    /// take typing with nowhere to send it. What it holds stays readable and
    /// copyable. A pane that can start a new conversation in its place,
    /// which takes the message along, and a refused first message stay
    /// editable.
    pub(super) fn composer_read_only(&self, transitioning: bool) -> bool {
        transitioning
            || (self
                .start_blocked
                .is_some_and(|reopen| !reopen.offers_fresh())
                && !self.is_draft())
    }

    /// The message's undo, or redo with `redo`, when its history has a step
    /// that way; a chord with none is left to the workspace.
    fn composer_history(&self, target: Target, redo: bool) -> Option<Message> {
        let step = if redo {
            self.composer_undo.can_redo()
        } else {
            self.composer_undo.can_undo()
        };
        step.then(|| action(Action::ComposerUndo(target, redo)))
    }

    fn attachment_tile<'a>(
        &'a self,
        target: Target,
        index: usize,
        attachment: &'a Attachment,
        transitioning: bool,
    ) -> Element<'a, Message> {
        let label = attachment_title(attachment);
        // While the draft is fixed, so are its attachments, for the keyboard
        // as for the ×, and the message's history.
        let fixed = self.composer_read_only(transitioning);
        let (undo, redo) = if fixed {
            (None, None)
        } else {
            (
                self.composer_history(target, false),
                self.composer_history(target, true),
            )
        };
        let removal =
            |removal| (!fixed).then(|| action(Action::RemoveAttachment(target, index, removal)));
        let remove = removal(Removal::Key);
        let close = widget::container(attachment_close(removal(Removal::Pointer)))
            .center_y(Length::Fixed(ATTACHMENT_CHIP - 6.0));
        let id = attachment_tile_id(target.card, index);
        // Room at the trailing end for the × it reveals, where it has one.
        let trailing = if fixed {
            step::GAP_S
        } else {
            ATTACHMENT_CLOSE + 6.0
        };
        if !is_image_attachment(attachment) {
            let face = file_chip(&label, trailing);
            // The chip names the file; where it is, the path, waits for the
            // pointer, above the chip rather than over the draft below it.
            return crate::interaction::tooltip_above(
                attachment_tile::tile(id, face, close, label, remove).on_history(undo, redo),
                attachment.path.display().to_string(),
            );
        }
        let source = attachment_source(attachment).filter(|source| *source != label);
        let name = match source {
            Some(source) => format!("{label}, {source}"),
            None => label.clone(),
        };
        let marked = attachment
            .reference
            .as_ref()
            .is_some_and(|reference| self.caret_reference == Some(reference.id));
        // Everything a reader needs is on the chip itself, so it has no
        // tooltip of its own to cover it or its neighbours, unless the file
        // it came from is named too long to show whole.
        let full = source
            .filter(|source| source.chars().count() > ATTACHMENT_NAME_LIMIT)
            .map(str::to_owned);
        let tile = attachment_tile::tile(
            id,
            image_chip(
                self.thumbnails.handle(&attachment.path),
                label,
                source,
                trailing,
            ),
            close,
            name,
            remove,
        )
        .on_open((!transitioning).then(|| action(Action::OpenAttachment(target, index))))
        .on_history(undo, redo)
        .marked(marked);
        match full {
            Some(full) => crate::interaction::tooltip_above(tile, full),
            None => tile.into(),
        }
    }

    /// The `+` at the composer's leading edge, and the menu it opens while it
    /// is open.
    ///
    /// Attaching, steering timing and the conversation commands are each used
    /// now and then, so they share one entry point instead of each holding a
    /// toolbar slot beside the draft. `None` when the conversation offers none
    /// of them.
    fn composer_actions(
        &self,
        transitioning: bool,
        waiting_for_workspace: bool,
    ) -> Option<(Element<'_, Message>, Option<Element<'_, Message>>)> {
        let target = self.target;
        let snapshot = &self.snapshot;
        let rows = self.composer_action_rows(transitioning);
        if rows.is_empty() && !self.composer_menu_searchable() {
            return None;
        }
        let open = self.composer_actions || self.branch_picker;
        let label = if rows.iter().any(|(row, _)| *row == ComposerRow::Attach) {
            "Attach files and more actions"
        } else {
            "More actions"
        };
        let anchor = crate::ui_controls::icon_button(Icon::Plus, label)
            .id(card_control_id(target.card, "chat-actions"))
            .selected(open)
            .on_press(action(Action::ComposerActions(target, !open)));
        let popup = open.then(|| {
            let content: Element<'_, Message> = if self.branch_picker {
                // Until the fork points are listed, the ones shown are the
                // last listing's, and nothing forks while that is asked.
                let enabled = self.can_fork(transitioning) && !waiting_for_workspace;
                let mut choices: Vec<Element<'_, Message>> = Vec::new();
                let codex = self.session.launch.provider == Provider::Codex;
                choices.push(design::heading("Fork chat").into());
                if waiting_for_workspace {
                    choices.push(design::caption(WAITING_FOR_WORKSPACE).into());
                }
                choices.push(
                    design::caption(if codex {
                        "Start a new chat after a completed turn, or copy the whole conversation."
                    } else {
                        "Start a new chat before a prompt, then edit or resend its draft."
                    })
                    .into(),
                );
                if codex {
                    choices.push(
                        crate::ui_controls::button::secondary("Fork entire conversation")
                            .width(Length::Fill)
                            .on_press_maybe(enabled.then(|| {
                                action(Action::Command(target, Command::Branch { id: None }))
                            }))
                            .into(),
                    );
                }
                for point in &snapshot.branch_points {
                    choices.push(crate::interaction::tooltip(
                        crate::ui_controls::button::secondary(Self::short_description(
                            &point.label,
                            36,
                        ))
                        .name(point.label.as_str())
                        .width(Length::Fill)
                        .on_press_maybe(enabled.then(|| {
                            action(Action::Command(
                                target,
                                Command::Branch {
                                    id: Some(point.id.clone()),
                                },
                            ))
                        })),
                        point.label.as_str(),
                    ));
                }
                choices.push(
                    crate::ui_controls::button::secondary("Back")
                        .on_press(action(Action::BranchPicker(target, false)))
                        .into(),
                );
                widget::column::with_children(choices)
                    .spacing(step::GAP_S)
                    .into()
            } else {
                self.composer_menu_view(transitioning, waiting_for_workspace)
            };
            widget::container(content).width(COMPOSER_MENU_WIDTH).into()
        });
        Some((anchor.into(), popup))
    }

    /// The `+` menu's own list: a search when there are commands or skills
    /// to find, then the composer's actions, then the commands and skills
    /// the search matches.
    fn composer_menu_view(
        &self,
        transitioning: bool,
        waiting_for_workspace: bool,
    ) -> Element<'_, Message> {
        let target = self.target;
        let snapshot = &self.snapshot;
        let entries = self.composer_menu(transitioning);
        // Enter in the search takes the first entry that can be pressed, so
        // while the search has the keyboard that row shows the key. Once the
        // keyboard moves into the rows, the row it is on is filled and Enter
        // takes that one instead; without a search it opens there.
        let searchable = self.composer_menu_searchable();
        let chosen = (searchable && self.composer_search_focused)
            .then(|| entries.iter().position(|(_, enabled)| *enabled))
            .flatten();
        let rows: Vec<Element<'_, Message>> = entries
            .into_iter()
            .enumerate()
            .map(|(index, (entry, enabled))| match entry {
                MenuEntry::Row(row) => {
                    let enabled = enabled && !(waiting_for_workspace && row == ComposerRow::Fork);
                    let pressed = enabled.then(|| action(self.composer_row_action(row)));
                    let (icon, label, description, name): (_, Cow<'_, str>, Cow<'_, str>, _) =
                        match row {
                            ComposerRow::Attach => (
                                Icon::Attachment,
                                "Attach files or images…".into(),
                                "Add to this draft".into(),
                                None,
                            ),
                            ComposerRow::Plan => {
                                let back = self.plan_toggle().unwrap_or(PLAN_MODE);
                                if back == PLAN_MODE {
                                    (
                                        Icon::List,
                                        "Plan mode".into(),
                                        "Explore and plan before making changes".into(),
                                        None,
                                    )
                                } else {
                                    (
                                        Icon::List,
                                        "Leave plan mode".into(),
                                        format!(
                                            "Return to {}",
                                            chat::permission_mode::label(
                                                self.session.launch.provider,
                                                back,
                                            )
                                        )
                                        .into(),
                                        None,
                                    )
                                }
                            }
                            ComposerRow::Steering => {
                                let wait = snapshot.interrupt_mode.as_deref() == Some("wait");
                                if wait {
                                    (
                                        Icon::Jump,
                                        "Steering: after turn".into(),
                                        "Switch to after tools".into(),
                                        Some(
                                            "Steering: after turn. Press to steer after tools instead",
                                        ),
                                    )
                                } else {
                                    (
                                        Icon::Jump,
                                        "Steering: after tools".into(),
                                        "Switch to after the turn".into(),
                                        Some(
                                            "Steering: after tools. Press to steer after the turn instead",
                                        ),
                                    )
                                }
                            }
                            ComposerRow::Fork => (
                                Icon::Branch,
                                "Fork conversation…".into(),
                                "Branch from an earlier turn".into(),
                                None,
                            ),
                            ComposerRow::Compact => (
                                Icon::Compress,
                                "Compact conversation".into(),
                                "Summarize earlier turns".into(),
                                Some(
                                    "Compact the conversation: summarize earlier turns to free context",
                                ),
                            ),
                        };
                    let current = RowCurrent::Menu {
                        enter: chosen == Some(index),
                    };
                    let lead = MenuLead::Column(Some(icon));
                    let mut button = menu_row(lead, label.clone(), description, None, current)
                        .id(card_control_id(target.card, row.id()))
                        .on_press_maybe(pressed);
                    button = button.name(name.map_or(label, Cow::Borrowed));
                    button.into()
                }
                MenuEntry::Named(name) => {
                    let insertion = name.insertion.clone().into_owned();
                    let kind = completion_kind(name.kind);
                    menu_row(
                        MenuLead::Column(None),
                        name.label(),
                        name.description,
                        Some(kind),
                        RowCurrent::Menu {
                            enter: chosen == Some(index),
                        },
                    )
                        .name(format!("{kind}: {}", name.label()))
                        .on_press_maybe(
                            enabled.then(|| action(Action::ComposerName(target, insertion))),
                        )
                        .into()
                }
            })
            .collect();
        let empty = rows.is_empty();
        // The rows scroll beneath the search field inside the popover.
        let list = crate::interaction::overflow_fade_y(
            widget::scrollable(crate::ui_controls::pointer_moves_focus(
                widget::column::with_children(rows)
                    .padding(design::with_vertical_rail(iced::Padding::ZERO)),
            ))
            .height(Length::Shrink),
            design::component_base,
        );
        let mut content: Vec<Element<'_, Message>> = Vec::new();
        if searchable {
            content.push(
                crate::ui_controls::field::search(
                    "Search actions, commands and skills",
                    self.composer_actions_query.as_str(),
                )
                .id(card_control_id(target.card, COMPOSER_SEARCH))
                .width(Length::Fill)
                .on_input(move |query| action(Action::ComposerActionsQuery(target, query)))
                .on_focus(action(Action::ComposerSearchFocus(target, true)))
                .on_unfocus(action(Action::ComposerSearchFocus(target, false)))
                // Enter takes the first match that can be pressed.
                .on_submit(move |_| action(Action::ComposerActionsSubmit(target)))
                .into(),
            );
        }
        if empty {
            content.push(
                widget::container(
                    design::caption("Nothing matches")
                        .class(cosmic::theme::Text::Custom(design::muted_text)),
                )
                // On the search field's text column.
                .padding([space::XS, design::list::label_offset()])
                .into(),
            );
        } else {
            content.push(
                widget::container(list)
                    .max_height(COMPOSER_MENU_CEILING)
                    .into(),
            );
        }
        widget::column::with_children(content)
            .spacing(space::XS)
            .into()
    }

    /// The account, model, reasoning effort, and permission mode, at the
    /// status line's own scale.
    ///
    /// They come back in two groups: the account leading the row, and the
    /// model followed by its permission mode at the footer's trailing edge.
    ///
    /// These were three full-size dropdowns stacked above the composer, which
    /// gave settings a reader changes occasionally more room than the message
    /// they were about to send. While a session is switching they are drawn as
    /// plain text: the values still matter, and a row of disabled controls
    /// says nothing a reader can act on.
    fn session_controls<'a>(
        &'a self,
        transitioning: bool,
        accounts: Option<ChatAccounts<'a>>,
        offers: Vec<Offer<'a>>,
        shortcuts: &crate::settings::KeyboardShortcuts,
        fit: FooterFit,
        status_bar: crate::settings::ComposerStatusBar,
    ) -> (Vec<Element<'a, Message>>, Vec<Element<'a, Message>>) {
        let target = self.target;
        let snapshot = &self.snapshot;
        let mut context: Vec<Element<'a, Message>> = Vec::new();
        let mut controls: Vec<Element<'a, Message>> = Vec::new();
        if (status_bar.account || self.account_picker)
            && let Some(accounts) = accounts
        {
            context.push(self.account_picker(accounts, transitioning, shortcuts, fit));
        }
        let draft = self.is_draft();
        if (status_bar.model || self.model_picker.is_some())
            && ((snapshot.capabilities.model_selection && !snapshot.models.is_empty()) || draft)
        {
            let own = offers
                .iter()
                .find(|offer| offer.provider == self.session.launch.provider);
            let default_effort = own
                .and_then(|offer| offer.catalog)
                .and_then(|catalog| catalog.default_effort(self.chosen_model().id));
            let label = footer_model_label(
                snapshot,
                self.chosen_model(),
                draft,
                self.session.launch.provider,
                fit,
                own.and_then(|offer| advertised_default(offer.models, offer.catalog)),
                default_effort,
            );
            if transitioning {
                controls.push(bounded(
                    footer_cell(
                        crate::ui_controls::FadeText::caption(label.clone())
                            .limit(fit.label_limit()),
                    ),
                    &label,
                    "Model",
                    fit.label_limit(),
                ));
            } else {
                controls.push(self.model_picker(label, offers, shortcuts, fit));
            }
        }
        if (status_bar.permissions || self.permission_picker)
            && !snapshot.capabilities.permission_modes.is_empty()
        {
            let modes = &snapshot.capabilities.permission_modes;
            let chosen = self.chosen_permission_mode();
            let provider = self.session.launch.provider;
            // A Codex draft whose launch pairs a policy and sandbox that no
            // offered mode names still runs in that pair.
            let label = modes
                .iter()
                .map(String::as_str)
                .find(|mode| Some(*mode) == chosen)
                .or_else(|| {
                    chosen.filter(|mode| {
                        provider == Provider::Codex && chat::permission_mode::is_codex_pair(mode)
                    })
                })
                .map_or("Permissions", |mode| {
                    chat::permission_mode::label(provider, mode)
                });
            if transitioning || self.permission_change_waits_for_turn() {
                controls.push(footer_cell(design::caption(label)));
            } else {
                let open = self.permission_picker;
                let anchor = widget::button::custom(
                    // Faded rather than wrapped where a narrow footer leaves
                    // the leading group little room; the chevron that says
                    // this is a picker keeps its place either way.
                    crate::ui_controls::trailing(
                        crate::ui_controls::FadeText::caption(label),
                        widget::icon(Icon::ChevronDown.handle()).size(design::COMPACT_ICON_SIZE),
                        step::GAP_XS,
                    ),
                )
                .name("Choose permission mode")
                .id(card_control_id(
                    target.card,
                    super::PERMISSION_PICKER_CONTROL,
                ))
                .class(crate::ui_controls::control_style(open, None))
                .padding(CONTROL_PADDING)
                .on_press(action(Action::PermissionPicker(target, !open)));
                controls.push(crate::interaction::tooltip_above(
                    anchor,
                    crate::workspace_widget::shortcut_tooltip_named(
                        crate::workspace_widget::GlobalShortcut::ChatPermissions,
                        shortcuts,
                        "Choose permissions",
                    ),
                ));
            }
        }
        (context, controls)
    }

    /// A draft can explicitly pin its account. Started conversations display
    /// their current account; automatic routing may hand off between turns.
    fn account_picker<'a>(
        &'a self,
        accounts: ChatAccounts<'a>,
        transitioning: bool,
        shortcuts: &crate::settings::KeyboardShortcuts,
        fit: FooterFit,
    ) -> Element<'a, Message> {
        let target = self.target;
        let open = self.account_picker && !transitioning;
        // A ring or avatar alone says nothing about whose allowance it is,
        // so the name stays beside it down to a split pane. There it is held
        // to the room the model, permission mode and context leave, and cut
        // first; the tightest footer shows the glyph alone, named on hover
        // and to assistive technology.
        let named = fit != FooterFit::Tight;
        let label = || -> Element<'a, Message> {
            let name = crate::ui_controls::FadeText::caption(accounts.current);
            if fit == FooterFit::Wide {
                name.into()
            } else {
                // Cut to a budget, and left out where the room left would
                // show only a faded sliver of it.
                name.limit(fit.label_limit())
                    .least(ACCOUNT_NAME_LEAST)
                    .into()
            }
        };
        // The account's usage stands where its avatar would: the allowance
        // it has least of, a figure a reader acts on before sending, where an
        // avatar only repeats the name beside it. An account with no current
        // figure keeps the avatar.
        let gauge = accounts.gauge;
        let glyph = |passive: bool| -> Element<'a, Message> {
            match gauge {
                Some(gauge) => {
                    crate::ui_controls::budget_radial_toned(gauge.fraction, gauge.tone.ring_tone())
                }
                None if passive => crate::ui_controls::passive_icon(
                    Icon::Avatar.handle(),
                    design::COMPACT_ICON_SIZE,
                ),
                None => widget::icon(Icon::Avatar.handle())
                    .size(design::COMPACT_ICON_SIZE)
                    .into(),
            }
        };
        let usage = |tip: crate::interaction::RichTip<'static>| match gauge {
            Some(gauge) => gauge.detail(tip),
            None => tip,
        };
        if transitioning || !self.choosing() || !accounts.choosable {
            // Manual choices are made before the first message. Automatic
            // routing can hand off later at a safe idle boundary.
            //
            // The glyph alone says nothing to a screen reader, so it carries
            // the figure, and the account's name too wherever the caption
            // beside it may be cut short or left out.
            let avatar = match (fit == FooterFit::Wide, gauge) {
                (true, None) => glyph(true),
                (true, Some(gauge)) => {
                    crate::ui_controls::labelled(glyph(true), gauge.label.clone())
                }
                (false, None) => crate::ui_controls::labelled(
                    glyph(true),
                    format!("Account: {}", accounts.current),
                ),
                (false, Some(gauge)) => crate::ui_controls::labelled(
                    glyph(true),
                    format!("Account: {}, {}", accounts.current, gauge.label),
                ),
            };
            return crate::interaction::tooltip_above(
                footer_cell(
                    widget::row::with_children(std::iter::once(avatar).chain(named.then(label)))
                        .spacing(step::GAP_XS)
                        .align_y(Alignment::Center),
                ),
                usage(
                    crate::interaction::RichTip::new(accounts.current.to_owned()).note(
                        if self.session.launch.provider == Provider::Antigravity && !self.is_draft() {
                            "Antigravity keeps this conversation on its original account. Start a new chat to use another account."
                        } else if !accounts.choosable {
                            "The only account signed in for this agent."
                        } else if self
                            .session
                            .launch
                            .recipe
                            .environment
                            .get(account::routing::AUTOMATIC_MARKER)
                            .is_some_and(|value| value == "1")
                        {
                            "Automatic can switch accounts between turns."
                        } else {
                            "Pinned to this conversation. Start a new one to use another account."
                        },
                    ),
                ),
            );
        }
        let chevron: Element<'a, Message> = widget::icon(Icon::ChevronDown.handle())
            .size(design::COMPACT_ICON_SIZE)
            .into();
        let anchor = widget::button::custom(
            widget::row::with_children([
                glyph(false),
                // The name gives way where the row is short; the chevron
                // that says this is a picker keeps its place.
                if named {
                    crate::ui_controls::trailing(label(), chevron, step::GAP_XS)
                } else {
                    chevron
                },
            ])
            .spacing(step::GAP_XS)
            .align_y(Alignment::Center),
        )
        .name(match (fit == FooterFit::Wide, gauge) {
            (true, None) => Cow::Borrowed("Choose an account"),
            (true, Some(gauge)) => Cow::Owned(format!("Choose an account, {}", gauge.label)),
            (false, None) => Cow::Owned(format!("Choose an account, now {}", accounts.current)),
            (false, Some(gauge)) => Cow::Owned(format!(
                "Choose an account, now {}, {}",
                accounts.current, gauge.label
            )),
        })
        .id(card_control_id(target.card, super::ACCOUNT_PICKER_CONTROL))
        .class(crate::ui_controls::control_style(open, None))
        .padding(CONTROL_PADDING)
        .on_press(action(Action::AccountPicker(target, !open)));
        let tip = crate::workspace_widget::shortcut_tooltip_named(
            crate::workspace_widget::GlobalShortcut::ChatAccount,
            shortcuts,
            "Choose an account",
        );
        // A footer that cuts or hides the name says it whole in the tooltip.
        let tip = if fit == FooterFit::Wide {
            tip
        } else {
            tip.row(crate::interaction::TipRow::new(
                "Account",
                accounts.current.to_owned(),
            ))
        };
        let anchor = crate::interaction::tooltip_above(anchor, usage(tip));
        let choices = open.then(|| {
            // Past a handful, the accounts are quicker named than found: a
            // search leads the list, takes the keyboard as it opens, and
            // narrows the list as it is typed into.
            let query = self.account_query.as_deref();
            let found = super::matching_accounts(accounts.choices, query.unwrap_or_default());
            // Only a search has a best match, which Enter takes; Enter in an
            // empty one would choose whichever account is listed first.
            let top = query
                .filter(|query| !query.trim().is_empty())
                .and(found.first())
                .map(|(_, choice)| action(Action::ChooseAccount(target, choice.id.clone())));
            let mut rows: Vec<Element<'a, Message>> = Vec::with_capacity(found.len() + 3);
            if let Some(query) = query {
                rows.push(
                    crate::ui_controls::field::search("Search accounts", query)
                        .id(card_control_id(target.card, super::ACCOUNT_SEARCH_CONTROL))
                        .width(Length::Fill)
                        .on_input(move |query| action(Action::AccountQuery(target, query)))
                        .on_focus(action(Action::SearchFocused(target)))
                        .on_submit_maybe(top.clone().map(|choice| move |_: String| choice.clone()))
                        .into(),
                );
                if found.is_empty() {
                    rows.push(
                        widget::container(
                            design::caption("No account matches that.")
                                .class(cosmic::theme::Text::Custom(design::muted_text)),
                        )
                        .padding([step::GAP_XS, step::GAP_S])
                        .into(),
                    );
                }
            }
            let submits = top.is_some();
            let listed = found
                .into_iter()
                .enumerate()
                .map(|(rank, (index, choice))| {
                    let mut row: Vec<Element<'a, Message>> = Vec::new();
                    match choice.usage_fraction {
                        Some(fraction) => row.push(crate::ui_controls::budget_radial_toned(
                            fraction,
                            choice.tone.ring_tone(),
                        )),
                        None => row.push(
                            iced::widget::Space::new()
                                .width(design::RADIAL_GAUGE_SIZE)
                                .into(),
                        ),
                    }
                    let mut text: Vec<Element<'a, Message>> =
                        vec![crate::ui_controls::fade_text(choice.label).into()];
                    if !choice.detail.is_empty() {
                        text.push(
                            design::caption(choice.detail)
                                .class(choice.tone.text_class())
                                .into(),
                        );
                    }
                    row.push(
                        widget::column::with_children(text)
                            .spacing(1)
                            .width(Length::Fill)
                            .into(),
                    );
                    // The row Enter takes shows its key, as the search's answer.
                    if submits && rank == 0 {
                        row.push(crate::interaction::key_caps(
                            &crate::interaction::KeyChord::new("Enter"),
                        ));
                    }
                    // The account in use is checked; the fill is where the
                    // keyboard and the pointer are.
                    row.push(crate::ui_controls::choice_mark(choice.selected));
                    widget::button::custom(
                        widget::row::with_children(row)
                            .spacing(step::GAP_S)
                            .align_y(Alignment::Center),
                    )
                    .name(choice.label)
                    .id(card_control_id(
                        target.card,
                        &format!("chat-account-choice-{index}"),
                    ))
                    .selected(choice.selected)
                    .class(crate::sidebar::menu_row_style())
                    .padding([step::GAP_XS, step::GAP_S])
                    .width(Length::Fill)
                    .on_press(action(Action::ChooseAccount(target, choice.id.clone())))
                    .into()
                });
            if query.is_some() {
                // Beside a search, the list can be long enough to scroll; the
                // field above it and Manage below stay in place.
                rows.push(
                    widget::container(crate::interaction::overflow_fade_y(
                        widget::scrollable(crate::interaction::type_to_search(
                            crate::ui_controls::pointer_moves_focus(
                                widget::column::with_children(listed.collect::<Vec<_>>())
                                    .spacing(space::XXS)
                                    .padding(design::with_vertical_rail(iced::Padding::ZERO)),
                            ),
                            move |text| {
                                action(Action::SearchType(
                                    target,
                                    super::SearchPicker::Account,
                                    text,
                                ))
                            },
                        ))
                        .id(card_control_id(target.card, super::ACCOUNT_LIST))
                        .direction(iced::widget::scrollable::Direction::Vertical(
                            design::scrollbar(),
                        ))
                        .height(Length::Shrink),
                        design::component_base,
                    ))
                    .max_height(design::MODEL_POPUP_CEILING)
                    .into(),
                );
            } else {
                rows.extend(listed);
            }
            rows.push(
                widget::button::custom(design::caption("Manage accounts…"))
                    .id(card_control_id(target.card, "chat-manage-accounts"))
                    .class(crate::sidebar::menu_row_style())
                    .padding([step::GAP_XS, step::GAP_S])
                    .width(Length::Fill)
                    .on_press(Message::AccountUi(crate::app::account_ui::Action::OpenPane))
                    .into(),
            );
            let rows = widget::column::with_children(rows)
                .spacing(space::XXS)
                .width(design::MODEL_POPUP_WIDTH);
            // Beside a search the pointer moves the keyboard only within the
            // scrolling list, never out of the search field above it.
            if query.is_some() {
                rows.into()
            } else {
                crate::ui_controls::pointer_moves_focus(rows)
            }
        });
        crate::ui_controls::popover(
            anchor,
            choices,
            widget::popover::Position::Top,
            self.picker_close(
                super::ACCOUNT_PICKER_CONTROL,
                Action::AccountPicker(target, false),
            ),
        )
    }

    /// Choosing a model by naming it rather than by finding it in a list.
    ///
    /// A dropdown is the right control for a handful of choices and the wrong
    /// one for hundreds. Providers now front models by the dozen - one of
    /// them offers every dated snapshot it has ever published - and a popup
    /// listing all of them left the reader scrolling a wall of near-identical
    /// slugs for one they could have named in three keystrokes. The field
    /// takes focus with the panel, narrows the list as they type, answers
    /// Enter with the top match and Escape by dismissing, so a model can be
    /// changed without the pointer ever entering the list.
    ///
    /// The anchor carries the provider's mark, because a draft's model is
    /// also its choice of agent: the one control says both which model and
    /// whose.
    fn model_picker<'a>(
        &'a self,
        label: Cow<'a, str>,
        offers: Vec<Offer<'a>>,
        shortcuts: &crate::settings::KeyboardShortcuts,
        fit: FooterFit,
    ) -> Element<'a, Message> {
        let target = self.target;
        let open = self.model_picker.is_some();
        let label = if self
            .snapshot
            .fast_mode
            .as_ref()
            .is_some_and(|mode| mode.enabled())
        {
            Cow::Owned(format!("{label} · Fast"))
        } else {
            label
        };
        // An unlisted model is named by its id, which has no bound. Cut, the
        // trailing group stays narrow enough that the footer's leading group
        // keeps a column, and the tooltip says the whole name.
        let tip = crate::workspace_widget::shortcut_tooltip_named(
            crate::workspace_widget::GlobalShortcut::ChatModel,
            shortcuts,
            "Choose a model",
        );
        // The tightest footer shows the provider's icon alone, and says the
        // model on hover and to assistive technology.
        let named = fit != FooterFit::Tight;
        let limit = fit.label_limit();
        let (mut tooltip, name) = if !named || label.chars().count() > limit {
            (
                tip.row(crate::interaction::TipRow::new("Model", label.to_string())),
                Cow::Owned(format!("Choose a model, now {label}")),
            )
        } else {
            (tip, Cow::Borrowed("Choose a model"))
        };
        if !self.is_draft()
            && let Some(choice) = staged_model_choice(&self.snapshot, self.chosen_model())
        {
            tooltip = tooltip.note(format!("{choice} applies from the next turn."));
        }
        let anchor = widget::button::custom(
            widget::row::with_children(
                std::iter::once(
                    widget::icon(crate::ui_controls::provider_icon(
                        self.session.launch.provider,
                    ))
                    .size(design::COMPACT_ICON_SIZE)
                    .into(),
                )
                .chain(named.then(|| {
                    crate::ui_controls::FadeText::caption(label)
                        .limit(limit)
                        .into()
                }))
                .chain(std::iter::once(
                    widget::icon(Icon::ChevronDown.handle())
                        .size(design::COMPACT_ICON_SIZE)
                        .into(),
                )),
            )
            .spacing(step::GAP_XS)
            .align_y(Alignment::Center),
        )
        .name(name)
        .id(card_control_id(target.card, super::MODEL_PICKER_CONTROL))
        .class(crate::ui_controls::control_style(open, None))
        .padding(CONTROL_PADDING)
        .on_press(action(Action::ModelPicker(target, !open)));
        let anchor = crate::interaction::tooltip_above(anchor, tooltip);
        crate::ui_controls::popover(
            anchor,
            self.model_search(offers),
            widget::popover::Position::Top,
            self.picker_close(
                super::MODEL_PICKER_CONTROL,
                Action::ModelPicker(target, false),
            ),
        )
    }

    /// The provider rail, search field and list, pinned above the status line
    /// the picker sits on, or nothing while the picker is closed.
    ///
    /// A started conversation lists its own provider's models. A draft can
    /// start on any provider, so its rail holds one icon for each and the
    /// list beside it shows the provider picked there, opening on the
    /// conversation's own. A search looks across every provider at once,
    /// grouped under each, so nothing hides behind the rail.
    ///
    /// The shared popover anchors this above its control without changing the
    /// transcript's height or scroll position.
    fn model_search<'a>(&'a self, offers: Vec<Offer<'a>>) -> Option<Element<'a, Message>> {
        let picker = self.model_picker.as_ref()?;
        let query = picker.query.as_str();
        let provider = self.session.launch.provider;
        let draft = self.choosing();
        let catalog = offers
            .iter()
            .find(|offer| offer.provider == provider)
            .and_then(|offer| offer.catalog);
        let offers = if draft {
            offers
        } else {
            vec![Offer {
                provider,
                models: &self.snapshot.models,
                catalog,
            }]
        };
        let offered =
            |candidate: &Provider| offers.iter().any(|offer| offer.provider == *candidate);
        let browsing = picker
            .provider
            .filter(offered)
            .or_else(|| offered(&provider).then_some(provider))
            .or_else(|| offers.first().map(|offer| offer.provider))
            .unwrap_or(provider);
        let (models, matches) = model_list(
            self.target,
            &offers,
            draft,
            (
                provider,
                self.chosen_model()
                    .model(&self.snapshot)
                    .map(|model| model.id.as_str())
                    .or(self.chosen_model().id),
            ),
            query,
            browsing,
        );
        let searching = !query.trim().is_empty();
        let show_rail = offers.len() > 1;
        let rail = show_rail.then(|| {
            model_rail(
                self.target,
                &offers,
                browsing,
                searching.then_some(matches.as_slice()),
            )
        });
        let mut settings: Vec<Element<'a, Message>> = Vec::new();
        // The effort and fast mode belong to the conversation's model. Under
        // another provider's models they would read as that provider's, and a
        // level chosen there could be one its models don't offer.
        let own = searching || browsing == provider;
        if own
            && self.snapshot.capabilities.reasoning_selection
            && let Some(model) = self.chosen_model().model(&self.snapshot)
            && !model.reasoning.is_empty()
        {
            let default_effort = reasoning_default(&self.snapshot, model, catalog);
            settings.push(
                widget::container(design::popover_section_label("Reasoning effort"))
                    .padding([0.0, design::POPOVER_ROW_INSET_X])
                    .into(),
            );
            settings.push(reasoning_control(
                self.target,
                model,
                default_effort,
                self.chosen_model().reasoning,
            ));
        }
        if own && let Some(mode) = &self.snapshot.fast_mode {
            let parked = self.silently_parked();
            let available = !self.disconnected
                && (!self.provider_stopped() || parked)
                && self.queued.is_none()
                && (self.snapshot.ready || parked)
                && self.snapshot.capabilities.fast_mode
                && self.snapshot.read_only_reason.is_none()
                && mode.changeable();
            let target = self.target;
            let enabled = mode.enabled();
            let label = match mode.state {
                crate::chat::FastModeState::Cooldown => "Fast mode · cooling down",
                _ => "Fast mode",
            };
            settings.push(crate::interaction::tooltip(
                widget::container(
                    crate::ui_controls::field::compact_toggle(enabled)
                        .label(label.to_owned())
                        .width(Length::Fill)
                        .id(card_control_id(target.card, "chat-fast-mode"))
                        .on_toggle_maybe(available.then_some(move |enabled| {
                            action(Action::Command(target, Command::SetFastMode { enabled }))
                        })),
                )
                .padding([space::XXS, design::POPOVER_ROW_INSET_X]),
                fast_mode_tooltip(mode),
            ));
        }
        let mut pane = vec![models];
        if !settings.is_empty() {
            pane.push(design::horizontal_rule());
            pane.push(
                widget::column::with_children(settings)
                    .spacing(space::S)
                    // Align the footer's trailing edge with the model rows above,
                    // which reserve the vertical scrollbar gutter.
                    .padding(design::with_vertical_rail(iced::Padding::from([
                        space::XXS,
                        0.0,
                    ])))
                    .into(),
            );
        }
        let content: Element<'a, Message> = widget::column::with_children(pane)
            .spacing(space::S)
            // The width is stated rather than left to the content:
            // without it the panel spanned the pane and the list
            // became a wall of slugs, and a panel that hugged its
            // widest row would change width with every keystroke.
            .width(design::MODEL_POPUP_WIDTH)
            .into();
        let body: Element<'a, Message> = match rail {
            Some(rail) => widget::row::with_children(vec![rail, design::vertical_rule(), content])
                .spacing(space::XS)
                // The rule takes the height of the rail or the pane, whichever
                // is taller, rather than every pixel the popover could have.
                .height(Length::Shrink)
                .into(),
            None => content,
        };
        Some(widget::container(body).padding(space::XXS).into())
    }

    /// One exchange's rows in a virtual transcript: each prompt, the step
    /// strip and each message is a row of its own, with its own key,
    /// fingerprint, height estimate and the item anchors find and scrolling
    /// address.
    ///
    /// A row is kept between frames, and built and laid out again only when
    /// something it draws changes, which is what stops a streaming answer
    /// from paying for every exchange above it twenty times a second. Rows
    /// are kept per message rather than per exchange, so an exchange that
    /// gains a message, or whose answer streams, pays for that message alone
    /// rather than for every message the exchange already holds.
    fn push_turn_rows<'a>(
        &'a self,
        transcript: &mut VirtualRows<'a>,
        turn: &'a turn::Turn,
        content_width: f32,
        settings: markdown::Settings,
        dark: bool,
    ) {
        self.push_turn_rows_with(transcript, turn, content_width, settings, dark, None);
    }

    /// The notices drawn in the main transcript's exchange `turn`.
    fn turn_notices<'s>(
        &'s self,
        turn: &'s turn::Turn,
    ) -> impl Iterator<Item = &'s failure::Incident> + 's {
        self.failure_ui.incidents.iter().filter(move |incident| {
            !incident.active_recovery
                && incident.child_scope.is_none()
                && incident.anchor.as_ref() == Some(&turn.key)
        })
    }

    /// Every item a row of `turn` draws, with its slot, in drawing order.
    /// A closed strip of steps draws none of its items' text.
    fn turn_part_items(
        &self,
        turn: &turn::Turn,
        part: TurnPart,
        steps_shown: bool,
    ) -> Vec<(usize, turn::Slot)> {
        match part {
            TurnPart::Prompt(index) => vec![(index, turn::Slot::Prose)],
            TurnPart::Card(prose) | TurnPart::Prose(prose) => {
                vec![(turn.prose[prose].index, turn.prose[prose].slot)]
            }
            TurnPart::Gallery {
                prompt: true,
                start,
                len,
            } => turn.prompt[start..start + len]
                .iter()
                .map(|index| (*index, turn::Slot::Prose))
                .collect(),
            TurnPart::Gallery { start, len, .. } => turn.prose[start..start + len]
                .iter()
                .map(|placed| (placed.index, placed.slot))
                .collect(),
            TurnPart::Steps if steps_shown => turn
                .steps
                .iter()
                .filter(|placed| {
                    self.snapshot
                        .items
                        .get(placed.index)
                        .is_some_and(|item| !turn::is_carded_edit(item))
                })
                .map(|placed| (placed.index, placed.slot))
                .collect(),
            TurnPart::Edits => turn
                .steps
                .iter()
                .filter(|placed| {
                    self.snapshot
                        .items
                        .get(placed.index)
                        .is_some_and(|item| turn::is_carded_edit(item))
                })
                .map(|placed| (placed.index, placed.slot))
                .collect(),
            TurnPart::Steps => Vec::new(),
        }
    }

    /// The first item, in the transcript's order, that a row of `turn`
    /// draws.
    fn turn_part_first(&self, turn: &turn::Turn, part: TurnPart) -> usize {
        match part {
            TurnPart::Prompt(index) => index,
            TurnPart::Card(prose) | TurnPart::Prose(prose) => turn.prose[prose].index,
            TurnPart::Gallery {
                prompt: true,
                start,
                ..
            } => turn.prompt[start],
            TurnPart::Gallery { start, .. } => turn.prose[start].index,
            TurnPart::Steps => turn
                .steps
                .iter()
                .filter(|placed| {
                    self.snapshot.items.get(placed.index).is_some_and(|item| {
                        !turn::is_carded_edit(item) && self.failure_ui.item(&item.id).is_none()
                    })
                })
                .map(|placed| placed.index)
                .min()
                .unwrap_or(usize::MAX),
            TurnPart::Edits => self.turn_edits_first(turn),
        }
    }

    /// How many rows an exchange draws.
    #[cfg(test)]
    pub(super) fn turn_row_count(&self, turn: &turn::Turn) -> usize {
        let mut rows = 0;
        self.for_each_turn_part(turn, |placement| {
            if matches!(placement, Placement::Row(..)) {
                rows += 1;
            }
        });
        rows
    }

    /// The notices of `turn`, each with the number of its rows drawn before
    /// it: those up to the last, in drawing order, that holds an item at or
    /// before the notice's own. A notice with no item of its own follows
    /// them all.
    pub(super) fn placed_turn_notices<'s>(
        &'s self,
        turn: &'s turn::Turn,
    ) -> Vec<(usize, &'s failure::Incident)> {
        let mut notices = self.turn_notices(turn).peekable();
        if notices.peek().is_none() {
            return Vec::new();
        }
        let mut firsts = Vec::new();
        self.for_each_turn_part(turn, |placement| {
            if let Placement::Row(part, _) = placement {
                firsts.push(self.turn_part_first(turn, part));
            }
        });
        notices
            .map(|incident| (notice_rows_before(&firsts, incident.at), incident))
            .collect()
    }

    /// Draws `incident`'s notice as a row of the transcript, a line of the
    /// timeline or a card set apart from it.
    fn push_notice<'a>(
        &self,
        transcript: &mut VirtualRows<'a>,
        incident: &failure::Incident,
        reset_controls: Option<&crate::app::account_ui::resets::Controls>,
    ) {
        let anchor = self.find_anchor(&format!("failure:{}", incident.key));
        self.push_notice_row(transcript, incident, reset_controls, anchor);
    }

    /// Draws `incident`'s notice as a row keyed by the incident, reached
    /// through `anchor` whether or not it is drawn.
    fn push_notice_row<'a>(
        &self,
        transcript: &mut VirtualRows<'a>,
        incident: &failure::Incident,
        reset_controls: Option<&crate::app::account_ui::resets::Controls>,
        anchor: iced::advanced::widget::Id,
    ) {
        use std::hash::{Hash, Hasher};
        let (notice, card) = self.failure_notice(incident, reset_controls);
        let open = self.failure_ui.expanded.contains(&incident.key);
        let mut key = crate::fingerprint::hasher();
        ("notice", &incident.key).hash(&mut key);
        let mut revision = crate::fingerprint::hasher();
        (self.failure_ui.revision, open, card).hash(&mut revision);
        let estimate = match (card, open) {
            (true, _) => 120.0,
            (false, true) => 140.0,
            (false, false) => TIMELINE_ROW,
        };
        transcript.push_keyed(
            (key.finish(), revision.finish(), estimate),
            vec![anchor.clone()],
            if card { Rhythm::Opening } else { Rhythm::Line },
            widget::container(notice).id(anchor).into(),
        );
    }

    /// Estimated height for a `TurnPart::Steps` row before measurement.
    /// A flat turn draws every visible step/thought and each non-leading
    /// hidden-thinking pause directly; a grouped strip starts at its one-line
    /// header height.
    pub(super) fn steps_row_estimate(&self, turn: &turn::Turn) -> f32 {
        if !self.flat_steps(turn) {
            return TIMELINE_ROW;
        }
        let rows = (self.strip_steps(turn).len() + self.flat_pauses(turn).count()).max(1);
        rows as f32 * TIMELINE_ROW + (rows - 1) as f32 * step::GAP_XS
    }

    fn push_turn_rows_with<'a>(
        &'a self,
        transcript: &mut VirtualRows<'a>,
        turn: &'a turn::Turn,
        content_width: f32,
        settings: markdown::Settings,
        dark: bool,
        notices: Option<Option<&crate::app::account_ui::resets::Controls>>,
    ) {
        use std::hash::{Hash, Hasher};
        let placed = match notices {
            Some(_) => self.placed_turn_notices(turn),
            None => Vec::new(),
        };
        let reset_controls = notices.flatten();
        let push_notices = |transcript: &mut VirtualRows<'a>, before: usize| {
            for (_, incident) in placed.iter().filter(|(rows, _)| *rows == before) {
                self.push_notice(transcript, incident, reset_controls);
            }
        };
        let items = &self.snapshot.items;
        let mut common = self.turn_common_hasher(turn, dark);
        // The rows keep what they were built with, colours included.
        prose::inks(&settings.style).hash(&mut common);
        // Find reaches an exchange through its first row, whether or not
        // that row is mounted, and so does anything drawn before it.
        // Room for the row's own item too, which is usually all it holds.
        let mut leading = Vec::with_capacity(2);
        leading.push(self.find_anchor(&turn.key));
        let mut rows = 0;
        self.for_each_turn_part(turn, |placement| {
            let (part, cached) = match placement {
                // An item that draws nothing of its own, such as one still
                // being prepared, is addressed by the row drawn before it.
                Placement::Unplaced(item) => {
                    let id = scroll::item_id(&item.id);
                    match rows {
                        0 => leading.push(id),
                        _ => transcript.alias_last(id),
                    }
                    return;
                }
                Placement::Row(part, cached) => (part, cached),
            };
            let key = self.turn_row_key(turn, part);
            let mut aliases = match rows {
                0 => std::mem::take(&mut leading),
                _ => Vec::with_capacity(1),
            };
            let (item, footer) = match part {
                TurnPart::Steps => {
                    aliases.reserve(turn.steps.len());
                    aliases.extend(
                        turn.steps
                            .iter()
                            .filter_map(|placed| items.get(placed.index))
                            .filter(|item| !turn::is_carded_edit(item))
                            .map(|item| scroll::item_id(&item.id)),
                    );
                    (None, 0.0)
                }
                TurnPart::Edits => {
                    aliases.extend(
                        turn.steps
                            .iter()
                            .filter_map(|placed| items.get(placed.index))
                            .filter(|item| turn::is_carded_edit(item))
                            .map(|item| scroll::item_id(&item.id)),
                    );
                    (None, 0.0)
                }
                TurnPart::Prompt(index) => {
                    let item = &items[index];
                    aliases.push(scroll::item_id(&item.id));
                    let footer = match item.content {
                        ItemContent::Delivery { .. } if !self.delivery_carries_actions(item) => 0.0,
                        _ => MESSAGE_ACTION_FOOTER,
                    };
                    (Some(item), footer)
                }
                TurnPart::Card(prose) | TurnPart::Prose(prose) => {
                    let placed = &turn.prose[prose];
                    let item = &items[placed.index];
                    aliases.push(scroll::item_id(&item.id));
                    let footer = match (part, cached) {
                        (TurnPart::Prose(_), Some(cached)) => {
                            self.prose_action_footer(item, cached, placed.slot)
                        }
                        _ => 0.0,
                    };
                    (Some(item), footer)
                }
                TurnPart::Gallery { .. } => {
                    aliases.extend(
                        self.turn_gallery(turn, part)
                            .iter()
                            .map(|item| scroll::item_id(&item.id)),
                    );
                    (None, 0.0)
                }
            };
            // An exchange the reader or another agent opened is set apart
            // from the one before it. Every other row is spaced by what it
            // and the row above it are, so the timeline reads as one list
            // across the groups it is folded into.
            let rhythm = match part {
                // What another agent or a background task sent is a line
                // of the timeline, like the steps that started it; a compaction
                // divider keeps block breathing room as a structural boundary.
                TurnPart::Prompt(index)
                    if matches!(items[index].content, ItemContent::Delivery { .. }) =>
                {
                    if step::is_compaction_notice(&items[index].content) {
                        Rhythm::Block
                    } else {
                        Rhythm::Line
                    }
                }
                _ if rows == 0 && !turn.prompt.is_empty() => Rhythm::Opening,
                TurnPart::Prompt(_) => Rhythm::Block,
                TurnPart::Steps | TurnPart::Card(_) => Rhythm::Line,
                // Pictures are read as a whole, as one image is, and the
                // cards of what changed as one block of them.
                TurnPart::Gallery { .. } | TurnPart::Edits => Rhythm::Block,
                TurnPart::Prose(prose) => {
                    let placed = &turn.prose[prose];
                    self.prose_layout
                        .continuations
                        .get(&placed.index)
                        .filter(|_| placed.slot != turn::Slot::Thinking)
                        .map_or_else(
                            || Rhythm::of(&items[placed.index], placed.slot, false),
                            |seam| Rhythm::Continuation(*seam),
                        )
                }
            };
            let estimate = match (part, item) {
                // Its tiles' room is known before any picture arrives.
                (TurnPart::Gallery { .. }, _) => self.gallery_estimate(turn, part, content_width),
                (TurnPart::Edits, _) => self.turn_edits_estimate(turn),
                // A card draws a row for each step its command took.
                (TurnPart::Card(_), Some(_)) => {
                    let rows = cached
                        .and_then(|cached| cached.coordination.as_deref())
                        .map_or(1, Coordinated::rows);
                    rows as f32 * TIMELINE_ROW
                }
                (_, Some(item)) => row_estimate(item, rhythm, footer, content_width),
                // A flat turn draws every visible row directly; a grouped
                // strip starts at its single summary line.
                (_, None) => self.steps_row_estimate(turn),
            };
            if rows == 0 {
                push_notices(transcript, 0);
            }
            rows += 1;
            let fingerprint = self.turn_part_fingerprint(turn, part, key, cached, &common);
            transcript.lazy(
                key,
                fingerprint,
                estimate,
                aliases,
                Some(rhythm),
                footer,
                move || {
                    retained::kept(fingerprint, move || {
                        self.turn_part_view(turn, part, settings)
                    })
                },
            );
            push_notices(transcript, rows);
        });
        if rows == 0 {
            // An exchange that draws nothing yet is still reached through a
            // row of its own, which takes no room: the rows around it are
            // spaced as if it were not there.
            let mut key = crate::fingerprint::hasher();
            (0u8, &turn.key).hash(&mut key);
            transcript.lazy(
                key.finish(),
                common.finish(),
                0.0,
                leading,
                None,
                0.0,
                || widget::Space::new().into(),
            );
            push_notices(transcript, 0);
        }
    }

    /// The newest exchanges, read-only, for a glance from outside the pane:
    /// the same rows as the transcript, bottom-aligned in whatever height the
    /// caller gives them, with what the agent is doing now beneath. It holds
    /// nothing while the chat's transcript is not loaded.
    pub(in crate::app) fn transcript_preview(&self) -> Option<Element<'_, Message>> {
        if self.turns.is_empty() {
            return None;
        }
        let dark = cosmic::theme::is_dark();
        let active_theme = cosmic::theme::active();
        let markdown_settings = design::markdown_settings(&active_theme, design::TEXT_TRANSCRIPT);
        let mut transcript = VirtualRows::new();
        // The preview shows the end of the conversation, which the last few
        // exchanges fill however long it has run.
        let tail = self.turns.len().saturating_sub(PREVIEW_TURNS);
        for turn in &self.turns[tail..] {
            self.push_turn_rows(
                &mut transcript,
                turn,
                super::layout::READING_COLUMN,
                markdown_settings,
                dark,
            );
        }
        // The preview is a picture of the chat, so it carries no failure
        // control to press.
        if let Some((glyph, label)) = self.timeline_activity(false, None)
            && let Some(row) = self.closing_row(glyph, label, None, None)
        {
            transcript.push_line(row);
        }
        Some(self.observe_page_cards(transcript.children, Default::default()))
    }

    /// One exchange alone, every row of it mounted, as the transcript draws
    /// it.
    #[cfg(test)]
    fn turn_view<'a>(
        &'a self,
        turn: &'a turn::Turn,
        settings: markdown::Settings,
        dark: bool,
    ) -> Element<'a, Message> {
        self.turn_view_in(
            turn,
            settings,
            dark,
            virtualized::Viewport {
                top: 0.0,
                height: 1.0e9,
                bottom: false,
            },
        )
    }

    /// One exchange alone, with the rows within `viewport` mounted.
    #[cfg(test)]
    fn turn_view_in<'a>(
        &'a self,
        turn: &'a turn::Turn,
        settings: markdown::Settings,
        dark: bool,
        viewport: virtualized::Viewport,
    ) -> Element<'a, Message> {
        let mut rows = VirtualRows::new();
        self.push_turn_rows(
            &mut rows,
            turn,
            super::layout::READING_COLUMN,
            settings,
            dark,
        );
        let window = std::rc::Rc::new(std::cell::Cell::new(Some(viewport)));
        virtualized::column(rows.children, window)
    }

    #[cfg(test)]
    pub(super) fn find_turn_view_for_test(&self) -> Element<'_, Message> {
        let settings = design::markdown_settings(&cosmic::theme::active(), design::TEXT_TRANSCRIPT);
        self.turn_view(&self.turns[0], settings, cosmic::theme::is_dark())
    }

    pub(super) fn find_turn_matches(&self, key: &str) -> bool {
        self.find_matches.contains(key)
    }

    /// Everything an exchange draws, as one value: it changes when any of
    /// the exchange's rows would be drawn again.
    #[cfg(test)]
    fn turn_fingerprint(&self, turn: &turn::Turn, dark: bool) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = self.turn_common_hasher(turn, dark);
        self.turn_row_fingerprints(turn, dark).hash(&mut hasher);
        hasher.finish()
    }

    /// Each row an exchange draws, with the value that decides whether it
    /// is drawn again.
    #[cfg(test)]
    fn turn_row_fingerprints(&self, turn: &turn::Turn, dark: bool) -> Vec<(TurnPart, u64)> {
        let common = self.turn_common_hasher(turn, dark);
        let mut rows = Vec::new();
        self.for_each_turn_part(turn, |placement| {
            if let Placement::Row(part, cached) = placement {
                let key = self.turn_row_key(turn, part);
                rows.push((
                    part,
                    self.turn_part_fingerprint(turn, part, key, cached, &common),
                ));
            }
        });
        rows
    }

    /// Visits, in order, where each item of an exchange is drawn: the rows
    /// it draws, with the prepared body each draws from, and the items that
    /// draw none of their own.
    fn for_each_turn_part<'a>(&'a self, turn: &turn::Turn, mut visit: impl FnMut(Placement<'a>)) {
        let items = &self.snapshot.items;
        let gallery = |indices: &mut dyn Iterator<Item = usize>| {
            images::tiles::run_length(
                indices.map(|index| items.get(index).is_some_and(|item| self.tiled(item))),
            )
        };
        let mut position = 0;
        while let Some(&index) = turn.prompt.get(position) {
            let len = gallery(&mut turn.prompt[position..].iter().copied());
            if len > 1 {
                visit(Placement::Row(
                    TurnPart::Gallery {
                        prompt: true,
                        start: position,
                        len,
                    },
                    None,
                ));
                position += len;
                continue;
            }
            position += 1;
            let Some(item) = items.get(index) else {
                continue;
            };
            let cached = self.cache.get(row_cache_key(&self.parent_cache_keys, item));
            // A delivery is drawn once its body is parsed, as an answer is.
            if matches!(item.content, ItemContent::Delivery { .. }) && cached.is_none() {
                visit(Placement::Unplaced(item));
            } else {
                visit(Placement::Row(TurnPart::Prompt(index), cached));
            }
        }
        let steps = || {
            turn.steps
                .iter()
                .filter_map(|placed| items.get(placed.index))
        };
        // A step shown as a failure is drawn as one rather than in
        // `TurnPart::Steps`, and succeeded file edits are always drawn once via
        // `TurnPart::Edits` directly beneath it (never duplicated). Emit
        // `TurnPart::Steps` whenever at least one non-omitted step or thought
        // remains.
        let has_visible_steps = steps()
            .any(|item| !turn::is_carded_edit(item) && self.failure_ui.item(&item.id).is_none());
        if has_visible_steps {
            visit(Placement::Row(TurnPart::Steps, None));
        } else {
            steps()
                .filter(|item| !turn::is_carded_edit(item))
                .for_each(|item| visit(Placement::Unplaced(item)));
        }
        if self.turn_has_edits(turn) {
            visit(Placement::Row(TurnPart::Edits, None));
        }
        let mut position = 0;
        while let Some(placed) = turn.prose.get(position) {
            let len = gallery(&mut turn.prose[position..].iter().map(|placed| placed.index));
            if len > 1 {
                visit(Placement::Row(
                    TurnPart::Gallery {
                        prompt: false,
                        start: position,
                        len,
                    },
                    None,
                ));
                position += len;
                continue;
            }
            let at = position;
            position += 1;
            let Some(item) = items.get(placed.index) else {
                continue;
            };
            let cached = Some(item)
                .filter(|item| self.failure_ui.item(&item.id).is_none())
                .and_then(|item| self.cache.get(row_cache_key(&self.parent_cache_keys, item)));
            visit(match cached {
                Some(prepared)
                    if placed.slot == turn::Slot::Card && prepared.coordination.is_some() =>
                {
                    Placement::Row(TurnPart::Card(at), cached)
                }
                Some(_) => Placement::Row(TurnPart::Prose(at), cached),
                None => Placement::Unplaced(item),
            });
        }
    }

    /// What names a row of an exchange from one frame to the next: the item
    /// it draws, or the exchange whose steps its strip folds.
    fn turn_row_key(&self, turn: &turn::Turn, part: TurnPart) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut key = crate::fingerprint::hasher();
        match part {
            TurnPart::Steps => (1u8, &turn.key).hash(&mut key),
            TurnPart::Edits => (5u8, &turn.key).hash(&mut key),
            TurnPart::Prompt(index) | TurnPart::Card(index) | TurnPart::Prose(index) => {
                let (kind, index) = match part {
                    TurnPart::Prompt(_) => (2u8, index),
                    _ => (3u8, turn.prose[index].index),
                };
                let item = &self.snapshot.items[index];
                (kind, &item.id).hash(&mut key);
                if self.colliding_row_ids.contains(&item.id) {
                    index.hash(&mut key);
                }
            }
            TurnPart::Gallery { .. } => (
                4u8,
                self.turn_gallery(turn, part).first().map(|item| &item.id),
            )
                .hash(&mut key),
        }
        key.finish()
    }

    /// What every row of an exchange draws alike, ready for each row to add
    /// its own.
    fn turn_common_hasher(&self, turn: &turn::Turn, dark: bool) -> crate::fingerprint::Hasher {
        use std::hash::Hash;
        let mut hasher = crate::fingerprint::hasher();
        (
            self.target,
            dark,
            self.syntax_theme,
            self.failure_ui.revision,
        )
            .hash(&mut hasher);
        for incident in &self.failure_ui.incidents {
            self.failure_ui
                .expanded
                .contains(&incident.key)
                .hash(&mut hasher);
        }
        turn.key.hash(&mut hasher);
        self.find
            .as_ref()
            .filter(|_| self.find_turn_matches(&turn.key))
            .map(|_| {
                (
                    self.find_navigation.search_epoch(),
                    find_navigation::render_revision(self.target),
                )
            })
            .hash(&mut hasher);
        hasher
    }

    /// Everything one row of an exchange draws, folded into the value that
    /// decides whether it is drawn again.
    ///
    /// It reads the items' change tokens rather than their bodies, so it
    /// costs the same for a one-line answer as for a long one.
    fn turn_part_fingerprint(
        &self,
        turn: &turn::Turn,
        part: TurnPart,
        key: u64,
        cached: Option<&CachedItem>,
        common: &crate::fingerprint::Hasher,
    ) -> u64 {
        use std::hash::{Hash, Hasher};
        let items = &self.snapshot.items;
        let mut hasher = common.clone();
        // The key names the row's own item, or its exchange's strip.
        key.hash(&mut hasher);
        let coordinating = match part {
            TurnPart::Prompt(index) => {
                0u8.hash(&mut hasher);
                self.hash_turn_item(index, cached, None, &mut hasher)
            }
            TurnPart::Steps => {
                1u8.hash(&mut hasher);
                (&turn.summary, self.strip_status(turn)).hash(&mut hasher);
                self.opened.get(&turn.key).hash(&mut hasher);
                self.tool_groups_expanded.hash(&mut hasher);
                (self.flat_steps(turn), turn.thinking, &turn.pauses).hash(&mut hasher);
                // A running group's live timer reads the shared clock on redraw
                // without rebuilding the row; a finished one hashes its settled
                // duration.
                if turn.running {
                    (true, turn.started_at()).hash(&mut hasher);
                } else {
                    (false, turn.working_for(0)).hash(&mut hasher);
                }
                let mut coordinating = false;
                for placed in &turn.steps {
                    let Some(item) = items.get(placed.index) else {
                        continue;
                    };
                    item.id.hash(&mut hasher);
                    coordinating |= self.hash_turn_item(
                        placed.index,
                        self.cache.get(row_cache_key(&self.parent_cache_keys, item)),
                        Some(placed.slot),
                        &mut hasher,
                    );
                }
                coordinating
            }
            TurnPart::Card(prose) | TurnPart::Prose(prose) => {
                2u8.hash(&mut hasher);
                let placed = &turn.prose[prose];
                self.prose_continues(placed.index, placed.slot)
                    .hash(&mut hasher);
                self.hash_turn_item(placed.index, cached, Some(placed.slot), &mut hasher)
            }
            TurnPart::Edits => {
                4u8.hash(&mut hasher);
                self.hash_turn_edits(turn, &mut hasher);
                false
            }
            TurnPart::Gallery { .. } => {
                3u8.hash(&mut hasher);
                for index in Self::turn_gallery_indices(turn, part) {
                    let Some(item) = self.snapshot.items.get(index) else {
                        continue;
                    };
                    item.id.hash(&mut hasher);
                    self.hash_turn_item(
                        index,
                        self.cache.get(row_cache_key(&self.parent_cache_keys, item)),
                        None,
                        &mut hasher,
                    );
                }
                false
            }
        };
        if coordinating {
            for agent in &self.snapshot.subagents {
                (&agent.id, &agent.kind, &agent.description, &agent.model).hash(&mut hasher);
                self.hash_agent_state(agent, &mut hasher);
            }
            // The client replaces its map whenever it learns an address, and a
            // new handle brings its own.
            std::sync::Arc::as_ptr(&self.agent_addresses).hash(&mut hasher);
        }
        hasher.finish()
    }

    /// What a row saying how `agent` stands draws from it.
    fn hash_agent_state(&self, agent: &chat::Subagent, hasher: &mut crate::fingerprint::Hasher) {
        use std::hash::Hash;
        (
            agent.status,
            agent.waiting,
            agent.unloaded(),
            self.agent_work.get(&agent.id),
        )
            .hash(hasher);
        // While live, the row's elapsed widget reads the shared clock directly;
        // once settled, the fixed duration is hashed.
        if agent.is_live() {
            (true, agent_start_ms(agent)).hash(hasher);
        } else {
            (
                false,
                agent_elapsed_ms(agent, None).map(|millis| millis / 1_000),
            )
                .hash(hasher);
        }
    }

    /// What one item of an exchange, drawn from `cached`, contributes to its
    /// row's fingerprint beside the item's identity, which the caller adds,
    /// and whether it coordinates other agents, so that the row also tracks
    /// them.
    fn hash_turn_item(
        &self,
        index: usize,
        cached: Option<&CachedItem>,
        slot: Option<turn::Slot>,
        hasher: &mut crate::fingerprint::Hasher,
    ) -> bool {
        use std::hash::Hash;
        let item = &self.snapshot.items[index];
        // The latest observation can change at provider heartbeat speed even
        // when the rendered content is unchanged.
        (
            self.row_owners.identity(item),
            item.started_at.or(item.at),
            slot,
            self.row_expanded(item),
        )
            .hash(hasher);
        if let Some(caption) = self.stopped_turn_caption(item) {
            caption.hash(hasher);
        }
        if item.content.is_step() {
            disclosure::item_duration_fingerprint(item).hash(hasher);
        }
        if slot == Some(turn::Slot::Thinking) {
            // A newer turn starting does not revive old reasoning that
            // already has another item after it.
            let finished = reasoning_finished(
                &self.snapshot.items,
                self.snapshot.busy && !self.snapshot.has_later,
                index,
            );
            (
                finished,
                reasoning_elapsed(
                    &self.snapshot.items,
                    index,
                    finished,
                    self.snapshot
                        .finished_at
                        .filter(|_| !self.snapshot.has_later),
                ),
            )
                .hash(hasher);
        }
        // Only this item's controls change on copy: which of them its last
        // copy answers at, and what it said there. Copying again refreshes
        // how long that shows without changing what is drawn.
        self.row_copy_feedback(item)
            .map(|feedback| (&feedback.key, feedback.refusal.as_deref()))
            .hash(hasher);
        cached
            .map(|cached| {
                (
                    cached.token,
                    cached.revision,
                    // Fixed footer strings change only when the displayed
                    // minute/date changes, not on every provider heartbeat.
                    cached.stamp.as_ref().map(|(_, label, full)| (label, full)),
                    cached.image.as_ref().map(iced::widget::image::Handle::id),
                    cached.image_source.is_some(),
                    self.preview_requested(item),
                    cached.image_wait.is_some(),
                    cached.image_unavailable,
                    cached.image_unreadable,
                )
            })
            .hash(hasher);
        // A running or failed change draws its cards in its step, again as
        // their patches are read and styled in the background.
        if let Some(cached) = cached.filter(|cached| !cached.edits.is_empty()) {
            (self.syntax_theme, cached.edit_previews(self.syntax_theme)).hash(hasher);
        }
        // What a Markdown image draws lives with the conversation, so a
        // preview that finished decoding redraws the row showing it.
        if cached.is_some_and(CachedItem::shows_figures) {
            self.figures.version().hash(hasher);
        }
        // So does a page card, as its preview arrives.
        for page in cached
            .and_then(|cached| cached.coordination.as_ref())
            .into_iter()
            .flat_map(|coordinated| coordinated.shown_pages())
        {
            self.page_previews.revisions(page.id).hash(hasher);
        }
        // An agent's report says how the agent stands now, so it tracks that
        // agent, and which agent its sender names. A heading that names its
        // sender as this conversation lists it changes when the listing does.
        // Nothing else a delivery says depends on either.
        if let ItemContent::Delivery {
            from,
            sender,
            summary,
            ..
        } = &item.content
            && from.is_empty()
            && !sender.is_empty()
        {
            if delivery_names_agent(from, sender, summary) {
                if let Some(agent) = self.subagent(sender) {
                    self.hash_agent_state(agent, hasher);
                }
                std::sync::Arc::as_ptr(&self.agent_addresses).hash(hasher);
            }
            self.listed_agent_name(sender).hash(hasher);
        }
        // A coordinating step names agents by what this conversation calls
        // them, links their transcripts while it lists them, tells how those
        // it left in the background are doing, and remembers which of its
        // parts the reader unfolded.
        if !cached.is_some_and(|cached| cached.coordination.is_some()) {
            return false;
        }
        let mut unfolded: Vec<&str> = self
            .unfolded
            .iter()
            .filter(|key| {
                key.strip_prefix(row_cache_key(&self.parent_cache_keys, item))
                    .is_some_and(|part| part.starts_with('#'))
            })
            .map(String::as_str)
            .chain(self.row_unfolded_parts(item))
            .collect();
        unfolded.sort_unstable();
        unfolded.hash(hasher);
        // A launch's open detail holds what its agent reported.
        self.folded_report(item)
            .map(|(report, reported)| (&report.id, reported.token, reported.revision))
            .hash(hasher);
        true
    }

    /// Whether the next row continues this message's displayed prose.
    fn prose_continues(&self, index: usize, slot: turn::Slot) -> bool {
        self.selected_subagent.is_none()
            && slot != turn::Slot::Thinking
            && self.prose_layout.continuations.contains_key(&(index + 1))
    }

    /// The room a prose row leaves under it for its hover actions. A
    /// coordination row carries its actions in its context menu instead.
    fn prose_action_footer(&self, item: &chat::Item, cached: &CachedItem, slot: turn::Slot) -> f32 {
        if slot == turn::Slot::Thinking
            && !(self.row_expanded(item)
                && cached
                    .reasoning
                    .as_ref()
                    .is_some_and(|preview| !preview.first.is_empty()))
        {
            return 0.0;
        }
        if matches!(item.content, ItemContent::Text { .. }) {
            MESSAGE_ACTION_FOOTER
        } else {
            0.0
        }
    }

    /// One row of an exchange, drawing `part` of it.
    fn turn_part_view(
        &self,
        turn: &turn::Turn,
        part: TurnPart,
        settings: markdown::Settings,
    ) -> Element<'static, Message> {
        let _stage = chat_stage::scope(Stage::TurnBuild);
        let items = &self.snapshot.items;
        let placed = |index: usize| {
            let item = items.get(index)?;
            Some((
                item,
                self.cache
                    .get(row_cache_key(&self.parent_cache_keys, item))?,
            ))
        };
        match part {
            TurnPart::Prompt(index) => {
                let Some(item) = items.get(index) else {
                    return widget::Space::new().into();
                };
                let body = match (
                    &item.content,
                    self.cache.get(row_cache_key(&self.parent_cache_keys, item)),
                ) {
                    // Never in the user's own bubble.
                    (ItemContent::Delivery { .. }, Some(cached)) => {
                        self.delivery_view(item, cached, settings)
                    }
                    _ => self.prompt_view(item),
                };
                scroll::item(&item.id, body)
            }
            TurnPart::Steps => {
                // Turns with at most one visible work step (outside message
                // runs and the live hidden-thinking `strip_stands_for_step`
                // placeholder) render their visible thoughts, single work step,
                // and non-leading hidden-thinking pauses flat on the timeline
                // in chronological order — never wrapped in a collapsible group
                // strip that would have an empty title or repeat the lone step.
                if self.flat_steps(turn) {
                    let mut first_id: Option<&str> = None;
                    let mut rows: Vec<Element<'static, Message>> =
                        Vec::with_capacity(turn.steps.len() + turn.pauses.len());
                    let mut pauses = self.flat_pauses(turn).peekable();
                    let mut push_pauses =
                        |rows: &mut Vec<Element<'static, Message>>, before: usize| {
                            while let Some(pause) = pauses.next_if(|pause| pause.after <= before) {
                                rows.push(pause_text_line(pause.millis));
                            }
                        };
                    for (at, placed_step) in turn.steps.iter().enumerate() {
                        push_pauses(&mut rows, at);
                        let Some((item, cached)) = placed(placed_step.index) else {
                            continue;
                        };
                        if self.omitted_from_strip(item) {
                            continue;
                        }
                        if first_id.is_none() {
                            first_id = Some(item.id.as_str());
                        }
                        let row = if placed_step.slot == turn::Slot::Thinking {
                            self.text_view(
                                placed_step.index,
                                item,
                                cached,
                                turn::Slot::Thinking,
                                settings,
                            )
                        } else {
                            self.lone_step_view(turn, item, cached, settings)
                        };
                        rows.push(scroll::item(&item.id, row));
                    }
                    push_pauses(&mut rows, turn.steps.len());
                    let body: Element<'static, Message> = match rows.len() {
                        0 => return widget::Space::new().into(),
                        1 => rows.pop().unwrap(),
                        _ => widget::column::with_children(rows)
                            .spacing(step::GAP_XS)
                            .width(Length::Fill)
                            .into(),
                    };
                    return match first_id {
                        Some(id) => widget::container(body).id(scroll::steps_id(id)).into(),
                        None => body,
                    };
                }
                let strip = self.step_strip(turn, || {
                    let mut rows = Vec::with_capacity(turn.steps.len() + turn.pauses.len());
                    let mut pauses = turn.pauses.iter().peekable();
                    // Thinking with nothing to read is listed where it fell
                    // among the steps, as a line of its own.
                    let mut think = |rows: &mut Vec<_>, before: usize| {
                        while let Some(pause) = pauses.next_if(|pause| pause.after <= before) {
                            if let Some(item) = items.get(pause.index) {
                                rows.push(pause_row(&item.id, pause.millis));
                            }
                        }
                    };
                    for (at, placed_step) in turn.steps.iter().enumerate() {
                        think(&mut rows, at);
                        let Some((item, cached)) = placed(placed_step.index) else {
                            continue;
                        };
                        if self.omitted_from_strip(item) {
                            continue;
                        }
                        let key = if self.colliding_row_ids.contains(&item.id) {
                            selection::logical_identity(&item.id, &[9, placed_step.index as u32])
                        } else {
                            selection::logical_identity(&item.id, &[9])
                        };
                        let revision = {
                            use std::hash::{Hash, Hasher};
                            let mut revision = crate::fingerprint::hasher();
                            (
                                cached.revision,
                                self.row_owners.identity(item),
                                self.row_expanded(item),
                                self.stopped_turn_caption(item),
                                cached
                                    .coordination
                                    .as_deref()
                                    .filter(|coordinated| coordinated.is_card())
                                    .map(|coordinated| self.card_disclosure(item, coordinated)),
                            )
                                .hash(&mut revision);
                            revision.finish()
                        };
                        // Header elements are cheap owned metadata; only a
                        // mounted row creates their widget tree and geometry.
                        // A message keeps the row it has alone, its
                        // recipient and how it stands.
                        let row = match cached.coordination.as_deref() {
                            // A thought among the steps is drawn as one
                            // among prose is, folded to its first line.
                            _ if placed_step.slot == turn::Slot::Thinking => self.text_view(
                                placed_step.index,
                                item,
                                cached,
                                turn::Slot::Thinking,
                                settings,
                            ),
                            Some(coordinated) if turn.messages => {
                                self.coordination_card(item, cached, coordinated, settings)
                            }
                            _ => self.step_view(item, cached, settings),
                        };
                        let id = item.id.clone();
                        // A card draws a row for each step its command
                        // took, whether a message run or a mixed card.
                        let lines = cached
                            .coordination
                            .as_deref()
                            .filter(|coordinated| turn.messages || coordinated.is_card())
                            .map_or(1, Coordinated::rows);
                        let mut row = virtualized::Row::once(
                            key,
                            revision,
                            lines as f32 * (TIMELINE_ROW + step::GAP_XS),
                            Some(scroll::item_id(&id)),
                            // The air above each row, so the strip's
                            // rows keep the pitch of the rows around
                            // it at both of its ends.
                            move || {
                                widget::container(scroll::item(&id, row))
                                    .padding(iced::Padding::ZERO.top(step::GAP_XS))
                                    .into()
                            },
                        );
                        row.anchor = true;
                        rows.push(row);
                    }
                    think(&mut rows, turn.steps.len());
                    rows
                });
                // One measured strip supplies aliases for folded steps;
                // expanded rows below it supply their own, more precise item
                // bounds.
                match self
                    .strip_steps(turn)
                    .first()
                    .and_then(|step| items.get(step.index))
                {
                    Some(item) => widget::container(strip)
                        .id(scroll::steps_id(&item.id))
                        .into(),
                    None => strip,
                }
            }
            TurnPart::Card(prose) | TurnPart::Prose(prose) => {
                let slot = turn.prose[prose].slot;
                let Some((item, cached)) = placed(turn.prose[prose].index) else {
                    return widget::Space::new().into();
                };
                let body = match (&cached.coordination, &item.content) {
                    (Some(coordinated), _) if part == TurnPart::Card(prose) => {
                        self.coordination_card(item, cached, coordinated, settings)
                    }
                    // A thought is a row of the timeline, whose glyph sits
                    // where the words around it start.
                    (_, ItemContent::Text { .. }) if slot == turn::Slot::Thinking => {
                        self.text_view(turn.prose[prose].index, item, cached, slot, settings)
                    }
                    (_, ItemContent::Text { .. }) => step::on_timeline_edge(self.text_view(
                        turn.prose[prose].index,
                        item,
                        cached,
                        slot,
                        settings,
                    )),
                    (_, ItemContent::Image { .. }) => {
                        step::on_timeline_edge(self.image_preview(item, cached))
                    }
                    // Anything else in the answer slot is a step the grouping
                    // did not recognize, drawn the way a step is.
                    _ => self.step_view(item, cached, settings),
                };
                scroll::item(&item.id, body)
            }
            TurnPart::Edits => self.turn_edits_view(turn),
            TurnPart::Gallery { prompt, .. } => {
                let pictures = self.turn_gallery(turn, part);
                let gallery = self.gallery_view(&pictures, prompt);
                // The reader's own pictures are on their side, as their words
                // are; the agent's start where its words do.
                let gallery = if prompt {
                    gallery
                } else {
                    step::on_timeline_edge(gallery)
                };
                scroll::item(&pictures[0].id, gallery)
            }
        }
    }

    /// About how tall a gallery row of `turn` is in a column `content_width`
    /// wide, before it is drawn.
    fn gallery_estimate(&self, turn: &turn::Turn, part: TurnPart, content_width: f32) -> f32 {
        let from_reader = matches!(part, TurnPart::Gallery { prompt: true, .. });
        gallery_height(&self.turn_gallery(turn, part), content_width, from_reader)
    }

    /// `pictures`, one after another from one sender, as one gallery. The
    /// reader's own are in the bubble one alone would have, on their side.
    fn gallery_view(
        &self,
        pictures: &[&chat::Item],
        from_reader: bool,
    ) -> Element<'static, Message> {
        let gallery = self.image_tiles(pictures);
        if from_reader {
            widget::container(user_bubble(gallery, true, false))
                .align_x(Alignment::End)
                .width(Length::Fill)
                .into()
        } else {
            gallery
        }
    }

    /// The snapshot indices of the pictures a gallery row of `turn` draws, in
    /// order.
    fn turn_gallery_indices(turn: &turn::Turn, part: TurnPart) -> Vec<usize> {
        let TurnPart::Gallery { prompt, start, len } = part else {
            return Vec::new();
        };
        if prompt {
            turn.prompt[start..start + len].to_vec()
        } else {
            turn.prose[start..start + len]
                .iter()
                .map(|placed| placed.index)
                .collect()
        }
    }

    /// The pictures a gallery row of `turn` draws, in order.
    fn turn_gallery<'a>(&'a self, turn: &turn::Turn, part: TurnPart) -> Vec<&'a chat::Item> {
        let items = &self.snapshot.items;
        Self::turn_gallery_indices(turn, part)
            .into_iter()
            .filter_map(|index| items.get(index).map(|item| &**item))
            .collect()
    }

    /// What to call an attachment the reader just sent.
    ///
    /// A file has a name, and the name is all the reader needs: the directories
    /// above it are the ones they were just browsing. An inline attachment has
    /// no name at all, because its "path" is the payload itself, so the tail of
    /// it is base64 and the provider's description is the only thing that reads
    /// as a label.
    fn attachment_label<'a>(path: &'a str, description: &'a str) -> &'a str {
        if !path.starts_with("data:")
            && let Some(name) = path.rsplit('/').next().filter(|name| !name.is_empty())
        {
            return name;
        }
        if description.is_empty() {
            "Attachment"
        } else {
            description
        }
    }

    /// Why something tried in this pane didn't happen, at the composer
    /// where it was tried. It is a note about that try rather than about the
    /// conversation, so it leaves the turn's outcome and the timeline alone.
    ///
    /// Without one, a draft whose provider isn't installed says so, before
    /// it is tried. That follows Accounts, so it has nothing to dismiss.
    fn composer_note_view(
        &self,
        provider_note: Option<String>,
        can_copy_draft: bool,
    ) -> Option<Element<'_, Message>> {
        let (mut note, dismiss): (Cow<'_, str>, _) = match self.composer_note() {
            Some(note) => (note.into(), true),
            None => (provider_note?.into(), false),
        };
        let copy_draft = if note != ANTIGRAVITY_NEW_CHAT_NOTE {
            None
        } else if can_copy_draft {
            Some(
                crate::ui_controls::button::secondary("Copy draft to new chat")
                    .on_press(action(Action::NewChatOnAvailableAccount(self.target)))
                    .into(),
            )
        } else {
            note = ANTIGRAVITY_ORIGINAL_HOME_NOTE.into();
            None
        };
        let notice = widget::row::with_children(
            [
                crate::ui_controls::passive_icon(Icon::Warning, design::COMPACT_ICON_SIZE),
                design::caption(note)
                    .live(if dismiss { Live::Polite } else { Live::Off })
                    .class(cosmic::theme::Text::Custom(design::warning_text))
                    .wrapping(iced::widget::text::Wrapping::Word)
                    .width(Length::Fill)
                    .into(),
            ]
            .into_iter()
            .chain(dismiss.then(|| {
                small_icon(
                    Icon::Close,
                    "Dismiss",
                    Action::DismissComposerNote(self.target),
                )
            })),
        )
        .spacing(step::GAP_S)
        .align_y(Alignment::Center);
        let content: Element<'_, Message> = match copy_draft {
            Some(copy_draft) => widget::column::with_children([notice.into(), copy_draft])
                .spacing(step::GAP_XS)
                .into(),
            None => notice.into(),
        };
        Some(
            widget::container(content)
                .width(Length::Fill)
                .padding(step::GAP_S)
                .class(design::surface(
                    Some(design::sunken),
                    [design::RADIUS_M, design::RADIUS_M, 0.0, 0.0],
                    false,
                ))
                .into(),
        )
    }

    /// Says, where the queue was, that what a provider which did not come
    /// back was holding is now the reader's draft, and was not sent again.
    fn restored_waiting_notice(&self) -> Option<Element<'_, Message>> {
        let restored = self.restored_waiting?;
        let text = restored.caption();
        Some(
            widget::container(
                widget::row::with_children(vec![
                    crate::ui_controls::passive_icon(Icon::History, design::COMPACT_ICON_SIZE),
                    design::caption(text).width(Length::Fill).into(),
                    small_icon(
                        Icon::Close,
                        "Dismiss",
                        Action::DismissRestoredWaiting(self.target),
                    ),
                ])
                .spacing(step::GAP_S)
                .align_y(Alignment::Center),
            )
            .width(Length::Fill)
            .padding(step::GAP_S)
            .class(design::surface(
                Some(design::sunken),
                [design::RADIUS_M, design::RADIUS_M, 0.0, 0.0],
                false,
            ))
            .into(),
        )
    }

    /// The messages waiting to be sent, docked on the composer.
    ///
    /// One list whoever holds a message - the provider's own queue or this
    /// chat, for a provider without one - because a reader asks the same of
    /// each: what is waiting, when it goes, and how to change their mind. A
    /// row is a glance rather than the message, so the list stays a list at
    /// a hundred entries; revising one takes it back into the composer, the
    /// one place that edits text and files.
    ///
    /// While the pane is `transitioning` its entries stay listed, but nothing
    /// in them can be pressed, as for the composer's other controls: the
    /// conversation takes no change then.
    fn queue_view(&self, transitioning: bool) -> Option<Element<'_, Message>> {
        let target = self.target;
        let caps = &self.snapshot.capabilities;
        let available = !transitioning && !self.disconnected && !self.provider_stopped();
        let control = |name, label: &'static str, enabled: bool, message: Action| {
            crate::ui_controls::icon_button(name, label)
                .compact()
                .on_press_maybe(enabled.then(|| action(message)))
                .tone(crate::design::Tone::Themed(crate::design::muted_icon_color))
                .into()
        };
        let copy = |text: &str, source: QueueCopy| {
            (!text.is_empty()).then(|| {
                small_icon(
                    Icon::Copy,
                    "Copy queued message",
                    Action::CopyQueued(target, source),
                )
            })
        };
        let mut rows = Vec::new();
        let held = self.queue_held();
        let send_now = self.send_now_standing();
        let compacting = self.waiting_for_compaction();
        for queued in &self.snapshot.queued_messages {
            if self.queue_taken_back(&queued.id) {
                continue;
            }
            let entry = QueueEntry::Provider(queued.id.clone());
            let recalling = self.is_recalling(&queued.id);
            let available = available && !recalling;
            let preview = self
                .provider_queue
                .borrow_mut()
                .get(&self.snapshot, &queued.id);
            let mut controls: Vec<Element<'_, Message>> = preview
                .as_ref()
                .and_then(|preview| {
                    copy(
                        &queued.text,
                        QueueCopy::Provider(Arc::downgrade(preview), queued.id.clone()),
                    )
                })
                .into_iter()
                .collect();
            // Already sent, it can only be copied.
            let with_agent = queued.delivery == chat::QueueDelivery::WithAgent;
            if caps.queue_remove && !with_agent {
                // An entry the composer cannot hold whole keeps the control,
                // so its absence is not left to be wondered at.
                controls.push(if queued.editable {
                    control(
                        Icon::Edit,
                        "Take back to edit",
                        available,
                        Action::TakeBackQueued(target, Some(entry.clone())),
                    )
                } else {
                    control(
                        Icon::Edit,
                        "Too large or too rich to edit here; it can still be removed",
                        false,
                        Action::TakeBackQueued(target, Some(entry.clone())),
                    )
                });
            }
            if caps.queue_start && !with_agent {
                controls.push(control(
                    Icon::ChevronUp,
                    if held {
                        "Send this now"
                    } else {
                        "Send next, ahead of the rest"
                    },
                    available,
                    Action::Command(
                        target,
                        Command::StartQueued {
                            id: queued.id.clone(),
                        },
                    ),
                ));
            }
            if caps.queue_remove && !with_agent {
                controls.push(control(
                    Icon::Close,
                    "Remove from the queue",
                    available,
                    Action::RemoveQueued(target, entry),
                ));
            }
            rows.push(QueueRow {
                timing: QueueTiming::of_provider_message(
                    queued.delivery,
                    recalling,
                    held,
                    send_now,
                    compacting,
                ),
                text: preview.as_ref().map_or_else(
                    || Cow::Borrowed("Message…"),
                    |preview| Cow::Owned(preview.preview.to_string()),
                ),
                attachments: &queued.attachments,
                controls,
            });
        }
        // A message on its way to the provider's queue, or to steer the
        // turn, joins the list at once; the provider's own listing replaces
        // it once it has the message.
        for unconfirmed in self
            .commands
            .unconfirmed()
            .iter()
            .filter(|unconfirmed| !unconfirmed.outgoing.in_transcript())
        {
            let outgoing = &unconfirmed.outgoing;
            let retry = self.can_retry(unconfirmed);
            rows.push(QueueRow {
                timing: QueueTiming::Unconfirmed(retry),
                text: outgoing.preview.as_str().into(),
                attachments: &outgoing.prompt.attachments,
                controls: copy(
                    outgoing.prompt.text(),
                    QueueCopy::Initial(Arc::downgrade(&outgoing.prompt.source)),
                )
                .into_iter()
                .chain(self.unconfirmed_controls(outgoing.delivery, retry))
                .collect(),
            });
        }
        // One the provider took goes when its own listing says; until that
        // listing has it, when it was asked to.
        let leaving = self
            .commands
            .accepted()
            .map(|outgoing| (outgoing, true))
            .chain(self.commands.unsent().map(|outgoing| (outgoing, false)));
        for (outgoing, taken) in leaving.filter(|(outgoing, _)| !outgoing.in_transcript()) {
            rows.push(QueueRow {
                timing: match outgoing.mode {
                    _ if !taken => QueueTiming::Leaving,
                    PromptMode::Steer if compacting => QueueTiming::AfterCompaction,
                    PromptMode::Steer => QueueTiming::NextStep,
                    _ => QueueTiming::NextTurn,
                },
                text: outgoing.preview.as_str().into(),
                attachments: &outgoing.prompt.attachments,
                controls: copy(
                    outgoing.prompt.text(),
                    QueueCopy::Initial(Arc::downgrade(&outgoing.prompt.source)),
                )
                .into_iter()
                .collect(),
            });
        }
        for followup in &self.followups {
            let entry = QueueEntry::Local(followup.id);
            let sending = self.followup_sending(followup.id);
            rows.push(QueueRow {
                timing: if sending {
                    QueueTiming::Leaving
                } else {
                    QueueTiming::NextTurn
                },
                text: followup.preview.as_str().into(),
                attachments: &followup.attachments,
                controls: copy(&followup.text, QueueCopy::Local(followup.id))
                    .into_iter()
                    .chain([
                        control(
                            Icon::Edit,
                            "Take back to edit",
                            !sending && !transitioning,
                            Action::TakeBackQueued(target, Some(entry.clone())),
                        ),
                        control(
                            Icon::Close,
                            "Remove from the queue",
                            !sending && !transitioning,
                            Action::RemoveQueued(target, entry),
                        ),
                    ])
                    .collect(),
            });
        }
        debug_assert_eq!(rows.is_empty(), self.queue_is_empty());
        if rows.is_empty() {
            return None;
        }
        let count = rows.len();
        let (label, status) = self.queue_heading(count);
        // "Sending…" is the one thing about the queue a reader can't see
        // from its rows.
        let status = match (status, self.queue_sending()) {
            (Some(status), true) if !status.ends_with("sending now…") => {
                Some(format!("{status} · Sending…"))
            }
            (None, true) => Some("Sending…".to_owned()),
            (status, _) => status,
        };
        let collapsed = self.queue_collapsed;
        // Folded, the queue still says when a message needs the reader: one
        // the agent never confirmed waits for a retry or a dismissal.
        let unconfirmed = rows
            .iter()
            .filter(|row| matches!(row.timing, QueueTiming::Unconfirmed(_)))
            .count();
        let status = match (collapsed && unconfirmed > 0, status) {
            (true, Some(status)) => Some(format!("{status} · {unconfirmed} not confirmed")),
            (true, None) => Some(format!("{unconfirmed} not confirmed")),
            (false, status) => status,
        };
        let toggle = widget::button::custom(
            widget::row::with_children(vec![
                crate::ui_controls::passive_icon(
                    if collapsed {
                        Icon::ChevronRight
                    } else {
                        Icon::ChevronDown
                    },
                    design::COMPACT_ICON_SIZE,
                ),
                design::body(label)
                    .font(design::heading_font())
                    .wrapping(iced::widget::text::Wrapping::None)
                    .into(),
                queue_count_badge(count),
            ])
            .spacing(step::GAP_S)
            .align_y(Alignment::Center),
        )
        .name(if collapsed {
            "Show the queue"
        } else {
            "Hide the queue"
        })
        .description(self.queue_title(count))
        .class(crate::ui_controls::button::quiet_class())
        .padding([0.0, step::GAP_XS])
        .height(design::DENSE_ROW_HEIGHT)
        .on_press(action(Action::ToggleQueue(target)));
        let mut header: Vec<Element<'_, Message>> = vec![toggle.into()];
        header.push(match status {
            Some(status) => crate::ui_controls::FadeText::caption(status)
                .width(Length::Fill)
                .into(),
            None => iced::widget::Space::new().width(Length::Fill).into(),
        });
        header.extend(self.send_now_control(transitioning));
        let header: Element<'_, Message> = widget::row::with_children(header)
            .align_y(Alignment::Center)
            .spacing(step::GAP_S)
            .into();
        let mut panel: Vec<Element<'_, Message>> = vec![header];
        if !collapsed {
            // Waiting for the next step or the next turn is what the queue
            // is; a row says which only while it holds both.
            let mixed = rows.iter().any(|row| row.timing == QueueTiming::NextStep)
                && rows.iter().any(|row| row.timing == QueueTiming::NextTurn);
            let mut list: Vec<Element<'_, Message>> = Vec::with_capacity(2 * rows.len());
            for (index, row) in rows.into_iter().enumerate() {
                // Messages are told apart by a hairline between them, not
                // a glyph on each.
                if index > 0 {
                    list.push(queue_hairline());
                }
                let marked = row.timing.marked(mixed);
                list.push(queue_row(row, marked));
            }
            if self.snapshot.queued_messages.len() == chat::QueuedMessage::LIMIT {
                list.push(
                    widget::container(design::caption("Showing the first 128 queued messages"))
                        .padding([step::GAP_XS, step::GAP_S])
                        .into(),
                );
            }
            // The list runs to the panel's foot, its inset scrolling with
            // it, so a row passing the foot fades into the composer rather
            // than stopping short of it.
            panel.push(
                widget::container(crate::interaction::overflow_fade_y(
                    widget::scrollable(
                        widget::column::with_children(list)
                            .padding(design::with_vertical_rail(iced::Padding::ZERO)),
                    )
                    .id(card_control_id(self.target.card, "chat-queue"))
                    .direction(iced::widget::scrollable::Direction::Vertical(
                        design::scrollbar(),
                    ))
                    .height(Length::Shrink),
                    design::raised,
                ))
                .max_height(QUEUE_CEILING)
                .into(),
            );
        }
        // On the composer's own surface, inside its one outline, set off
        // from the draft below by a single rule.
        Some(
            widget::column![
                widget::column::with_children(panel)
                    .spacing(step::GAP_XS)
                    .padding(
                        iced::Padding::from([step::GAP_XS, step::GAP_S]).bottom(if collapsed {
                            step::GAP_XS
                        } else {
                            step::GAP_S
                        })
                    ),
                queue_hairline(),
            ]
            .width(Length::Fill)
            .into(),
        )
    }

    /// Whether item `id`'s own Copy is saying what its copy did.
    #[cfg(test)]
    pub(super) fn copy_note_shown(&self, id: &str) -> bool {
        self.copy_state(id, None).is_telling()
    }

    pub(super) fn row_copy_note_shown(&self, item: &chat::Item) -> bool {
        self.row_copy_state(item, None).is_telling()
    }

    pub(super) fn message_copy(&self, item: &chat::Item) -> Element<'static, Message> {
        let state = self.row_copy_state(item, None);
        let mut controls = vec![small_icon(
            state.icon(),
            state.label("Copy this message"),
            if item.logical_copy_body().is_some()
                && !self
                    .coordination_for(item)
                    .is_some_and(|card| card.is_card())
            {
                Action::CopyMessage(
                    self.target,
                    self.row_target(item),
                    self.message_copy_source(item),
                )
            } else if let Some(source) = self.excerpted_output_source(item) {
                Action::CopyStep(self.target, self.row_target(item), CopyPart::Text, source)
            } else {
                Action::Copy(self.target, self.row_target(item), CopyPart::Text)
            },
        )];
        // What the copy did, beside the Copy that made it. It stands in for
        // the timestamp until it lapses.
        if let Some(said) = state.said() {
            controls.push(said);
        } else if let Some((at, stamp, full)) = self
            .presentation_cache()
            .get(self.cache_key(item))
            .and_then(|cached| cached.stamp.as_ref())
            && item.at == Some(*at)
        {
            controls.push(
                widget::tooltip(
                    design::body(stamp.clone())
                        .class(cosmic::theme::Text::Custom(design::timeline_text)),
                    design::caption(full.clone()),
                    widget::tooltip::Position::Top,
                )
                .into(),
            );
        }
        widget::row::with_children(controls)
            .spacing(step::GAP_XS)
            .align_y(Alignment::Center)
            .into()
    }

    /// What can be done about a message the agent never confirmed, sent
    /// under `key`: send it again, which delivers it at most once, where
    /// `retry` allows, or stop showing it.
    fn unconfirmed_controls<'a>(
        &self,
        key: chat::DeliveryKey,
        retry: bool,
    ) -> Vec<Element<'a, Message>> {
        let mut controls = Vec::new();
        if retry {
            controls.push(
                crate::ui_controls::icon_button(
                    Icon::Refresh,
                    "Send again. It won't arrive twice.",
                )
                .compact()
                .on_press(action(Action::RetryUnconfirmed(self.target, key)))
                .into(),
            );
        }
        controls.push(
            crate::ui_controls::icon_button(Icon::Close, "Stop showing this. It may still arrive.")
                .compact()
                .on_press(action(Action::DismissUnconfirmed(self.target, key)))
                .into(),
        );
        controls
    }

    /// A draft's first message while its conversation starts.
    ///
    /// It is drawn where it will be once sent, as the reader's own message,
    /// with what it is waiting on under it: sending it cleared the composer,
    /// and a message that vanished until the provider answered would read
    /// as lost.
    fn queued_view(&self, queued: &Queued) -> Element<'static, Message> {
        let waiting = if let Some(hold) = &queued.admission {
            hold.waiting().to_owned()
        } else if self.is_draft() || !self.snapshot.ready {
            format!("Starting {}…", family_label(self.session.launch.provider))
        } else {
            "Sending…".to_owned()
        };
        // Until the message itself is on its way it can still be taken back,
        // to be edited or sent somewhere else.
        let sending = self
            .commands
            .iter()
            .any(|pending| pending.queued == Some(super::QueuedStep::Prompt));
        self.local_prompt_view(
            &queued.prompt,
            LocalStatus::Waiting(waiting),
            Some(!sending),
        )
    }

    /// A message of the reader's this window holds until its conversation
    /// has it: a first message while its conversation starts, or one sent
    /// and not yet shown.
    ///
    /// It is drawn where it will be once sent, as the reader's own message,
    /// with what it is waiting on under it: sending it cleared the composer,
    /// and a message that vanished until the provider answered would read
    /// as lost. `take_back` offers to return it to the composer, enabled or
    /// not, where that can be done.
    fn local_prompt_view(
        &self,
        local: &super::prompt::LocalPrompt,
        status: LocalStatus,
        take_back: Option<bool>,
    ) -> Element<'static, Message> {
        // One message is prepared at a time; another, rarely, reads plain
        // until its turn.
        let prepared = self
            .local_prompt()
            .filter(|shown| Arc::ptr_eq(&shown.source, &local.source))
            .and(local.presentation.prepared.as_ref());
        let logical =
            selectable_prose::Logical::new(selection::logical_identity("queued-prompt", &[2]), 0);
        let body: Element<'static, Message> = if let Some(prepared) = prepared {
            let mut settings =
                design::markdown_settings(&cosmic::theme::active(), design::TEXT_TRANSCRIPT);
            settings.style.font = iced::Font::default();
            if prepared.full.len() > 2048 {
                let flow = local.presentation.flow.markdown_entry(
                    logical.identity,
                    prepared.full.clone(),
                    settings.style,
                );
                selectable_prose::flow_source(
                    settings.text_size,
                    settings.style.font,
                    self.target,
                    None,
                    logical,
                    flow,
                )
            } else {
                selectable_prose::logical_text(
                    prepared.full.spans(settings.style),
                    settings.text_size,
                    settings.style.font,
                    self.target,
                    None,
                    logical,
                )
            }
        } else {
            widget::text(prompt::preview(local.text()).0)
                .size(design::TEXT_TRANSCRIPT)
                .into()
        };
        let mut rows: Vec<Element<'static, Message>> = Vec::new();
        if !local.text().trim().is_empty() {
            rows.push(user_bubble(body, false, false));
        }
        // Its attachments read as they did in the composer: an image by its
        // chip, a file by its name.
        if !local.attachments.is_empty() {
            rows.push(
                widget::row::with_children(
                    local
                        .attachments
                        .iter()
                        .map(|attachment| {
                            let title = attachment_title(attachment);
                            if is_image_attachment(attachment) {
                                let source =
                                    attachment_source(attachment).filter(|source| *source != title);
                                image_chip(
                                    self.thumbnails.handle(&attachment.path),
                                    title,
                                    source,
                                    step::GAP_S,
                                )
                            } else {
                                design::caption(title).into()
                            }
                        })
                        .collect::<Vec<_>>(),
                )
                .spacing(step::GAP_S)
                .align_y(Alignment::Center)
                .wrap()
                .vertical_spacing(step::GAP_S)
                .into(),
            );
        }
        let mut controls = Vec::new();
        let mut status: Vec<Element<'static, Message>> = match status {
            LocalStatus::Waiting(waiting) => vec![
                crate::ui_controls::activity_spinner(
                    f32::from(design::COMPACT_ICON_SIZE),
                    design::accent_color,
                ),
                design::caption(waiting)
                    .live(Live::Polite)
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .into(),
            ],
            LocalStatus::Sent => vec![
                design::caption("Sent")
                    .live(Live::Polite)
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .into(),
            ],
            LocalStatus::Unconfirmed(key, retry) => {
                controls = self.unconfirmed_controls(key, retry);
                vec![crate::interaction::tooltip(
                    widget::row::with_children(vec![
                        crate::ui_controls::passive_icon(Icon::Warning, design::COMPACT_ICON_SIZE),
                        design::caption(UNCONFIRMED_LABEL)
                            .live(Live::Polite)
                            .class(cosmic::theme::Text::Custom(design::warning_text))
                            .into(),
                    ])
                    .spacing(step::GAP_XS)
                    .align_y(Alignment::Center),
                    unconfirmed_detail(retry),
                )]
            }
        };
        status.push(small_icon(
            Icon::Copy,
            // A message still to send is in the queue; one sent is the
            // reader's message like any other.
            if take_back.is_some() {
                "Copy queued message"
            } else {
                "Copy this message"
            },
            Action::CopyQueued(
                self.target,
                QueueCopy::Initial(Arc::downgrade(&local.source)),
            ),
        ));
        status.extend(controls);
        if let Some(enabled) = take_back {
            status.push(
                crate::ui_controls::icon_button(Icon::Undo, "Take the message back to edit it")
                    .compact()
                    .on_press_maybe(enabled.then(|| action(Action::CancelQueued(self.target))))
                    .into(),
            );
        }
        rows.push(
            widget::row::with_children(status)
                .spacing(step::GAP_XS)
                .align_y(Alignment::Center)
                .into(),
        );
        widget::column::with_children(rows)
            .spacing(step::GAP_XS)
            .align_x(Alignment::End)
            .width(Length::Fill)
            .into()
    }

    /// A user message's shown text, before its prepared form is ready: the
    /// text, whether it is an attachment, and whether it folds.
    fn prompt_text(&self, item: &chat::Item) -> (String, bool, bool) {
        if let ItemContent::Image {
            reference: Some(reference),
            ..
        } = &item.content
        {
            return (reference.label(), true, false);
        }
        let attachment = matches!(item.content, ItemContent::Image { .. });
        let text = match &item.content {
            ItemContent::Text { text, .. } => Cow::Borrowed(text.as_str()),
            ItemContent::Image {
                path, description, ..
            } => Cow::Borrowed(Self::attachment_label(path, description)),
            content => turn::step_label(content),
        };
        if attachment {
            (text.into_owned(), true, false)
        } else {
            let (preview, long) = prompt::preview(&text);
            (preview, false, long)
        }
    }

    /// The user's own message.
    ///
    /// Set on the accent wash and tucked to the right. That placement is what
    /// identifies the author without printing "You" above every message, and
    /// the narrower measure keeps a turn's opening findable when scrolling
    /// back.
    fn prompt_view(&self, item: &chat::Item) -> Element<'static, Message> {
        let prepared = self.prepared_prompt(item);
        let attachment = matches!(item.content, ItemContent::Image { .. });
        let image_text = self
            .prepared_literal(item)
            .and_then(literal_content::Content::image_prompt);
        // Pending cold/replaced sources show only their own bounded prefix.
        // Full literal text and catalog authority wait for the exact worker DTO.
        let (fallback, attachment, pending_long) = if attachment {
            (String::new(), true, false)
        } else if prepared.is_some() {
            (String::new(), false, false)
        } else {
            self.prompt_text(item)
        };
        let long = prepared.map_or(pending_long, |prompt| prompt.long);
        let expanded = self.row_expanded(item);
        let logical =
            selectable_prose::Logical::new(selection::logical_identity(&item.id, &[2]), 0);
        let body: Element<'static, Message> = if attachment {
            if let Some(path) = item.content.attached_file() {
                // A file the agent was handed by its path, such as a
                // spreadsheet: it has no picture, so its chip names it and
                // its type, and where it is waits for the pointer.
                let name = Path::new(path).file_name().map_or_else(
                    || path.to_owned(),
                    |name| name.to_string_lossy().into_owned(),
                );
                return self.attached_file_message(item, name, path.to_owned());
            }
            // Empty unowned paths also represent documents and refused image
            // receipts. Keep their descriptor instead of a generic read error.
            if let Some(cached) = self.presentation_cache().get(self.cache_key(item))
                && matches!(&item.content, ItemContent::Image { path, reference, .. }
                    if reference.is_some() || !path.is_empty())
            {
                self.image_preview(item, cached)
            } else {
                widget::row::with_children(vec![
                    widget::icon(Icon::Attachment.handle())
                        .size(design::COMPACT_ICON_SIZE)
                        .into(),
                    if let Some(text) = image_text {
                        prose::paragraph(
                            design::markdown_settings(
                                &cosmic::theme::active(),
                                design::TEXT_CAPTION,
                            ),
                            text,
                            self.target,
                            None,
                            Some(logical),
                            self.presentation_cache()
                                .get(self.cache_key(item))
                                .map(|cached| &cached.flow_cache),
                        )
                    } else if let ItemContent::Image {
                        reference: Some(reference),
                        ..
                    } = &item.content
                    {
                        design::caption(reference.label()).into()
                    } else {
                        design::caption("Loading attachment…").into()
                    },
                ])
                .spacing(step::GAP_XS)
                .align_y(Alignment::Center)
                .into()
            }
        } else {
            let text = if let Some(prompt) = prepared {
                let text = prompt.shown(expanded);
                let mut settings =
                    design::markdown_settings(&cosmic::theme::active(), design::TEXT_TRANSCRIPT);
                settings.style.font = iced::Font::default();
                if text.len() > 2048 {
                    let flow = self.presentation_cache()[self.cache_key(item)]
                        .flow_cache
                        .markdown_entry(logical.identity, text.clone(), settings.style);
                    selectable_prose::flow_source(
                        settings.text_size,
                        settings.style.font,
                        self.target,
                        None,
                        logical,
                        flow,
                    )
                } else {
                    selectable_prose::logical_text(
                        text.spans(settings.style),
                        settings.text_size,
                        settings.style.font,
                        self.target,
                        None,
                        logical,
                    )
                }
            } else {
                // This bounded nonselectable preview cannot certify a full
                // source/catalog before preparation accepts the current Item.
                widget::text(fallback).size(design::TEXT_TRANSCRIPT).into()
            };
            if long {
                widget::column::with_children(vec![
                    text,
                    disclosure::row(
                        if expanded { "Show less" } else { "Show more" }.to_owned(),
                        if expanded { "Show less" } else { "Show more" }.into(),
                        Icon::Chat,
                        None,
                        None,
                        Some(expanded),
                        Some(Action::Toggle(self.target, self.row_target(item))),
                    ),
                ])
                .spacing(step::GAP_S)
                .into()
            } else {
                text
            }
        };
        let message = user_bubble(body, attachment, long);
        widget::container(message_actions(
            message,
            self.message_copy(item),
            Alignment::End,
            self.row_copy_note_shown(item),
        ))
        .align_x(Alignment::End)
        .width(Length::Fill)
        .into()
    }

    /// A file the reader attached that the provider was handed by its path,
    /// as its chip, where the reader's own messages are; its path shows on
    /// hover. The chip opens the file with the application the system
    /// opens it with.
    fn attached_file_message(
        &self,
        item: &chat::Item,
        name: String,
        path: String,
    ) -> Element<'static, Message> {
        let open = crate::interaction::a11y_target(
            widget::button::custom(file_chip_face(&name, step::GAP_S))
                .name(name.clone())
                .class(crate::ui_controls::sunken_control_style())
                .padding(0)
                .on_press(action(Action::OpenAttachedFile(
                    self.target,
                    self.row_target(item),
                ))),
        );
        let chip = crate::interaction::tooltip(
            crate::ui_controls::owned(self.row_target(item), open),
            path,
        );
        widget::container(message_actions(
            chip,
            self.message_copy(item),
            Alignment::End,
            self.row_copy_note_shown(item),
        ))
        .align_x(Alignment::End)
        .width(Length::Fill)
        .into()
    }

    /// A delivery's heading as the person reads it, which its row, tooltip
    /// and Copy all say. A summary that only repeats the body is left out.
    /// A sender the provider addresses only by a task or agent ID, with no
    /// summary to describe it, is named as this conversation lists that
    /// agent, or else as another agent: the ID itself means nothing to the
    /// person and is never shown.
    pub(super) fn delivery_heading(
        &self,
        kind: chat::DeliveryKind,
        from: &str,
        sender: &str,
        summary: &str,
        body: &str,
    ) -> String {
        let summary = if !body.is_empty() && body.trim() == summary.trim() {
            ""
        } else {
            summary
        };
        if from.is_empty() && summary.is_empty() && !sender.is_empty() {
            let name = self.listed_agent_name(sender);
            return chat::delivery_heading(kind, name.as_deref().unwrap_or_default(), "", "");
        }
        chat::delivery_heading(kind, from, sender, summary)
    }

    /// How a delivery's one line reads: its title, the outcome its badge
    /// gives, whether that is a failure, its glyph and the whole heading for
    /// its tooltip and accessible name. `first` is the heading's first line.
    ///
    /// Only explicit command and report outcomes are errors; a peer's prose
    /// mentioning a failure is ordinary delivered content. A report from an
    /// agent this conversation lists says how the agent stands now, as its
    /// row and tab do, so that a report it sent before it went on waiting for
    /// its own work, or that a later run settled otherwise, contradicts
    /// neither.
    fn delivery_outcome<'a>(
        &self,
        kind: chat::DeliveryKind,
        monitor: bool,
        stopped: bool,
        from: &str,
        sender: &str,
        first: &'a str,
        heading: &str,
    ) -> DeliveryOutcome<'a> {
        let notice = kind == chat::DeliveryKind::Notice && !monitor;
        let command = notice.then(|| turn::command_outcome(first)).flatten();
        // An agent that ended with nothing to report, or whose result is
        // shown elsewhere, arrives as a notice under a report's heading, and
        // reads as one. A monitor's event is not a report, whatever it says.
        let report = match kind {
            chat::DeliveryKind::Report => true,
            chat::DeliveryKind::Notice => notice && command.is_none(),
            _ => false,
        }
        .then(|| delivery_report_outcome(from, first))
        .flatten();
        let agent = report
            .and_then(|_| (!sender.is_empty()).then(|| self.subagent(sender)))
            .flatten();
        let failed = match agent {
            Some(agent) => agent.status == chat::ToolStatus::Failed,
            None => {
                (notice && delivery_command_failed(heading))
                    || report.is_some_and(|(_, outcome)| outcome == "failed")
            }
        };
        // Where a turn was stopped is marked as other stopped work is, by a
        // still mark unlike the Stop control. A report keeps its kind's
        // glyph, and says how its agent stands beside its time.
        let glyph = if failed {
            Icon::Error
        } else if stopped {
            Icon::Ended
        } else if notice && turn::command_outcome(heading).is_some() {
            Icon::Terminal
        } else if kind == chat::DeliveryKind::Notice && report.is_none() {
            // An agent's notice reads as its report, under a report's glyph.
            Icon::Attention
        } else {
            Icon::Chat
        };
        let (title, outcome) = match (command, report, agent) {
            (Some((title, outcome)), ..) => (title, Some(Cow::Borrowed(outcome))),
            (None, Some((title, _)), Some(agent)) => (
                title,
                Some(Cow::Owned(lowercase_initial(
                    self.native_child_status(agent),
                ))),
            ),
            (None, Some((title, outcome)), None) => (title, Some(Cow::Borrowed(outcome))),
            (None, None, _) => (first, None),
        };
        let (mark, detail) = match (command, report, agent) {
            (Some((_, outcome)), ..) => command_mark(outcome),
            (None, _, Some(agent)) => agent_mark(agent, self.agent_work.get(&agent.id)),
            (None, Some((_, "finished")), None) => (Some(disclosure::Mark::Finished), None),
            (None, Some((_, "was stopped")), None) => (Some(disclosure::Mark::Stopped), None),
            _ => (None, None),
        };
        // Its tooltip and accessible name say it in the same words, and keep
        // what the report said where the agent has since moved on.
        let heading = match (agent, report, &outcome) {
            (Some(_), Some((_, reported)), Some(now)) => {
                let rest = &heading[first.len()..];
                // "was stopped" reads as it was said; "finished" was reported.
                let word = reported.strip_prefix("was ");
                if word.unwrap_or(reported) == now {
                    format!("{title} {now}{rest}")
                } else if word.is_some() {
                    format!("{title} {reported} · now {now}{rest}")
                } else {
                    format!("{title} reported {reported} · now {now}{rest}")
                }
            }
            _ => heading.to_owned(),
        };
        DeliveryOutcome {
            title,
            outcome,
            failed,
            glyph,
            mark,
            detail,
            heading,
            report: report.is_some(),
        }
    }

    /// A delivery stays at the point where it prompted the next reply. The
    /// one-line disclosure names its source or outcome; literal notice output
    /// and full reports are available on demand.
    fn delivery_view(
        &self,
        item: &chat::Item,
        cached: &CachedItem,
        settings: markdown::Settings,
    ) -> Element<'static, Message> {
        let ItemContent::Delivery {
            kind,
            from,
            sender,
            summary,
            body,
        } = &item.content
        else {
            return self.prompt_view(item);
        };
        if step::is_compaction_notice(&item.content) {
            return self.compaction_divider_view(item, cached, settings);
        }
        let expanded = self.row_expanded(item);
        let notice = if *kind == chat::DeliveryKind::Notice {
            let Some(notice) = self
                .prepared_literal(item)
                .and_then(literal_content::Content::notice)
            else {
                return design::caption("Loading notice…").into();
            };
            Some(notice)
        } else {
            None
        };
        let stopped = self.stopped_turn_caption(item);
        let heading = if let Some(caption) = stopped {
            caption.to_owned()
        } else {
            notice.map_or_else(
                || self.delivery_heading(*kind, from, sender, summary, body),
                |notice| notice.summary.plain().to_string(),
            )
        };
        let (first, remainder) = heading
            .split_once(['\r', '\n'])
            .map_or((heading.as_str(), ""), |(first, rest)| {
                (first, rest.trim_start_matches(['\r', '\n']))
            });
        let monitor = delivery_monitor(*kind, summary);
        let has_body = delivery_has_body(notice, body, remainder);
        let DeliveryOutcome {
            title,
            outcome: _,
            failed,
            glyph,
            mark,
            detail,
            mut heading,
            report,
        } = self.delivery_outcome(
            *kind,
            monitor,
            stopped.is_some(),
            from,
            sender,
            first,
            &heading,
        );
        // An agent's report is told by its glyph and outcome, so its row
        // names the agent as every row of the timeline does, in the row's
        // own words, without the "Agent" and quotes the provider's heading
        // wraps it in.
        let headline = match report
            .then(|| delivery_report_name(title, &mut heading))
            .flatten()
        {
            Some(name) => disclosure::Headline::Line {
                kept: name.clone(),
                text: name,
            },
            // Open, the message itself is beneath its row.
            None => (stopped.is_none() && remainder.is_empty() && !expanded)
                .then(|| {
                    delivery_message_line(
                        *kind,
                        title,
                        summary,
                        body,
                        cached.message_preview.as_deref(),
                    )
                })
                .flatten()
                .unwrap_or_else(|| disclosure::Headline::Text(title.chars().take(1024).collect())),
        };
        let disclosure = delivery_opens(
            has_body,
            monitor,
            notice.is_some_and(|notice| notice.body.long),
        );
        // An agent's report counts the agent's time, as a step's row does.
        let elapsed = report
            .then(|| self.subagent(sender))
            .flatten()
            .and_then(|agent| agent_elapsed(agent, &self.shared_source_clock));
        let named = match elapsed.as_ref().and_then(disclosure::Elapsed::static_text) {
            Some(elapsed) => format!("{heading} · {elapsed}"),
            None => heading.clone(),
        };
        let trailing = disclosure::Trailing {
            detail,
            mark,
            elapsed,
        };
        let heading_row = disclosure::row_named(
            headline,
            if disclosure {
                format!(
                    "{} delivery details: {named}",
                    if expanded { "Hide" } else { "Show" }
                )
            } else {
                named
            },
            glyph,
            failed.then_some(chat::ToolStatus::Failed.into()),
            trailing,
            disclosure.then_some(expanded),
            disclosure.then(|| Action::Toggle(self.target, self.row_target(item))),
        );
        let heading_row = crate::interaction::tooltip(heading_row, heading.clone());
        let mut rows = Vec::new();
        if (expanded || monitor) && has_body {
            // The way into the session that sent it, as a sent message's
            // detail holds the way into whom it went to.
            if expanded && let Some(session) = delivery_sender_session(*kind, sender) {
                let name = if from.is_empty() {
                    session
                } else {
                    from.as_str()
                };
                rows.push(
                    widget::row::with_children([
                        widget::Space::new().width(Length::Fill).into(),
                        widget::button::link(format!(
                            "Open {}",
                            Self::short_description(name, super::coordination::OPEN_LABEL_CHARS)
                        ))
                        .on_press(action(Action::OpenSession(session.to_owned())))
                        .into(),
                    ])
                    .align_y(Alignment::Center)
                    .width(Length::Fill)
                    .into(),
                );
            }
            if expanded && !remainder.is_empty() {
                rows.push(selectable_prose::plain(
                    remainder.to_owned(),
                    design::TEXT_CAPTION,
                    iced::Font::default(),
                    self.target,
                ));
            }
            if expanded && first.chars().nth(1024).is_some() {
                rows.push(selectable_prose::plain(
                    first.to_owned(),
                    design::TEXT_CAPTION,
                    iced::Font::default(),
                    self.target,
                ));
            }
            let detail = if notice.is_some() {
                literal_content::notice_body(self, item, cached, settings, None)
            } else {
                prose::view(cached, settings, self.target, self.find.as_deref())
            };
            rows.push(
                widget::container(detail)
                    .padding([0, step::GAP_M as u16])
                    .into(),
            );
        }
        // Like a step or a thought, a delivery that opens is a line of the
        // timeline until its detail is open. Open, or when it has nothing to
        // open, the whole message, its row included, carries the message's
        // actions beneath it, so hovering the row shows them.
        debug_assert_eq!(
            !rows.is_empty(),
            (expanded || monitor) && has_body,
            "delivery_actions mirrors the detail drawn here"
        );
        let body: Element<'static, Message> = if !delivery_actions(
            has_body,
            monitor,
            notice.is_some_and(|notice| notice.body.long),
            expanded,
        ) {
            step::expanded_row_container(heading_row, false)
        } else {
            let show_surface = expanded && has_body;
            let mut column_rows = vec![heading_row];
            if show_surface {
                column_rows.push(step::hairline_divider());
                column_rows.push(
                    widget::container(
                        widget::column::with_children(rows)
                            .spacing(step::GAP_XS)
                            .width(Length::Fill),
                    )
                    .padding(iced::Padding::from([step::GAP_S, 0.0]).bottom(step::GAP_M))
                    .width(Length::Fill)
                    .into(),
                );
            } else {
                column_rows.extend(rows);
            }
            step::expanded_row_container(
                message_actions(
                    widget::column::with_children(column_rows).into(),
                    self.message_copy(item),
                    Alignment::Start,
                    self.row_copy_note_shown(item),
                ),
                show_surface,
            )
        };
        widget::container(body)
            .max_width(design::READABLE_MEASURE)
            .width(Length::Fill)
            .into()
    }

    /// Whether a delivered message draws its actions, and so reserves the
    /// room for them beneath it: while its detail is shown, or always when
    /// it has no detail to open, as a message does.
    fn delivery_carries_actions(&self, item: &chat::Item) -> bool {
        let ItemContent::Delivery {
            kind,
            from,
            sender,
            summary,
            body,
        } = &item.content
        else {
            return false;
        };
        let monitor = delivery_monitor(*kind, summary);
        let (has_body, long) = if *kind == chat::DeliveryKind::Notice {
            // Drawn as loading, without actions, until it is prepared.
            let Some(notice) = self
                .prepared_literal(item)
                .and_then(literal_content::Content::notice)
            else {
                return false;
            };
            (delivery_has_body(Some(notice), body, ""), notice.body.long)
        } else {
            let heading = self.delivery_heading(*kind, from, sender, summary, body);
            let remainder = heading
                .split_once(['\r', '\n'])
                .map_or("", |(_, rest)| rest.trim_start_matches(['\r', '\n']));
            (delivery_has_body(None, body, remainder), false)
        };
        delivery_actions(has_body, monitor, long, self.row_expanded(item))
    }

    fn kept_child_prose<'a>(
        &'a self,
        index: usize,
        item: &'a chat::Item,
        cached: &'a CachedItem,
        revision: u64,
        settings: markdown::Settings,
    ) -> Element<'a, Message> {
        use std::hash::{Hash, Hasher};
        let mut fingerprint = crate::fingerprint::hasher();
        revision.hash(&mut fingerprint);
        prose::inks(&settings.style).hash(&mut fingerprint);
        self.message_copy_source(item)
            .map(|source| (source.cache, source.token, source.revision, source.bytes))
            .hash(&mut fingerprint);
        retained::kept(fingerprint.finish(), move || {
            self.text_view(index, item, cached, turn::slot_of(item), settings)
        })
    }

    /// A text item in its slot, as an element that owns what it draws.
    /// `index` is the item's place in the transcript it is drawn from.
    fn text_view(
        &self,
        index: usize,
        item: &chat::Item,
        cached: &CachedItem,
        slot: turn::Slot,
        settings: markdown::Settings,
    ) -> Element<'static, Message> {
        #[cfg(test)]
        TEXT_VIEWS.with(|built| built.set(built.get() + 1));
        let target = self.target;
        let prose_actions = |body| {
            let (body, alignment) = if self.prose_continues(index, slot) {
                // Keep the same text measure even when a short fragment or
                // a copy status needs less or more room than its body.
                (
                    widget::container(body).width(Length::Fill).into(),
                    Alignment::End,
                )
            } else {
                (body, Alignment::Start)
            };
            // Hovering reveals the copy and timestamp overlay cleanly without
            // keeping a persistent always-on copy icon or reserving dead air.
            message_actions(
                body,
                self.message_copy(item),
                alignment,
                self.row_copy_note_shown(item),
            )
        };
        if slot == turn::Slot::Commentary {
            // Notes written between steps are the agent speaking to the
            // reader, as its answer is, so they keep the answer's ink; it is
            // the timeline of what it did around them that recedes.
            return widget::container(prose_actions(prose::view(
                cached,
                settings,
                self.target,
                self.find.as_deref(),
            )))
            .max_width(design::READABLE_MEASURE)
            .width(Length::Fill)
            .into();
        }
        if slot == turn::Slot::Thinking {
            let (items, busy, finished_at) = self
                .selected_subagent
                .as_ref()
                .and_then(|id| self.snapshot.subagents.iter().find(|agent| &agent.id == id))
                .map_or(
                    (
                        self.snapshot.items.as_slice(),
                        self.snapshot.busy && !self.snapshot.has_later,
                        self.snapshot
                            .finished_at
                            .filter(|_| !self.snapshot.has_later),
                    ),
                    |agent| (agent.items.as_slice(), agent.is_running(), None),
                );
            debug_assert!(
                items.get(index).is_none_or(|at| at.id == item.id),
                "a thought is drawn at its own position in its stream"
            );
            let finished = reasoning_finished(items, busy, index);
            let preview = cached.reasoning.as_ref();
            let has_text = preview.is_some_and(|preview| !preview.first.is_empty());
            let expanded = has_text && self.row_expanded(item);
            let mut elapsed = reasoning_elapsed(items, index, finished, finished_at);
            // A closed row names the thought by its text. An open one shows
            // that text beneath, once, so its header names it as a row with
            // nothing to read does.
            let label = if has_text && !expanded {
                let preview = preview.expect("reasoning text has a prepared preview");
                if finished {
                    &preview.first
                } else {
                    &preview.latest
                }
                .clone()
            } else if finished {
                // With no text to name it, the duration completes the
                // sentence rather than standing apart from it.
                match elapsed.take() {
                    Some(elapsed) => format!("Thought for {elapsed}"),
                    None => "Thought process".to_owned(),
                }
            } else {
                "Thinking".to_owned()
            };
            // Open or closed, the row's name says what the thought is about.
            let topic = preview.filter(|_| has_text).map(|preview| {
                if finished {
                    &preview.first
                } else {
                    &preview.latest
                }
            });
            let name = format!("Reasoning: {}", topic.unwrap_or(&label));
            let header = disclosure::row(
                label,
                name,
                Icon::Reasoning,
                (!finished).then_some(chat::ToolStatus::Running.into()),
                elapsed.map(disclosure::Elapsed::Static),
                has_text.then_some(expanded),
                has_text.then(|| Action::Toggle(target, self.row_target(item))),
            );
            let mut rows = vec![header];
            if expanded {
                rows.push(step::hairline_divider());
                rows.push(
                    widget::container(message_actions(
                        prose::view(cached, settings, target, self.find.as_deref()),
                        self.message_copy(item),
                        Alignment::Start,
                        self.row_copy_note_shown(item),
                    ))
                    .padding(iced::Padding::from([step::GAP_S, step::GAP_M]).bottom(step::GAP_M))
                    .max_width(design::READABLE_MEASURE)
                    .into(),
                );
            }
            let message = widget::container(widget::column::with_children(rows))
                .width(Length::Fill)
                .class(cosmic::theme::Container::custom(move |theme| {
                    widget::container::Style {
                        background: expanded.then(|| design::raised(theme).into()),
                        text_color: Some(design::timeline_color(theme)),
                        border: if expanded {
                            iced::Border {
                                color: design::hairline(theme),
                                width: design::BORDER_WIDTH,
                                radius: design::RADIUS_M.into(),
                            }
                        } else {
                            iced::Border::default()
                        },
                        ..Default::default()
                    }
                }))
                .into();
            return message;
        }
        // The answer is bare prose on the pane's own surface. Wrapping it in
        // a panel would put a frame around the one thing the reader came for,
        // and would make it look like just another block.
        widget::container(prose_actions(prose::view(
            cached,
            settings,
            self.target,
            self.find.as_deref(),
        )))
        .max_width(design::READABLE_MEASURE)
        .width(Length::Fill)
        .into()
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
