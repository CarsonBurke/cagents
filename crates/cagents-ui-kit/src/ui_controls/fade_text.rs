//! One line of text that fades out where it runs out of room.

use std::borrow::Cow;
use std::ops::Range;

use unicode_segmentation::UnicodeSegmentation;

use cosmic::iced::advanced::{
    Clipboard, Layout, Shell, Widget, layout,
    renderer::{self, Renderer as _},
    widget::{Id, Operation, Tree, tree},
};
use cosmic::iced::widget::text::{Catalog as _, LineHeight, Shaping, Wrapping};
use cosmic::iced::{Event, Font, Length, Pixels, Rectangle, Size, Vector, mouse};
use cosmic::{Element, Renderer, Theme};

use crate::design;

mod highlighted;
mod two_lines;
pub use two_lines::MeasuredWidth;
#[cfg(test)]
pub(crate) use two_lines::SHAPED;

/// How far into the text the fade reaches.
///
/// About two narrow glyphs at body size: enough to read as the text running
/// on past the edge, short enough that the visible words stay legible.
const FADE: f32 = 24.0;

/// How many steps the fade is drawn in.
///
/// The renderer has no alpha mask, so the fading stretch is drawn as narrow
/// clipped copies of the same paragraph, each a step fainter. Two logical
/// pixels a step is finer than a glyph stroke, so the steps read as a ramp.
const STEPS: usize = 12;

/// Which end of the line gives way when the text does not fit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FadeEdge {
    /// The text starts at the leading edge and fades at the trailing one:
    /// names and titles, read from their start.
    #[default]
    End,
    /// The text ends at the trailing edge and fades at the leading one:
    /// paths, which are told apart by their last components.
    Start,
    /// The text keeps both its ends and gives way in the middle, where an
    /// ellipsis stands for what is left out: a line whose start and end each
    /// say something the other cannot, such as `author · base ← head`, or a
    /// file name whose tail and extension tell it from its siblings.
    ///
    /// Two halves fading into each other read as a smudge in the middle of
    /// a word, so this edge is elided at whole glyphs instead. A line held
    /// to a [`FadeText::limit`], or with marks, fades at its end.
    Middle,
}

impl FadeEdge {
    /// The edge a file list's label gives way at, from the label as it is
    /// drawn rather than the path behind it.
    ///
    /// A path, or a rename `old → new`, is told apart by its end, the file it
    /// names, so it gives way at its start. A bare name, as a tree draws under
    /// its folder, is read from its start but told from its siblings by its
    /// end: `report_v1.md` and `report_v2.md`, a timestamp, the extension. It
    /// keeps both, eliding the middle.
    pub fn for_file(label: &str) -> Self {
        if label.contains(['/', '\\', '\u{2192}']) {
            Self::Start
        } else {
            Self::Middle
        }
    }
}

/// One line of UI text that fades at its edge when it overflows, instead of
/// being cut short with an ellipsis, except in the middle (see
/// [`FadeEdge::Middle`]). Given [`FadeText::lines`], a few lines
/// that wrap, the last fading at its end where there is more.
///
/// The fade is an alpha ramp on the glyphs themselves, not a gradient painted
/// over them, so it is right on any surface, in every hover, selection and
/// theme state, without knowing what is behind it. Text that fits is drawn
/// once, untouched. The fade stays inside the text's own bounds, so a status
/// icon or control after it in the row is never faded.
///
/// Accessibility and any tooltip see the whole text: only the drawing is cut,
/// and a text held to [`FadeText::limit`] is still named in full.
///
/// The colour comes from [`FadeText::class`], never from the text itself, so
/// the faded steps always match the unfaded part.
pub struct FadeText<'a> {
    content: Cow<'a, str>,
    role: Role,
    size: Option<f32>,
    line_height: Option<LineHeight>,
    font: Option<Font>,
    shaping: Shaping,
    class: cosmic::theme::Text,
    width: Length,
    edge: FadeEdge,
    limit: Option<usize>,
    whole: bool,
    least: f32,
    lines: usize,
    marks: Vec<Mark>,
    accessible_name: Option<String>,
    continues: bool,
    selectable: bool,
    struck: bool,
}

/// A stretch of a line set apart from the rest: drawn in a colour of its
/// own, in bold when it is a match or in a face of its own when it is
/// highlighted code, and over a ground of its own where one is given.
struct Mark {
    /// Byte range into the content.
    range: Range<usize>,
    class: cosmic::theme::Text,
    face: Face,
    ground: Option<cosmic::iced::Color>,
}

/// The face a [`Mark`] is set in.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Face {
    /// The line's own.
    Line,
    /// The line's own, in bold.
    Bold,
    Font(Font),
}

/// A stretch of a line set in a style of its own; see [`FadeText::styled`].
#[derive(Clone, Debug, PartialEq)]
pub struct Stretch {
    /// Byte range into the line, after the stretch before it.
    pub range: Range<usize>,
    pub color: cosmic::iced::Color,
    /// Its face, where not the line's own, such as highlighted code's bold
    /// or italic.
    pub font: Option<Font>,
    /// What it is drawn over, where not the line's own surface, such as the
    /// words a change replaced.
    pub ground: Option<cosmic::iced::Color>,
}

/// The [`design`] text a line is set as, whose size, line box and face it
/// takes.
#[derive(Clone, Copy)]
enum Role {
    Body,
    Transcript,
    Caption,
    Heading,
    Title,
}

impl Role {
    /// The text this role is set as.
    fn text<'a>(
        self,
        content: impl Into<Cow<'a, str>> + 'a,
    ) -> cosmic::widget::text::Text<'a, Theme, Renderer> {
        match self {
            Role::Body => design::body(content),
            Role::Transcript => design::transcript(content),
            Role::Caption => design::caption(content),
            Role::Heading => design::heading(content),
            Role::Title => design::title(content),
        }
    }

    /// The size, line box and face of [`Self::text`], for a line that is
    /// shaped by hand. A test holds the two to the same metrics.
    fn format(self) -> (f32, LineHeight, Font) {
        let absolute = |line: f32| LineHeight::Absolute(Pixels(line));
        match self {
            Role::Body => (design::TEXT_BODY, absolute(design::LINE_BODY), font()),
            Role::Transcript => (
                design::TEXT_TRANSCRIPT,
                absolute(design::LINE_TRANSCRIPT),
                font(),
            ),
            Role::Caption => (design::TEXT_CAPTION, absolute(design::LINE_CAPTION), font()),
            Role::Heading => (
                design::TEXT_HEADING,
                absolute(design::LINE_BODY),
                design::heading_font(),
            ),
            Role::Title => (
                design::TEXT_TITLE,
                absolute(design::LINE_TITLE),
                design::title_font(),
            ),
        }
    }
}

fn font() -> Font {
    cosmic::font::default()
}

/// One line of body text; see [`FadeText`].
pub fn fade_text<'a>(content: impl Into<Cow<'a, str>>) -> FadeText<'a> {
    FadeText {
        content: content.into(),
        role: Role::Body,
        size: None,
        line_height: None,
        font: None,
        shaping: Shaping::default(),
        class: cosmic::theme::Text::Default,
        width: Length::Shrink,
        edge: FadeEdge::End,
        limit: None,
        whole: false,
        least: 0.0,
        lines: 1,
        marks: Vec::new(),
        accessible_name: None,
        continues: false,
        selectable: false,
        struck: false,
    }
}

/// A file or folder's name in a file list, as body text giving way at the
/// edge [`FadeEdge::for_file`] picks for it as drawn: a tree's bare name keeps
/// its start and its tail, a flat list's path keeps its end.
pub fn file_label<'a>(label: impl Into<Cow<'a, str>>) -> FadeText<'a> {
    let label = label.into();
    let edge = FadeEdge::for_file(&label);
    fade_text(label).edge(edge)
}

/// The room a [`file_label`] needs to show the name of the file, to measure
/// rather than to draw: for a bare name all of it, and for a path its last
/// component clear of the fade that the folders before it go under.
pub fn file_name_room<'a, Message: 'a>(label: &'a str) -> Element<'a, Message> {
    let (faded, name) = match FadeEdge::for_file(label) {
        FadeEdge::Start => {
            let name = label.rsplit(['/', '\\']).next().unwrap_or(label);
            (FADE, name)
        }
        FadeEdge::Middle | FadeEdge::End => (0.0, label),
    };
    cosmic::widget::container(file_label(name))
        .padding(cosmic::iced::Padding {
            left: faded,
            ..cosmic::iced::Padding::ZERO
        })
        .into()
}

impl<'a> FadeText<'a> {
    /// A [`design::caption`], in the muted caption colour.
    pub fn caption(content: impl Into<Cow<'a, str>>) -> Self {
        Self {
            role: Role::Caption,
            class: cosmic::theme::Text::Custom(design::muted_text),
            ..fade_text(content)
        }
    }

    /// A [`design::transcript`] line: a row of a conversation's transcript.
    pub fn transcript(content: impl Into<Cow<'a, str>>) -> Self {
        Self {
            role: Role::Transcript,
            ..fade_text(content)
        }
    }

    /// A [`design::heading`].
    pub fn heading(content: impl Into<Cow<'a, str>>) -> Self {
        Self {
            role: Role::Heading,
            ..fade_text(content)
        }
    }

    /// A [`design::title`].
    pub fn title(content: impl Into<Cow<'a, str>>) -> Self {
        Self {
            role: Role::Title,
            ..fade_text(content)
        }
    }

    /// A [`design::section_heading`].
    pub fn section_heading(content: impl Into<Cow<'a, str>>) -> Self {
        fade_text(content)
            .size(design::TEXT_DESCRIPTION)
            .line_height(LineHeight::Absolute(design::LINE_DESCRIPTION.into()))
            .font(design::section_heading_font())
            .class(cosmic::theme::Text::Custom(design::muted_text))
    }

    pub fn size(mut self, size: impl Into<Pixels>) -> Self {
        self.size = Some(size.into().0);
        self
    }

    pub fn line_height(mut self, line_height: impl Into<LineHeight>) -> Self {
        self.line_height = Some(line_height.into());
        self
    }

    pub fn font(mut self, font: Font) -> Self {
        self.font = Some(font);
        self
    }

    /// How the text is shaped. Plain ASCII is not kerned by default, and a
    /// text with marks, like Markdown, always is: a line that takes the place
    /// of one of those is shaped as it is, so that no letter moves.
    pub fn shaping(mut self, shaping: Shaping) -> Self {
        self.shaping = shaping;
        self
    }

    pub fn class(mut self, class: cosmic::theme::Text) -> Self {
        self.class = class;
        self
    }

    /// How wide the line may be. Like any text it shrinks to fit by default,
    /// and is held to the room its row leaves it; [`Length::Fill`] takes all
    /// of that room, so a trailing sibling stays at the row's end.
    pub fn width(mut self, width: impl Into<Length>) -> Self {
        self.width = width.into();
        self
    }

    pub fn edge(mut self, edge: FadeEdge) -> Self {
        self.edge = edge;
        self
    }

    /// Shows at most `chars` characters (grapheme clusters, so an emoji or
    /// an accented letter is never split), fading out the last of them when
    /// there were more, for a label held to a budget of its own rather than
    /// to the room its row has left. At [`FadeEdge::Start`] it keeps the last
    /// of them instead, and fades the first.
    pub fn limit(mut self, chars: usize) -> Self {
        self.limit = Some(chars);
        self
    }

    /// Draws the text only where it fits whole, and nothing where it would
    /// fade: for a term such as a type name, whose start alone reads as a
    /// different word or as text cut off, and which its row can do without.
    pub fn whole(mut self) -> Self {
        self.whole = true;
        self
    }

    /// Draws nothing, and takes no room, where its row leaves it less than
    /// `width` and the line doesn't fit: a few faded pixels of a name read
    /// as a smudge rather than as the name. For a single unmarked line.
    pub fn least(mut self, width: f32) -> Self {
        self.least = width;
        self
    }

    /// Lets the text wrap over at most `lines` lines, at words where it can
    /// and anywhere in a word too long for one, the last line fading at its
    /// end where there is more. For a preview, a summary or a reason whose
    /// first few lines say what it is.
    ///
    /// Line breaks in the text are kept. [`FadeText::whole`] and the fade's
    /// edge apply only to a single line.
    pub fn lines(mut self, lines: usize) -> Self {
        self.lines = lines.max(1);
        self
    }

    /// The text across its row: on one line, as it is without this, or over
    /// two lines each `line` high where its row has the height for both, with
    /// an ellipsis where even those do not hold it. The row decides which, by
    /// the height it gives, so what else is in it never adds a line.
    ///
    /// The two lines are shaped when they are drawn. [`FadeText::limit`],
    /// [`FadeText::whole`] and [`FadeText::least`] apply only to the one.
    pub fn two_lines_of<Message: 'a>(self, line: f32) -> Element<'a, Message> {
        two_lines::element(self, line)
    }

    /// Sets the stretches of the text at `ranges`, byte ranges in order, in
    /// bold and in `class`'s colour: the matches of a search. They fade with
    /// the rest of the line.
    pub fn highlight(mut self, ranges: &[Range<usize>], class: cosmic::theme::Text) -> Self {
        self.marks.extend(ranges.iter().map(|range| Mark {
            range: range.clone(),
            class,
            face: Face::Bold,
            ground: None,
        }));
        self
    }

    /// Draws the stretch of the text at `range`, a byte range after any
    /// stretch marked before it, in `class`'s colour: a fact among others
    /// on the line that has a tone of its own.
    pub fn tint(mut self, range: Range<usize>, class: cosmic::theme::Text) -> Self {
        self.marks.push(Mark {
            range,
            class,
            face: Face::Line,
            ground: None,
        });
        self
    }

    /// Sets each of `stretches`, in order, in its own colour and face and
    /// over its own ground, as highlighted code is: they fade with the rest
    /// of the line.
    ///
    /// Stretches in a fixed colour are drawn with one pass over the part of
    /// the line that does not fade, however many there are, so a line of
    /// code costs about what a plain line does.
    pub fn styled(mut self, stretches: impl IntoIterator<Item = Stretch>) -> Self {
        self.marks.extend(stretches.into_iter().map(|stretch| Mark {
            range: stretch.range,
            class: cosmic::theme::Text::Color(stretch.color),
            face: stretch.font.map_or(Face::Line, Face::Font),
            ground: stretch.ground,
        }));
        self
    }

    /// Fades at its edge even where it fits, when `more` holds: for a text
    /// already cut short of its whole before it got here, such as a preview
    /// bounded for memory or an excerpt that starts partway into its line.
    pub fn continues(mut self, more: bool) -> Self {
        self.continues = more;
        self
    }

    /// Lets the text be selected and copied, and stops keyboard focus on it
    /// so it can be from the keyboard too: diagnostic detail someone pastes
    /// into a report or a search. It fades as it would otherwise, its
    /// selection and focus ring included. Not for a text with marks.
    pub fn selectable(mut self) -> Self {
        self.selectable = true;
        self
    }

    /// Strikes the text through, line by line, the strike fading with the
    /// words it crosses: something done or withdrawn, still read as context.
    pub fn struck(mut self) -> Self {
        self.struck = true;
        self
    }

    /// Overrides the accessible label read out by assistive technology while
    /// keeping the drawn text unchanged.
    pub fn accessible_name(mut self, name: impl Into<String>) -> Self {
        self.accessible_name = Some(name.into());
        self
    }

    fn into_faded<Message: 'a>(self, cut: bool, name: AccessibleName) -> Element<'a, Message> {
        use cosmic::iced::core::text::{Ellipsize, EllipsizeHeightLimit};
        let wraps = self.lines > 1;
        // The shaper elides the middle at whole glyphs and lays the line out
        // as wide as what it keeps, so the line fits and is drawn whole.
        let elides = !wraps && !cut && self.edge == FadeEdge::Middle;
        let wrapping = if wraps {
            Wrapping::WordOrGlyph
        } else {
            Wrapping::None
        };
        let ellipsize = if elides {
            Ellipsize::Middle(EllipsizeHeightLimit::Lines(1))
        } else {
            Ellipsize::None
        };
        let line: Element<'a, Message> = if self.selectable {
            let (size, line_height, font) = self.role.format();
            // Selectable text sends nothing, so it is built for a message
            // that cannot be, which any line's message stands in for.
            let line: Element<'a, std::convert::Infallible> =
                cosmic::widget::selectable_text(self.content)
                    .focus_stop(true)
                    .size(self.size.unwrap_or(size))
                    .line_height(self.line_height.unwrap_or(line_height))
                    .font(self.font.unwrap_or(font))
                    .wrapping(wrapping)
                    .ellipsize(ellipsize)
                    .shaping(self.shaping)
                    .width(self.width)
                    // The colour is applied by the fade, step by step.
                    .class(cosmic::theme::Text::Default)
                    .into();
            line.map(|never| match never {})
        } else {
            let mut line = self
                .role
                .text(self.content)
                .wrapping(wrapping)
                .ellipsize(ellipsize)
                .shaping(self.shaping)
                .width(self.width)
                // The colour is applied by the fade, step by step.
                .class(cosmic::theme::Text::Default);
            if let Some(size) = self.size {
                line = line.size(size);
            }
            if let Some(line_height) = self.line_height {
                line = line.line_height(line_height);
            }
            if let Some(font) = self.font {
                line = line.font(font);
            }
            line.into()
        };
        Element::new(Faded {
            line,
            selectable: self.selectable,
            struck: self.struck,
            class: Some(self.class),
            edge: self.edge,
            name,
            cut,
            whole: self.whole && !wraps,
            least: if wraps { 0.0 } else { self.least },
            lines: self.lines,
        })
    }
}

impl<'a, Message: 'a> From<FadeText<'a>> for Element<'a, Message> {
    fn from(text: FadeText<'a>) -> Self {
        if !text.marks.is_empty() {
            debug_assert!(
                !text.selectable && !text.struck,
                "highlighted text is neither selectable nor struck through"
            );
            return highlighted::element(text);
        }
        let content = if text.lines > 1 {
            text.content
        } else {
            one_line(text.content)
        };
        // What a budget cuts from the drawing is still read out.
        let explicit = text.accessible_name.clone();
        let name = text.limit.map(|_| content.clone().into_owned());
        let (content, cut) = within(content, text.limit, text.edge);
        let name = match explicit.or_else(|| name.filter(|_| cut)) {
            Some(full) => AccessibleName::Full(full),
            None => AccessibleName::Text,
        };
        let cut = cut || text.continues;
        FadeText { content, ..text }.into_faded(cut, name)
    }
}

/// `content` on a single line: a line break would make the label a line
/// taller and drop what follows it from view, so the lines run on instead,
/// a space apart, and the fade says where they go on past the edge.
fn one_line(content: Cow<'_, str>) -> Cow<'_, str> {
    if !content.contains(['\n', '\r']) {
        return content;
    }
    Cow::Owned(
        content
            .split(['\n', '\r'])
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>()
            .join(" "),
    )
}

/// `content` held to `limit` grapheme clusters, the first of them or, giving
/// way at [`FadeEdge::Start`], the last, and whether any were cut. A cut
/// leaves no space at the cut edge for the fade to spend itself on.
fn within(content: Cow<'_, str>, limit: Option<usize>, edge: FadeEdge) -> (Cow<'_, str>, bool) {
    let Some(limit) = limit else {
        return (content, false);
    };
    let kept = if edge == FadeEdge::Start {
        let mut back = content.grapheme_indices(true).rev();
        let start = match limit.checked_sub(1) {
            Some(last) => match back.nth(last) {
                Some((start, _)) => start,
                None => return (content, false),
            },
            None => content.len(),
        };
        if start == 0 {
            return (content, false);
        }
        start..content.len()
    } else {
        let Some((end, _)) = content.grapheme_indices(true).nth(limit) else {
            return (content, false);
        };
        0..end
    };
    fn trim(text: &str, edge: FadeEdge) -> &str {
        if edge == FadeEdge::Start {
            text.trim_start()
        } else {
            text.trim_end()
        }
    }
    let kept = match content {
        Cow::Borrowed(text) => Cow::Borrowed(trim(&text[kept], edge)),
        Cow::Owned(text) => Cow::Owned(trim(&text[kept], edge).to_owned()),
    };
    (kept, true)
}

enum AccessibleName {
    Text,
    /// The whole text, when a budget cut what is drawn of it.
    Full(String),
}

struct Faded<'a, Message> {
    line: Element<'a, Message>,
    /// The line is selectable text, which draws its own selection and focus
    /// ring.
    selectable: bool,
    /// The line is struck through.
    struck: bool,
    /// The text colour, or the inherited one when the line brings its own.
    class: Option<cosmic::theme::Text>,
    edge: FadeEdge,
    name: AccessibleName,
    /// The text was cut to a budget, so it fades even where it fits.
    cut: bool,
    /// The text is drawn whole or not at all.
    whole: bool,
    /// Less room than this, too little for the line, leaves it out.
    least: f32,
    /// The most lines the text wraps over; one does not wrap.
    lines: usize,
}

/// A text read out as `name` where `layout` shows it, whatever of it is drawn.
fn paragraph_node(layout: Layout<'_>, name: &str, id: Id) -> iced_accessibility::A11yTree {
    use iced_accessibility::{
        A11yTree,
        accesskit::{Live, Node, Rect, Role},
    };
    let bounds = layout.bounds() - layout.virtual_offset();
    let mut node = Node::new(Role::Paragraph);
    node.set_label(name.to_owned().into_boxed_str());
    node.set_bounds(Rect::new(
        f64::from(bounds.x),
        f64::from(bounds.y),
        f64::from(bounds.x + bounds.width),
        f64::from(bounds.y + bounds.height),
    ));
    node.set_live(Live::Polite);
    A11yTree::leaf(node, id)
}

/// What layout measured of the text.
#[derive(Clone, Copy, Default)]
struct Measured {
    /// The line's natural width.
    natural: f32,
    /// Where wrapped text is held to fewer lines than it takes, or was cut
    /// to a budget, the last line it shows, which fades.
    last: Option<LastLine>,
}

/// The last line a wrapped text shows, from the text's top left.
#[derive(Clone, Copy, Debug, PartialEq)]
struct LastLine {
    /// The bottom of the last line shown, which may be blank.
    bottom: f32,
    /// The box of the last shown line with ink, which fades.
    top: f32,
    height: f32,
    /// Across, from the start of its first glyph to the end of its last,
    /// passing over the spaces a wrap leaves at a line's end.
    ink: (f32, f32),
    /// Set right to left, so its end is on the left.
    rtl: bool,
}

type TextState = cosmic::iced::advanced::widget::text::State<
    <Renderer as cosmic::iced::advanced::text::Renderer>::Paragraph,
>;

/// The state of the text `tree` draws, whether plain or selectable: selectable
/// text with a context menu keeps its text's state beneath its own.
fn text_state(tree: &Tree) -> Option<&TextState> {
    let text = tree::Tag::of::<TextState>();
    if tree.tag == text {
        return Some(tree.state.downcast_ref::<TextState>());
    }
    match tree.children.as_slice() {
        [inner] if inner.tag == text => Some(inner.state.downcast_ref::<TextState>()),
        _ => None,
    }
}

/// How far a selectable text's keyboard focus ring stands off its letters, as
/// [`cosmic::widget::selectable_text`] draws it.
const FOCUS_RING_GAP: f32 = 3.0;

/// The keyboard focus ring a selectable text draws around itself, drawn for a
/// faded one, whose own would be clipped away with the steps of its fade.
fn focus_ring(renderer: &mut Renderer, theme: &Theme, bounds: Rectangle) {
    let cosmic = theme.cosmic();
    let on: cosmic::iced::Color = theme.current_container().on.into();
    let edge = if cosmic.is_high_contrast {
        on
    } else {
        cosmic::iced::Color {
            a: on.a * 0.36,
            ..on
        }
    };
    renderer.fill_quad(
        renderer::Quad {
            bounds: bounds.expand(FOCUS_RING_GAP),
            border: cosmic::iced::Border {
                color: edge,
                width: 1.0,
                radius: cosmic.corner_radii.radius_s.into(),
            },
            ..renderer::Quad::default()
        },
        cosmic::iced::Color::TRANSPARENT,
    );
}

/// Where a struck line's strike runs on each line `buffer` shows, at most
/// `lines` of them, from the text's top left: through the middle of the line
/// box, across its ink, as iced strikes rich text through.
fn strikes(
    buffer: &cosmic::iced::advanced::graphics::text::cosmic_text::Buffer,
    lines: usize,
) -> Vec<Rectangle> {
    buffer
        .layout_runs()
        .take(lines)
        .filter_map(|run| {
            let ink = run
                .glyphs
                .iter()
                .filter(|glyph| {
                    run.text
                        .get(glyph.start..glyph.end)
                        .is_some_and(|text| !text.chars().all(char::is_whitespace))
                })
                .fold(None::<(f32, f32)>, |ink, glyph| {
                    let (start, end) = (glyph.x, glyph.x + glyph.w);
                    Some(match ink {
                        Some((from, to)) => (from.min(start), to.max(end)),
                        None => (start, end),
                    })
                })?;
            Some(Rectangle {
                x: ink.0,
                y: run.line_top + run.line_height / 2.0,
                width: ink.1 - ink.0,
                height: 1.0,
            })
        })
        .collect()
}

/// Draws `text`, one line `natural` wide, from `position` through `slot`,
/// fading at its end where it does not fit, as a [`FadeText`] does: for a
/// widget that draws its own text, such as a picker's trigger and menu,
/// rather than holding a [`FadeText`] as a child. Measure `natural` once, as
/// the text changes, rather than as it is drawn.
pub(crate) fn fill_faded(
    renderer: &mut Renderer,
    text: cosmic::iced::advanced::text::Text<String>,
    position: cosmic::iced::Point,
    color: cosmic::iced::Color,
    slot: Rectangle,
    natural: f32,
) {
    use cosmic::iced::advanced::text::Renderer as _;
    if Drawn::of(natural, slot.width, false, false) == Drawn::Whole {
        renderer.fill_text(text, position, color, slot);
        return;
    }
    for region in regions(slot, FadeEdge::End, natural) {
        let color = cosmic::iced::Color {
            a: color.a * region.alpha,
            ..color
        };
        renderer.fill_text(text.clone(), position, color, region.clip);
    }
}

/// How a line is drawn in the room it was given.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Drawn {
    Whole,
    Faded,
    Nothing,
}

impl Drawn {
    /// For a line `natural` wide in `room`, `cut` to a budget, that may be
    /// drawn only `whole`.
    fn of(natural: f32, room: f32, cut: bool, whole: bool) -> Self {
        match (!cut && natural <= room + 0.5, whole) {
            (true, _) => Self::Whole,
            (false, false) => Self::Faded,
            (false, true) => Self::Nothing,
        }
    }
}

/// The end of a stretch of text that fades.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Side {
    End,
    Start,
}

/// The clip of each fading step across `fade`, faintest last, with the share
/// of the colour's alpha it keeps.
///
/// Step edges are computed from the fade's ends rather than accumulated, so
/// neighbouring steps share an edge exactly and the renderer's rounding of
/// each clip to whole pixels never leaves a gap or a doubled column.
fn steps(fade: Rectangle, side: Side) -> impl Iterator<Item = (Rectangle, f32)> {
    let at = move |index: usize| fade.x + fade.width * index as f32 / STEPS as f32;
    (0..STEPS).map(move |index| {
        let clip = Rectangle {
            x: at(index),
            width: at(index + 1) - at(index),
            ..fade
        };
        // Toward the side the text gives way at.
        let position = (index as f32 + 0.5) / STEPS as f32;
        let alpha = match side {
            Side::End => 1.0 - position,
            Side::Start => position,
        };
        (clip, alpha)
    })
}

/// The part of `bounds` a line overflowing it is drawn whole in, and the
/// part it fades over at `side`.
///
/// The fade reaches [`FADE`] into the line, but never past half its width,
/// so even a very narrow slot keeps its first glyphs at full strength.
fn split(bounds: Rectangle, side: Side) -> (Rectangle, Rectangle) {
    let depth = FADE.min(bounds.width / 2.0);
    let solid = Rectangle {
        width: bounds.width - depth,
        ..bounds
    };
    let fade = Rectangle {
        width: depth,
        ..bounds
    };
    match side {
        Side::End => (
            solid,
            Rectangle {
                x: bounds.x + bounds.width - depth,
                ..fade
            },
        ),
        Side::Start => (
            Rectangle {
                x: bounds.x + depth,
                ..solid
            },
            fade,
        ),
    }
}

/// One clip a faded line is drawn through: where across, at what share of
/// its colour's alpha, and how far the line is moved back for it.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Region {
    clip: Rectangle,
    alpha: f32,
    shift: f32,
}

/// The clips that draw a line `natural` wide, overflowing `bounds` or cut to
/// a budget, giving way at `edge`. Together they tile, each drawn once, the
/// part of `bounds` the line reaches across: a line cut short of its slot's
/// end fades over its own last glyphs, not over the empty room after them.
fn regions(bounds: Rectangle, edge: FadeEdge, natural: f32) -> Vec<Region> {
    let bounds = Rectangle {
        width: bounds.width.min(natural),
        ..bounds
    };
    // A line that keeps its end is drawn moved back so its end meets the
    // far edge.
    let back = (natural - bounds.width).max(0.0);
    let side = |part: Rectangle, side: Side, shift: f32| {
        let (solid, fade) = split(part, side);
        let solid = Region {
            clip: solid,
            alpha: 1.0,
            shift,
        };
        std::iter::once(solid).chain(steps(fade, side).map(move |(clip, alpha)| Region {
            clip,
            alpha,
            shift,
        }))
    };
    match edge {
        // A middle that is faded rather than elided is a line cut to a
        // budget or one with marks; it fades at its end, as a name does.
        FadeEdge::End | FadeEdge::Middle => side(bounds, Side::End, 0.0).collect(),
        FadeEdge::Start => side(bounds, Side::Start, back).collect(),
    }
}

/// The last of `lines` lines that `buffer`'s wrapped text shows, when it
/// takes more lines than that or was `cut` to a budget; `None` when it shows
/// all of itself. A blank line, such as one between paragraphs, cannot show
/// that more follows, so the fade goes on the last shown line with ink.
fn last_line(
    buffer: &cosmic::iced::advanced::graphics::text::cosmic_text::Buffer,
    lines: usize,
    cut: bool,
) -> Option<LastLine> {
    let mut runs = buffer.layout_runs();
    let shown: Vec<_> = runs.by_ref().take(lines).collect();
    let bottom = shown.last()?;
    if runs.next().is_none() && !cut {
        return None;
    }
    let ink = |run: &cosmic::iced::advanced::graphics::text::cosmic_text::LayoutRun<'_>| {
        run.glyphs
            .iter()
            .filter(|glyph| {
                run.text
                    .get(glyph.start..glyph.end)
                    .is_some_and(|text| !text.chars().all(char::is_whitespace))
            })
            .fold(None::<(f32, f32)>, |ink, glyph| {
                let (start, end) = (glyph.x, glyph.x + glyph.w);
                Some(match ink {
                    Some((from, to)) => (from.min(start), to.max(end)),
                    None => (start, end),
                })
            })
    };
    let (last, ink) = shown
        .iter()
        .rev()
        .find_map(|run| ink(run).map(|ink| (run, ink)))
        // Nothing but blank lines shown: none fades, and none past them shows.
        .unwrap_or((bottom, (0.0, 0.0)));
    Some(LastLine {
        bottom: bottom.line_top + bottom.line_height,
        top: last.line_top,
        height: last.line_height,
        ink,
        rtl: last.rtl,
    })
}

/// One clip a line is drawn through, at what share of its colour's alpha,
/// and how far across it is moved back for it.
type Piece = (Rectangle, f32, f32);

impl<Message> Faded<'_, Message> {
    /// The clips the line is drawn through in `bounds`, as `measured`: the
    /// viewport alone for a line drawn whole, none for one left out, and for
    /// one that fades, the part drawn whole and each step of the fade.
    fn pieces(&self, measured: Measured, bounds: Rectangle, viewport: &Rectangle) -> Vec<Piece> {
        if self.lines > 1 {
            let Some(last) = measured.last else {
                return vec![(*viewport, 1.0, 0.0)];
            };
            // The lines above the last are drawn whole, and nothing below
            // the last line's box.
            let top = bounds.y + last.top;
            let above = Rectangle {
                height: top - viewport.y,
                ..*viewport
            };
            // The last line fades over the end of its own words, which a
            // wrap leaves short of the right edge, toward the side its
            // text is read to.
            let (start, end) = if last.rtl {
                (bounds.x + last.ink.0, viewport.x + viewport.width)
            } else {
                (viewport.x, bounds.x + last.ink.1)
            };
            let ink = Rectangle {
                x: bounds.x + last.ink.0,
                width: last.ink.1 - last.ink.0,
                y: top,
                height: last.height,
            };
            let side = if last.rtl { Side::Start } else { Side::End };
            let (solid, fade) = split(ink, side);
            // The solid part runs out to the viewport away from the fade, so
            // ink that overhangs the line's start is kept.
            let solid = match side {
                Side::End => Rectangle {
                    x: start,
                    width: solid.x + solid.width - start,
                    ..solid
                },
                Side::Start => Rectangle {
                    width: end - solid.x,
                    ..solid
                },
            };
            return [(above, 1.0, 0.0), (solid, 1.0, 0.0)]
                .into_iter()
                .chain(steps(fade, side).map(|(clip, alpha)| (clip, alpha, 0.0)))
                .collect();
        }
        match Drawn::of(measured.natural, bounds.width, self.cut, self.whole) {
            Drawn::Nothing => Vec::new(),
            // Text that fits is drawn as any text is, clipped only to the
            // viewport, so ink above or below its line box is kept.
            Drawn::Whole => vec![(*viewport, 1.0, 0.0)],
            // Each clip bounds the line across only; up and down the
            // viewport decides, as it does for text that fits.
            Drawn::Faded => regions(bounds, self.edge, measured.natural)
                .into_iter()
                .map(|region| {
                    let clip = Rectangle {
                        y: viewport.y,
                        height: viewport.height,
                        ..region.clip
                    };
                    (clip, region.alpha, region.shift)
                })
                .collect(),
        }
    }
}

impl<Message> Widget<Message, Theme, Renderer> for Faded<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<Measured>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(Measured::default())
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.line)]
    }

    fn diff(&mut self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_mut(&mut self.line));
    }

    fn size(&self) -> Size<Length> {
        self.line.as_widget().size()
    }

    fn size_hint(&self) -> Size<Length> {
        self.line.as_widget().size_hint()
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let line = &mut tree.children[0];
        // Plain text keeps its shaped paragraph, which knows its full width
        // whatever room it is laid out in. Anything else is measured by
        // laying it out with all the room it wants first; unwrapped text
        // only re-flows for that, it is not shaped again.
        let plain = text_state(line).is_some();
        if self.lines > 1 && plain {
            // Wrapped over every line it takes, so the paragraph knows
            // whether there are more than it shows; only the line box is
            // held to the lines shown.
            let room =
                layout::Limits::new(limits.min(), Size::new(limits.max().width, f32::INFINITY));
            let node = self.line.as_widget_mut().layout(line, renderer, &room);
            let buffer = text_state(line)
                .expect("plain text")
                .paragraph
                .raw()
                .buffer();
            let last = last_line(buffer, self.lines, self.cut);
            let height = last.map_or(node.size().height, |last| last.bottom);
            *tree.state.downcast_mut::<Measured>() = Measured {
                natural: node.size().width,
                last,
            };
            return layout::Node::new(Size::new(
                node.size().width,
                height.clamp(limits.min().height, limits.max().height),
            ));
        }
        let unbounded = (!plain).then(|| {
            let room =
                layout::Limits::new(limits.min(), Size::new(f32::INFINITY, limits.max().height));
            self.line
                .as_widget_mut()
                .layout(line, renderer, &room)
                .size()
                .width
        });
        let node = self.line.as_widget_mut().layout(line, renderer, limits);
        let natural = unbounded.unwrap_or_else(|| {
            text_state(line)
                .expect("plain text")
                .paragraph
                .min_bounds()
                .width
        });
        *tree.state.downcast_mut::<Measured>() = Measured {
            natural,
            last: None,
        };
        let width = node.size().width;
        if width < self.least && natural > width + 0.5 {
            return layout::Node::new(Size::new(0.0, node.size().height));
        }
        node
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        self.line
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        self.line.as_widget_mut().update(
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

    /// The line's own overlay, such as the menu selectable text opens where
    /// it has no popup to open it in.
    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<cosmic::iced::advanced::overlay::Element<'b, Message, Theme, Renderer>> {
        self.line.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        self.line.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let bounds = layout.bounds();
        // Left out for want of room, or with nothing to draw.
        if bounds.width <= 0.0 || bounds.intersection(viewport).is_none() {
            return;
        }
        let color = self
            .class
            .as_ref()
            .and_then(|class| theme.style(class).color)
            .unwrap_or(style.text_color);
        let measured = *tree.state.downcast_ref::<Measured>();
        let pieces = self.pieces(measured, bounds, viewport);
        let faded = pieces.len() > 1;
        let text = text_state(&tree.children[0]);
        // A selection's wash and a focus ring are quads, which a clip given
        // to the text does not hold, so each step of a fade would paint them
        // again. Each step of a focused selectable line is drawn in a layer
        // of its own instead, within the line's bounds; the ring, outside
        // them, is drawn once afterwards.
        let decorated = faded && self.selectable && text.is_some_and(TextState::is_focused);
        // Draws the line through `clip`, at `alpha` of its colour, moved
        // back by `shift`.
        let draw = |renderer: &mut Renderer, clip: Rectangle, alpha: f32, shift: f32| {
            let Some(clip) = clip.intersection(viewport) else {
                return;
            };
            let clip = if decorated {
                match clip.intersection(&bounds) {
                    Some(clip) => clip,
                    None => return,
                }
            } else {
                clip
            };
            let style = renderer::Style {
                text_color: cosmic::iced::Color {
                    a: color.a * alpha,
                    ..color
                },
                ..*style
            };
            let line = |renderer: &mut Renderer| {
                renderer.with_translation(Vector::new(-shift, 0.0), |renderer| {
                    // The clip is given before the move, which applies to it too.
                    let clip = clip + Vector::new(shift, 0.0);
                    self.line.as_widget().draw(
                        &tree.children[0],
                        renderer,
                        theme,
                        &style,
                        layout,
                        cursor,
                        &clip,
                    );
                });
            };
            if decorated {
                renderer.with_layer(clip, line);
            } else {
                line(renderer);
            }
        };
        for &(clip, alpha, shift) in &pieces {
            draw(renderer, clip, alpha, shift);
        }
        if decorated && text.is_some_and(TextState::is_keyboard_focused) {
            focus_ring(renderer, theme, bounds);
        }
        if self.struck
            && let Some(text) = text
        {
            for strike in strikes(text.paragraph.raw().buffer(), self.lines) {
                // On a whole pixel row where it is drawn, so it stays sharp.
                let strike = Rectangle {
                    y: (strike.y + bounds.y).round(),
                    ..strike + Vector::new(bounds.x, 0.0)
                };
                for &(clip, alpha, shift) in &pieces {
                    let Some(part) = (strike - Vector::new(shift, 0.0))
                        .intersection(&clip)
                        .and_then(|part| part.intersection(viewport))
                    else {
                        continue;
                    };
                    renderer.fill_quad(
                        renderer::Quad {
                            bounds: part,
                            ..renderer::Quad::default()
                        },
                        cosmic::iced::Color {
                            a: color.a * alpha,
                            ..color
                        },
                    );
                }
            }
        }
    }

    fn a11y_nodes(
        &self,
        layout: Layout<'_>,
        tree: &Tree,
        cursor: mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        match (&self.name, self.line.as_widget().id()) {
            (AccessibleName::Full(name), Some(id)) => paragraph_node(layout, name, id),
            _ => self
                .line
                .as_widget()
                .a11y_nodes(layout, &tree.children[0], cursor),
        }
    }

    fn id(&self) -> Option<Id> {
        self.line.as_widget().id()
    }

    fn set_id(&mut self, id: Id) {
        self.line.as_widget_mut().set_id(id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui_controls::accessibility_probe::headless_renderer;

    /// The natural width a line measured, and the width it was given.
    fn measure(mut line: Element<'_, ()>, room: f32) -> (f32, f32) {
        let renderer = headless_renderer();
        let mut tree = Tree::new(line.as_widget());
        let node = line.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(room, 100.0)),
        );
        (
            tree.state.downcast_ref::<Measured>().natural,
            node.size().width,
        )
    }

    #[test]
    fn line_breaks_run_on_as_one_line() {
        assert!(matches!(one_line("plain".into()), Cow::Borrowed("plain")));
        assert_eq!(
            one_line("Fix the build\r\n\n  then  rerun\n".into()),
            "Fix the build then  rerun"
        );
    }

    #[test]
    fn a_budget_cuts_by_character_and_says_so() {
        let end = FadeEdge::End;
        assert!(matches!(
            within("Short".into(), Some(8), end),
            (Cow::Borrowed("Short"), false)
        ));
        assert!(matches!(
            within("Exactly8".into(), Some(8), end),
            (_, false)
        ));
        let (kept, cut) = within("feature/a much longer branch".into(), Some(10), end);
        assert_eq!((kept.as_ref(), cut), ("feature/a", true));
        assert!(matches!(within("Unbounded".into(), None, end), (_, false)));
        // A flag is one character to the reader, two to Rust.
        let (kept, cut) = within("ab\u{1F1EB}\u{1F1F7}cd".into(), Some(3), end);
        assert_eq!((kept.as_ref(), cut), ("ab\u{1F1EB}\u{1F1F7}", true));
    }

    /// A line that gives way at its start keeps its end, as a path keeps
    /// the file it names, and fades into it.
    #[test]
    fn a_budget_at_the_start_keeps_the_end() {
        let start = FadeEdge::Start;
        assert!(matches!(
            within("src/lib.rs".into(), Some(10), start),
            (Cow::Borrowed("src/lib.rs"), false)
        ));
        let (kept, cut) = within("a long path src/lib.rs".into(), Some(11), start);
        assert_eq!((kept.as_ref(), cut), ("src/lib.rs", true));
        let (kept, cut) = within("ab\u{1F1EB}\u{1F1F7}cd".into(), Some(3), start);
        assert_eq!((kept.as_ref(), cut), ("\u{1F1EB}\u{1F1F7}cd", true));
        assert!(matches!(
            within("Anything".into(), Some(0), start),
            (_, true)
        ));
    }

    /// A struck step that wraps is struck through on each line it shows,
    /// across its words and through the middle of each line's box, and not
    /// on the lines it holds back.
    #[test]
    fn a_struck_text_is_struck_on_each_line_it_shows() {
        let renderer = headless_renderer();
        let words = "Audit every call site that creates or mutates token refresh state \
                     across all of the workspaces, including the ones only the daemon reaches";
        let mut line: Element<'_, ()> = fade_text(words).lines(2).struck().width(160.0).into();
        let mut tree = Tree::new(line.as_widget());
        line.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(160.0, 400.0)),
        );
        let text = text_state(&tree.children[0]).expect("plain text");
        let buffer = text.paragraph.raw().buffer();
        assert!(buffer.layout_runs().count() > 2, "it wraps past its lines");
        let struck = strikes(buffer, 2);
        assert_eq!(struck.len(), 2);
        for (strike, run) in struck.iter().zip(buffer.layout_runs()) {
            assert_eq!(strike.height, 1.0);
            assert!(strike.width > 0.0 && strike.x >= 0.0, "{strike:?}");
            assert!(strike.x + strike.width <= 160.0 + 0.5, "{strike:?}");
            let middle = run.line_top + run.line_height / 2.0;
            assert!((strike.y - middle).abs() < 0.01, "{strike:?} {middle}");
        }
    }

    #[test]
    fn a_line_knows_when_it_overflows_the_room_it_was_given() {
        let title = "A chat title long enough to run out of room";
        let (natural, width) = measure(fade_text(title).into(), 600.0);
        assert!(
            natural > 0.0 && natural <= width + 0.5,
            "{natural} in {width}"
        );
        let (narrow, width) = measure(fade_text(title).into(), 80.0);
        assert!((narrow - natural).abs() < 0.5, "measured whatever the room");
        assert!(width <= 80.0 && narrow > width + 0.5, "{narrow} in {width}");
    }

    #[test]
    fn a_file_label_keeps_what_tells_it_apart() {
        // A tree draws a bare name under its folder: its start is what is
        // read, its tail what tells `run_v1.py` from `run_v2.py`.
        for name in [
            "sepclip_stream_intentional_v1.py",
            "credit_assignment_1793598180.npz",
            "README.md",
            "Makefile",
        ] {
            assert_eq!(FadeEdge::for_file(name), FadeEdge::Middle, "{name}");
        }
        // A path and a rename are told apart by the file at their end.
        for label in [
            "benchmarks/sepclip_stream_intentional_v1.py",
            "old_name.rs \u{2192} new_name.rs",
        ] {
            assert_eq!(FadeEdge::for_file(label), FadeEdge::Start, "{label}");
        }
        // The label is drawn at that edge.
        let label = file_label("run_v1.py");
        assert_eq!(label.edge, FadeEdge::Middle);
        assert_eq!(label.content, "run_v1.py");
    }

    #[test]
    fn a_whole_term_is_left_out_rather_than_faded() {
        assert_eq!(Drawn::of(100.0, 120.0, false, false), Drawn::Whole);
        assert_eq!(Drawn::of(100.0, 120.0, false, true), Drawn::Whole);
        assert_eq!(Drawn::of(100.0, 80.0, false, false), Drawn::Faded);
        assert_eq!(Drawn::of(100.0, 80.0, false, true), Drawn::Nothing);
        // A line held to a budget always fades, so is never whole.
        assert_eq!(Drawn::of(100.0, 120.0, true, true), Drawn::Nothing);
    }

    #[test]
    fn a_narrow_slot_keeps_its_first_half_solid() {
        let bounds = Rectangle {
            x: 10.0,
            y: 0.0,
            width: 20.0,
            height: 18.0,
        };
        let (solid, fade) = split(bounds, Side::End);
        assert_eq!((solid.x, solid.width), (10.0, 10.0));
        assert_eq!((fade.x, fade.width), (20.0, 10.0));
        let (solid, fade) = split(bounds, Side::Start);
        assert_eq!((fade.x, fade.width), (10.0, 10.0));
        assert_eq!((solid.x, solid.width), (20.0, 10.0));
        let wide = Rectangle {
            width: 200.0,
            ..bounds
        };
        let (solid, fade) = split(wide, Side::End);
        assert_eq!(
            (solid.width, fade.x, fade.width),
            (200.0 - FADE, 210.0 - FADE, FADE)
        );
    }

    #[test]
    fn steps_tile_the_fade_and_ramp_toward_the_edge_it_gives_way_at() {
        let fade = Rectangle {
            x: 100.25,
            y: 4.0,
            width: 24.0,
            height: 18.0,
        };
        let end: Vec<_> = steps(fade, Side::End).collect();
        assert_eq!(end.len(), STEPS);
        assert_eq!(end[0].0.x, fade.x);
        for pair in end.windows(2) {
            assert_eq!(pair[0].0.x + pair[0].0.width, pair[1].0.x);
            assert!(pair[0].1 > pair[1].1);
        }
        let last = end[STEPS - 1].0;
        assert!((last.x + last.width - (fade.x + fade.width)).abs() < 1e-3);
        assert!(end[0].1 < 1.0 && end[STEPS - 1].1 > 0.0);

        let start: Vec<_> = steps(fade, Side::Start).collect();
        for pair in start.windows(2) {
            assert!(pair[0].1 < pair[1].1);
        }
    }

    #[test]
    fn every_edge_tiles_its_line_once() {
        let bounds = Rectangle {
            x: 10.0,
            y: 0.0,
            width: 200.0,
            height: 18.0,
        };
        let natural = 320.0;
        for edge in [FadeEdge::End, FadeEdge::Start, FadeEdge::Middle] {
            let mut regions = regions(bounds, edge, natural);
            regions.sort_by(|a, b| a.clip.x.total_cmp(&b.clip.x));
            let mut at = bounds.x;
            for region in &regions {
                assert!((region.clip.x - at).abs() < 1e-3, "{edge:?}: {regions:?}");
                at = region.clip.x + region.clip.width;
            }
            assert!((at - (bounds.x + bounds.width)).abs() < 1e-3, "{edge:?}");
        }
        let shifts = |edge| -> Vec<f32> {
            regions(bounds, edge, natural)
                .iter()
                .map(|region| region.shift)
                .collect()
        };
        assert!(shifts(FadeEdge::End).iter().all(|shift| *shift == 0.0));
        assert!(shifts(FadeEdge::Start).iter().all(|shift| *shift == 120.0));
        // Nothing fades in the middle of a line: a middle that is not
        // elided fades at its end.
        assert_eq!(
            regions(bounds, FadeEdge::Middle, natural),
            regions(bounds, FadeEdge::End, natural)
        );
    }

    /// What a single line shows in `room`, as shaped, with `…` where the
    /// shaper set its ellipsis, and the width it was measured at.
    fn shown(line: FadeText<'_>, room: f32) -> (String, f32) {
        let mut line: Element<'_, ()> = line.into();
        let renderer = headless_renderer();
        let mut tree = Tree::new(line.as_widget());
        let node = line.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(room, 100.0)),
        );
        assert!(node.size().width <= room + 0.5, "{node:?} in {room}");
        let natural = tree.state.downcast_ref::<Measured>().natural;
        let buffer = tree.children[0]
            .state
            .downcast_ref::<TextState>()
            .paragraph
            .raw()
            .buffer();
        let run = buffer.layout_runs().next().expect("one line");
        let mut text = String::new();
        for glyph in run.glyphs {
            // The ellipsis covers none of the line's own text.
            if glyph.start == glyph.end {
                text.push('\u{2026}');
            } else {
                text.push_str(&run.text[glyph.start..glyph.end]);
            }
        }
        (text, natural)
    }

    #[test]
    fn a_long_file_name_keeps_its_start_and_its_tail_around_an_ellipsis() {
        let name = "overnight_macro_plan_20261207.md";
        let (whole, natural) = shown(file_label(name).width(Length::Fill), 2000.0);
        assert_eq!(whole, name);
        let room = (natural * 0.6).round();
        let (elided, width) = shown(file_label(name).width(Length::Fill), room);
        assert!(width <= room + 0.5, "measured {width} in {room}");
        let (head, tail) = elided.split_once('\u{2026}').expect(&elided);
        assert!(name.starts_with(head) && head.len() > 4, "{elided}");
        assert!(name.ends_with(tail) && tail.ends_with("07.md"), "{elided}");
        // A path still gives way at its start, by fading.
        let (path, _) = shown(
            file_label("notes/overnight_macro_plan_20261207.md").width(Length::Fill),
            room,
        );
        assert!(!path.contains('\u{2026}'), "{path}");
    }

    /// The last line a wrapped text shows in `room`, held to `lines`.
    fn last_shown(line: FadeText<'_>, room: f32) -> (Option<LastLine>, Size) {
        let mut line: Element<'_, ()> = line.into();
        let renderer = headless_renderer();
        let mut tree = Tree::new(line.as_widget());
        let node = line.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(room, 1000.0)),
        );
        (tree.state.downcast_ref::<Measured>().last, node.size())
    }

    #[test]
    fn wrapped_text_is_held_to_its_lines_and_fades_the_last_one() {
        let summary = "Key the response cache by locale, finish the retry budget, \
                       land the legacy flag cleanup and then write up what changed";
        let (last, size) = last_shown(fade_text(summary).lines(2).width(Length::Fill), 160.0);
        let last = last.expect("more than two lines in 160px");
        assert_eq!(size.height, 2.0 * design::LINE_BODY, "{size:?}");
        assert_eq!(last.top, design::LINE_BODY);
        assert!(!last.rtl);
        assert!(
            last.ink.0 >= 0.0 && last.ink.1 <= 160.0 && last.ink.1 > 80.0,
            "{last:?}"
        );
        // Room for all of it: drawn whole, as tall as it is.
        let (last, size) = last_shown(fade_text(summary).lines(2), 2000.0);
        assert_eq!(last, None);
        assert_eq!(size.height, design::LINE_BODY);
        // Line breaks are kept, and count.
        let (last, size) = last_shown(fade_text("One\nTwo\nThree").lines(2), 2000.0);
        assert!(last.is_some());
        assert_eq!(size.height, 2.0 * design::LINE_BODY);
        // A text cut to a budget fades its last line even where it fits.
        let (last, _) = last_shown(fade_text(summary).lines(3).limit(20), 2000.0);
        assert!(last.is_some());
        // A blank last line cannot show that more follows: the line above
        // it fades, and the box still takes the lines shown.
        let (last, size) = last_shown(fade_text("One\n\nThree").lines(2), 2000.0);
        let last = last.expect("a third line is hidden");
        assert_eq!(last.top, 0.0, "{last:?}");
        assert!(last.ink.1 > last.ink.0, "{last:?}");
        assert_eq!(size.height, 2.0 * design::LINE_BODY);
    }

    /// A budget cuts what is drawn, not what a screen reader is told.
    #[test]
    fn a_budget_cut_line_is_read_out_whole() {
        let label = |text: FadeText<'static>| {
            let mut text: Element<'_, ()> = text.into();
            let renderer = headless_renderer();
            let mut tree = Tree::new(text.as_widget());
            let node = text.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(400.0, 100.0)),
            );
            let nodes =
                text.as_widget()
                    .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
            nodes
                .root()
                .iter()
                .chain(nodes.children())
                .find_map(|node| node.node().label().map(str::to_owned))
                .expect("a labelled node")
        };
        let whole = "Key the response cache by locale";
        assert_eq!(label(fade_text(whole).limit(12)), whole);
        assert_eq!(
            label(
                fade_text(whole)
                    .limit(12)
                    .highlight(&[0..3], cosmic::theme::Text::Default)
            ),
            whole
        );
        assert_eq!(label(fade_text(whole)), whole);
    }

    /// A line cut to a budget short of a wide slot fades over its own last
    /// glyphs, so its end reads as cut rather than ending at full strength
    /// in empty room.
    #[test]
    fn a_budget_cut_line_fades_at_its_own_end_in_a_wide_slot() {
        let bounds = Rectangle {
            x: 10.0,
            y: 0.0,
            width: 400.0,
            height: 20.0,
        };
        let natural = 120.0;
        for edge in [FadeEdge::End, FadeEdge::Start, FadeEdge::Middle] {
            let regions = regions(bounds, edge, natural);
            let reach = regions
                .iter()
                .map(|region| region.clip.x + region.clip.width)
                .fold(f32::MIN, f32::max);
            assert!(
                (reach - (bounds.x + natural)).abs() < 1e-3,
                "{edge:?} reaches {reach}"
            );
            assert!(regions.iter().all(|region| region.shift == 0.0), "{edge:?}");
        }
        let end = regions(bounds, FadeEdge::End, natural);
        let faintest = end
            .iter()
            .min_by(|a, b| a.alpha.total_cmp(&b.alpha))
            .unwrap();
        assert!(
            faintest.clip.x + faintest.clip.width > bounds.x + natural - 3.0,
            "{faintest:?}"
        );
        // Through the widget: a budget-cut line in a Fill slot measures
        // narrower than the slot, which is what the fade is held to.
        let mut line: Element<'_, ()> = fade_text("Key the response cache by locale")
            .limit(12)
            .width(Length::Fill)
            .into();
        let renderer = headless_renderer();
        let mut tree = Tree::new(line.as_widget());
        let node = line.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(400.0, 100.0)),
        );
        let natural = tree.state.downcast_ref::<Measured>().natural;
        assert_eq!(node.size().width, 400.0);
        assert!(natural > 0.0 && natural < 200.0, "{natural}");
    }
}
