//! Indicators the shell draws itself: the activity spinner and budget gauges.

use cosmic::{
    Element,
    iced::{self, Length},
};

/// The instant every activity spinner measures its rotation from.
///
/// Phase has to come from one value shared by the whole process rather than
/// from each widget's own mount time, so two indicators that appear a second
/// apart still draw the same arc instead of chasing each other.
static SPINNER_EPOCH: std::sync::LazyLock<cosmic::iced::time::Instant> =
    std::sync::LazyLock::new(cosmic::iced::time::Instant::now);

/// How a visible spinner asks for frames while its window is focused: one per
/// frame of the display.
///
/// A spinner's frames neither update nor draw the window's widgets. The
/// spinner draws its arc as a spinning SVG, the renderer turns it from the
/// clock, and the window presents its retained drawing again for each frame
/// (`AnimationRequest` in `vendor/iced-core`). Such a frame costs the present
/// alone, which is what makes display refresh affordable (docs/performance.md,
/// "What a spinner frame costs").
const SPINNER_ANIMATION: cosmic::iced::window::AnimationRequest =
    cosmic::iced::window::AnimationRequest::EveryFrame;

/// How often a spinner asks for a frame while its window is unfocused.
///
/// An unfocused window is often still in view, on a second monitor or tiled
/// beside a terminal, and a spinner that stopped there would read as a hung
/// agent. It keeps moving at a fraction of the focused frame rate instead,
/// and turns slower, by [`BACKGROUND_SLOWDOWN`], so each frame advances the
/// arc by [`SPINNER_BACKGROUND_STEP`] rather than a jump of nearly half a
/// turn.
const SPINNER_BACKGROUND_FRAME: std::time::Duration = std::time::Duration::from_millis(500);

/// How far, in focused time, an unfocused spinner's arc moves each frame:
/// thirty degrees. A smaller step would make the arc's
/// edge on a 12 px indicator move barely a pixel and a half per frame, which
/// reads as stalled.
const SPINNER_BACKGROUND_STEP: std::time::Duration = std::time::Duration::from_millis(100);

/// How many times slower an unfocused spinner turns.
const BACKGROUND_SLOWDOWN: u32 =
    (SPINNER_BACKGROUND_FRAME.as_millis() / SPINNER_BACKGROUND_STEP.as_millis()) as u32;

// A whole multiple keeps the slowdown exact.
const _: () = assert!(
    SPINNER_BACKGROUND_FRAME
        .as_millis()
        .is_multiple_of(SPINNER_BACKGROUND_STEP.as_millis())
        && BACKGROUND_SLOWDOWN > 1
);

std::thread_local! {
    /// Whether spinners step at the focused cadence: true only while the
    /// window they are drawn in is focused. Until the first focus event they
    /// use the slower background cadence.
    ///
    /// This is the window's state rather than any one spinner's, because a
    /// spinner mounted while the window is in the background has never seen
    /// the focus event that put it there. It is thread-local because the
    /// window's widgets and the application that reports its focus share one
    /// UI thread, which keeps tests on their own threads from seeing each
    /// other's windows.
    static ANIMATE_ACTIVITY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Tell every activity spinner whether its window is focused.
///
/// The application calls this for its main window's focus changes. A small
/// window that only waits, such as the startup one, calls it once and lets its
/// spinner turn at full rate. While unfocused, spinners turn slowly and ask
/// for a frame every [`SPINNER_BACKGROUND_FRAME`] instead of every display
/// frame. A window that is minimized, on another workspace or behind a lock
/// screen has lost focus too, and the compositor's frame callbacks may
/// throttle it further. Regaining focus restores the full cadence on the
/// redraw that follows the application's update.
pub fn animate_activity(focused: bool) {
    ANIMATE_ACTIVITY.set(focused);
}

#[cfg(any(test, feature = "test-support"))]
pub fn activity_animates() -> bool {
    ANIMATE_ACTIVITY.get()
}

/// How far the spinner has turned `elapsed` after [`SPINNER_EPOCH`], in
/// radians clockwise.
///
/// Deriving the angle from elapsed time rather than accumulating a per-frame
/// delta means a dropped frame skips ahead instead of rewinding, and two
/// spinners mounted at different moments stay in phase. The reduction to a
/// single turn happens in `f64` because a shell left running overnight
/// accumulates enough seconds that `f32` can no longer resolve a frame.
fn spinner_rotation(elapsed: std::time::Duration) -> f32 {
    let period = crate::design::SPINNER_PERIOD.as_secs_f64();
    let turns = (elapsed.as_secs_f64() % period) / period;
    turns as f32 * std::f32::consts::TAU
}

/// A small activity glyph that owns its clock: there is no application
/// subscription and no view rebuild behind its motion.
///
/// `tone` names the arc's color and is resolved from the drawing theme, so a
/// per-row indicator never locks the process-global theme to learn it. The
/// arc is a comet: a round, solid head in the tone whose tail fades to
/// nothing behind it, so the glyph reads as motion even in a still frame and
/// needs no track to look whole.
pub fn activity_spinner<'a, Message: Clone + 'a>(
    size: f32,
    tone: fn(&cosmic::Theme) -> iced::Color,
) -> Element<'a, Message> {
    Element::new(ActivitySpinner {
        size,
        tone,
        arc: spinner_handle(size),
    })
}

/// The arc drawing for a spinner `size` pixels across.
fn spinner_handle(size: f32) -> cosmic::iced::advanced::svg::Handle {
    use cosmic::iced::advanced::svg::Handle;
    use std::sync::LazyLock;

    // These are the shell's indicator sizes. Stable handles keep rasterized
    // SVGs shared between rows and frames without a growing geometry cache,
    // and spare a view rebuild from formatting a fresh document per spinner.
    const SIZES: [f32; 6] = [10.0, 12.0, 14.0, 16.0, 20.0, 24.0];
    static HANDLES: LazyLock<[Handle; 6]> = LazyLock::new(|| SIZES.map(spinner_svg));
    SIZES
        .iter()
        .position(|candidate| *candidate == size)
        .map_or_else(|| spinner_svg(size), |index| HANDLES[index].clone())
}

/// The width of a spinner's stroke: two pixels at row-icon size, so the head
/// holds its tone at 10-14 px, growing with larger indicators.
fn spinner_stroke(size: f32) -> f32 {
    (size / 8.0).max(2.0)
}

/// The fewest layers that draw the comet's fading tail.
///
/// Each layer is an arc ending at the head, starting one step further along
/// the tail than the last. Stacking rather than abutting segments keeps the
/// tail free of the hairline seams that anti-aliased neighbouring edges
/// leave. A larger spinner takes a layer per logical pixel of its arc (see
/// [`spinner_tail_layers`]), so the opacity rises in steps no longer than a
/// pixel or two even on a HiDPI display.
const SPINNER_TAIL_MIN_LAYERS: u16 = 24;

/// How many layers draw the tail of a comet whose stroke runs `radius`
/// pixels from its centre: one per logical pixel of the arc, and never fewer
/// than [`SPINNER_TAIL_MIN_LAYERS`]. They are rasterized once per size,
/// scale and tone, so the count costs nothing per frame.
fn spinner_tail_layers(radius: f32) -> u16 {
    let length = crate::design::SPINNER_ARC_SPAN * std::f32::consts::TAU * radius;
    (length.ceil() as u16).max(SPINNER_TAIL_MIN_LAYERS)
}

/// How the tail's opacity rises toward the head: its opacity a fraction `t`
/// of the way from the tail's end is `t` to this power. Above one, the fade
/// concentrates the ink near the head, which is what makes the arc read as
/// moving rather than as a ring with a gap; kept near one, so the tail still
/// gives a row-icon-sized spinner its weight.
const SPINNER_TAIL_EASE: f32 = 1.15;

/// The opacity of each tail layer, from the tail's end to the head, such that
/// the layers stacked over a point `k` steps along the arc reach
/// `((k + 1) / layers)^ease`. The last layer, the head, is opaque.
fn spinner_tail_opacities(layers: u16) -> impl Iterator<Item = f32> {
    (1..=layers).scan(0.0_f32, move |below, step| {
        let target = (f32::from(step) / f32::from(layers)).powf(SPINNER_TAIL_EASE);
        let opacity = if target >= 1.0 {
            1.0
        } else {
            1.0 - (1.0 - target) / (1.0 - *below)
        };
        *below = target;
        Some(opacity)
    })
}

/// The comet drawn upright: the head at twelve o'clock, its tail reaching
/// [`crate::design::SPINNER_ARC_SPAN`] of a turn back, anticlockwise, so the
/// head leads as the renderer turns it clockwise.
///
/// The document is black under varying opacity; the renderer tints every
/// texel to the spinner's tone and keeps its alpha, so one rasterization per
/// size and tone serves every frame.
fn spinner_svg(size: f32) -> cosmic::iced::advanced::svg::Handle {
    use std::f32::consts::{FRAC_PI_2, TAU};
    use std::fmt::Write as _;

    let stroke = spinner_stroke(size);
    let radius = (size - stroke) / 2.0;
    let center = size / 2.0;
    let point = |turns: f32| {
        let angle = turns * TAU - FRAC_PI_2;
        (center + radius * angle.cos(), center + radius * angle.sin())
    };
    let span = crate::design::SPINNER_ARC_SPAN;
    let (head_x, head_y) = point(0.0);
    let mut document = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {size} {size}"><g fill="none" stroke="black" stroke-width="{stroke}">"#
    );
    let layers = spinner_tail_layers(radius);
    for (step, opacity) in spinner_tail_opacities(layers).enumerate() {
        let reach = span * (1.0 - step as f32 / f32::from(layers));
        let (x, y) = point(-reach);
        let large = u8::from(reach > 0.5);
        // Only the head, the last and opaque layer, is round: a round end
        // on a faint layer would stack a visible bead onto the tail.
        let cap = if opacity >= 1.0 { "round" } else { "butt" };
        let _ = write!(
            document,
            r#"<path d="M{x:.3} {y:.3}A{radius} {radius} 0 {large} 1 {head_x:.3} {head_y:.3}" stroke-opacity="{opacity:.4}" stroke-linecap="{cap}"/>"#
        );
    }
    document.push_str("</g></svg>");
    cosmic::iced::advanced::svg::Handle::from_memory(document.into_bytes())
}

/// A comet of fixed span turning at a fixed rate.
///
/// COSMIC's own indeterminate indicator, like Material's, grows its arc to
/// nearly a full circle and shrinks it back on top of the rotation. Besides
/// reading as a progress report the shell has no way to make, a changing arc
/// is new geometry every frame, where a fixed one is a single rasterized image
/// the renderer turns between the window's draws (see `draw`).
struct ActivitySpinner {
    size: f32,
    tone: fn(&cosmic::Theme) -> iced::Color,
    arc: cosmic::iced::advanced::svg::Handle,
}

#[derive(Default)]
struct SpinnerState {
    /// Where the arc stood at the window's last redraw event, kept here
    /// because `draw` is handed no clock of its own.
    turn: Option<Turn>,
}

/// The arc's motion as of one redraw event.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Turn {
    /// The redraw event's instant.
    at: cosmic::iced::time::Instant,
    /// Time since [`SPINNER_EPOCH`] at `at`. While the window is unfocused
    /// this is that time slowed by [`BACKGROUND_SLOWDOWN`].
    elapsed: std::time::Duration,
    /// How long a turn takes from `at` on.
    period: std::time::Duration,
}

impl<Message> cosmic::iced::advanced::Widget<Message, cosmic::Theme, cosmic::Renderer>
    for ActivitySpinner
{
    fn tag(&self) -> cosmic::iced::advanced::widget::tree::Tag {
        cosmic::iced::advanced::widget::tree::Tag::of::<SpinnerState>()
    }

    fn state(&self) -> cosmic::iced::advanced::widget::tree::State {
        cosmic::iced::advanced::widget::tree::State::new(SpinnerState::default())
    }

    fn size(&self) -> cosmic::iced::Size<Length> {
        cosmic::iced::Size {
            width: Length::Fixed(self.size),
            height: Length::Fixed(self.size),
        }
    }

    fn layout(
        &mut self,
        _tree: &mut cosmic::iced::advanced::widget::Tree,
        _renderer: &cosmic::Renderer,
        limits: &cosmic::iced::advanced::layout::Limits,
    ) -> cosmic::iced::advanced::layout::Node {
        cosmic::iced::advanced::layout::atomic(limits, self.size, self.size)
    }

    fn update(
        &mut self,
        tree: &mut cosmic::iced::advanced::widget::Tree,
        event: &cosmic::iced::Event,
        layout: cosmic::iced::advanced::Layout<'_>,
        _cursor: cosmic::iced::mouse::Cursor,
        _renderer: &cosmic::Renderer,
        _clipboard: &mut dyn cosmic::iced::advanced::Clipboard,
        shell: &mut cosmic::iced::advanced::Shell<'_, Message>,
        viewport: &cosmic::iced::Rectangle,
    ) {
        // A spinner nobody can see must not hold the frame clock. Indicators
        // are mounted in cards sitting in an off-screen workspace column and
        // in strips scrolled past their own viewport, and asking for the next
        // frame from each of them pins the whole window to the compositor's
        // cadence on behalf of nothing - worst exactly when many agents are
        // working at once, which is when the shell can least afford it.
        if !layout.bounds().intersects(viewport) {
            return;
        }
        if let cosmic::iced::Event::Window(cosmic::iced::window::Event::RedrawRequested(now)) =
            event
        {
            let state = tree.state.downcast_mut::<SpinnerState>();
            let since = now.saturating_duration_since(*SPINNER_EPOCH);
            // The renderer turns the arc from here on, until the window next
            // draws its widgets and this runs again. An unfocused window turns
            // it slower and presents fewer frames. The angle stays a function
            // of the shared epoch, so every spinner in the window draws the
            // same arc.
            let (turn, animation) = if ANIMATE_ACTIVITY.get() {
                (
                    Turn {
                        at: *now,
                        elapsed: since,
                        period: crate::design::SPINNER_PERIOD,
                    },
                    SPINNER_ANIMATION,
                )
            } else {
                (
                    Turn {
                        at: *now,
                        elapsed: since / BACKGROUND_SLOWDOWN,
                        period: crate::design::SPINNER_PERIOD * BACKGROUND_SLOWDOWN,
                    },
                    cosmic::iced::window::AnimationRequest::Every(SPINNER_BACKGROUND_FRAME),
                )
            };
            state.turn = Some(turn);
            shell.request_animation(animation);
        }
    }

    fn draw(
        &self,
        tree: &cosmic::iced::advanced::widget::Tree,
        renderer: &mut cosmic::Renderer,
        theme: &cosmic::Theme,
        _style: &cosmic::iced::advanced::renderer::Style,
        layout: cosmic::iced::advanced::Layout<'_>,
        _cursor: cosmic::iced::mouse::Cursor,
        viewport: &cosmic::iced::Rectangle,
    ) {
        use cosmic::iced::advanced::Renderer as _;
        use cosmic::iced::advanced::svg::{Renderer as _, Svg};

        let bounds = layout.bounds();
        let Some(clip) = bounds.intersection(viewport) else {
            return;
        };
        if bounds.width < 1.0 || bounds.height < 1.0 {
            return;
        }
        let turn = tree.state.downcast_ref::<SpinnerState>().turn;
        let rotation =
            spinner_rotation(turn.map_or(std::time::Duration::ZERO, |turn| turn.elapsed));
        let color = (self.tone)(theme);
        // Rotate a stable SVG through the image pipeline, and let the
        // renderer keep turning it from the clock between the frames that
        // draw the window's widgets. Dynamic canvas meshes in the pinned WGPU
        // renderer retained arcs after their panes unmounted; sharing one
        // icon per size also avoids retessellation on every animation frame.
        renderer.with_layer(clip, |renderer| {
            renderer.draw_svg(
                Svg::new(self.arc.clone())
                    .color(cosmic::iced::Color { a: 1.0, ..color })
                    .opacity(color.a)
                    .rotation(cosmic::iced::Radians(rotation))
                    .spin(turn.map(|turn| cosmic::iced::advanced::svg::Spin {
                        since: turn.at,
                        period: turn.period,
                    })),
                bounds,
                clip,
            );
        });
    }
}

/// How fast an indeterminate progress bar sweeps across its track, in cycles
/// per second (matching the prior 0.035 step per 50 ms tick).
const PROGRESS_BAR_CYCLES_PER_SEC: f64 = 0.7;

/// Frame cadence for a focused indeterminate progress bar.
const PROGRESS_BAR_FRAME: std::time::Duration = std::time::Duration::from_millis(50);

/// A thin sliding accent bar that owns its clock: there is no application
/// subscription and no view rebuild behind its motion.
///
/// When `active` is false, the widget still reserves its `height` across the
/// full width (so toolbars never jump when loading begins or ends), draws
/// nothing, and schedules no redraws.
pub fn indeterminate_progress_bar<'a, Message: 'a>(
    active: bool,
    height: f32,
) -> Element<'a, Message> {
    Element::new(IndeterminateProgressBar { active, height })
}

struct IndeterminateProgressBar {
    active: bool,
    height: f32,
}

#[derive(Default)]
struct ProgressBarState {
    started_at: Option<cosmic::iced::time::Instant>,
    phase: f32,
}

impl<Message> cosmic::iced::advanced::Widget<Message, cosmic::Theme, cosmic::Renderer>
    for IndeterminateProgressBar
{
    fn tag(&self) -> cosmic::iced::advanced::widget::tree::Tag {
        cosmic::iced::advanced::widget::tree::Tag::of::<ProgressBarState>()
    }

    fn state(&self) -> cosmic::iced::advanced::widget::tree::State {
        cosmic::iced::advanced::widget::tree::State::new(ProgressBarState::default())
    }

    fn size(&self) -> cosmic::iced::Size<Length> {
        cosmic::iced::Size {
            width: Length::Fill,
            height: Length::Fixed(self.height),
        }
    }

    fn layout(
        &mut self,
        _tree: &mut cosmic::iced::advanced::widget::Tree,
        _renderer: &cosmic::Renderer,
        limits: &cosmic::iced::advanced::layout::Limits,
    ) -> cosmic::iced::advanced::layout::Node {
        cosmic::iced::advanced::layout::atomic(limits, Length::Fill, self.height)
    }

    fn update(
        &mut self,
        tree: &mut cosmic::iced::advanced::widget::Tree,
        event: &cosmic::iced::Event,
        layout: cosmic::iced::advanced::Layout<'_>,
        _cursor: cosmic::iced::mouse::Cursor,
        _renderer: &cosmic::Renderer,
        _clipboard: &mut dyn cosmic::iced::advanced::Clipboard,
        shell: &mut cosmic::iced::advanced::Shell<'_, Message>,
        viewport: &cosmic::iced::Rectangle,
    ) {
        if let cosmic::iced::Event::Window(cosmic::iced::window::Event::RedrawRequested(now)) =
            event
        {
            let state = tree.state.downcast_mut::<ProgressBarState>();
            if !self.active || !layout.bounds().intersects(viewport) {
                state.started_at = None;
                state.phase = 0.0;
                return;
            }
            let start = *state.started_at.get_or_insert(*now);
            let elapsed = now.saturating_duration_since(start).as_secs_f64();
            state.phase = ((elapsed * PROGRESS_BAR_CYCLES_PER_SEC) % 1.0) as f32;
            let cadence = if ANIMATE_ACTIVITY.get() {
                PROGRESS_BAR_FRAME
            } else {
                SPINNER_BACKGROUND_FRAME
            };
            shell.request_redraw_at(*now + cadence);
        }
    }

    fn draw(
        &self,
        tree: &cosmic::iced::advanced::widget::Tree,
        renderer: &mut cosmic::Renderer,
        theme: &cosmic::Theme,
        _style: &cosmic::iced::advanced::renderer::Style,
        layout: cosmic::iced::advanced::Layout<'_>,
        _cursor: cosmic::iced::mouse::Cursor,
        viewport: &cosmic::iced::Rectangle,
    ) {
        use cosmic::iced::advanced::Renderer as _;

        if !self.active {
            return;
        }
        let bounds = layout.bounds();
        let Some(clip) = bounds.intersection(viewport) else {
            return;
        };
        if bounds.width < 1.0 || bounds.height < 1.0 {
            return;
        }
        let phase = tree.state.downcast_ref::<ProgressBarState>().phase;
        let bar_w = bounds.width * 0.25;
        let bar = cosmic::iced::Rectangle {
            x: bounds.x + (bounds.width - bar_w) * phase,
            width: bar_w,
            ..bounds
        };
        if let Some(visible) = bar.intersection(&clip) {
            renderer.fill_quad(
                cosmic::iced::advanced::renderer::Quad {
                    bounds: visible,
                    ..Default::default()
                },
                iced::Color::from(*theme.cosmic().accent_color()),
            );
        }
    }
}

/// The sweep a radial gauge fills for `fraction`, as start and end angles in
/// radians measured from twelve o'clock, or `None` when nothing is filled.
///
/// A fraction outside the unit range is clamped rather than wrapped: a
/// provider reporting more context than its own window says the reader is
/// full, not that the ring should start a second lap. A non-finite figure
/// fills nothing, because a ring is a claim about a proportion and there is
/// none to make.
fn radial_sweep(fraction: f32) -> Option<(f32, f32)> {
    use std::f32::consts::{FRAC_PI_2, TAU};

    let filled = if fraction.is_finite() {
        fraction.clamp(0.0, 1.0)
    } else {
        0.0
    };
    (filled > 0.0).then(|| (-FRAC_PI_2, -FRAC_PI_2 + filled * TAU))
}

/// A ring whose filled sweep is the supplied budget fraction.
/// Callers pass the fraction described by the adjacent text: left or used.
///
/// The sweep takes the theme accent, so every ring in the window reads as one
/// family of measurements against its neutral track; a caller whose budget is
/// in trouble, or whose figure is stale, tones it with
/// [`budget_radial_toned`].
///
/// The linear capsule this replaces cost a status line the width of a whole
/// caption and, at the height a caption row allows, read as a crack in the
/// layout. A ring carries the same proportion in the space of a glyph, which
/// is what lets the budget stay pinned to the pane's right edge however
/// narrow the pane gets.
pub fn budget_radial<'a, Message: 'a>(fraction: f32) -> Element<'a, Message> {
    budget_radial_toned(fraction, None)
}

/// A [`budget_radial`] whose sweep takes `tone` instead of the accent, for a
/// gauge whose budget is in trouble, or whose figure is out of date, and
/// should say so on its own.
pub fn budget_radial_toned<'a, Message: 'a>(
    fraction: f32,
    tone: Option<crate::design::Tone>,
) -> Element<'a, Message> {
    Element::new(BudgetRadial {
        fraction: Some(fraction),
        tone,
    })
}

/// The ring of a budget nothing is known of: broken, so that it isn't read as
/// an empty one.
pub fn unknown_radial<'a, Message: 'a>() -> Element<'a, Message> {
    Element::new(BudgetRadial {
        fraction: None,
        tone: None,
    })
}

/// How many arcs the ring of an unknown budget is broken into.
const UNKNOWN_ARCS: u8 = 6;

struct BudgetRadial {
    /// None where it isn't known.
    fraction: Option<f32>,
    tone: Option<crate::design::Tone>,
}

/// Cached tessellated geometry for a radial ring gauge and the inputs it was
/// built from.
///
/// A status line redraws with the rest of the window many times a second
/// while its budget or device load changes much less often, so the two strokes
/// are rebuilt only when the figure, theme colors, or size actually move.
#[derive(Default)]
pub struct RadialGaugeCache {
    geometry: cosmic::widget::canvas::Cache,
    drawn: std::cell::Cell<Option<RadialKey>>,
}

impl RadialGaugeCache {
    /// Draws a radial gauge ring at `bounds` using cached geometry when
    /// `fraction`, `tone`, `theme`, and `bounds.size()` are unchanged. The
    /// ring of an unknown fraction is broken.
    pub fn draw(
        &self,
        renderer: &mut cosmic::Renderer,
        theme: &cosmic::Theme,
        bounds: cosmic::iced::Rectangle,
        viewport: &cosmic::iced::Rectangle,
        fraction: impl Into<Option<f32>>,
        tone: Option<crate::design::Tone>,
    ) {
        use cosmic::iced::advanced::Renderer as _;
        use cosmic::iced::advanced::graphics::geometry::Renderer as _;
        use cosmic::widget::canvas;

        let fraction = fraction.into();
        let radius = (bounds.width.min(bounds.height) - crate::design::RADIAL_GAUGE_STROKE) / 2.0;
        if radius <= 0.0 || !bounds.intersects(viewport) {
            return;
        }
        let key = RadialKey {
            known: fraction.is_some(),
            sweep: fraction.and_then(radial_sweep),
            track: crate::design::track(theme),
            used: tone.map_or_else(
                || crate::design::accent_color(theme),
                |tone| tone.resolve(theme),
            ),
            size: bounds.size(),
        };
        if self.drawn.replace(Some(key)) != Some(key) {
            self.geometry.clear();
        }
        let geometry = self.geometry.draw(renderer, key.size, |frame| {
            let stroke = canvas::Stroke::default().with_width(crate::design::RADIAL_GAUGE_STROKE);
            // The unfilled ring is drawn whatever the occupancy, because a
            // gauge has to read as a whole for its filled part to mean
            // anything.
            let mut track = canvas::path::Builder::new();
            if key.known {
                track.circle(frame.center(), radius);
            } else {
                let step = std::f32::consts::TAU / UNKNOWN_ARCS as f32;
                for arc in 0..UNKNOWN_ARCS {
                    let start = arc as f32 * step;
                    track.arc(canvas::path::Arc {
                        center: frame.center(),
                        radius,
                        start_angle: cosmic::iced::Radians(start),
                        end_angle: cosmic::iced::Radians(start + step * 0.55),
                    });
                }
            }
            frame.stroke(&track.build(), stroke.with_color(key.track));
            if let Some((start, end)) = key.sweep {
                let mut used = canvas::path::Builder::new();
                used.arc(canvas::path::Arc {
                    center: frame.center(),
                    radius,
                    start_angle: cosmic::iced::Radians(start),
                    end_angle: cosmic::iced::Radians(end),
                });
                frame.stroke(&used.build(), stroke.with_color(key.used));
            }
        });

        renderer.with_translation(cosmic::iced::Vector::new(bounds.x, bounds.y), |renderer| {
            renderer.draw_geometry(geometry);
        });
    }
}

#[derive(Clone, Copy, PartialEq)]
struct RadialKey {
    known: bool,
    sweep: Option<(f32, f32)>,
    track: iced::Color,
    used: iced::Color,
    size: iced::Size,
}

impl<Message> cosmic::iced::advanced::Widget<Message, cosmic::Theme, cosmic::Renderer>
    for BudgetRadial
{
    fn tag(&self) -> cosmic::iced::advanced::widget::tree::Tag {
        cosmic::iced::advanced::widget::tree::Tag::of::<RadialGaugeCache>()
    }

    fn state(&self) -> cosmic::iced::advanced::widget::tree::State {
        cosmic::iced::advanced::widget::tree::State::new(RadialGaugeCache::default())
    }

    fn size(&self) -> cosmic::iced::Size<Length> {
        cosmic::iced::Size {
            width: Length::Fixed(crate::design::RADIAL_GAUGE_SIZE),
            height: Length::Fixed(crate::design::RADIAL_GAUGE_SIZE),
        }
    }

    fn layout(
        &mut self,
        _tree: &mut cosmic::iced::advanced::widget::Tree,
        _renderer: &cosmic::Renderer,
        limits: &cosmic::iced::advanced::layout::Limits,
    ) -> cosmic::iced::advanced::layout::Node {
        cosmic::iced::advanced::layout::atomic(
            limits,
            crate::design::RADIAL_GAUGE_SIZE,
            crate::design::RADIAL_GAUGE_SIZE,
        )
    }

    fn draw(
        &self,
        tree: &cosmic::iced::advanced::widget::Tree,
        renderer: &mut cosmic::Renderer,
        theme: &cosmic::Theme,
        _style: &cosmic::iced::advanced::renderer::Style,
        layout: cosmic::iced::advanced::Layout<'_>,
        _cursor: cosmic::iced::mouse::Cursor,
        viewport: &cosmic::iced::Rectangle,
    ) {
        tree.state.downcast_ref::<RadialGaugeCache>().draw(
            renderer,
            theme,
            layout.bounds(),
            viewport,
            self.fraction,
            self.tone,
        );
    }
}

/// The filled width of a linear gauge `width` wide at `fraction`, clamped the
/// same way as [`radial_sweep`]: past full is full, and a non-finite figure
/// fills nothing.
fn bar_fill(width: f32, fraction: f32) -> f32 {
    let filled = if fraction.is_finite() {
        fraction.clamp(0.0, 1.0)
    } else {
        0.0
    };
    width * filled
}

/// A thin horizontal gauge the width of its row, for a list of budgets read
/// against each other.
///
/// The ring is right where a budget sits beside a caption; where several
/// windows are listed one under another, bars of one length let the eye
/// compare them down the column, which rings of one size cannot.
/// The highlighted fraction is the allowance still available.
pub fn budget_bar<'a, Message: 'a>(
    fraction: f32,
    tone: crate::design::Tone,
) -> Element<'a, Message> {
    Element::new(BudgetBar { fraction, tone })
}

struct BudgetBar {
    fraction: f32,
    tone: crate::design::Tone,
}

impl<Message> cosmic::iced::advanced::Widget<Message, cosmic::Theme, cosmic::Renderer>
    for BudgetBar
{
    fn size(&self) -> cosmic::iced::Size<Length> {
        cosmic::iced::Size {
            width: Length::Fill,
            height: Length::Fixed(crate::design::BUDGET_BAR_HEIGHT),
        }
    }

    fn layout(
        &mut self,
        _tree: &mut cosmic::iced::advanced::widget::Tree,
        _renderer: &cosmic::Renderer,
        limits: &cosmic::iced::advanced::layout::Limits,
    ) -> cosmic::iced::advanced::layout::Node {
        cosmic::iced::advanced::layout::atomic(
            limits,
            Length::Fill,
            crate::design::BUDGET_BAR_HEIGHT,
        )
    }

    fn draw(
        &self,
        _tree: &cosmic::iced::advanced::widget::Tree,
        renderer: &mut cosmic::Renderer,
        theme: &cosmic::Theme,
        _style: &cosmic::iced::advanced::renderer::Style,
        layout: cosmic::iced::advanced::Layout<'_>,
        _cursor: cosmic::iced::mouse::Cursor,
        _viewport: &cosmic::iced::Rectangle,
    ) {
        use cosmic::iced::advanced::Renderer as _;

        let bounds = layout.bounds();
        let radius = bounds.height / 2.0;
        renderer.fill_quad(
            cosmic::iced::advanced::renderer::Quad {
                bounds,
                border: iced::Border {
                    radius: radius.into(),
                    ..Default::default()
                },
                ..Default::default()
            },
            crate::design::track(theme),
        );
        let filled = bar_fill(bounds.width, self.fraction);
        if filled > 0.0 {
            renderer.fill_quad(
                cosmic::iced::advanced::renderer::Quad {
                    bounds: cosmic::iced::Rectangle {
                        // Never narrower than the bar is tall, so a sliver of
                        // remaining allowance reads as a rounded mark rather than a seam.
                        width: filled.max(bounds.height).min(bounds.width),
                        ..bounds
                    },
                    border: iced::Border {
                        radius: radius.into(),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                self.tone.resolve(theme),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui_controls::accessibility_probe::headless_renderer;
    use std::f32::consts::TAU;
    use std::time::Duration;

    /// The defect an earlier spinner replaced was an arc that grew and
    /// shrank while it turned. The comet is one fixed drawing, so what is
    /// left to hold onto is the constant rate.
    #[test]
    fn the_arc_turns_at_a_constant_rate() {
        let period = crate::design::SPINNER_PERIOD;
        let step = period / 8;
        for tick in 0..8 {
            let rotation = spinner_rotation(step * tick);
            assert!(
                (rotation - span_per(step, period) * tick as f32).abs() < 1e-4,
                "the arc stood at {rotation} rad at tick {tick}"
            );
        }
    }

    fn span_per(step: Duration, period: Duration) -> f32 {
        step.as_secs_f32() / period.as_secs_f32() * TAU
    }

    /// A spinner that has been turning all day has to draw the same arc as
    /// one mounted a moment ago, which is what keeps several of them in phase
    /// and what stops the angle losing resolution as the shell stays open.
    #[test]
    fn the_angle_depends_only_on_time_within_the_period() {
        let period = crate::design::SPINNER_PERIOD;
        for offset in [Duration::ZERO, period / 3, period / 2] {
            let fresh = spinner_rotation(offset);
            let aged = spinner_rotation(offset + period * 72_000);
            assert!(
                (fresh - aged).abs() < 1e-4,
                "a whole number of turns later the arc starts at {aged} rather than {fresh}"
            );
        }
    }

    /// Half a period after the shared epoch, so a spinner that does read the
    /// clock lands on a distinctly non-zero angle.
    fn half_turn() -> cosmic::iced::time::Instant {
        *SPINNER_EPOCH + crate::design::SPINNER_PERIOD / 2
    }

    /// Delivers the window's redraw at `now` to a spinner laid out at
    /// `origin` in a 400 x 300 window, returning the frames it asks for and
    /// the motion it will draw.
    fn redraw(
        element: &mut Element<'_, ()>,
        tree: &mut cosmic::iced::advanced::widget::Tree,
        origin: cosmic::iced::Point,
        now: cosmic::iced::time::Instant,
    ) -> (
        cosmic::iced::window::RedrawRequest,
        cosmic::iced::window::AnimationRequest,
        Option<Turn>,
    ) {
        use cosmic::iced::advanced::{Layout, Shell, clipboard, layout, mouse};
        use cosmic::iced::{Event, Point, Rectangle, Size, window};

        let renderer = headless_renderer();
        let viewport = Rectangle::new(Point::ORIGIN, Size::new(400.0, 300.0));
        let node = layout::Node::new(Size::new(24.0, 24.0)).move_to(origin);
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            tree,
            &Event::Window(window::Event::RedrawRequested(now)),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut clipboard::Null,
            &mut shell,
            &viewport,
        );
        (
            shell.redraw_request(),
            shell.animation_request(),
            tree.state.downcast_ref::<SpinnerState>().turn,
        )
    }

    fn mounted() -> (Element<'static, ()>, cosmic::iced::advanced::widget::Tree) {
        let element: Element<'_, ()> = activity_spinner(24.0, crate::design::accent_color);
        let tree = cosmic::iced::advanced::widget::Tree::new(element.as_widget());
        (element, tree)
    }

    /// A visible spinner asks for a frame per display frame, and none of
    /// them is a redraw of the window's widgets: the renderer turns the arc.
    /// One mounted in an off-screen card or scrolled past the end of a strip
    /// asks for nothing, since several of those at once would pin the whole
    /// window to the compositor's cadence for motion nobody can see.
    #[test]
    fn a_visible_spinner_asks_for_animation_frames_and_an_offscreen_one_for_none() {
        use cosmic::iced::{Point, window};

        animate_activity(true);
        let (mut element, mut tree) = mounted();
        let (redraw_request, animation, turn) =
            redraw(&mut element, &mut tree, Point::new(8.0, 8.0), half_turn());
        assert_eq!(redraw_request, window::RedrawRequest::Wait);
        assert_eq!(animation, window::AnimationRequest::EveryFrame);
        assert_eq!(
            turn,
            Some(Turn {
                at: half_turn(),
                elapsed: crate::design::SPINNER_PERIOD / 2,
                period: crate::design::SPINNER_PERIOD,
            })
        );

        let (mut element, mut tree) = mounted();
        let (redraw_request, animation, turn) =
            redraw(&mut element, &mut tree, Point::new(8.0, 900.0), half_turn());
        assert_eq!(redraw_request, window::RedrawRequest::Wait);
        assert_eq!(animation, window::AnimationRequest::None);
        assert_eq!(turn, None, "the hidden arc advanced anyway");
    }

    /// A spinner left in view beneath a covering front, such as a running
    /// agent's beneath an inspector over a narrow pane, keeps turning though
    /// nothing beneath answers input.
    #[test]
    fn a_spinner_beneath_a_covering_layer_keeps_turning() {
        use cosmic::iced::advanced::{Shell, clipboard, layout, mouse};
        use cosmic::iced::{Event, Length, Point, Rectangle, Size, window};

        animate_activity(true);
        let mut element: Element<'_, ()> = crate::interaction::covering_layer(
            activity_spinner(24.0, crate::design::accent_color),
            cosmic::iced::widget::Space::new()
                .width(Length::Fill)
                .height(Length::Fill)
                .into(),
        );
        let mut tree = cosmic::iced::advanced::widget::Tree::new(element.as_widget());
        let renderer = headless_renderer();
        let viewport = Rectangle::new(Point::ORIGIN, Size::new(400.0, 300.0));
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &Event::Window(window::Event::RedrawRequested(half_turn())),
            cosmic::iced::advanced::Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut clipboard::Null,
            &mut shell,
            &viewport,
        );
        assert_eq!(
            shell.animation_request(),
            window::AnimationRequest::EveryFrame
        );
    }

    /// An unfocused window may still be in view, so its spinners keep moving,
    /// but slowly: one frame every background cadence, each advancing the arc
    /// by one background step. That holds whether a spinner was turning when
    /// focus left or was mounted after it did, and the full rate returns on
    /// the first redraw once the window has focus back.
    #[test]
    fn an_unfocused_window_turns_its_spinners_slowly_until_focus_returns() {
        use cosmic::iced::{Point, window};

        let origin = Point::new(8.0, 8.0);
        animate_activity(true);
        let (mut turning, mut turning_tree) = mounted();
        let _ = redraw(&mut turning, &mut turning_tree, origin, half_turn());

        animate_activity(false);
        let later = half_turn() + Duration::from_millis(16);
        let (mut fresh, mut fresh_tree) = mounted();
        for (element, tree) in [
            (&mut turning, &mut turning_tree),
            (&mut fresh, &mut fresh_tree),
        ] {
            let (_, animation, turn) = redraw(element, tree, origin, later);
            assert_eq!(
                animation,
                window::AnimationRequest::Every(SPINNER_BACKGROUND_FRAME),
                "an unfocused spinner kept the focused cadence or stopped"
            );
            let turn = turn.expect("an unfocused spinner still turns");
            // What the renderer turns the arc by over one background frame.
            let spin = cosmic::iced::advanced::svg::Spin {
                since: turn.at,
                period: turn.period,
            };
            let step = spin.angle(later + SPINNER_BACKGROUND_FRAME).0;
            assert!(
                (step - span_per(SPINNER_BACKGROUND_STEP, crate::design::SPINNER_PERIOD)).abs()
                    < 1e-4,
                "one background frame should advance the arc by one background step, not {step}"
            );
            assert_eq!(
                SPINNER_BACKGROUND_STEP * 12,
                crate::design::SPINNER_PERIOD,
                "a background step should stay thirty degrees"
            );
        }

        animate_activity(true);
        let resumed = later + SPINNER_BACKGROUND_FRAME * 2;
        for (element, tree) in [
            (&mut turning, &mut turning_tree),
            (&mut fresh, &mut fresh_tree),
        ] {
            let (_, animation, turn) = redraw(element, tree, origin, resumed);
            assert_eq!(animation, window::AnimationRequest::EveryFrame);
            assert_eq!(
                turn.map(|turn| turn.elapsed),
                Some(resumed.saturating_duration_since(*SPINNER_EPOCH)),
                "a refocused spinner did not return to the shared full-speed arc"
            );
        }
    }

    /// A window may present its retained drawing for a spinner's frames only
    /// while that drawing still shows the interface. The spinner's request
    /// reaches the shell through containers, and anything that reaches the
    /// interface after it is drawn, an event or an operation, means the next
    /// frame draws the widgets again.
    #[test]
    fn a_drawn_interface_with_a_spinner_asks_for_frames_that_only_present() {
        use cosmic::iced::advanced::widget::operation;
        use cosmic::iced::runtime::user_interface::{Cache, State, UserInterface};
        use cosmic::iced::{Event, Point, Size, mouse, window};

        animate_activity(true);
        let mut renderer = headless_renderer();
        let view = || -> Element<'static, ()> {
            cosmic::widget::container(cosmic::widget::row::with_children(vec![
                cosmic::widget::text("Working").into(),
                activity_spinner(16.0, crate::design::accent_color),
            ]))
            .into()
        };
        let mut ui = UserInterface::build(
            view(),
            Size::new(400.0, 300.0),
            Cache::default(),
            &mut renderer,
        );
        assert!(!ui.is_drawn(), "a new interface has not been drawn");

        let mut messages = Vec::new();
        let redraw = |ui: &mut UserInterface<'_, (), cosmic::Theme, cosmic::Renderer>,
                      renderer: &mut cosmic::Renderer,
                      messages: &mut Vec<()>| {
            let (state, _) = ui.update(
                &[Event::Window(window::Event::RedrawRequested(half_turn()))],
                mouse::Cursor::Unavailable,
                renderer,
                &mut cosmic::iced::advanced::clipboard::Null,
                messages,
            );
            ui.draw(
                renderer,
                &cosmic::Theme::default(),
                &cosmic::iced::advanced::renderer::Style::default(),
                mouse::Cursor::Unavailable,
            );
            state
        };
        let State::Updated {
            redraw_request,
            animation_request,
            ..
        } = redraw(&mut ui, &mut renderer, &mut messages)
        else {
            panic!("a spinner's redraw left the interface outdated")
        };
        assert_eq!(redraw_request, window::RedrawRequest::Wait);
        assert_eq!(animation_request, window::AnimationRequest::EveryFrame);
        assert!(ui.is_drawn());

        let _ = ui.update(
            &[Event::Mouse(mouse::Event::CursorMoved {
                position: Point::new(10.0, 10.0),
            })],
            mouse::Cursor::Available(Point::new(10.0, 10.0)),
            &mut renderer,
            &mut cosmic::iced::advanced::clipboard::Null,
            &mut messages,
        );
        assert!(!ui.is_drawn(), "an event left the drawing in place");

        let _ = redraw(&mut ui, &mut renderer, &mut messages);
        assert!(ui.is_drawn());
        ui.operate(&renderer, &mut operation::focusable::unfocus::<()>());
        assert!(!ui.is_drawn(), "an operation left the drawing in place");
    }

    #[test]
    fn spinner_draws_only_inside_its_current_viewport_after_navigation() {
        use cosmic::iced::advanced::renderer::Headless as _;
        use cosmic::iced::advanced::{
            Layout, Renderer as _, layout, mouse, renderer, widget::Tree,
        };
        use cosmic::iced::{Color, Point, Rectangle, Size};

        let mut renderer = headless_renderer();
        let theme = cosmic::Theme::default();
        let extent = Rectangle::with_size(Size::new(64.0, 64.0));
        let element: Element<'_, ()> = activity_spinner(24.0, |_| Color::WHITE);
        let mut tree = Tree::new(element.as_widget());
        let node = layout::Node::new(Size::new(24.0, 24.0)).move_to(Point::new(8.0, 8.0));
        let size = Size::new(64, 64);
        let mut draw = |viewport: Rectangle, elapsed: Duration| {
            tree.state.downcast_mut::<SpinnerState>().turn = Some(Turn {
                at: *SPINNER_EPOCH + elapsed,
                elapsed,
                period: crate::design::SPINNER_PERIOD,
            });
            renderer.reset(extent);
            element.as_widget().draw(
                &tree,
                &mut renderer,
                &theme,
                &renderer::Style::default(),
                Layout::new(&node),
                mouse::Cursor::Unavailable,
                &viewport,
            );
            renderer.screenshot(size, 1.0, Color::BLACK)
        };
        let painted = |pixels: &[u8]| {
            pixels
                .chunks_exact(4)
                .filter(|pixel| pixel[..3] != [0, 0, 0])
                .count()
        };
        let initial = draw(extent, Duration::ZERO);
        assert!(painted(&initial) > 0, "the visible spinner must paint");
        assert_ne!(
            initial,
            draw(extent, crate::design::SPINNER_PERIOD / 2),
            "the visible spinner must rotate between frames"
        );

        // The old pane is still mounted at its previous on-screen position,
        // but its viewport no longer includes it after navigation.
        let hidden = Rectangle::new(Point::new(40.0, 0.0), Size::new(24.0, 64.0));
        assert_eq!(
            painted(&draw(hidden, Duration::ZERO)),
            0,
            "a hidden pane leaked a frozen arc"
        );
        let clipped = Rectangle::new(Point::new(20.0, 0.0), Size::new(44.0, 64.0));
        let pixels = draw(clipped, Duration::ZERO);
        assert!(painted(&pixels) > 0, "the visible portion must still paint");
        for y in 0..64 {
            for x in 0..20 {
                let index = (y * 64 + x) * 4;
                assert_eq!(
                    &pixels[index..index + 3],
                    &[0, 0, 0],
                    "arc escaped its pane at ({x}, {y})"
                );
            }
        }
    }

    /// The tail's layers stack up to the eased ramp, ending in an opaque
    /// head, without any layer asking for an impossible opacity.
    #[test]
    fn the_tail_layers_stack_to_the_eased_ramp() {
        for layers in [SPINNER_TAIL_MIN_LAYERS, spinner_tail_layers(22.5)] {
            let opacities: Vec<f32> = spinner_tail_opacities(layers).collect();
            assert_eq!(opacities.len(), usize::from(layers));
            assert_eq!(opacities.last(), Some(&1.0), "the head is opaque");
            let mut stacked = 0.0_f32;
            for (step, opacity) in opacities.iter().enumerate() {
                assert!((0.0..=1.0).contains(opacity), "layer {step}: {opacity}");
                stacked = 1.0 - (1.0 - stacked) * (1.0 - opacity);
                let expected = ((step + 1) as f32 / f32::from(layers)).powf(SPINNER_TAIL_EASE);
                assert!(
                    (stacked - expected).abs() < 1e-4,
                    "{step} of {layers} steps along the tail stack to {stacked}, not {expected}"
                );
            }
        }
        // A spinner too small to need more keeps the floor; a large one takes
        // a layer per pixel of its arc.
        assert_eq!(spinner_tail_layers(4.0), SPINNER_TAIL_MIN_LAYERS);
        assert!(spinner_tail_layers(22.5) > SPINNER_TAIL_MIN_LAYERS);
    }

    /// The comet in either theme: a head in the spinner's full tone, a tail
    /// that fades steadily behind it, and an open gap before the head with
    /// nothing drawn in it, no track.
    #[test]
    fn the_comet_fades_from_its_head_to_an_open_gap_in_either_theme() {
        use cosmic::iced::advanced::renderer::Headless as _;
        use cosmic::iced::advanced::{
            Layout, Renderer as _, layout, mouse, renderer, widget::Tree,
        };
        use cosmic::iced::{Color, Rectangle, Size};
        use std::f32::consts::FRAC_PI_2;

        const SIZE: f32 = 48.0;
        let tone = |_: &cosmic::Theme| Color::from_rgb(1.0, 0.0, 0.0);
        for (name, theme) in [
            ("dark", cosmic::Theme::dark()),
            ("light", cosmic::Theme::light()),
        ] {
            let mut renderer = headless_renderer();
            let extent = Rectangle::with_size(Size::new(SIZE, SIZE));
            let element: Element<'_, ()> = activity_spinner(SIZE, tone);
            let tree = Tree::new(element.as_widget());
            let node = layout::Node::new(Size::new(SIZE, SIZE));
            renderer.reset(extent);
            element.as_widget().draw(
                &tree,
                &mut renderer,
                &theme,
                &renderer::Style::default(),
                Layout::new(&node),
                mouse::Cursor::Unavailable,
                &extent,
            );
            let surface = crate::design::base(&theme);
            let pixels = renderer.screenshot(Size::new(48, 48), 1.0, surface);

            // How far the middle of the stroke `turns` clockwise of twelve
            // o'clock leans from the surface toward the tone.
            let radius = (SIZE - spinner_stroke(SIZE)) / 2.0;
            let lean = |turns: f32| {
                let angle = turns * TAU - FRAC_PI_2;
                let x = (SIZE / 2.0 + radius * angle.cos()) as usize;
                let y = (SIZE / 2.0 + radius * angle.sin()) as usize;
                let index = (y * SIZE as usize + x) * 4;
                let [r, g, b] = [0, 1, 2].map(|channel| f32::from(pixels[index + channel]) / 255.0);
                ((r - surface.r) / (1.0 - surface.r)
                    + (g - surface.g) / (0.0 - surface.g)
                    + (b - surface.b) / (0.0 - surface.b))
                    / 3.0
            };
            let along = [-0.02, -0.2, -0.4, -0.6, -0.8].map(lean);
            assert!(along[0] > 0.9, "{name}: the head is faint: {along:?}");
            assert!(
                along.windows(2).all(|pair| pair[1] < pair[0]),
                "{name}: the tail should fade steadily behind the head: {along:?}"
            );
            assert!(
                along[4] < 0.1,
                "{name}: the tail's end is still heavy: {along:?}"
            );
            let gap = lean(0.1);
            assert!(
                gap.abs() < 0.02,
                "{name}: the gap ahead of the head shows ink: {gap}"
            );
        }
    }

    /// The ring is the only thing a reader looks at before deciding to
    /// compact, so a full budget has to look full and an empty one has to
    /// draw no sweep at all rather than a stray dot at twelve o'clock.
    #[test]
    fn the_bar_fill_is_the_clamped_fraction_of_its_width() {
        assert_eq!(bar_fill(200.0, 0.25), 50.0);
        assert_eq!(bar_fill(200.0, 1.7), 200.0);
        for nothing in [0.0, -1.0, f32::NAN, f32::INFINITY] {
            assert_eq!(bar_fill(200.0, nothing), 0.0, "{nothing} filled the bar");
        }
    }

    /// Both the radial ring and the straight budget bar draw their unfilled
    /// track from translucent ink, so the painted empty portion differs
    /// visibly from every control fill (rest, hover, open, focus, pressed,
    /// card and popup rows) in dark, light and high-contrast themes.
    #[test]
    fn the_unfilled_ring_and_bar_stand_off_every_control_fill() {
        use cosmic::iced::advanced::renderer::Headless as _;
        use cosmic::iced::advanced::{
            Layout, Renderer as _, layout, mouse, renderer, widget::Tree,
        };
        use cosmic::iced::{Color, Rectangle, Size};

        let over = |surface: Color, fill: Color| {
            crate::design::mix(surface, Color { a: 1.0, ..fill }, fill.a)
        };
        let pixel_at = |pixels: &[u8], width: usize, x: usize, y: usize| {
            let index = (y * width + x) * 4;
            Color::from_rgb8(pixels[index], pixels[index + 1], pixels[index + 2])
        };
        let themes = [
            ("dark", cosmic::Theme::dark()),
            (
                "app dark",
                crate::theme::resolve_theme(
                    crate::settings::AppTheme::Dark,
                    &cosmic::Theme::dark(),
                ),
            ),
            (
                "light",
                crate::theme::resolve_theme(
                    crate::settings::AppTheme::Light,
                    &cosmic::Theme::light(),
                ),
            ),
            ("cosmic light", cosmic::Theme::light()),
            ("dark high contrast", cosmic::Theme::dark_hc()),
            ("light high contrast", cosmic::Theme::light_hc()),
        ];

        let mut renderer = headless_renderer();
        let ring_size = crate::design::RADIAL_GAUGE_SIZE;
        let ring_extent = Rectangle::with_size(Size::new(ring_size, ring_size));
        let ring_node = layout::Node::new(Size::new(ring_size, ring_size));
        let ring_dims = Size::new(ring_size as u32, ring_size as u32);

        let bar_width = 64.0;
        let bar_height = crate::design::BUDGET_BAR_HEIGHT;
        let bar_extent = Rectangle::with_size(Size::new(bar_width, bar_height * 2.0));
        let bar_node = layout::Node::new(Size::new(bar_width, bar_height));
        let bar_dims = Size::new(bar_width as u32, (bar_height * 2.0) as u32);

        let ring: Element<'_, ()> = budget_radial(0.12);
        let ring_tree = Tree::new(ring.as_widget());
        let bar: Element<'_, ()> = budget_bar(
            0.12,
            crate::design::Tone::Themed(crate::design::accent_color),
        );
        let bar_tree = Tree::new(bar.as_widget());

        for (theme_name, theme) in themes {
            let base = crate::design::base(&theme);
            let popup = crate::design::floating_fill(&theme);
            let fills = [
                ("rest", base),
                ("hover", over(base, crate::ui_controls::hover_fill(&theme))),
                (
                    "open",
                    over(base, crate::ui_controls::selected_fill(&theme)),
                ),
                ("focus", over(base, crate::design::focus_fill(&theme))),
                (
                    "pressed",
                    over(base, crate::ui_controls::pressed_fill(&theme)),
                ),
                ("accounts card", crate::design::raised(&theme)),
                ("popup", popup),
                (
                    "popup row",
                    over(popup, crate::design::current_row_fill(&theme, 0.0)),
                ),
            ];

            for (state, ground) in fills {
                renderer.reset(ring_extent);
                ring.as_widget().draw(
                    &ring_tree,
                    &mut renderer,
                    &theme,
                    &renderer::Style::default(),
                    Layout::new(&ring_node),
                    mouse::Cursor::Unavailable,
                    &ring_extent,
                );
                let ring_pixels = renderer.screenshot(ring_dims, 1.0, ground);
                // Center of the 16x16 ring is unfilled background; 9 o'clock
                // sits squarely inside the 3px stroke (radii [5, 8]) opposite
                // the 12% sweep at 12..1:30.
                let ring_ground = pixel_at(&ring_pixels, ring_dims.width as usize, 8, 8);
                let ring_track = pixel_at(&ring_pixels, ring_dims.width as usize, 1, 8);
                let ring_ratio = crate::design::contrast(ring_track, ring_ground);
                assert!(
                    ring_ratio >= 1.3,
                    "{theme_name} ({state}): ring empty track vanished into fill \
                     ({ring_track:?} on {ring_ground:?}, contrast {ring_ratio:.3})"
                );

                renderer.reset(bar_extent);
                bar.as_widget().draw(
                    &bar_tree,
                    &mut renderer,
                    &theme,
                    &renderer::Style::default(),
                    Layout::new(&bar_node),
                    mouse::Cursor::Unavailable,
                    &bar_extent,
                );
                let bar_pixels = renderer.screenshot(bar_dims, 1.0, ground);
                let bar_ground = pixel_at(&bar_pixels, bar_dims.width as usize, 48, 6);
                let bar_track = pixel_at(&bar_pixels, bar_dims.width as usize, 48, 2);
                let bar_ratio = crate::design::contrast(bar_track, bar_ground);
                assert!(
                    bar_ratio >= 1.3,
                    "{theme_name} ({state}): bar empty track vanished into fill \
                     ({bar_track:?} on {bar_ground:?}, contrast {bar_ratio:.3})"
                );
            }
        }
    }

    #[test]
    fn the_radial_sweep_is_the_fraction_of_the_budget_in_use() {
        let quarter = radial_sweep(0.25).expect("a quarter of a budget is a sweep");
        assert!((quarter.1 - quarter.0 - TAU / 4.0).abs() < 1e-4);
        let full = radial_sweep(1.0).expect("a full budget is a whole ring");
        assert!((full.1 - full.0 - TAU).abs() < 1e-4);
        // A provider reporting past its own window still means "full".
        let over = radial_sweep(2.5).expect("an overrun budget is a whole ring");
        assert_eq!(over, full);
        for nothing in [0.0, -1.0, f32::NAN] {
            assert_eq!(
                radial_sweep(nothing),
                None,
                "{nothing} drew a sweep of its own"
            );
        }
    }

    fn redraw_progress(
        element: &mut Element<'_, ()>,
        tree: &mut cosmic::iced::advanced::widget::Tree,
        origin: cosmic::iced::Point,
        now: cosmic::iced::time::Instant,
    ) -> (
        cosmic::iced::window::RedrawRequest,
        f32,
        Option<cosmic::iced::time::Instant>,
    ) {
        use cosmic::iced::advanced::{Layout, Shell, clipboard, layout, mouse};
        use cosmic::iced::{Event, Point, Rectangle, Size, window};

        let renderer = headless_renderer();
        let viewport = Rectangle::new(Point::ORIGIN, Size::new(400.0, 300.0));
        let node = layout::Node::new(Size::new(200.0, 2.0)).move_to(origin);
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            tree,
            &Event::Window(window::Event::RedrawRequested(now)),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut clipboard::Null,
            &mut shell,
            &viewport,
        );
        let state = tree.state.downcast_ref::<ProgressBarState>();
        (shell.redraw_request(), state.phase, state.started_at)
    }

    #[test]
    fn indeterminate_progress_bar_schedules_redraws_only_when_active_and_visible() {
        use cosmic::iced::{Point, time::Instant, window};

        let t0 = Instant::now();
        animate_activity(true);

        // Active & visible schedules 50ms redraws and advances phase at 0.7 cycles/s.
        let mut active: Element<'_, ()> = indeterminate_progress_bar(true, 2.0);
        let mut tree = cosmic::iced::advanced::widget::Tree::new(active.as_widget());
        let (req0, phase0, started0) =
            redraw_progress(&mut active, &mut tree, Point::new(0.0, 10.0), t0);
        assert_eq!(req0, window::RedrawRequest::At(t0 + PROGRESS_BAR_FRAME));
        assert!((phase0 - 0.0).abs() < 1e-5);
        assert_eq!(started0, Some(t0));

        let t1 = t0 + Duration::from_millis(500);
        let (req1, phase1, _) = redraw_progress(&mut active, &mut tree, Point::new(0.0, 10.0), t1);
        assert_eq!(req1, window::RedrawRequest::At(t1 + PROGRESS_BAR_FRAME));
        assert!(
            (phase1 - 0.35).abs() < 1e-4,
            "expected phase 0.35 after 500ms, got {phase1}"
        );

        // Unfocused window slows down to SPINNER_BACKGROUND_FRAME.
        animate_activity(false);
        let t2 = t0 + Duration::from_secs(1);
        let (req2, phase2, _) = redraw_progress(&mut active, &mut tree, Point::new(0.0, 10.0), t2);
        assert_eq!(
            req2,
            window::RedrawRequest::At(t2 + SPINNER_BACKGROUND_FRAME)
        );
        assert!(
            (phase2 - 0.7).abs() < 1e-4,
            "expected phase 0.7, got {phase2}"
        );

        // Off-viewport resets started_at/phase and requests no redraw.
        animate_activity(true);
        let (req_off, phase_off, started_off) =
            redraw_progress(&mut active, &mut tree, Point::new(0.0, 900.0), t2);
        assert_eq!(req_off, window::RedrawRequest::Wait);
        assert_eq!(started_off, None);
        assert_eq!(phase_off, 0.0);

        // Inactive requests no redraw and resets started_at/phase.
        let _ = redraw_progress(&mut active, &mut tree, Point::new(0.0, 10.0), t0);
        let _ = redraw_progress(&mut active, &mut tree, Point::new(0.0, 10.0), t1);
        let mut inactive: Element<'_, ()> = indeterminate_progress_bar(false, 2.0);
        let (req_idle, phase_idle, started_idle) =
            redraw_progress(&mut inactive, &mut tree, Point::new(0.0, 10.0), t2);
        assert_eq!(req_idle, window::RedrawRequest::Wait);
        assert_eq!(started_idle, None);
        assert_eq!(phase_idle, 0.0);
    }
}
