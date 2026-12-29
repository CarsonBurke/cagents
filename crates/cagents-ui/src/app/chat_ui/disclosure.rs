//! One scan line for transcript activity and content disclosures.

use super::*;
use std::{cell::Cell, rc::Rc};

/// Shared handle to a conversation's latest [`chat::client::SourceClock`].
///
/// Mounted [`ElapsedLabel`] widgets read through this cell on redraw without
/// needing the row's widget tree or fingerprint to rebuild when the clock
/// advances or refreshes.
#[derive(Clone, Default)]
pub(super) struct SharedSourceClock(Rc<Cell<Option<chat::client::SourceClock>>>);

impl std::fmt::Debug for SharedSourceClock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("SharedSourceClock")
            .field(&self.0.get())
            .finish()
    }
}

impl PartialEq for SharedSourceClock {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for SharedSourceClock {}

impl SharedSourceClock {
    pub(super) fn set(&self, clock: Option<chat::client::SourceClock>) {
        self.0.set(clock);
    }

    pub(super) fn at(&self, now: std::time::Instant) -> Option<u64> {
        self.0
            .get()
            .map(|clock| clock.at(now))
            .or_else(chat::now_ms)
    }
}

/// Duration shown in a disclosure row's trailing column.
///
/// Settled items carry a fixed formatted string; live items carry only their
/// start timestamp and shared clock so [`ElapsedLabel`] ticks on redraw
/// without invalidating `TranscriptMemo` or `retained::kept`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Elapsed {
    Static(String),
    Live {
        start_ms: u64,
        clock: SharedSourceClock,
    },
    LiveSince(std::time::Instant),
}

impl Elapsed {
    pub(super) fn live(start_ms: u64, clock: SharedSourceClock) -> Self {
        Self::Live { start_ms, clock }
    }

    pub(super) fn live_since(started: std::time::Instant) -> Self {
        Self::LiveSince(started)
    }

    pub(super) fn static_text(&self) -> Option<&str> {
        match self {
            Self::Static(text) => Some(text),
            Self::Live { .. } | Self::LiveSince(_) => None,
        }
    }
    /// The time as a caption in the timeline's ink: a live one counts on by
    /// itself, a second at a time, without the view being built again.
    pub(super) fn view(self) -> Element<'static, Message> {
        match self {
            Self::Static(text) => design::caption(text)
                .class(cosmic::theme::Text::Custom(design::timeline_text))
                .wrapping(iced::widget::text::Wrapping::None)
                .into(),
            Self::Live { start_ms, clock } => Element::new(ElapsedLabel {
                source: ElapsedSource::Clock { start_ms, clock },
            }),
            Self::LiveSince(started) => Element::new(ElapsedLabel {
                source: ElapsedSource::Since(started),
            }),
        }
    }
}

impl From<String> for Elapsed {
    fn from(text: String) -> Self {
        Self::Static(text)
    }
}

impl From<&str> for Elapsed {
    fn from(text: &str) -> Self {
        Self::Static(text.to_owned())
    }
}

/// How long work took, or has taken: whole seconds, then minutes and seconds,
/// then hours and minutes, which is as close as an hour's work needs.
pub(super) fn duration(millis: u64) -> String {
    let seconds = millis / 1_000;
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3_600 => format!("{}m {}s", seconds / 60, seconds % 60),
        _ => format!("{}h {}m", seconds / 3_600, seconds / 60 % 60),
    }
}

/// A row's time as it shows it: none under a second, which says nothing
/// beside a finished mark and would read as no time at all.
pub(super) fn shown_duration(millis: u64) -> Option<String> {
    (millis >= 1_000).then(|| duration(millis))
}

/// Unformatted timing for retained rows, hashed at the displayed second cadence.
pub(super) fn item_duration_ms(item: &chat::Item, now: Option<u64>) -> Option<u64> {
    let status = item.content.status();
    let running = status == Some(chat::ToolStatus::Running);
    if !running
        && let ItemContent::Command {
            duration_ms: Some(millis),
            ..
        } = item.content
    {
        return Some(millis);
    }
    let start = item.started_at?;
    let end = if running { now } else { item.at }?;
    Some(end.saturating_sub(start))
}

/// A step's trailing elapsed time: live while running, fixed once settled.
pub(super) fn item_elapsed(item: &chat::Item, clock: &SharedSourceClock) -> Option<Elapsed> {
    if item.content.status() == Some(chat::ToolStatus::Running) {
        item.started_at
            .map(|start_ms| Elapsed::live(start_ms, clock.clone()))
    } else {
        item_duration_ms(item, None)
            .and_then(shown_duration)
            .map(Elapsed::Static)
    }
}

/// Stable fingerprint input for a step's duration: invariant across elapsed
/// seconds while running, and capturing the settled duration once finished.
pub(super) fn item_duration_fingerprint(item: &chat::Item) -> (bool, Option<u64>) {
    if item.content.status() == Some(chat::ToolStatus::Running) {
        (true, item.started_at)
    } else {
        (
            false,
            item_duration_ms(item, None).map(|millis| millis / 1_000),
        )
    }
}

/// How a row's work stands, or how a group's steps stand together.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Status {
    Tool(chat::ToolStatus),
    /// Some of a group's steps failed and the others did not. Its mark is
    /// the error colour's, as a failure's is, so collapsing the group never
    /// hides one, but half filled rather than the full error mark, which
    /// stays for a group in which nothing worked.
    PartlyFailed,
    /// Under way, where another row carries the transcript's one activity
    /// indicator: a still mark rather than a second spinner.
    Working,
    /// Held until the person answers what it asks, in this state's words.
    Waiting(crate::sidebar::AttentionState),
}

impl From<chat::ToolStatus> for Status {
    fn from(status: chat::ToolStatus) -> Self {
        Self::Tool(status)
    }
}

/// A row's leading glyph: what kind of work it is, or, where it failed, the
/// failure, in the error colour. A failure is marked there and only there,
/// so the eye finds every one down the row's leading edge.
fn status_glyph(kind: Icon, status: Option<Status>) -> Icon {
    match status {
        Some(Status::PartlyFailed) => Icon::PartlyFailed,
        Some(Status::Tool(chat::ToolStatus::Failed)) => Icon::Error,
        _ => kind,
    }
}

fn failed(status: Option<Status>) -> bool {
    matches!(
        status,
        Some(Status::Tool(chat::ToolStatus::Failed) | Status::PartlyFailed)
    )
}

/// How a row's work stands, marked small in its trailing column, just
/// before its time, so every row says it in the same place and at the
/// same weight. A failure has no mark here: the leading glyph tells it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Mark {
    /// The transcript's one activity indicator.
    Spinning,
    /// Under way, without it: a still dot in the accent colour.
    Working,
    Finished,
    /// Stopped, or ended without saying how it went. Neither has failed.
    Stopped,
    WaitingOnBackgroundWork,
    Denied,
    /// Taken in, but not yet by whom it is for, such as a message queued
    /// for its agent's next step: a clock, which a narrow row keeps where
    /// its words give way.
    Pending,
    /// Known only from a listing, its own record not loaded: the mark the
    /// inspector gives such an agent.
    NotLoaded,
    /// Something for the person to look at, such as a message not yet
    /// confirmed: a still dot in the warning colour.
    Attention,
    /// An agent, or a plan, waiting on the person: the mark every other
    /// surface gives that state, so a narrow row that keeps only its mark
    /// still says it waits, in shape as well as colour (#3633).
    Waiting(crate::sidebar::AttentionState),
}

impl Mark {
    pub(super) fn of(status: Status) -> Option<Self> {
        Some(match status {
            Status::Tool(chat::ToolStatus::Running) => Self::Spinning,
            Status::Working => Self::Working,
            Status::Waiting(state) => Self::Waiting(state),
            Status::Tool(chat::ToolStatus::Succeeded) => Self::Finished,
            Status::Tool(chat::ToolStatus::Stopped | chat::ToolStatus::Ended) => Self::Stopped,
            Status::Tool(chat::ToolStatus::Waiting) => Self::WaitingOnBackgroundWork,
            Status::Tool(chat::ToolStatus::Denied) => Self::Denied,
            Status::Tool(chat::ToolStatus::Failed) | Status::PartlyFailed => return None,
        })
    }

    /// The mark in words, for the row's accessible name and tooltip.
    pub(super) fn word(self) -> &'static str {
        match self {
            Self::Spinning | Self::Working => "working",
            Self::Finished => "finished",
            Self::Stopped => "stopped",
            Self::WaitingOnBackgroundWork => "waiting on background work",
            Self::Denied => "denied",
            Self::Pending => "pending",
            Self::NotLoaded => "not loaded",
            Self::Attention => "needs attention",
            Self::Waiting(_) => "waiting",
        }
    }

    /// The mark, named in words for assistive technology, where a row with
    /// nothing to open has no accessible name of its own to carry them.
    pub(super) fn view(self) -> Element<'static, Message> {
        crate::ui_controls::labelled(self.glyph(), self.word())
    }

    fn glyph(self) -> Element<'static, Message> {
        let size = design::COMPACT_ICON_SIZE;
        let centred = |dot: Element<'static, Message>| {
            widget::container(dot)
                .width(Length::Fixed(f32::from(size)))
                .height(Length::Fixed(f32::from(size)))
                .align_x(Alignment::Center)
                .align_y(Alignment::Center)
                .into()
        };
        match self {
            Self::Spinning => {
                crate::ui_controls::activity_spinner(f32::from(size), design::muted_color)
            }
            Self::Working => centred(state_dot(design::accent_color)),
            Self::Attention => centred(state_dot(design::warning_color)),
            Self::Waiting(state) => crate::sidebar::attention_mark(state, size),
            Self::Finished => crate::ui_controls::passive_icon(Icon::Check, size),
            Self::Stopped => crate::ui_controls::passive_icon(Icon::Ended, size),
            Self::WaitingOnBackgroundWork => {
                crate::ui_controls::passive_icon(Icon::AgentBackground, size)
            }
            Self::Denied => crate::ui_controls::passive_icon(Icon::Unavailable, size),
            Self::Pending => crate::ui_controls::passive_icon(Icon::Pending, size),
            Self::NotLoaded => crate::ui_controls::passive_icon(Icon::History, size),
        }
    }
}

/// A row's trailing column: any words its state still needs, such as what
/// an agent waits on, then the state's mark, then how long the work took.
/// All of it is a muted caption, so it never outweighs the row's own words.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Trailing {
    pub(super) detail: Option<String>,
    pub(super) mark: Option<Mark>,
    pub(super) elapsed: Option<Elapsed>,
}

impl Trailing {
    pub(super) fn is_empty(&self) -> bool {
        self.detail.is_none() && self.mark.is_none() && self.elapsed.is_none()
    }

    /// What the column says, after the row's name: " · finished · 3m 2s".
    ///
    /// Live durations are omitted from the button's static name and instead
    /// exposed through [`ElapsedLabel::a11y_nodes`] so the button label never
    /// freezes on a stale second.
    pub(super) fn described(&self) -> String {
        let mut words = String::new();
        if let Some(detail) = &self.detail {
            words.push_str(&format!(" · {detail}"));
        } else if let Some(mark) = self.mark {
            words.push_str(&format!(" · {}", mark.word()));
        }
        if let Some(elapsed) = self.elapsed.as_ref().and_then(Elapsed::static_text) {
            words.push_str(&format!(" · {elapsed}"));
        }
        words
    }

    /// The column, and what of it stays where the row's name needs the
    /// room: its mark, but for a finish, without the words or the time.
    pub(super) fn view(self) -> (Element<'static, Message>, Option<Element<'static, Message>>) {
        let mut cells: Vec<Element<'static, Message>> = Vec::new();
        // Narrow, a finish gives way with the rest: it is how work most
        // often stands, so a row without a mark reads as finished, and the
        // name keeps the room. Every other mark stays.
        let compact = self
            .mark
            .filter(|mark| *mark != Mark::Finished)
            .map(Mark::view);
        if let Some(detail) = self.detail {
            cells.push(
                crate::ui_controls::FadeText::caption(detail)
                    .limit(STATUS_CHARS)
                    .class(cosmic::theme::Text::Custom(design::timeline_text))
                    .into(),
            );
        }
        if let Some(mark) = self.mark {
            cells.push(mark.view());
        }
        if let Some(elapsed) = self.elapsed {
            cells.push(elapsed.view());
        }
        (
            widget::row::with_children(cells)
                .spacing(space::XS)
                .align_y(Alignment::Center)
                .into(),
            compact,
        )
    }
}

type CaptionParagraph = <cosmic::Renderer as iced::advanced::text::Renderer>::Paragraph;

fn shape_elapsed(content: &str, font: cosmic::iced::Font) -> CaptionParagraph {
    use iced::{
        Pixels, Size,
        advanced::text::{self, Paragraph as _},
    };
    CaptionParagraph::with_text(text::Text {
        content,
        bounds: Size::new(f32::INFINITY, f32::INFINITY),
        size: Pixels(design::text_caption()),
        line_height: text::LineHeight::Absolute(Pixels(design::line_caption())),
        font,
        align_x: text::Alignment::Left,
        align_y: iced::alignment::Vertical::Top,
        shaping: text::Shaping::Advanced,
        wrapping: text::Wrapping::None,
        ellipsize: text::Ellipsize::None,
    })
}

fn font_system_version() -> iced::advanced::graphics::text::Version {
    iced::advanced::graphics::text::font_system()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .version()
}

/// Whether `bounds` lies within `viewport`, including zero-size `< 1s` bounds
/// whose anchor position is inside a visible row.
fn elapsed_visible(bounds: iced::Rectangle, viewport: &iced::Rectangle) -> bool {
    if viewport.width <= 0.0 || viewport.height <= 0.0 {
        return false;
    }
    if bounds.width > 0.0 && bounds.height > 0.0 {
        bounds.intersects(viewport)
    } else {
        bounds.x >= viewport.x
            && bounds.x <= viewport.x + viewport.width
            && bounds.y >= viewport.y
            && bounds.y <= viewport.y + viewport.height
    }
}

enum ElapsedSource {
    Clock {
        start_ms: u64,
        clock: SharedSourceClock,
    },
    Since(std::time::Instant),
}

impl ElapsedSource {
    fn elapsed_ms(&self, now: std::time::Instant) -> Option<u64> {
        match self {
            Self::Clock { start_ms, clock } => {
                clock.at(now).map(|now_ms| now_ms.saturating_sub(*start_ms))
            }
            Self::Since(started) => Some(
                now.saturating_duration_since(*started)
                    .as_millis()
                    .min(u64::MAX as u128) as u64,
            ),
        }
    }
}

/// Self-updating elapsed caption that ticks on whole-second boundaries
/// without triggering an application update, view rebuild, or `Tree::diff`.
struct ElapsedLabel {
    source: ElapsedSource,
}

struct ElapsedLabelState {
    a11y_id: iced_accessibility::Id,
    font_version: Option<iced::advanced::graphics::text::Version>,
    typography: u64,
    font: cosmic::iced::Font,
    shown_secs: Option<u64>,
    text: String,
    paragraph: Option<CaptionParagraph>,
    laid_out_size: iced::Size,
    pending_layout_now: Option<std::time::Instant>,
}

impl Default for ElapsedLabelState {
    fn default() -> Self {
        Self {
            a11y_id: iced_accessibility::Id::unique(),
            font_version: None,
            typography: design::typography_epoch(),
            font: cosmic::font::default(),
            shown_secs: None,
            text: String::new(),
            paragraph: None,
            laid_out_size: iced::Size::ZERO,
            pending_layout_now: None,
        }
    }
}

impl ElapsedLabelState {
    fn sync(&mut self, source: &ElapsedSource, now: std::time::Instant) -> iced::Size {
        use iced::advanced::text::Paragraph as _;

        let elapsed_ms = source.elapsed_ms(now).unwrap_or(0);
        let next_secs = (elapsed_ms >= 1_000).then_some(elapsed_ms / 1_000);
        let font_version = font_system_version();
        let typography = design::typography_epoch();
        let font = cosmic::font::default();
        let font_changed = self.font_version != Some(font_version)
            || self.typography != typography
            || self.font != font;

        if self.shown_secs != next_secs
            || font_changed
            || (next_secs.is_some() && self.paragraph.is_none())
        {
            self.shown_secs = next_secs;
            self.font_version = Some(font_version);
            self.typography = typography;
            self.font = font;
            match next_secs {
                Some(secs) => {
                    self.text = duration(secs.saturating_mul(1_000));
                    self.paragraph = Some(shape_elapsed(&self.text, font));
                }
                None => {
                    self.text.clear();
                    self.paragraph = None;
                }
            }
        }
        match &self.paragraph {
            Some(paragraph) => {
                let bounds = paragraph.min_bounds();
                iced::Size::new(
                    bounds.width.ceil(),
                    bounds.height.max(design::line_caption()).ceil(),
                )
            }
            None => iced::Size::ZERO,
        }
    }
}

impl<Message> iced::advanced::Widget<Message, cosmic::Theme, cosmic::Renderer> for ElapsedLabel {
    fn tag(&self) -> iced::advanced::widget::tree::Tag {
        iced::advanced::widget::tree::Tag::of::<ElapsedLabelState>()
    }

    fn state(&self) -> iced::advanced::widget::tree::State {
        iced::advanced::widget::tree::State::new(ElapsedLabelState::default())
    }

    fn diff(&mut self, tree: &mut iced::advanced::widget::Tree) {
        tree.state
            .downcast_mut::<ElapsedLabelState>()
            .pending_layout_now = None;
    }

    fn size(&self) -> iced::Size<Length> {
        iced::Size::new(Length::Shrink, Length::Shrink)
    }

    fn layout(
        &mut self,
        tree: &mut iced::advanced::widget::Tree,
        _renderer: &cosmic::Renderer,
        limits: &iced::advanced::layout::Limits,
    ) -> iced::advanced::layout::Node {
        let state = tree.state.downcast_mut::<ElapsedLabelState>();
        let now = state
            .pending_layout_now
            .take()
            .unwrap_or_else(std::time::Instant::now);
        let size = state.sync(&self.source, now);
        state.laid_out_size = size;
        if size == iced::Size::ZERO {
            iced::advanced::layout::Node::new(iced::Size::ZERO)
        } else {
            iced::advanced::layout::atomic(limits, size.width, size.height)
        }
    }

    fn operate(
        &mut self,
        tree: &mut iced::advanced::widget::Tree,
        layout: iced::advanced::Layout<'_>,
        _renderer: &cosmic::Renderer,
        operation: &mut dyn iced::advanced::widget::Operation,
    ) {
        let state = tree.state.downcast_ref::<ElapsedLabelState>();
        if state.shown_secs.is_some() && !state.text.is_empty() {
            operation.text(None, layout.bounds(), &state.text);
        }
    }

    fn update(
        &mut self,
        tree: &mut iced::advanced::widget::Tree,
        event: &iced::Event,
        layout: iced::advanced::Layout<'_>,
        _cursor: iced::mouse::Cursor,
        _renderer: &cosmic::Renderer,
        _clipboard: &mut dyn iced::advanced::Clipboard,
        shell: &mut iced::advanced::Shell<'_, Message>,
        viewport: &iced::Rectangle,
    ) {
        if let iced::Event::Window(iced::window::Event::RedrawRequested(now)) = event {
            if !elapsed_visible(layout.bounds(), viewport) {
                return;
            }
            let Some(elapsed_ms) = self.source.elapsed_ms(*now) else {
                return;
            };
            let rem = elapsed_ms % 1_000;
            shell.request_redraw_at(*now + std::time::Duration::from_millis(1_000 - rem));

            let state = tree.state.downcast_mut::<ElapsedLabelState>();
            let size = state.sync(&self.source, *now);
            let width_changed = size.width > state.laid_out_size.width
                || (size.width - state.laid_out_size.width).abs() > 0.25;
            let height_changed = size.height > state.laid_out_size.height
                || (size.height - state.laid_out_size.height).abs() > 0.25;
            if width_changed || height_changed {
                state.pending_layout_now = Some(*now);
                shell.invalidate_layout();
            }
        }
    }

    fn draw(
        &self,
        tree: &iced::advanced::widget::Tree,
        renderer: &mut cosmic::Renderer,
        theme: &cosmic::Theme,
        style: &iced::advanced::renderer::Style,
        layout: iced::advanced::Layout<'_>,
        _cursor: iced::mouse::Cursor,
        viewport: &iced::Rectangle,
    ) {
        use iced::advanced::text::Renderer as _;

        let bounds = layout.bounds();
        let Some(clip) = bounds.intersection(viewport) else {
            return;
        };
        let state = tree.state.downcast_ref::<ElapsedLabelState>();
        let Some(paragraph) = &state.paragraph else {
            return;
        };
        let color = design::timeline_text(theme)
            .color
            .unwrap_or(style.text_color);
        renderer.fill_paragraph(paragraph, bounds.position(), color, clip);
    }

    fn a11y_nodes(
        &self,
        layout: iced::advanced::Layout<'_>,
        tree: &iced::advanced::widget::Tree,
        _cursor: iced::mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        use iced_accessibility::{
            A11yTree,
            accesskit::{Node, Rect, Role},
        };

        let state = tree.state.downcast_ref::<ElapsedLabelState>();
        if state.shown_secs.is_none() || state.text.is_empty() {
            return A11yTree::default();
        }
        let bounds = layout.bounds() - layout.virtual_offset();
        let mut node = Node::new(Role::Paragraph);
        node.set_label(state.text.clone().into_boxed_str());
        node.set_bounds(Rect::new(
            f64::from(bounds.x),
            f64::from(bounds.y),
            f64::from(bounds.x + bounds.width),
            f64::from(bounds.y + bounds.height),
        ));
        A11yTree::leaf(node, state.a11y_id.clone())
    }
}

/// How many characters of a state's words a row shows: as many as its tab's
/// caption, so the row says what the tab says.
pub(super) const STATUS_CHARS: usize = super::view::AGENT_CAPTION_CHARS;

/// What a row says. A path is told apart from its neighbours by its last
/// components, so a row that names one keeps those in view and lets the
/// start of the path give way instead, behind a verb that always shows.
pub(super) enum Headline {
    Text(String),
    /// Words whose start, `kept`, tells the row apart, such as the verb and
    /// whom a message went to before what it said: drawn as one run, as
    /// [`Self::Text`] is, but any words the row's state needs give way to
    /// that start rather than to the whole of it.
    Line {
        text: String,
        kept: String,
    },
    Path {
        verb: String,
        path: String,
        /// Full absolute path shown in a hover tooltip when known.
        full_path: Option<String>,
    },
    /// A permission request: the chat that asks, then the command, file or
    /// tool it asks about, which is what the row is read for.
    Request {
        from: String,
        asked: String,
    },
}

impl From<String> for Headline {
    fn from(text: String) -> Self {
        Self::Text(text)
    }
}

impl Headline {
    fn view(self) -> Element<'static, Message> {
        let line = |text: String| {
            crate::ui_controls::FadeText::transcript(text)
                .class(cosmic::theme::Text::Custom(design::timeline_text))
        };
        match self {
            // The fade is in the glyphs themselves, so it is right on the
            // row's resting, hovered, pressed and focused paint alike.
            Self::Text(text) | Self::Line { text, .. } => line(text).width(Length::Fill).into(),
            Self::Path { verb, path, .. } => {
                // Every path-bearing tool row and edit card fades a path at
                // its start, keeping the file it names; the verb is laid out
                // apart from it, so it stays whole.
                let path = line(path)
                    .edge(super::edit_card::PATH_FADE_EDGE)
                    .width(Length::Fill);
                if verb.is_empty() {
                    return path.into();
                }
                widget::row::with_children(vec![line(verb).into(), path.into()])
                    .spacing(space::XS)
                    .width(Length::Fill)
                    .into()
            }
            Self::Request { from, asked } => widget::row::with_children(vec![
                line(from).limit(super::coordination::LABEL_CHARS).into(),
                crate::ui_controls::FadeText::transcript(asked)
                    .font(iced::Font::MONOSPACE)
                    .size(design::text_transcript() * design::INLINE_CODE_RELATIVE_SIZE)
                    .width(Length::Fill)
                    .into(),
            ])
            .spacing(step::GAP_S)
            .align_y(Alignment::Center)
            .width(Length::Fill)
            .into(),
        }
    }
}

impl Headline {
    /// What the headline says, as one line of plain text.
    pub(super) fn plain(&self) -> String {
        match self {
            Self::Text(text) | Self::Line { text, .. } => text.clone(),
            Self::Path { verb, path, .. } => format!("{verb} {path}"),
            Self::Request { from, asked } => format!("{from}: {asked}"),
        }
    }

    /// Hover tooltip text for the headline, if any: a file's full absolute
    /// path, where it says more than the path shown.
    pub(super) fn tooltip(&self) -> Option<&str> {
        match self {
            Self::Path {
                path, full_path, ..
            } => full_path
                .as_deref()
                .filter(|full| !full.is_empty() && full != path),
            Self::Text(_) | Self::Line { .. } | Self::Request { .. } => None,
        }
    }

    /// The headline's words at their natural width, never drawn: what a
    /// row's trailing state gives way to.
    fn measure(&self) -> Element<'static, Message> {
        let line = |text: &str| {
            design::transcript(text.to_owned()).wrapping(iced::widget::text::Wrapping::None)
        };
        match self {
            Self::Text(text) => line(text).into(),
            Self::Line { kept, .. } => line(kept).into(),
            Self::Path { verb, path, .. } => {
                widget::row::with_children(vec![line(verb).into(), line(path).into()])
                    .spacing(space::XS)
                    .into()
            }
            Self::Request { from, asked } => {
                widget::row::with_children(vec![line(from).into(), line(asked).into()])
                    .spacing(step::GAP_S)
                    .into()
            }
        }
    }
}

/// The keyboard's stop on the row that presses `toggle`, where focus is
/// handed to or from it: a group's line, and the line beneath a live
/// group's newest rows that opens it. Other rows are named by the row they
/// draw, or have no stop of their own. A strip draws
/// each at most once, and the window's state tree takes one widget per Id,
/// so a second row pressing the same action needs an Id of its own.
fn control_id(toggle: &Action) -> Option<widget::Id> {
    match toggle {
        Action::ToggleTurn(target, key) => Some(step::group_line_id(*target, key)),
        Action::OpenTurn(target, key) => Some(step::earlier_line_id(*target, key)),
        Action::Toggle(target, row) => step::row_line_id(*target, row),
        _ => None,
    }
}

/// A short pinned outcome note drawn in a row's trailing column beside its
/// mark and duration (such as `"exit 101"`), so narrow rows fade the headline
/// rather than hiding why a step failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Outcome {
    pub(super) text: String,
    pub(super) error: bool,
}

impl Outcome {
    fn view(&self) -> Element<'static, Message> {
        let style: fn(&cosmic::Theme) -> iced::widget::text::Style = if self.error {
            design::destructive_text
        } else {
            design::timeline_text
        };
        let label = design::caption(self.text.clone())
            .class(cosmic::theme::Text::Custom(style))
            .wrapping(iced::widget::text::Wrapping::None);
        if self.error {
            // Subtle pill separates a non-zero exit code cleanly from a
            // faded truncated command without adding vertical height.
            widget::container(label)
                .padding([0.0, space::XS])
                .class(cosmic::theme::Container::custom(|theme| {
                    let mut bg = design::destructive_color(theme);
                    bg.a = 0.14;
                    widget::container::Style {
                        background: Some(iced::Background::Color(bg)),
                        border: iced::Border {
                            radius: theme.cosmic().corner_radii.radius_xs.into(),
                            ..Default::default()
                        },
                        ..Default::default()
                    }
                }))
                .into()
        } else {
            label.into()
        }
    }
}

/// Optional hover/focus action revealed inside a disclosure row's header
/// immediately to the left of its trailing status/outcome/chevron column.
///
/// Using [`Self::Reserved`] while collapsed keeps the same outer hover wrapper
/// around the toggle button across expand/collapse transitions so keyboard
/// focus on the header button is never lost.
pub(super) enum HeaderAction {
    /// No overlaid header action wrapper.
    None,
    /// Keeps the outer hover wrapper in place with an empty overlay while the
    /// action is not active (for example while the row is collapsed or has its
    /// own Command box).
    Reserved,
    /// Shows `control` on hover, keyboard focus in the row or control, or
    /// while `pinned` (such as displaying `"Copied"` feedback via `said`).
    Active {
        control: Element<'static, Message>,
        said: Option<Element<'static, Message>>,
        slot_width: f32,
        pinned: bool,
    },
}

/// Width of a compact header icon action button and the gap separating it from
/// the headline or refusal caption to its left.
pub(super) const HEADER_ACTION_SLOT: f32 = design::COMPACT_CONTROL_SIZE + step::GAP_XS;

/// Width reserved for a compact `"Copied"` header confirmation button and the
/// gap separating it from a truncated headline to its left, derived from the
/// caption width bound so wider system fonts never touch the headline.
pub(super) fn header_copied_slot() -> f32 {
    design::caption_width_bound("Copied") + 2.0 * space::XS + step::GAP_XS
}

/// Horizontal offset from a disclosure button's left edge to its headline cell.
const HEADER_LABEL_LEFT: f32 = step::TIMELINE_EDGE + design::LEADING_ICON_SIZE as f32 + step::GAP_S;

struct MeasureWidthTag;
struct PinnedAtTag;

/// Transparent wrapper around a disclosure row's headline cell that records
/// its laid-out width so an overlaid header control aligns cleanly to the left
/// of the trailing outcome, status mark, duration, and chevron.
struct MeasureWidth<'a, Message> {
    child: Element<'a, Message>,
    width: Rc<Cell<f32>>,
}

impl<Message> iced::advanced::Widget<Message, cosmic::Theme, cosmic::Renderer>
    for MeasureWidth<'_, Message>
{
    fn tag(&self) -> iced::advanced::widget::tree::Tag {
        iced::advanced::widget::tree::Tag::of::<MeasureWidthTag>()
    }

    fn size(&self) -> iced::Size<Length> {
        self.child.as_widget().size()
    }

    fn size_hint(&self) -> iced::Size<Length> {
        self.child.as_widget().size_hint()
    }

    fn children(&self) -> Vec<iced::advanced::widget::Tree> {
        vec![iced::advanced::widget::Tree::new(&self.child)]
    }

    fn diff(&mut self, tree: &mut iced::advanced::widget::Tree) {
        tree.diff_children(std::slice::from_mut(&mut self.child));
    }

    fn layout(
        &mut self,
        tree: &mut iced::advanced::widget::Tree,
        renderer: &cosmic::Renderer,
        limits: &iced::advanced::layout::Limits,
    ) -> iced::advanced::layout::Node {
        let node = self
            .child
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits);
        self.width.set(node.size().width);
        node
    }

    fn operate(
        &mut self,
        tree: &mut iced::advanced::widget::Tree,
        layout: iced::advanced::Layout<'_>,
        renderer: &cosmic::Renderer,
        operation: &mut dyn iced::advanced::widget::Operation,
    ) {
        self.child
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
    }

    fn update(
        &mut self,
        tree: &mut iced::advanced::widget::Tree,
        event: &iced::Event,
        layout: iced::advanced::Layout<'_>,
        cursor: iced::mouse::Cursor,
        renderer: &cosmic::Renderer,
        clipboard: &mut dyn iced::advanced::Clipboard,
        shell: &mut iced::advanced::Shell<'_, Message>,
        viewport: &iced::Rectangle,
    ) {
        self.child.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
    }

    fn draw(
        &self,
        tree: &iced::advanced::widget::Tree,
        renderer: &mut cosmic::Renderer,
        theme: &cosmic::Theme,
        style: &iced::advanced::renderer::Style,
        layout: iced::advanced::Layout<'_>,
        cursor: iced::mouse::Cursor,
        viewport: &iced::Rectangle,
    ) {
        self.child.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
    }

    fn mouse_interaction(
        &self,
        tree: &iced::advanced::widget::Tree,
        layout: iced::advanced::Layout<'_>,
        cursor: iced::mouse::Cursor,
        viewport: &iced::Rectangle,
        renderer: &cosmic::Renderer,
    ) -> iced::mouse::Interaction {
        self.child.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut iced::advanced::widget::Tree,
        layout: iced::advanced::Layout<'b>,
        renderer: &cosmic::Renderer,
        viewport: &iced::Rectangle,
        translation: iced::Vector,
    ) -> Option<iced::advanced::overlay::Element<'b, Message, cosmic::Theme, cosmic::Renderer>>
    {
        self.child.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }

    fn a11y_nodes(
        &self,
        layout: iced::advanced::Layout<'_>,
        tree: &iced::advanced::widget::Tree,
        cursor: iced::mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        self.child
            .as_widget()
            .a11y_nodes(layout, &tree.children[0], cursor)
    }
}

/// Positions an overlaid header control right-aligned at the measured end of
/// the row's headline cell and vertically centred in the row.
struct PinnedAt<'a, Message> {
    child: Element<'a, Message>,
    left_offset: f32,
    span: Rc<Cell<f32>>,
}

impl<Message> PinnedAt<'_, Message> {
    fn child_layout<'b>(layout: iced::advanced::Layout<'b>) -> iced::advanced::Layout<'b> {
        layout
            .children()
            .next()
            .expect("PinnedAt lays out one child")
            .with_virtual_offset(layout.virtual_offset())
    }
}

impl<Message> iced::advanced::Widget<Message, cosmic::Theme, cosmic::Renderer>
    for PinnedAt<'_, Message>
{
    fn tag(&self) -> iced::advanced::widget::tree::Tag {
        iced::advanced::widget::tree::Tag::of::<PinnedAtTag>()
    }

    fn size(&self) -> iced::Size<Length> {
        iced::Size::new(Length::Fill, Length::Fill)
    }

    fn children(&self) -> Vec<iced::advanced::widget::Tree> {
        vec![iced::advanced::widget::Tree::new(&self.child)]
    }

    fn diff(&mut self, tree: &mut iced::advanced::widget::Tree) {
        tree.diff_children(std::slice::from_mut(&mut self.child));
    }

    fn layout(
        &mut self,
        tree: &mut iced::advanced::widget::Tree,
        renderer: &cosmic::Renderer,
        limits: &iced::advanced::layout::Limits,
    ) -> iced::advanced::layout::Node {
        let max = limits.max();
        let end_x = (self.left_offset + self.span.get()).min(max.width);
        let available = (end_x - self.left_offset).max(0.0);
        let child = self.child.as_widget_mut().layout(
            &mut tree.children[0],
            renderer,
            &iced::advanced::layout::Limits::new(
                iced::Size::ZERO,
                iced::Size::new(available, max.height),
            ),
        );
        let x = (end_x - child.size().width).max(self.left_offset);
        let y = ((max.height - child.size().height) / 2.0).max(0.0);
        iced::advanced::layout::Node::with_children(
            max,
            vec![child.move_to(iced::Point::new(x, y))],
        )
    }

    fn operate(
        &mut self,
        tree: &mut iced::advanced::widget::Tree,
        layout: iced::advanced::Layout<'_>,
        renderer: &cosmic::Renderer,
        operation: &mut dyn iced::advanced::widget::Operation,
    ) {
        self.child.as_widget_mut().operate(
            &mut tree.children[0],
            Self::child_layout(layout),
            renderer,
            operation,
        );
    }

    fn update(
        &mut self,
        tree: &mut iced::advanced::widget::Tree,
        event: &iced::Event,
        layout: iced::advanced::Layout<'_>,
        cursor: iced::mouse::Cursor,
        renderer: &cosmic::Renderer,
        clipboard: &mut dyn iced::advanced::Clipboard,
        shell: &mut iced::advanced::Shell<'_, Message>,
        viewport: &iced::Rectangle,
    ) {
        self.child.as_widget_mut().update(
            &mut tree.children[0],
            event,
            Self::child_layout(layout),
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
    }

    fn draw(
        &self,
        tree: &iced::advanced::widget::Tree,
        renderer: &mut cosmic::Renderer,
        theme: &cosmic::Theme,
        style: &iced::advanced::renderer::Style,
        layout: iced::advanced::Layout<'_>,
        cursor: iced::mouse::Cursor,
        viewport: &iced::Rectangle,
    ) {
        self.child.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            Self::child_layout(layout),
            cursor,
            viewport,
        );
    }

    fn mouse_interaction(
        &self,
        tree: &iced::advanced::widget::Tree,
        layout: iced::advanced::Layout<'_>,
        cursor: iced::mouse::Cursor,
        viewport: &iced::Rectangle,
        renderer: &cosmic::Renderer,
    ) -> iced::mouse::Interaction {
        self.child.as_widget().mouse_interaction(
            &tree.children[0],
            Self::child_layout(layout),
            cursor,
            viewport,
            renderer,
        )
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut iced::advanced::widget::Tree,
        layout: iced::advanced::Layout<'b>,
        renderer: &cosmic::Renderer,
        viewport: &iced::Rectangle,
        translation: iced::Vector,
    ) -> Option<iced::advanced::overlay::Element<'b, Message, cosmic::Theme, cosmic::Renderer>>
    {
        self.child.as_widget_mut().overlay(
            &mut tree.children[0],
            Self::child_layout(layout),
            renderer,
            viewport,
            translation,
        )
    }

    fn a11y_nodes(
        &self,
        layout: iced::advanced::Layout<'_>,
        tree: &iced::advanced::widget::Tree,
        cursor: iced::mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        self.child
            .as_widget()
            .a11y_nodes(Self::child_layout(layout), &tree.children[0], cursor)
    }
}

/// One disclosure row. Its accessible name carries what its trailing
/// column marks, which is drawn in a cell of its own.
pub(super) fn row(
    label: impl Into<Headline>,
    name: String,
    icon: Icon,
    status: Option<Status>,
    elapsed: Option<Elapsed>,
    expanded: Option<bool>,
    toggle: Option<Action>,
) -> Element<'static, Message> {
    row_with_outcome(
        label,
        name,
        icon,
        status,
        None,
        elapsed,
        expanded,
        toggle,
        HeaderAction::None,
    )
}

/// As [`row`], with a pinned trailing [`Outcome`] that never fades off a long
/// headline and an optional overlaid [`HeaderAction`].
#[allow(clippy::too_many_arguments)]
pub(super) fn row_with_outcome(
    label: impl Into<Headline>,
    name: String,
    icon: Icon,
    status: Option<Status>,
    outcome: Option<Outcome>,
    elapsed: Option<Elapsed>,
    expanded: Option<bool>,
    toggle: Option<Action>,
    header_action: HeaderAction,
) -> Element<'static, Message> {
    let trailing = Trailing {
        detail: match status {
            Some(Status::Waiting(state)) => Some(state.look().label.to_owned()),
            _ => None,
        },
        mark: status.and_then(Mark::of),
        elapsed,
    };
    let outcome_name = outcome
        .as_ref()
        .map(|outcome| format!(" · {}", outcome.text))
        .unwrap_or_default();
    // A failure is marked by the leading glyph alone, so its words are the
    // accessible name's to carry. A group failing in part says how many of
    // its steps failed in its own words.
    let failure = match status {
        // "all failed" already says it.
        Some(Status::Tool(chat::ToolStatus::Failed)) if !name.ends_with(" all failed") => {
            " · failed"
        }
        _ => "",
    };
    let name = format!("{name}{outcome_name}{failure}{}", trailing.described());
    row_full(
        label,
        name,
        icon,
        status,
        trailing,
        outcome,
        expanded,
        toggle,
        None,
        header_action,
    )
}

/// The still mark of a state, in a dot the size of a caption's lowercase
/// letters: the accent beside a live caption, or in its place, the state's
/// colour, where a narrow row has no room for its words.
pub(super) fn state_dot(color: fn(&cosmic::Theme) -> iced::Color) -> Element<'static, Message> {
    const SIZE: f32 = 6.0;
    widget::container(widget::Space::new())
        .width(Length::Fixed(SIZE))
        .height(Length::Fixed(SIZE))
        .class(cosmic::theme::Container::custom(move |theme| {
            widget::container::Style {
                background: Some(iced::Background::Color(color(theme))),
                border: iced::Border {
                    radius: (SIZE / 2.0).into(),
                    ..Default::default()
                },
                ..Default::default()
            }
        }))
        .into()
}

/// A row whose accessible name already includes its trailing metadata.
/// Delivered reports retain their canonical full heading even when the title
/// and outcome are drawn in separate cells.
pub(super) fn row_named(
    label: impl Into<Headline>,
    name: String,
    icon: Icon,
    status: Option<Status>,
    trailing: Trailing,
    expanded: Option<bool>,
    toggle: Option<Action>,
) -> Element<'static, Message> {
    row_beneath(label, name, icon, status, trailing, expanded, toggle, None)
}

/// A row as [`row_named`] draws it, with `beneath` set under its words, in
/// the same control: one line of what opening the row shows, such as what
/// an agent it started reported. It is the row's to press, hover and focus,
/// and `name` says it too.
#[allow(clippy::too_many_arguments)]
pub(super) fn row_beneath(
    label: impl Into<Headline>,
    name: String,
    icon: Icon,
    status: Option<Status>,
    trailing: Trailing,
    expanded: Option<bool>,
    toggle: Option<Action>,
    beneath: Option<Element<'static, Message>>,
) -> Element<'static, Message> {
    row_full(
        label,
        name,
        icon,
        status,
        trailing,
        None,
        expanded,
        toggle,
        beneath,
        HeaderAction::None,
    )
}

#[allow(clippy::too_many_arguments)]
fn row_full(
    label: impl Into<Headline>,
    name: String,
    icon: Icon,
    status: Option<Status>,
    trailing: Trailing,
    outcome: Option<Outcome>,
    expanded: Option<bool>,
    toggle: Option<Action>,
    beneath: Option<Element<'static, Message>>,
    mut header_action: HeaderAction,
) -> Element<'static, Message> {
    let label = label.into();
    let tooltip = label.tooltip().map(str::to_owned);
    let yields = !(trailing.is_empty() && outcome.is_none())
        && (trailing.detail.is_some() || matches!(label, Headline::Line { .. }));
    let measure = yields.then(|| label.measure());
    let glyph = status_glyph(icon, status);
    let indicator = if failed(status) {
        widget::icon(glyph.handle())
            .size(design::LEADING_ICON_SIZE)
            .class(cosmic::theme::Svg::Custom(Rc::new(|theme| {
                iced::widget::svg::Style {
                    color: Some(design::destructive_color(theme)),
                }
            })))
            .into()
    } else {
        crate::ui_controls::passive_icon(glyph, design::LEADING_ICON_SIZE)
    };
    let (label_view, action_span, outer_tooltip) = match &mut header_action {
        HeaderAction::Active {
            said, slot_width, ..
        } if toggle.is_some() => {
            let span = Rc::new(Cell::new(0.0));
            // Scope any full-path tooltip strictly to the headline left of
            // `slot_width` so hovering or clicking the overlaid Copy control
            // never triggers or resurrects the row's path tooltip.
            let headline = match tooltip {
                Some(tip) => crate::interaction::tooltip(label.view(), tip),
                None => label.view(),
            };
            let content: Element<'static, Message> = match said.take() {
                Some(said) => {
                    crate::ui_controls::trailing_apart(headline, said, step::GAP_XS, 48.0)
                }
                None => headline,
            };
            let padded: Element<'static, Message> = widget::container(content)
                .padding(iced::Padding::ZERO.right(*slot_width))
                .width(Length::Fill)
                .into();
            (
                Element::new(MeasureWidth {
                    child: padded,
                    width: span.clone(),
                }),
                Some(span),
                None,
            )
        }
        HeaderAction::Active { .. } => {
            debug_assert!(
                toggle.is_some(),
                "HeaderAction::Active requires a toggle row"
            );
            (label.view(), None, tooltip)
        }
        HeaderAction::None | HeaderAction::Reserved => (label.view(), None, tooltip),
    };
    let mut cells = vec![indicator];
    if trailing.is_empty() && outcome.is_none() {
        cells.push(label_view);
    } else if let Some(measure) = measure {
        // Words about the state, and the time beside a line's start, give
        // way to the headline where both no longer fit: what the row is
        // about is what a reader needs. Its mark and pinned outcome stay,
        // and the words stay in the row's accessible name and tooltip.
        let trailing_empty = trailing.is_empty();
        let (column, compact) = trailing.view();
        let (column, compact) = match outcome {
            Some(outcome) => {
                let compact_outcome = outcome.view();
                let column = if trailing_empty {
                    outcome.view()
                } else {
                    widget::row::with_children(vec![outcome.view(), column])
                        .spacing(space::XS)
                        .align_y(Alignment::Center)
                        .into()
                };
                let compact = Some(match compact {
                    Some(mark) => widget::row::with_children(vec![compact_outcome, mark])
                        .spacing(space::XS)
                        .align_y(Alignment::Center)
                        .into(),
                    None => compact_outcome,
                });
                (column, compact)
            }
            None => (column, compact),
        };
        cells.push(crate::ui_controls::yielding(
            label_view,
            measure,
            column,
            compact,
            step::GAP_S,
        ));
    } else {
        // A mark, pinned outcome, and time are short enough to keep their
        // place, beside words that fade where they run short.
        cells.push(label_view);
        if let Some(outcome) = outcome {
            cells.push(outcome.view());
        }
        if !trailing.is_empty() {
            cells.push(trailing.view().0);
        }
    }
    if let Some(expanded) = expanded {
        cells.push(crate::ui_controls::passive_icon(
            if expanded {
                Icon::ChevronDown
            } else {
                Icon::ChevronRight
            },
            design::COMPACT_ICON_SIZE,
        ));
    } else {
        // Non-expandable thoughts keep the duration column aligned without
        // advertising a disclosure that has no content.
        cells.push(widget::Space::new().width(design::COMPACT_ICON_SIZE).into());
    }
    let line = widget::row::with_children(cells)
        .width(Length::Fill)
        .spacing(step::GAP_S)
        .align_y(Alignment::Center);
    let line: Element<'static, Message> = match beneath {
        // Under the words, clear of the glyph before them and the arrow
        // after, so it reads as theirs.
        Some(beneath) => widget::column::with_children(vec![
            line.into(),
            widget::container(beneath)
                .padding(
                    iced::Padding::ZERO
                        .left(design::LEADING_ICON_SIZE as f32 + step::GAP_S)
                        .right(design::COMPACT_ICON_SIZE as f32 + step::GAP_S),
                )
                .width(Length::Fill)
                .into(),
        ])
        .width(Length::Fill)
        .into(),
        None => line.into(),
    };
    if let Some(toggle) = toggle {
        let owner = match &toggle {
            Action::Toggle(_, row) => Some((row.clone(), None)),
            Action::Unfold(_, row, part) => Some((row.clone(), Some(part.clone()))),
            _ => None,
        };
        let mut button = widget::button::custom(line);
        if let Some(id) = control_id(&toggle) {
            button = button.id(id);
        }
        let control = crate::interaction::a11y_target(
            button
                .name(name)
                .description(if expanded == Some(true) {
                    "Collapse details"
                } else {
                    "Expand details"
                })
                .class(crate::ui_controls::control_style(false, None))
                .width(Length::Fill)
                .padding([step::GAP_XS as u16, step::TIMELINE_EDGE as u16])
                .on_press(action(toggle)),
        );
        let control = match outer_tooltip {
            Some(tip) => crate::interaction::tooltip(control, tip),
            None => crate::interaction::tipless_tooltip(control),
        };
        let control = match owner {
            Some(owner) => crate::ui_controls::owned(owner, control),
            None => control,
        };
        match header_action {
            HeaderAction::None => control,
            HeaderAction::Reserved => {
                super::hover::over_pinned(control, widget::Space::new(), false)
            }
            HeaderAction::Active {
                control: top_control,
                pinned,
                ..
            } => super::hover::over_within_pinned(
                control,
                Element::new(PinnedAt {
                    child: top_control,
                    left_offset: HEADER_LABEL_LEFT,
                    span: action_span.expect("active header action measures headline span"),
                }),
                pinned,
            ),
        }
    } else {
        let container: Element<'static, Message> = widget::container(line)
            .width(Length::Fill)
            .padding([step::GAP_XS as u16, step::TIMELINE_EDGE as u16])
            .into();
        match outer_tooltip {
            Some(tip) => crate::interaction::tooltip(container, tip),
            None => crate::interaction::tipless_tooltip(container),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_headlines_fade_at_their_start() {
        assert_eq!(
            super::edit_card::PATH_FADE_EDGE,
            crate::ui_controls::FadeEdge::Start
        );
    }

    #[test]
    fn a_duration_reads_as_a_person_would_say_it() {
        for (ms, expected) in [
            (0, "0s"),
            (999, "0s"),
            (12_999, "12s"),
            (65_000, "1m 5s"),
            (842_000, "14m 2s"),
            (3_599_000, "59m 59s"),
            (3_600_000, "1h 0m"),
            (4_530_000, "1h 15m"),
        ] {
            assert_eq!(duration(ms), expected);
        }
        assert_eq!(shown_duration(999), None);
        assert_eq!(shown_duration(4_530_000).as_deref(), Some("1h 15m"));
    }

    #[test]
    fn a_failure_is_marked_at_the_leading_edge_and_every_other_state_beside_the_time() {
        use chat::ToolStatus::*;
        for status in [Running, Succeeded, Stopped, Ended, Waiting, Denied] {
            assert_eq!(
                status_glyph(Icon::Terminal, Some(status.into())),
                Icon::Terminal,
                "{status:?} keeps the kind glyph"
            );
        }
        assert_eq!(
            status_glyph(Icon::Terminal, Some(Failed.into())),
            Icon::Error
        );
        // Some steps failing among others that did not is its own mark.
        assert_eq!(
            status_glyph(Icon::Terminal, Some(Status::PartlyFailed)),
            Icon::PartlyFailed
        );
        // A failure is marked once, so not again in the trailing column.
        assert_eq!(Mark::of(Failed.into()), None);
        assert_eq!(Mark::of(Status::PartlyFailed), None);
        assert_eq!(Mark::of(Running.into()), Some(Mark::Spinning));
        assert_eq!(Mark::of(Status::Working), Some(Mark::Working));
        assert_eq!(Mark::of(Succeeded.into()), Some(Mark::Finished));
        // Stopping is not failing, and nor is ending unreported.
        assert_eq!(Mark::of(Stopped.into()), Some(Mark::Stopped));
        assert_eq!(Mark::of(Ended.into()), Some(Mark::Stopped));
        assert_eq!(
            Mark::of(Waiting.into()),
            Some(Mark::WaitingOnBackgroundWork)
        );
        assert_eq!(Mark::of(Denied.into()), Some(Mark::Denied));
    }

    /// The column's words reach the row's accessible name, so the mark is
    /// never the only way the state is told.
    #[test]
    fn a_rows_name_says_what_its_trailing_column_marks() {
        let trailing = Trailing {
            detail: None,
            mark: Some(Mark::Finished),
            elapsed: Some("3m 2s".into()),
        };
        assert_eq!(trailing.described(), " · finished · 3m 2s");
        let waiting = Trailing {
            detail: Some("waiting on scripts/restart-check".into()),
            mark: Some(Mark::WaitingOnBackgroundWork),
            elapsed: None,
        };
        assert_eq!(waiting.described(), " · waiting on scripts/restart-check");
        assert_eq!(Trailing::default().described(), "");
    }

    #[test]
    fn empty_reasoning_reserves_the_disclosure_column_for_aligned_time() {
        use iced::advanced::{Layout, layout, widget::Tree};
        let renderer = crate::app::tests::headless_renderer();
        let mut times = Vec::new();
        for expanded in [None, Some(false), Some(true)] {
            let mut element = row(
                "Thinking".to_owned(),
                "Reasoning".into(),
                Icon::Reasoning,
                None,
                Some("12s".into()),
                expanded,
                None,
            );
            let mut tree = Tree::new(element.as_widget());
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(iced::Size::ZERO, iced::Size::new(200.0, 80.0)),
            );
            let line = Layout::new(&node).children().next().unwrap();
            times.push(line.children().nth(2).unwrap().bounds());
        }
        assert_eq!(times[0], times[1]);
        assert_eq!(times[1], times[2]);
    }

    /// The glyph leads a line of body text, so it is drawn at the leading
    /// size in every state, and the words start in the same place whether
    /// the step is running, failed or done.
    #[test]
    fn the_leading_glyph_is_sized_to_the_line_in_every_state() {
        use iced::advanced::{Layout, layout, widget::Tree};
        let renderer = crate::app::tests::headless_renderer();
        let mut words = Vec::new();
        for status in [
            None,
            Some(chat::ToolStatus::Running),
            Some(chat::ToolStatus::Failed),
            Some(chat::ToolStatus::Succeeded),
            Some(chat::ToolStatus::Stopped),
        ]
        .map(|status| status.map(Status::from))
        .into_iter()
        .chain([Some(Status::PartlyFailed)])
        {
            let mut element = row(
                "Ran 2 commands".to_owned(),
                "Ran 2 commands".into(),
                Icon::Terminal,
                status,
                None,
                Some(false),
                None,
            );
            let mut tree = Tree::new(element.as_widget());
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(iced::Size::ZERO, iced::Size::new(300.0, 80.0)),
            );
            let line = Layout::new(&node).children().next().unwrap();
            let glyph = line.children().next().unwrap().bounds();
            let size = f32::from(design::LEADING_ICON_SIZE);
            assert_eq!((glyph.width, glyph.height), (size, size), "{status:?}");
            words.push(line.children().nth(1).unwrap().bounds().x);
        }
        assert!(words.windows(2).all(|pair| pair[0] == pair[1]), "{words:?}");
    }

    /// Where a state's words give way to the name, its mark stays in
    /// their place, so a narrow pane still tells a finish from a stop.
    #[test]
    fn a_narrow_row_keeps_its_mark_when_its_words_give_way() {
        use iced::advanced::{Layout, layout, widget::Tree};
        fn marks(layout: Layout<'_>) -> usize {
            let bounds = layout.bounds();
            let size = f32::from(design::COMPACT_ICON_SIZE);
            usize::from(
                bounds.width == size && bounds.height == size && layout.children().count() > 0,
            ) + layout.children().map(marks).sum::<usize>()
        }
        let renderer = crate::app::tests::headless_renderer();
        let drawn = |width: f32| {
            let mut element = row_named(
                Headline::Line {
                    text: "Consolidate the directions".into(),
                    kept: "Consolidate the directions".into(),
                },
                "Agent \"Consolidate the directions\" waiting on scripts/check".into(),
                Icon::Chat,
                None,
                Trailing {
                    detail: Some("waiting on scripts/check".into()),
                    mark: Some(Mark::WaitingOnBackgroundWork),
                    elapsed: Some("6m 12s".into()),
                },
                // No disclosure arrow, whose glyph is the mark's size.
                None,
                None,
            );
            let mut tree = Tree::new(element.as_widget());
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(iced::Size::ZERO, iced::Size::new(width, 80.0)),
            );
            marks(Layout::new(&node))
        };
        assert_eq!(drawn(160.0), 1, "narrow, the mark stays");
        assert_eq!(drawn(600.0), 1, "wide, the mark shows with its words");
    }

    #[test]
    fn elapsed_label_ticks_live_and_relayouts_only_on_width_changes() {
        use iced::advanced::{
            Layout, Shell, clipboard, layout, mouse, text::Paragraph as _, widget::Tree,
        };
        use iced::{Event, Point, Rectangle, Size, window};
        use std::time::{Duration, Instant};

        let renderer = crate::app::tests::headless_renderer();
        let viewport = Rectangle::new(Point::ORIGIN, Size::new(400.0, 300.0));
        let limits = layout::Limits::new(Size::ZERO, Size::new(200.0, 40.0));
        let t0 = Instant::now();
        let clock = SharedSourceClock::default();
        clock.set(Some(chat::client::SourceClock::for_test(10_000, t0)));

        let mut element: Element<'static, Message> = Element::new(ElapsedLabel {
            source: ElapsedSource::Clock {
                start_ms: 10_000,
                clock: clock.clone(),
            },
        });
        let mut tree = Tree::new(element.as_widget());

        let measure = |element: &mut Element<'static, Message>, tree: &mut Tree| {
            element
                .as_widget_mut()
                .layout(tree, &renderer, &limits)
                .move_to(Point::new(20.0, 12.0))
        };
        let a11y_label = |element: &Element<'static, Message>,
                          tree: &Tree,
                          node: &layout::Node|
         -> Option<String> {
            let accessible =
                element
                    .as_widget()
                    .a11y_nodes(Layout::new(node), tree, mouse::Cursor::Unavailable);
            accessible.root().first().and_then(|node| {
                assert!(
                    node.node().live().is_none(),
                    "elapsed caption must stay readable on demand without live-region announcement spam"
                );
                node.node().label().map(str::to_owned)
            })
        };
        let redraw = |element: &mut Element<'static, Message>,
                      tree: &mut Tree,
                      node: &layout::Node,
                      now: Instant|
         -> (window::RedrawRequest, bool) {
            let mut messages = Vec::new();
            let mut shell = Shell::new(&mut messages);
            element.as_widget_mut().update(
                tree,
                &Event::Window(window::Event::RedrawRequested(now)),
                Layout::new(node),
                mouse::Cursor::Unavailable,
                &renderer,
                &mut clipboard::Null,
                &mut shell,
                &viewport,
            );
            (shell.redraw_request(), shell.is_layout_invalid())
        };

        // Initially < 1s: Size::ZERO, no a11y label.
        let mut node = measure(&mut element, &mut tree);
        assert_eq!(node.size(), Size::ZERO);
        assert_eq!(a11y_label(&element, &tree, &node), None);

        // Redraw at +250ms: still hidden, schedules exact whole-second boundary (+750ms).
        let t_250 = t0 + Duration::from_millis(250);
        let (req, invalid) = redraw(&mut element, &mut tree, &node, t_250);
        assert_eq!(
            req,
            window::RedrawRequest::At(t_250 + Duration::from_millis(750))
        );
        assert!(!invalid);
        assert_eq!(a11y_label(&element, &tree, &node), None);

        // Transition "" -> "1s": invalidates layout and updates a11y node.
        let t_1s = t0 + Duration::from_secs(1);
        let (req, invalid) = redraw(&mut element, &mut tree, &node, t_1s);
        assert_eq!(
            req,
            window::RedrawRequest::At(t_1s + Duration::from_secs(1))
        );
        assert!(invalid, "appearing at 1s must request relayout");
        node = measure(&mut element, &mut tree);
        assert!(node.size().width > 0.0 && node.size().height > 0.0);
        assert_eq!(a11y_label(&element, &tree, &node).as_deref(), Some("1s"));

        // Ticking between same-width single digits ("2s" -> "3s") does NOT invalidate layout.
        let t_2s = t0 + Duration::from_secs(2);
        let (_, invalid_2s) = redraw(&mut element, &mut tree, &node, t_2s);
        if invalid_2s {
            node = measure(&mut element, &mut tree);
        }
        assert_eq!(a11y_label(&element, &tree, &node).as_deref(), Some("2s"));

        let w2 = shape_elapsed("2s", cosmic::font::default())
            .min_bounds()
            .width
            .ceil();
        let w3 = shape_elapsed("3s", cosmic::font::default())
            .min_bounds()
            .width
            .ceil();
        let t_3s = t0 + Duration::from_secs(3);
        let (req_3s, invalid_3s) = redraw(&mut element, &mut tree, &node, t_3s);
        assert_eq!(
            req_3s,
            window::RedrawRequest::At(t_3s + Duration::from_secs(1))
        );
        if (w3 - w2).abs() <= 0.25 {
            assert!(
                !invalid_3s,
                "same-width digit tick 2s -> 3s must not request relayout"
            );
        }
        assert_eq!(a11y_label(&element, &tree, &node).as_deref(), Some("3s"));

        // "9s" -> "10s" widens and invalidates layout.
        let t_9s = t0 + Duration::from_secs(9);
        let (_, invalid_9s) = redraw(&mut element, &mut tree, &node, t_9s);
        if invalid_9s {
            node = measure(&mut element, &mut tree);
        }
        let w_9s = node.size().width;
        let t_10s = t0 + Duration::from_secs(10);
        let (_, invalid_10s) = redraw(&mut element, &mut tree, &node, t_10s);
        assert!(invalid_10s, "9s -> 10s must request relayout");
        node = measure(&mut element, &mut tree);
        assert!(node.size().width > w_9s);
        assert_eq!(a11y_label(&element, &tree, &node).as_deref(), Some("10s"));

        // "59s" -> "1m 0s" widens and invalidates layout.
        let t_59s = t0 + Duration::from_secs(59);
        let (_, invalid_59s) = redraw(&mut element, &mut tree, &node, t_59s);
        if invalid_59s {
            node = measure(&mut element, &mut tree);
        }
        let w_59s = node.size().width;
        let t_60s = t0 + Duration::from_secs(60);
        let (_, invalid_60s) = redraw(&mut element, &mut tree, &node, t_60s);
        assert!(invalid_60s, "59s -> 1m 0s must request relayout");
        node = measure(&mut element, &mut tree);
        assert!(node.size().width > w_59s);
        assert_eq!(a11y_label(&element, &tree, &node).as_deref(), Some("1m 0s"));

        // SharedSourceClock updates are observed without rebuilding the widget.
        clock.set(Some(chat::client::SourceClock::for_test(135_000, t_60s)));
        let (_, invalid_jump) = redraw(&mut element, &mut tree, &node, t_60s);
        if invalid_jump {
            node = measure(&mut element, &mut tree);
        }
        assert_eq!(a11y_label(&element, &tree, &node).as_deref(), Some("2m 5s"));

        // Off-viewport skips wakeups completely.
        let offscreen = layout::Node::new(node.size()).move_to(Point::new(20.0, 900.0));
        let (req_off, invalid_off) = redraw(
            &mut element,
            &mut tree,
            &offscreen,
            t_60s + Duration::from_secs(5),
        );
        assert_eq!(req_off, window::RedrawRequest::Wait);
        assert!(!invalid_off);

        // Zero-size bounds off-viewport also skip wakeups.
        let zero_offscreen = layout::Node::new(Size::ZERO).move_to(Point::new(20.0, 900.0));
        let (req_zero_off, _) = redraw(
            &mut element,
            &mut tree,
            &zero_offscreen,
            t_60s + Duration::from_secs(6),
        );
        assert_eq!(req_zero_off, window::RedrawRequest::Wait);
    }

    #[test]
    fn elapsed_live_since_ticks_from_monotonic_start() {
        use iced::advanced::{Layout, Shell, clipboard, layout, mouse, widget::Tree};
        use iced::{Event, Point, Rectangle, Size, window};
        use std::time::{Duration, Instant};

        let renderer = crate::app::tests::headless_renderer();
        let viewport = Rectangle::new(Point::ORIGIN, Size::new(400.0, 300.0));
        let limits = layout::Limits::new(Size::ZERO, Size::new(200.0, 40.0));
        let started = Instant::now();
        let mut element = Elapsed::live_since(started).view();
        let mut tree = Tree::new(element.as_widget());
        let mut node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits)
            .move_to(Point::new(10.0, 10.0));

        let t_5s = started + Duration::from_secs(5);
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &Event::Window(window::Event::RedrawRequested(t_5s)),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut clipboard::Null,
            &mut shell,
            &viewport,
        );
        assert!(shell.is_layout_invalid());
        assert_eq!(
            shell.redraw_request(),
            window::RedrawRequest::At(t_5s + Duration::from_secs(1))
        );
        assert!(messages.is_empty());
        node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits)
            .move_to(Point::new(10.0, 10.0));
        let a11y =
            element
                .as_widget()
                .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
        let label = a11y.root().first().and_then(|entry| entry.node().label());
        assert_eq!(label, Some("5s"));
    }
}
