//! A chart of how much of an allowance was left over time, and how much is
//! projected to be left: the observed part as a line over a wash that fades
//! toward the baseline, the projection as a dashed line inside a lighter
//! band of its plausible range, a hairline at now, a dashed upright at each
//! reset, each named above the plot, and a marker where the projection runs
//! out.
//!
//! A time nothing observed is a fine dotted bridge in a muted ink, from the
//! last figure before it to the first after, over a markedly lighter wash,
//! so an overnight gap reads as unobserved rather than as a fall to nothing
//! or a hole cut out of the chart, and a reset inside it as a rise rather
//! than a jump out of nowhere.
//!
//! Every label stays inside the chart's bounds: the plot is inset from them
//! by room for its percentages, its day names, and the names of now and the
//! reset above it, and a day or marker name near an edge is moved in to fit
//! rather than cut off.
//!
//! One series, one hue: everything is drawn in the theme's accent, with the
//! projection told apart by its dashes alone, and only the run-out marker in
//! the warning tone, beside words in the text tone. Gridlines are solid
//! hairlines.
//!
//! The chart redraws with the window many times a second while its data
//! changes every half minute at most, so its geometry is tessellated once
//! per data, size and palette, in a [`canvas::Cache`]; the pointer's
//! crosshair and readout are a second, small frame, cached by the moment it
//! reads out, so a redraw for an unrelated update reuses it too.

use std::{cell::RefCell, sync::Arc};

use cosmic::iced::advanced::{
    Clipboard, Layout, Shell, Widget, layout, renderer,
    widget::{Tree, tree},
};
use cosmic::iced::{Color, Event, Length, Point, Rectangle, Size, mouse};
use cosmic::widget::canvas;
use cosmic::{Element, Renderer, Theme};

/// What a [`usage_chart`] draws. Times are Unix seconds and fractions are
/// of the allowance left, from 0 to 1. Build it off the interface thread,
/// and hand the chart the same `Arc` while it is unchanged: the chart
/// tessellates again only for a new one.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsageChartData {
    /// The span the horizontal axis covers.
    pub start: u64,
    pub end: u64,
    /// Where the now hairline stands.
    pub now: u64,
    /// Where the window resets, each marked with a dashed upright.
    pub resets: Vec<u64>,
    /// Observed stretches, each a run of readings with no gap inside; a time
    /// nothing observed parts two, as does a change in what they measure,
    /// such as where an account joins a pool.
    pub observed: Vec<Vec<(u64, f32)>>,
    /// The central projection, from the latest reading on.
    pub projected: Vec<(u64, f32)>,
    /// The projection's plausible range: at each time, the least and most
    /// left.
    pub band: Vec<(u64, f32, f32)>,
    /// Where the central projection first reaches nothing, and how to say
    /// so.
    pub run_out: Option<(u64, String)>,
    /// Labelled times along the horizontal axis, such as each day.
    pub ticks: Vec<(u64, String)>,
    /// How a moment under the pointer is named, and its figure, for each
    /// observed reading and projected point: `Tue 14:00 · 52% left`.
    pub readouts: Vec<(u64, String)>,
}

/// A [`UsageChartData`] chart `height` tall, filling its width.
pub fn usage_chart<'a, Message: 'a>(
    data: Arc<UsageChartData>,
    height: f32,
) -> Element<'a, Message> {
    Element::new(UsageChart { data, height })
}

struct UsageChart {
    data: Arc<UsageChartData>,
    height: f32,
}

/// The size of the chart's labels: the captions' around it.
fn label_size() -> f32 {
    crate::design::text_caption()
}
/// The height of a label's line box.
fn label_line() -> f32 {
    label_size() * 1.3
}
/// Between a label and the line it names.
const LABEL_GAP: f32 = 4.0;
/// Room for the percentage labels to the left, the day names below, the
/// names of now and the reset above, and the end of the lines to the right.
fn axis_left() -> f32 {
    (label_width("100%") + PERCENT_GAP).max(36.0)
}
fn axis_bottom() -> f32 {
    LABEL_GAP + label_line() + 2.0
}
fn axis_top() -> f32 {
    LABEL_GAP + label_line() + 2.0
}
/// Between a percentage and the plot.
const PERCENT_GAP: f32 = 6.0;
const RIGHT: f32 = 12.0;
const LINE_WIDTH: f32 = 2.0;
const DASH: [f32; 2] = [5.0, 4.0];
/// The bridge across a time nothing observed: finer than the projection's
/// dashes, so the two are not read as one.
const BRIDGE_DASH: [f32; 2] = [1.5, 3.0];
/// How strong the wash beneath a time nothing observed is, of the observed
/// wash's.
const GAP_WASH: f32 = 0.35;
/// A reset's upright: finer than the projection's dashes.
const RESET_DASH: [f32; 2] = [3.0, 3.0];

#[derive(Default)]
struct State {
    geometry: canvas::Cache,
    drawn: RefCell<Option<Key>>,
    /// The crosshair and readout for the chart `drawn` names, and what they
    /// show.
    hover: canvas::Cache,
    hover_drawn: RefCell<Option<Hover>>,
    hovered: Option<f32>,
}

impl State {
    /// Invalidates both cached frames when the chart's data, size or palette
    /// changed. Returns whether they were invalidated.
    fn sync_chart(&self, key: &Key) -> bool {
        let mut drawn = self.drawn.borrow_mut();
        let same = drawn.as_ref().is_some_and(|drawn| {
            Arc::ptr_eq(&drawn.data, &key.data)
                && drawn.size == key.size
                && drawn.palette == key.palette
                && drawn.typography == key.typography
        });
        if same {
            return false;
        }
        self.geometry.clear();
        self.hover.clear();
        self.hover_drawn.replace(None);
        *drawn = Some(key.clone());
        true
    }

    /// Invalidates only the hover overlay cache when what the crosshair shows
    /// changed. Returns whether it was invalidated.
    fn sync_hover(&self, shown: Hover) -> bool {
        if self.hover_drawn.replace(Some(shown)) == Some(shown) {
            return false;
        }
        self.hover.clear();
        true
    }
}

/// What a hover frame shows: the reading it names, or, away from any
/// reading, the pixel column of a bare crosshair. Neighbouring readings can
/// share a column on a narrow chart, so a reading is keyed by its moment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hover {
    Reading(u64),
    Column(u32),
}

#[derive(Clone, PartialEq)]
struct Key {
    data: Arc<UsageChartData>,
    size: Size,
    palette: Palette,
    /// [`crate::design::typography_epoch`] when it was drawn.
    typography: u64,
}

#[derive(Clone, Copy, PartialEq)]
struct Palette {
    accent: Color,
    /// The wash under the observed line, at the line; it fades to nothing
    /// at the baseline.
    area: Color,
    band: Color,
    /// The wash beneath a time nothing observed: the same fade, markedly
    /// lighter.
    gap_area: Color,
    grid: Color,
    label: Color,
    /// The names of now and the reset, and the reset's upright.
    faint: Color,
    warning: Color,
    surface: Color,
    text: Color,
}

impl Palette {
    fn of(theme: &Theme) -> Self {
        let accent = crate::design::accent_color(theme);
        // A light surface shows a wash more strongly than a dark one.
        let dark = theme.cosmic().is_dark;
        let alpha = |color: Color, a: f32| Color { a, ..color };
        let area = if dark { 0.24 } else { 0.18 };
        Self {
            accent,
            area: alpha(accent, area),
            gap_area: alpha(accent, area * GAP_WASH),
            band: alpha(accent, if dark { 0.07 } else { 0.05 }),
            grid: crate::design::track(theme),
            label: crate::design::muted_color(theme),
            faint: crate::design::faint_color(theme),
            warning: crate::design::warning_color(theme),
            surface: theme.current_container().base.into(),
            text: theme.current_container().on.into(),
        }
    }
}

/// Where data lands inside the plot.
#[derive(Clone, Copy)]
struct Plot {
    area: Rectangle,
    /// Unix seconds, kept whole: an `f32` of today's time is only exact to
    /// two minutes, so times become offsets from it before they are scaled.
    start: u64,
    span: f32,
}

impl Plot {
    fn new(size: Size, data: &UsageChartData) -> Self {
        Self {
            area: Rectangle {
                x: axis_left(),
                y: axis_top(),
                width: (size.width - axis_left() - RIGHT).max(1.0),
                height: (size.height - axis_top() - axis_bottom()).max(1.0),
            },
            start: data.start,
            span: (data.end.saturating_sub(data.start)).max(1) as f32,
        }
    }

    fn x(&self, at: u64) -> f32 {
        let offset = at as i64 - self.start as i64;
        self.area.x + offset as f32 / self.span * self.area.width
    }

    fn y(&self, left: f32) -> f32 {
        self.area.y + (1.0 - left.clamp(0.0, 1.0)) * self.area.height
    }

    fn point(&self, (at, left): (u64, f32)) -> Point {
        Point::new(self.x(at), self.y(left))
    }

    fn time(&self, x: f32) -> u64 {
        let offset = ((x - self.area.x) / self.area.width * self.span).max(0.0);
        self.start.saturating_add(offset as u64)
    }
}

fn label(content: impl Into<String>, position: Point, color: Color) -> canvas::Text {
    canvas::Text {
        content: content.into(),
        position,
        color,
        size: label_size().into(),
        font: crate::design::interface_font(),
        ..canvas::Text::default()
    }
}

/// A label's width, estimated from its length: the labels are short, and
/// an average advance of a caption's glyphs is close enough for the room
/// around them to absorb.
fn label_width(text: &str) -> f32 {
    text.chars().count() as f32 * label_size() * 0.56
}

/// Where each of `labels`, each at a time, is centred along a row as wide
/// as the chart: under or over its time, moved in where it would cross the
/// chart's right edge or reach under the percentages at its left, and left
/// out where it would touch one already placed, as
/// on a narrow card, so the rest stay whole and legible. Times outside the
/// plot are left out.
fn place_labels<'a>(
    plot: Plot,
    size: Size,
    labels: impl IntoIterator<Item = (u64, &'a str)>,
) -> Vec<(f32, &'a str)> {
    let mut placed: Vec<(f32, f32, &str)> = Vec::new();
    for (at, text) in labels {
        let x = plot.x(at);
        if x < plot.area.x - 0.5 || x > plot.area.x + plot.area.width + 0.5 {
            continue;
        }
        let half = label_width(text) / 2.0;
        // Clear of the percentages at the left, and inside the right edge.
        let least = plot.area.x - LABEL_GAP + half;
        let centre = x.clamp(least, (size.width - half).max(least));
        let clear = placed.iter().all(|&(other, other_half, _)| {
            (centre - other).abs() >= half + other_half + label_size() * 0.5
        });
        if clear {
            placed.push((centre, half, text));
        }
    }
    placed.sort_by(|one, other| one.0.total_cmp(&other.0));
    placed
        .into_iter()
        .map(|(centre, _, text)| (centre, text))
        .collect()
}

/// The names above the plot: now's, then each reset's where they fit.
fn marker_labels(plot: Plot, size: Size, data: &UsageChartData) -> Vec<(f32, &'static str)> {
    place_labels(
        plot,
        size,
        std::iter::once((data.now, "now")).chain(data.resets.iter().map(|&at| (at, "resets"))),
    )
}

/// The wash beneath the observed line, piece by piece, each an outline
/// from the baseline, along its readings and back down: one beneath each
/// stretch, and between one stretch and the next, one beneath the bridge,
/// marked as a time nothing observed, so a gap leaves no hole in the wash
/// but can be told apart.
fn wash_pieces(plot: Plot, data: &UsageChartData) -> Vec<(Vec<Point>, bool)> {
    let baseline = plot.y(0.0);
    let under = |points: &mut dyn Iterator<Item = Point>| {
        let mut outline: Vec<Point> = Vec::new();
        for point in points {
            if outline.is_empty() {
                outline.push(Point::new(point.x, baseline));
            }
            outline.push(point);
        }
        let last = *outline.last()?;
        outline.push(Point::new(last.x, baseline));
        // Nothing to fill beneath a single moment.
        (last.x > outline[0].x).then_some(outline)
    };
    let mut pieces = Vec::new();
    for (index, stretch) in data.observed.iter().enumerate() {
        if let Some(outline) = under(&mut stretch.iter().map(|&point| plot.point(point))) {
            pieces.push((outline, false));
        }
        let next = data.observed.get(index + 1).and_then(|next| next.first());
        if let (Some(&before), Some(&after)) = (stretch.last(), next)
            && let Some(outline) =
                under(&mut [before, after].into_iter().map(|point| plot.point(point)))
        {
            pieces.push((outline, true));
        }
    }
    pieces
}

fn draw_chart(frame: &mut canvas::Frame, data: &UsageChartData, palette: Palette) {
    use cosmic::iced::advanced::text::Alignment;
    use cosmic::iced::alignment::Vertical;
    let size = frame.size();
    let plot = Plot::new(size, data);
    let hairline = canvas::Stroke::default().with_width(1.0);
    let dashed = |segments: &'static [f32], width: f32, color: Color| canvas::Stroke {
        line_dash: canvas::LineDash {
            segments,
            offset: 0,
        },
        ..canvas::Stroke::default()
            .with_width(width)
            .with_color(color)
    };

    for (fraction, text) in [(0.0, "0%"), (0.5, "50%"), (1.0, "100%")] {
        let y = plot.y(fraction).round() + 0.5;
        frame.stroke(
            &canvas::Path::line(
                Point::new(plot.area.x, y),
                Point::new(plot.area.x + plot.area.width, y),
            ),
            hairline.with_color(palette.grid),
        );
        frame.fill_text(canvas::Text {
            align_x: Alignment::Right,
            align_y: Vertical::Center,
            ..label(
                text,
                Point::new(plot.area.x - PERCENT_GAP, y),
                palette.label,
            )
        });
    }
    let baseline = plot.y(0.0);
    let ticks = data.ticks.iter().map(|(at, text)| (*at, text.as_str()));
    for (x, text) in place_labels(plot, size, ticks) {
        frame.fill_text(canvas::Text {
            align_x: Alignment::Center,
            align_y: Vertical::Top,
            ..label(text, Point::new(x, baseline + LABEL_GAP), palette.label)
        });
    }

    // The band beneath the projection, then the observed area, so the
    // observed line sits on top where they meet at now.
    if data.band.len() >= 2 {
        let band = canvas::Path::new(|path| {
            let mut points = data.band.iter();
            if let Some(&(at, _, high)) = points.next() {
                path.move_to(plot.point((at, high)));
            }
            for &(at, _, high) in points {
                path.line_to(plot.point((at, high)));
            }
            for &(at, low, _) in data.band.iter().rev() {
                path.line_to(plot.point((at, low)));
            }
            path.close();
        });
        frame.fill(&band, palette.band);
    }
    // Each reset: a dashed upright from its name to the baseline.
    for &at in &data.resets {
        let x = plot.x(at).round() + 0.5;
        if x < plot.area.x || x > plot.area.x + plot.area.width {
            continue;
        }
        frame.stroke(
            &canvas::Path::line(Point::new(x, plot.area.y - 2.0), Point::new(x, baseline)),
            dashed(&RESET_DASH, 1.0, palette.faint),
        );
    }
    // The wash, from full at the top to nothing at the baseline, so a
    // stretch with little left is as faint as its height, and markedly
    // lighter beneath a time nothing observed.
    let fade = |color: Color| {
        canvas::Fill::from(
            canvas::gradient::Linear::new(Point::new(0.0, plot.area.y), Point::new(0.0, baseline))
                .add_stop(0.0, color)
                .add_stop(1.0, Color { a: 0.0, ..color }),
        )
    };
    for (outline, unobserved) in wash_pieces(plot, data) {
        let area = canvas::Path::new(|path| {
            path.move_to(outline[0]);
            for &point in &outline[1..] {
                path.line_to(point);
            }
            path.close();
        });
        let color = if unobserved {
            palette.gap_area
        } else {
            palette.area
        };
        frame.fill(&area, fade(color));
    }
    // Between one stretch and the next, a dotted bridge between their
    // figures, whether a gap or a change in what is measured parts them.
    for pair in data.observed.windows(2) {
        let (Some(&before), Some(&after)) = (pair[0].last(), pair[1].first()) else {
            continue;
        };
        frame.stroke(
            &canvas::Path::line(plot.point(before), plot.point(after)),
            canvas::Stroke {
                line_cap: canvas::LineCap::Round,
                ..dashed(&BRIDGE_DASH, 1.0, palette.label)
            },
        );
    }
    for stretch in &data.observed {
        let Some(&first) = stretch.first() else {
            continue;
        };
        if stretch.len() == 1 {
            // A lone reading is a point, not a line.
            frame.fill(
                &canvas::Path::circle(plot.point(first), 2.0),
                palette.accent,
            );
            continue;
        }
        let line = canvas::Path::new(|path| {
            path.move_to(plot.point(first));
            for &point in &stretch[1..] {
                path.line_to(plot.point(point));
            }
        });
        frame.stroke(
            &line,
            canvas::Stroke {
                line_join: canvas::LineJoin::Round,
                ..canvas::Stroke::default()
                    .with_width(LINE_WIDTH)
                    .with_color(palette.accent)
            },
        );
    }
    if data.projected.len() >= 2 {
        let projection = canvas::Path::new(|path| {
            path.move_to(plot.point(data.projected[0]));
            for &point in &data.projected[1..] {
                path.line_to(plot.point(point));
            }
        });
        frame.stroke(&projection, dashed(&DASH, LINE_WIDTH - 0.5, palette.accent));
    }

    let now = plot.x(data.now).round() + 0.5;
    if now >= plot.area.x && now <= plot.area.x + plot.area.width {
        frame.stroke(
            &canvas::Path::line(
                Point::new(now, plot.area.y - 2.0),
                Point::new(now, baseline),
            ),
            hairline.with_color(palette.label),
        );
    }
    for (x, text) in marker_labels(plot, size, data) {
        frame.fill_text(canvas::Text {
            align_x: Alignment::Center,
            align_y: Vertical::Bottom,
            ..label(
                text,
                Point::new(x, plot.area.y - LABEL_GAP),
                if text == "now" {
                    palette.label
                } else {
                    palette.faint
                },
            )
        });
    }
    // Where the observed line hands over to the projection: the latest
    // reading.
    if let (Some(&latest), false) = (data.projected.first(), data.observed.is_empty()) {
        frame.fill(
            &canvas::Path::circle(plot.point(latest), 3.0),
            palette.accent,
        );
    }
    if let Some((at, text)) = &data.run_out {
        // A solid dot needs no surface behind it, whatever the chart sits
        // on.
        let point = Point::new(plot.x(*at), baseline);
        frame.fill(&canvas::Path::circle(point, 3.5), palette.warning);
        // Words that cannot sit clear of the lines are left out: the
        // marker stands alone, and the forecast beside the chart, or its
        // readout under the pointer, says when.
        if let Some(position) = run_out_label(plot, size, data, point.x, label_width(text)) {
            frame.fill_text(canvas::Text {
                align_x: Alignment::Left,
                align_y: Vertical::Bottom,
                ..label(text.clone(), position, palette.label)
            });
        }
    }
}

/// Where the run-out marker at `marker` puts its words, `width` wide: the
/// bottom left of their line, or `None` where no place is clear.
///
/// They go on whichever side of the marker has room and crosses no upright
/// line (the now hairline, or the projection climbing back at a reset),
/// the right first, and sit just above the baseline, or above whatever
/// line runs beneath them, so no line strikes through them. A side whose
/// line would lift them out of the chart is passed over, and where neither
/// side will do, as in a narrow popover, there is no place for them.
fn run_out_label(
    plot: Plot,
    size: Size,
    data: &UsageChartData,
    marker: f32,
    width: f32,
) -> Option<Point> {
    const GAP: f32 = 6.0;
    let baseline = plot.y(0.0);
    let mut uprights: Vec<(f32, f32)> = Vec::new();
    let now = plot.x(data.now);
    if now >= plot.area.x && now <= plot.area.x + plot.area.width {
        uprights.push((now, now));
    }
    // Each reset's upright, and the central projection, which only falls
    // but where a window resets.
    uprights.extend(data.resets.iter().map(|&at| (plot.x(at), plot.x(at))));
    uprights.extend(
        data.projected
            .windows(2)
            .filter(|pair| pair[1].1 > pair[0].1)
            .map(|pair| (plot.x(pair[0].0), plot.x(pair[1].0))),
    );
    let inside = |x: f32| x >= 0.0 && x + width <= size.width;
    let clear = |x: f32| {
        inside(x)
            && !uprights
                .iter()
                .any(|&(from, to)| to >= x - 2.0 && from <= x + width + 2.0)
    };
    // The highest any drawn line reaches across the span from `x`.
    let top = |x: f32| {
        std::iter::once(data.projected.as_slice())
            .chain(data.observed.iter().map(Vec::as_slice))
            .flat_map(|line| line.windows(2))
            .filter_map(|pair| {
                let (from, to) = (plot.point(pair[0]), plot.point(pair[1]));
                let (low, high) = (from.x.max(x), to.x.min(x + width));
                (low <= high).then(|| {
                    let at = |edge: f32| {
                        let run = to.x - from.x;
                        if run <= f32::EPSILON {
                            from.y.min(to.y)
                        } else {
                            from.y + (to.y - from.y) * (edge - from.x) / run
                        }
                    };
                    at(low).min(at(high))
                })
            })
            .fold(f32::INFINITY, f32::min)
    };
    let right = marker + GAP;
    let left = marker - GAP - width;
    let ceiling = plot.area.y + label_size();
    [right, left]
        .into_iter()
        .filter(|x| clear(*x))
        .map(|x| Point::new(x, (baseline - GAP).min(top(x) - 4.0)))
        .find(|at| at.y >= ceiling)
}

/// The line box of a readout's lines.
fn readout_line() -> f32 {
    label_size() + 4.0
}

/// How many lines fit inside a readout chip kept within the plot area,
/// above the horizontal axis labels.
fn readout_room(plot: Plot) -> usize {
    (((plot.area.height - 8.0) / readout_line()).floor() as usize).max(1)
}

/// `text`'s lines in a chip beside the crosshair at `x`: the first, the
/// moment and figure, in the text tone, the rest muted, and as many as
/// the plot's height holds.
fn draw_readout(
    frame: &mut canvas::Frame,
    plot: Plot,
    size: Size,
    x: f32,
    text: &str,
    palette: Palette,
) {
    use cosmic::iced::advanced::text::Alignment;
    use cosmic::iced::alignment::Vertical;
    let room = readout_room(plot);
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    if lines.len() > room {
        let hidden = lines.len() - room + 1;
        lines.truncate(room - 1);
        lines.push(format!("{hidden} more accounts"));
    }
    // Text is not measured on this path; an average advance of a caption's
    // glyphs sizes the chip closely enough for its padding to absorb.
    let longest = lines
        .iter()
        .map(|line| line.chars().count())
        .max()
        .unwrap_or(0);
    let width = longest as f32 * label_size() * 0.56 + 14.0;
    let height = lines.len() as f32 * readout_line() + 8.0;
    let right = x > plot.area.x + plot.area.width * 0.6;
    let left = if right { x - 8.0 - width } else { x + 8.0 };
    let chip = Rectangle {
        x: left.clamp(0.0, (size.width - width).max(0.0)),
        y: plot.area.y,
        width,
        height,
    };
    let outline = canvas::Path::rounded_rectangle(
        chip.position(),
        chip.size(),
        crate::design::RADIUS_S.into(),
    );
    frame.fill(&outline, palette.surface);
    frame.stroke(
        &outline,
        canvas::Stroke::default()
            .with_width(1.0)
            .with_color(palette.grid),
    );
    for (index, line) in lines.into_iter().enumerate() {
        let color = if index == 0 {
            palette.text
        } else {
            palette.label
        };
        frame.fill_text(canvas::Text {
            align_x: Alignment::Left,
            align_y: Vertical::Center,
            ..label(
                line,
                Point::new(
                    chip.x + 7.0,
                    chip.y + 4.0 + readout_line() * (index as f32 + 0.5),
                ),
                color,
            )
        });
    }
}

/// The readout nearest `at`, if any is near enough to name, and its time,
/// where the crosshair snaps.
fn readout(data: &UsageChartData, at: u64) -> Option<(u64, &str)> {
    let index = data.readouts.partition_point(|(time, _)| *time < at);
    let candidates = [index.checked_sub(1), Some(index)];
    candidates
        .into_iter()
        .flatten()
        .filter_map(|index| data.readouts.get(index))
        .min_by_key(|(time, _)| time.abs_diff(at))
        .filter(|(time, _)| time.abs_diff(at) <= data.end.saturating_sub(data.start) / 40)
        .map(|(time, text)| (*time, text.as_str()))
}

/// Resolves what the hover overlay shows for pointer coordinate `x`:
/// its cache key, snapped x coordinate, crisp hairline x, and optional readout.
fn resolve_hover(
    data: &UsageChartData,
    plot: Plot,
    x: f32,
) -> (Hover, f32, f32, Option<(u64, &str)>) {
    let readout = readout(data, plot.time(x));
    // The crosshair snaps to the reading it names.
    let snapped_x = readout.map_or(x, |(at, _)| plot.x(at));
    let line_x = snapped_x.round() + 0.5;
    let shown = readout.map_or(Hover::Column(line_x.to_bits()), |(at, _)| {
        Hover::Reading(at)
    });
    (shown, snapped_x, line_x, readout)
}

impl<Message> Widget<Message, Theme, Renderer> for UsageChart {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(State::default())
    }

    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Fixed(self.height))
    }

    fn layout(
        &mut self,
        _tree: &mut Tree,
        _renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        layout::atomic(limits, Length::Fill, self.height)
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _renderer: &Renderer,
        _clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        _viewport: &Rectangle,
    ) {
        if !matches!(
            event,
            Event::Mouse(mouse::Event::CursorMoved { .. } | mouse::Event::CursorLeft)
        ) {
            return;
        }
        let bounds = layout.bounds();
        let plot = Plot::new(bounds.size(), &self.data);
        let hovered = cursor
            .position_in(bounds)
            .filter(|position| {
                position.x >= plot.area.x && position.x <= plot.area.x + plot.area.width
            })
            .map(|position| position.x);
        let state = tree.state.downcast_mut::<State>();
        if state.hovered != hovered {
            let previous = state.hovered.map(|x| resolve_hover(&self.data, plot, x).0);
            let next = hovered.map(|x| resolve_hover(&self.data, plot, x).0);
            state.hovered = hovered;
            if previous != next {
                shell.request_redraw();
            }
        }
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        _style: &renderer::Style,
        layout: Layout<'_>,
        _cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        use cosmic::iced::advanced::Renderer as _;
        use cosmic::iced::advanced::graphics::geometry::Renderer as _;

        let bounds = layout.bounds();
        if bounds.width <= axis_left() || !bounds.intersects(viewport) {
            return;
        }
        let state = tree.state.downcast_ref::<State>();
        let key = Key {
            data: self.data.clone(),
            size: bounds.size(),
            palette: Palette::of(theme),
            typography: crate::design::typography_epoch(),
        };
        state.sync_chart(&key);
        let palette = key.palette;
        let geometry = state.geometry.draw(renderer, key.size, |frame| {
            draw_chart(frame, &self.data, palette);
        });
        let hover = state.hovered.map(|x| {
            let plot = Plot::new(key.size, &self.data);
            let (shown, x, line_x, readout) = resolve_hover(&self.data, plot, x);
            // A redraw that shows the same thing reuses the frame.
            state.sync_hover(shown);
            state.hover.draw(renderer, key.size, |frame| {
                frame.stroke(
                    &canvas::Path::line(
                        Point::new(line_x, plot.area.y),
                        Point::new(line_x, plot.area.y + plot.area.height),
                    ),
                    canvas::Stroke::default()
                        .with_width(1.0)
                        .with_color(palette.label),
                );
                if let Some((_, text)) = readout {
                    draw_readout(frame, plot, key.size, x, text, palette);
                }
            })
        });
        renderer.with_translation(cosmic::iced::Vector::new(bounds.x, bounds.y), |renderer| {
            renderer.draw_geometry(geometry);
            if let Some(hover) = hover {
                renderer.draw_geometry(hover);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data() -> UsageChartData {
        UsageChartData {
            start: 0,
            end: 4_000,
            now: 2_000,
            readouts: vec![(0, "a".into()), (1_000, "b".into()), (3_000, "c".into())],
            ..UsageChartData::default()
        }
    }

    #[test]
    fn the_pointer_reads_the_nearest_readout_only_when_near() {
        let data = data();
        assert_eq!(readout(&data, 1_050), Some((1_000, "b")));
        assert_eq!(readout(&data, 2_950), Some((3_000, "c")));
        assert_eq!(readout(&data, 2_000), None);
    }

    /// The run-out words keep clear of the projection climbing back at a
    /// reset just after the marker, and of the line they would sit on.
    #[test]
    fn the_run_out_words_avoid_a_reset_and_sit_above_the_line() {
        let size = Size::new(1_000.0, 160.0);
        let data = UsageChartData {
            start: 0,
            end: 10_000,
            now: 2_000,
            // Draining to nothing at 7,000, then full again at 7,600.
            projected: vec![
                (2_000, 0.5),
                (6_000, 0.1),
                (7_000, 0.0),
                (7_500, 0.0),
                (7_600, 1.0),
                (10_000, 0.6),
            ],
            ..UsageChartData::default()
        };
        let plot = Plot::new(size, &data);
        let marker = plot.x(7_000);
        let width = 100.0;
        let at = run_out_label(plot, size, &data, marker, width).unwrap();
        assert!(at.x + width < marker, "{at:?} left of the marker");
        // Above the falling projection under it, not through it.
        let under = plot.y(0.1).min(plot.y(0.0));
        assert!(at.y < under, "{at:?} above {under}");

        // With no reset in the way, they keep to the right, on the baseline.
        let mut open = data.clone();
        open.projected.truncate(4);
        let at = run_out_label(plot, size, &open, marker, width).unwrap();
        assert!(at.x > marker);
        assert_eq!(at.y, plot.y(0.0) - 6.0);

        // Where the line over the only clear side would lift them out of
        // the chart, nothing is clear: they are left out rather than struck
        // through.
        let mut high = data.clone();
        high.observed = vec![vec![(6_000, 1.0), (6_900, 1.0)]];
        assert_eq!(run_out_label(plot, size, &high, marker, width), None);

        // So are they in a chart too narrow for either side to be clear,
        // such as the popover's.
        let narrow = Size::new(200.0, 80.0);
        let plot = Plot::new(narrow, &data);
        assert_eq!(
            run_out_label(plot, narrow, &data, plot.x(7_000), width),
            None
        );
    }

    #[test]
    fn data_lands_inside_the_plot() {
        let data = data();
        let plot = Plot::new(Size::new(400.0, 160.0), &data);
        assert_eq!(plot.x(0), plot.area.x);
        assert_eq!(plot.x(4_000), plot.area.x + plot.area.width);
        assert_eq!(plot.y(1.0), plot.area.y);
        assert_eq!(plot.y(-1.0), plot.area.y + plot.area.height);
        assert_eq!(plot.time(plot.x(2_000)), 2_000);
    }

    fn test_palette(accent: Color) -> Palette {
        Palette {
            accent,
            area: Color { a: 0.2, ..accent },
            band: Color { a: 0.06, ..accent },
            gap_area: Color { a: 0.07, ..accent },
            grid: Color::from_rgb(0.3, 0.3, 0.3),
            label: Color::from_rgb(0.6, 0.6, 0.6),
            faint: Color::from_rgb(0.45, 0.45, 0.45),
            warning: Color::from_rgb(0.9, 0.6, 0.1),
            surface: Color::from_rgb(0.1, 0.1, 0.1),
            text: Color::WHITE,
        }
    }

    #[test]
    fn hover_cache_reuses_same_readout_across_unrelated_redraws_and_invalidates_on_changes() {
        let state = State::default();
        let chart_data = Arc::new(data());
        let size = Size::new(400.0, 160.0);
        let dark = test_palette(Color::from_rgb(0.2, 0.5, 0.9));
        let light = test_palette(Color::from_rgb(0.1, 0.4, 0.8));

        let key = Key {
            data: chart_data.clone(),
            size,
            palette: dark,
            typography: 0,
        };
        assert!(state.sync_chart(&key), "first draw builds chart geometry");
        assert!(
            state.sync_hover(Hover::Reading(1_000)),
            "first hover builds hover geometry"
        );

        // An unrelated redraw while the pointer rests on the same readout hits
        // both caches with zero rebuilds.
        assert!(!state.sync_chart(&key));
        assert!(!state.sync_hover(Hover::Reading(1_000)));

        // Moving to another reading invalidates only the hover cache.
        assert!(!state.sync_chart(&key));
        assert!(state.sync_hover(Hover::Reading(3_000)));
        assert!(!state.sync_hover(Hover::Reading(3_000)));

        // Moving to a bare column away from readings invalidates only hover.
        assert!(!state.sync_chart(&key));
        let column = Hover::Column(200.5f32.to_bits());
        assert!(state.sync_hover(column));
        assert!(!state.sync_hover(column));

        // Changing bounds invalidates both chart and hover caches.
        let resized = Key {
            size: Size::new(500.0, 160.0),
            ..key.clone()
        };
        assert!(state.sync_chart(&resized));
        assert!(state.sync_hover(column));

        // Changing theme palette invalidates both caches.
        let rethemed = Key {
            palette: light,
            ..resized.clone()
        };
        assert!(state.sync_chart(&rethemed));
        assert!(state.sync_hover(column));

        // Another font or text size invalidates both caches.
        let resized_text = Key {
            typography: 1,
            ..rethemed
        };
        assert!(state.sync_chart(&resized_text));
        assert!(state.sync_hover(column));

        // Replacing the data Arc invalidates both caches.
        let replaced = Key {
            data: Arc::new((*chart_data).clone()),
            ..resized_text
        };
        assert!(state.sync_chart(&replaced));
        assert!(state.sync_hover(column));
    }

    #[test]
    fn pointer_motion_within_same_readout_keeps_same_hover_target() {
        let chart_data = data();
        let plot = Plot::new(Size::new(400.0, 160.0), &chart_data);
        let at_1000 = plot.x(1_000);
        let (first, snapped_a, _, readout_a) = resolve_hover(&chart_data, plot, at_1000 - 1.5);
        let (second, snapped_b, _, readout_b) = resolve_hover(&chart_data, plot, at_1000 + 1.5);
        assert_eq!(first, Hover::Reading(1_000));
        assert_eq!(second, first);
        assert_eq!(snapped_a, snapped_b);
        assert_eq!(readout_a, Some((1_000, "b")));
        assert_eq!(readout_b, Some((1_000, "b")));

        // Away from any reading, the hover target tracks the rounded pixel column.
        let bare = plot.x(2_000);
        let (col_a, _, line_a, none_a) = resolve_hover(&chart_data, plot, bare);
        let (col_b, _, line_b, none_b) = resolve_hover(&chart_data, plot, bare + 3.0);
        assert!(none_a.is_none() && none_b.is_none());
        assert_eq!(col_a, Hover::Column(line_a.to_bits()));
        assert_ne!(col_a, col_b);
        assert_ne!(line_a, line_b);
    }

    /// Every label keeps inside the chart: the percentages left of the plot
    /// and the names above and below it have room inside its bounds, and a
    /// day or marker name at either end is moved in rather than cut off.
    #[test]
    fn labels_stay_inside_the_chart() {
        let size = Size::new(600.0, 168.0);
        let data = UsageChartData {
            start: 0,
            end: 10_000,
            now: 9_990,
            resets: vec![10_000],
            ticks: vec![
                (0, "Mon".into()),
                (5_000, "Tue".into()),
                (10_000, "Wed".into()),
            ],
            ..UsageChartData::default()
        };
        let plot = Plot::new(size, &data);
        // The top percentage and the names over the plot, each a line box
        // high, fit above it; the day names fit below.
        assert!(plot.area.y - label_line() / 2.0 >= 0.0);
        assert!(plot.area.y - LABEL_GAP - label_line() >= 0.0);
        assert!(plot.y(0.0) + LABEL_GAP + label_line() <= size.height);
        assert!(label_width("100%") + PERCENT_GAP <= axis_left());
        // The plot leaves room at the right for the end of its lines.
        assert!(plot.area.x + plot.area.width <= size.width - RIGHT);

        let within = |placed: &[(f32, &str)]| {
            placed.iter().all(|&(centre, text)| {
                let half = label_width(text) / 2.0;
                centre - half >= axis_left() - LABEL_GAP - 0.01
                    && centre + half <= size.width + 0.01
            })
        };
        let ticks = place_labels(
            plot,
            size,
            data.ticks.iter().map(|(at, text)| (*at, text.as_str())),
        );
        assert_eq!(ticks.len(), 3, "first and last days are kept: {ticks:?}");
        assert!(within(&ticks), "{ticks:?}");

        // Now and the reset share the right end: now is named, and the
        // reset's name, which would touch it, is left out.
        let markers = marker_labels(plot, size, &data);
        assert_eq!(
            markers.iter().map(|(_, text)| *text).collect::<Vec<_>>(),
            ["now"]
        );
        assert!(within(&markers));
        // Apart, both are named, in order.
        let apart = UsageChartData {
            now: 3_000,
            ..data.clone()
        };
        let markers = marker_labels(plot, size, &apart);
        assert_eq!(
            markers.iter().map(|(_, text)| *text).collect::<Vec<_>>(),
            ["now", "resets"]
        );
        assert!(within(&markers));
        // A reset past the span is not named.
        let beyond = UsageChartData {
            resets: vec![20_000],
            ..apart
        };
        assert_eq!(marker_labels(plot, size, &beyond).len(), 1);
    }

    /// A time nothing observed leaves no hole in the wash, yet stands
    /// apart: a lighter piece beneath its bridge, between the stretches'
    /// full pieces, and the bridge in a muted ink, not the line's accent.
    #[test]
    fn a_gap_is_a_lighter_wash_under_a_muted_bridge() {
        let size = Size::new(400.0, 160.0);
        let data = UsageChartData {
            start: 0,
            end: 4_000,
            now: 3_000,
            observed: vec![
                vec![(0, 0.8), (500, 0.7)],
                vec![(1_500, 0.6)],
                vec![(2_000, 0.5), (3_000, 0.4)],
            ],
            ..UsageChartData::default()
        };
        let plot = Plot::new(size, &data);
        let pieces = wash_pieces(plot, &data);
        let kinds: Vec<bool> = pieces.iter().map(|(_, gap)| *gap).collect();
        // The lone reading has nothing beneath it of its own.
        assert_eq!(kinds, [false, true, true, false]);
        // Each piece meets the next: from the first reading to the last.
        let baseline = plot.y(0.0);
        for pair in pieces.windows(2) {
            assert_eq!(pair[0].0.last().unwrap().x, pair[1].0[0].x);
        }
        assert_eq!(pieces[0].0[0], Point::new(plot.x(0), baseline));
        assert_eq!(
            pieces[3].0.last(),
            Some(&Point::new(plot.x(3_000), baseline))
        );
        // A gap's piece runs beneath its bridge, from one figure to the next.
        assert_eq!(
            pieces[1].0[1..3],
            [plot.point((500, 0.7)), plot.point((1_500, 0.6))]
        );
        assert!(wash_pieces(plot, &UsageChartData::default()).is_empty());

        for theme in [Theme::dark(), Theme::light()] {
            let palette = Palette::of(&theme);
            assert!(
                palette.gap_area.a <= palette.area.a * 0.5,
                "markedly lighter"
            );
            assert!(palette.gap_area.a > 0.0, "still a wash, not a hole");
            assert_ne!(
                palette.label, palette.accent,
                "the bridge is not the line's ink"
            );
        }
    }

    #[test]
    fn readout_chip_stays_inside_plot_area_with_ten_accounts() {
        let chart_data = data();
        let size = Size::new(1_200.0, 168.0);
        let plot = Plot::new(size, &chart_data);
        let room = readout_room(plot);
        let chip_height = room as f32 * readout_line() + 8.0;
        assert!(
            plot.area.y + chip_height <= plot.area.y + plot.area.height,
            "chip bottom {} must stay above baseline {}",
            plot.area.y + chip_height,
            plot.area.y + plot.area.height
        );
        assert!(
            room < 11,
            "10-account readout truncates cleanly to fit plot"
        );
    }
}
