//! A PDF read as one scrolling column of pages.
//!
//! The editor's preview turns one page at a time; a reader who opens a paper
//! in the browser expects what every browser does instead: the whole document
//! in a column they scroll through, with the page they are on named, and a
//! zoom that fits the page to the pane until they choose a size.
//!
//! Pages are rasterized by the same sandboxed helper the editor uses
//! ([`crate::document_render`]). The helper keeps the parsed PDF and renders
//! one page at a time off the UI thread. Only pages at or near the viewport
//! are rendered, and rasters far from it are dropped.
//!
//! The column itself is [`PageColumn`], a widget that lays the pages out from
//! their printed sizes before any of them is drawn, draws only the ones that
//! intersect the viewport, and reports which pages those are.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use cosmic::{
    Element, Renderer, Task, Theme,
    iced::{
        self, Color, Event, Length, Rectangle, Size,
        advanced::{
            Clipboard, Layout, Shell, Widget, layout, mouse, renderer,
            widget::{Tree, tree},
        },
    },
    widget,
};

use crate::{
    design::{self, space},
    document_render::DocumentRenderer,
    editor::{PDF_LOGICAL_SCALE, PageSize, PdfTone},
    ui_controls::{Icon, icon_button},
};

/// Pages beyond the visible ones, on each side, that are rendered ahead so a
/// reader scrolling at reading speed rarely meets a blank sheet.
const RENDER_AHEAD: usize = 1;

/// Pages beyond the visible ones, on each side, whose rasters are kept.
/// Anything further is dropped, because a page at reading size is several
/// megabytes of pixels.
const KEEP_AROUND: usize = 3;

/// The gap between two pages and around the column, in logical pixels.
const PAGE_GAP: f32 = space::M;

/// The zoom steps a reader moves through, as fractions of the printed size.
const STEPS: [f32; 11] = [0.5, 0.67, 0.75, 0.9, 1.0, 1.1, 1.25, 1.5, 2.0, 3.0, 4.0];

/// The smallest and largest fraction of the printed size a fitted page may be
/// drawn at, so a narrow pane still shows text and a very wide one does not
/// ask for a poster.
const FIT_BOUNDS: (f32, f32) = (0.25, 4.0);

/// The width assumed before the column has been laid out in a pane.
const FIRST_PANE_WIDTH: f32 = 800.0;

/// How much sharper or softer than wanted a raster may be before the page is
/// rendered again. A small mismatch is drawn scaled, which is invisible,
/// rather than spending a render on every step of a pane resize.
const SHARPNESS_TOLERANCE: (f32, f32) = (0.85, 1.6);

/// How large the pages are drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Zoom {
    /// The widest page fills the pane's width.
    #[default]
    FitWidth,
    /// A fraction of the printed size, indexed into [`STEPS`].
    Step(usize),
}

impl Zoom {
    /// The fraction of the printed size this draws, given the fraction that
    /// would fit the pane.
    fn fraction(self, fitted: f32) -> f32 {
        match self {
            Self::FitWidth => fitted,
            Self::Step(step) => STEPS[step.min(STEPS.len() - 1)],
        }
    }

    /// The next step larger than what is drawn, or `None` at the largest.
    fn larger(self, fitted: f32) -> Option<Self> {
        let current = self.fraction(fitted);
        STEPS
            .iter()
            .position(|step| *step > current + 0.005)
            .map(Self::Step)
    }

    /// The next step smaller than what is drawn, or `None` at the smallest.
    fn smaller(self, fitted: f32) -> Option<Self> {
        let current = self.fraction(fitted);
        STEPS
            .iter()
            .rposition(|step| *step < current - 0.005)
            .map(Self::Step)
    }
}

/// Where the column sits in its pane, as the widget last laid it out.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Visible {
    /// The first and last pages that intersect the viewport.
    pub first: usize,
    pub last: usize,
    /// The page the reader is on, under the reading line when scrolling.
    pub current: usize,
    /// How far into `current` that line falls, as a fraction of its height,
    /// so a zoom can keep the same line in place.
    pub within: f32,
    /// The pane's width in logical pixels, which `Zoom::FitWidth` fills.
    pub pane_width: f32,
    /// The height available to the scrolling column in logical pixels.
    pub pane_height: f32,
}

impl Visible {
    /// Whether `other` reports the same place, give or take the step
    /// [`Self::within`] is rounded to.
    fn is_near(&self, other: &Self) -> bool {
        self.current == other.current && (self.within - other.within).abs() < 0.03
    }
}

#[derive(Debug, Clone)]
pub enum PdfAction {
    Visible(Visible),
    Rendered {
        page: usize,
        request: u64,
        result: Result<crate::editor::DocumentPage, String>,
    },
    ZoomIn,
    ZoomOut,
    FitWidth,
    ToggleTone,
    PreviousPage,
    NextPage,
    /// Renders the pages that failed once more.
    TryAgain,
}

/// Where the reader was when the pane's width began to change.
///
/// A fitted column is as long as its pane is wide, so the same scroll offset
/// then shows other pages. Dragging a divider changes the width many times,
/// and the place each report rounds would drift if every step started from
/// the last one's.
#[derive(Debug, Clone, Copy)]
struct Held {
    page: usize,
    within: f32,
    /// What the column reports once it is scrolled there. A report of
    /// anything else at the same width is the reader scrolling away.
    shown: Visible,
}

#[derive(Debug, Clone)]
struct Raster {
    handle: iced::widget::image::Handle,
    pixels_per_point: f32,
    tone: PdfTone,
}

#[derive(Debug)]
struct Render {
    page: usize,
    request: u64,
    pixels_per_point: f32,
    tone: PdfTone,
    task: iced::task::Handle,
}

/// One open document and how it is being read.
#[derive(Debug)]
pub struct PdfDocument {
    path: PathBuf,
    renderer: DocumentRenderer,
    /// Every page's printed size, learned from the first page rendered.
    sizes: Arc<[PageSize]>,
    zoom: Zoom,
    tone: PdfTone,
    /// Whether the reader chose the tone, which a theme change then leaves
    /// alone.
    tone_chosen: bool,
    /// Device pixels per logical pixel, so a raster is sharp on the display
    /// it is drawn on.
    scale_factor: f32,
    rasters: HashMap<usize, Raster>,
    rendering: Option<Render>,
    /// Pages whose render failed at the current size and tone, with why.
    failed: HashMap<usize, String>,
    visible: Option<Visible>,
    held: Option<Held>,
    next_request: u64,
    scroll: widget::Id,
    focus: widget::Id,
}

impl PdfDocument {
    /// Opens the document at `path`, starting the render of its first page.
    ///
    /// The helper reports every page's size with that page, so until it
    /// answers the column has nothing to lay out and says it is opening.
    pub fn open(path: PathBuf, tone: PdfTone, scale_factor: f32) -> (Self, Task<PdfAction>) {
        let mut document = Self {
            renderer: DocumentRenderer::new(&path),
            path,
            sizes: Arc::from([]),
            zoom: Zoom::default(),
            tone,
            tone_chosen: false,
            scale_factor: sanitize_scale(scale_factor),
            rasters: HashMap::new(),
            rendering: None,
            failed: HashMap::new(),
            visible: None,
            held: None,
            next_request: 0,
            scroll: widget::Id::unique(),
            focus: widget::Id::unique(),
        };
        let pixels_per_point = document.wanted_pixels_per_point(FIRST_PANE_WIDTH);
        let task = document.start_render(0, pixels_per_point);
        (document, task)
    }

    /// The control that scrolls the pages with the keyboard, once
    /// [`Self::view`] shows any.
    pub fn focus_id(&self) -> widget::Id {
        self.focus.clone()
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn page_count(&self) -> usize {
        self.sizes.len()
    }

    /// Why the document could not be shown at all, once its first page has
    /// failed with nothing laid out.
    pub fn failure(&self) -> Option<&str> {
        self.sizes
            .is_empty()
            .then(|| self.failed.get(&0).map(String::as_str))
            .flatten()
    }

    /// The device scale changed, as when the window moved to another display.
    pub fn set_scale_factor(&mut self, scale_factor: f32) -> Task<PdfAction> {
        let scale_factor = sanitize_scale(scale_factor);
        if (scale_factor - self.scale_factor).abs() < f32::EPSILON {
            return Task::none();
        }
        self.scale_factor = scale_factor;
        self.schedule()
    }

    /// The shell's theme changed. A tone the reader chose is theirs to keep.
    pub fn set_theme_tone(&mut self, tone: PdfTone) -> Task<PdfAction> {
        if self.tone_chosen || self.tone == tone {
            return Task::none();
        }
        self.tone = tone;
        self.failed.clear();
        self.schedule()
    }

    pub fn update(&mut self, action: PdfAction) -> Task<PdfAction> {
        match action {
            PdfAction::Visible(visible) => {
                if self.visible == Some(visible) {
                    return Task::none();
                }
                let width_changed = self
                    .visible
                    .is_none_or(|previous| previous.pane_width != visible.pane_width);
                let scroll = if width_changed {
                    self.failed.clear();
                    self.resize_to(visible)
                } else {
                    self.held = self.held.filter(|held| held.shown.is_near(&visible));
                    self.visible = Some(visible);
                    Task::none()
                };
                Task::batch([scroll, self.schedule()])
            }
            PdfAction::Rendered {
                page,
                request,
                result,
            } => {
                let Some(render) = self
                    .rendering
                    .take_if(|render| render.request == request && render.page == page)
                else {
                    return Task::none();
                };
                match result {
                    Ok(rendered) => {
                        if self.sizes.is_empty() || self.sizes.len() != rendered.pages {
                            self.sizes = rendered.sizes;
                        }
                        self.failed.remove(&page);
                        let raster = rendered.page;
                        self.rasters.insert(
                            page,
                            Raster {
                                handle: iced::widget::image::Handle::from_rgba(
                                    raster.width,
                                    raster.height,
                                    raster.rgba,
                                ),
                                // What was asked for, not what came back:
                                // the helper caps a huge page's raster, and
                                // measuring that would ask again forever.
                                pixels_per_point: render.pixels_per_point,
                                tone: render.tone,
                            },
                        );
                    }
                    Err(message) => {
                        self.failed.insert(page, message);
                    }
                }
                self.schedule()
            }
            PdfAction::ZoomIn => self.zoom_to(self.zoom.larger(self.fitted())),
            PdfAction::ZoomOut => self.zoom_to(self.zoom.smaller(self.fitted())),
            PdfAction::FitWidth => self.zoom_to(Some(Zoom::FitWidth)),
            PdfAction::ToggleTone => {
                self.tone_chosen = true;
                self.tone = match self.tone {
                    PdfTone::Original => {
                        crate::repository_widget::pdf_tone_inverted(&cosmic::theme::active())
                    }
                    PdfTone::Inverted { .. } => PdfTone::Original,
                };
                self.failed.clear();
                self.schedule()
            }
            PdfAction::PreviousPage => {
                let current = self.current_page();
                self.go_to(current.saturating_sub(1))
            }
            PdfAction::NextPage => {
                let current = self.current_page();
                self.go_to((current + 1).min(self.sizes.len().saturating_sub(1)))
            }
            PdfAction::TryAgain => {
                self.failed.clear();
                self.schedule()
            }
        }
    }

    /// Whether a page on screen is blank because its render failed. One that
    /// failed at a new size keeps the raster it had.
    fn shows_a_failure(&self) -> bool {
        let (first, last) = self
            .visible
            .map_or((0, 0), |visible| (visible.first, visible.last));
        (first..=last)
            .any(|page| self.failed.contains_key(&page) && !self.rasters.contains_key(&page))
    }

    /// The page the reader is on.
    pub fn current_page(&self) -> usize {
        self.visible.map_or(0, |visible| visible.current)
    }

    pub fn zoom(&self) -> Zoom {
        self.zoom
    }

    /// The fraction of the printed size the pages are drawn at.
    pub fn zoom_fraction(&self) -> f32 {
        self.zoom.fraction(self.fitted())
    }

    pub fn tone(&self) -> PdfTone {
        self.tone
    }

    /// The fraction of the printed size that fits the widest page to the
    /// pane.
    fn fitted(&self) -> f32 {
        let pane = self
            .visible
            .map_or(FIRST_PANE_WIDTH, |visible| visible.pane_width);
        fitted_fraction(&self.sizes, pane)
    }

    fn zoom_to(&mut self, zoom: Option<Zoom>) -> Task<PdfAction> {
        let Some(zoom) = zoom else {
            return Task::none();
        };
        if zoom == self.zoom {
            return Task::none();
        }
        self.zoom = zoom;
        self.held = None;
        self.failed.clear();
        // Keep the line the reader was on where it was: the column's length
        // changes with the zoom, so the scroll offset that showed it does not
        // show it any more.
        let scroll = self.visible.map_or_else(Task::none, |visible| {
            self.scroll_to_offset(self.geometry().offset_for_place(
                visible.current,
                visible.within,
                visible.pane_height,
            ))
        });
        Task::batch([scroll, self.schedule()])
    }

    /// Takes the pane's new width, scrolling to where the reader was if the
    /// pages are now drawn at another size.
    fn resize_to(&mut self, visible: Visible) -> Task<PdfAction> {
        let Some(previous) = self.visible else {
            self.visible = Some(visible);
            return Task::none();
        };
        let drawn = self.zoom_fraction();
        let (page, within) = match self.held {
            Some(held) => (held.page, held.within),
            None => {
                let top = self
                    .geometry()
                    .visible(0.0, previous.pane_height, previous.current);
                if previous.current == 0 && top.is_some_and(|top| top.within == previous.within) {
                    // At the top, and not merely with the reading line there.
                    (0, 0.0)
                } else {
                    (previous.current, previous.within)
                }
            }
        };
        self.visible = Some(visible);
        if self.zoom_fraction() == drawn {
            return Task::none();
        }
        let geometry = self.geometry();
        let offset = geometry.offset_for_place(page, within, visible.pane_height);
        let shown = geometry
            .visible(offset, visible.pane_height, page)
            .unwrap_or(visible);
        self.held = Some(Held {
            page,
            within,
            shown,
        });
        // The pages it scrolls to are the ones to render.
        self.visible = Some(shown);
        self.scroll_to_offset(offset)
    }

    fn go_to(&mut self, page: usize) -> Task<PdfAction> {
        let Some(visible) = self.visible else {
            return Task::none();
        };
        if self.sizes.is_empty() || visible.current == page {
            return Task::none();
        }
        self.held = None;
        let geometry = self.geometry();
        let line = geometry.reading_line(visible.pane_height);
        if line.end == 0.0 {
            // All pages are already visible, so paging only changes which
            // page is selected. The next layout keeps that selection.
            self.visible = Some(Visible {
                current: page,
                within: 0.0,
                ..visible
            });
            return self.schedule();
        }
        self.scroll_to_offset(geometry.offset_for_page(page, &line))
    }

    fn scroll_to_offset(&self, y: f32) -> Task<PdfAction> {
        iced::widget::operation::scroll_to(
            self.scroll.clone(),
            iced::widget::operation::AbsoluteOffset {
                x: None,
                y: Some(y.max(0.0)),
            },
        )
    }

    fn geometry(&self) -> Geometry {
        let pane = self
            .visible
            .map_or(FIRST_PANE_WIDTH, |visible| visible.pane_width);
        Geometry::new(&self.sizes, self.zoom, pane)
    }

    fn wanted_pixels_per_point(&self, pane_width: f32) -> f32 {
        let fraction = self.zoom.fraction(fitted_fraction(&self.sizes, pane_width));
        quantize(fraction * PDF_LOGICAL_SCALE * self.scale_factor)
    }

    /// Starts the renders the viewport needs, nearest first, and drops the
    /// rasters it no longer does.
    fn schedule(&mut self) -> Task<PdfAction> {
        if self.sizes.is_empty() {
            // Still waiting for the first page, which brings the layout.
            return Task::none();
        }
        let visible = self.visible.unwrap_or(Visible {
            first: 0,
            last: 0,
            current: 0,
            within: 0.0,
            pane_width: FIRST_PANE_WIDTH,
            pane_height: 0.0,
        });
        let last_page = self.sizes.len() - 1;
        let first = visible.first.min(last_page);
        let last = visible.last.clamp(first, last_page);
        let keep = first.saturating_sub(KEEP_AROUND)..=(last + KEEP_AROUND).min(last_page);
        self.rasters.retain(|page, _| keep.contains(page));
        let wanted = self.wanted_pixels_per_point(visible.pane_width);
        // The current page first, then the rest on screen downward, then the
        // ones just past either edge.
        let ahead = first.saturating_sub(RENDER_AHEAD)..=(last + RENDER_AHEAD).min(last_page);
        let current = visible.current.clamp(first, last);
        let mut on_screen =
            std::iter::once(current).chain((first..=last).filter(|page| *page != current));
        let next = if let Some(active) = &self.rendering {
            if (first..=last).contains(&active.page) {
                return Task::none();
            }
            // When scrolling leaves an active render behind, an empty page
            // on screen should not wait for it. Keep work in progress when
            // the pages on screen already have something to draw.
            let Some(required) = on_screen
                .find(|page| !self.failed.contains_key(page) && !self.rasters.contains_key(page))
            else {
                return Task::none();
            };
            active.task.abort();
            Some(required)
        } else {
            on_screen
                .chain(ahead.filter(|page| *page < first || *page > last))
                .find(|page| !self.failed.contains_key(page) && self.needs_render(*page, wanted))
        };
        next.map_or_else(Task::none, |page| self.start_render(page, wanted))
    }

    fn needs_render(&self, page: usize, wanted: f32) -> bool {
        self.rasters
            .get(&page)
            .is_none_or(|raster| !adequate(raster.pixels_per_point, raster.tone, wanted, self.tone))
    }

    fn start_render(&mut self, page: usize, pixels_per_point: f32) -> Task<PdfAction> {
        self.next_request = self.next_request.wrapping_add(1);
        let request = self.next_request;
        let tone = self.tone;
        let render = self.renderer.render(page, tone, pixels_per_point);
        let (task, handle) = cosmic::task::future(async move {
            PdfAction::Rendered {
                page,
                request,
                result: render.await,
            }
        })
        .abortable();
        self.rendering = Some(Render {
            page,
            request,
            pixels_per_point,
            tone,
            task: handle.abort_on_drop(),
        });
        task
    }

    /// The page and zoom controls, for the host to place in its toolbar
    /// beside its own: each element is a group that stays together, so a
    /// narrow toolbar can wrap between groups.
    pub fn controls(&self) -> Vec<Element<'_, PdfAction>> {
        let pages = self.sizes.len();
        let current = self.current_page();
        let fitted = self.fitted();
        let mut paging: Vec<Element<'_, PdfAction>> = Vec::with_capacity(4);
        if pages > 1 {
            paging.push(
                icon_button(Icon::ChevronUp, "Previous page")
                    .on_press_maybe((current > 0).then_some(PdfAction::PreviousPage))
                    .into(),
            );
            paging.push(
                icon_button(Icon::ChevronDown, "Next page")
                    .on_press_maybe((current + 1 < pages).then_some(PdfAction::NextPage))
                    .into(),
            );
        }
        if pages > 0 {
            paging.push(
                design::body(format!("Page {} of {pages}", current + 1))
                    .wrapping(iced::widget::text::Wrapping::None)
                    .into(),
            );
        }
        if self.shows_a_failure() {
            paging.push(
                icon_button(Icon::Refresh, "Try drawing the page again")
                    .on_press(PdfAction::TryAgain)
                    .into(),
            );
        }
        let mut zooming: Vec<Element<'_, PdfAction>> = Vec::with_capacity(5);
        zooming.push(
            icon_button(Icon::ZoomOut, "Zoom out")
                .on_press_maybe(
                    (pages > 0 && self.zoom.smaller(fitted).is_some())
                        .then_some(PdfAction::ZoomOut),
                )
                .into(),
        );
        zooming.push(
            widget::container(
                design::body(format!(
                    "{}%",
                    (self.zoom.fraction(fitted) * 100.0).round() as u32
                ))
                .width(Length::Fill)
                .center(),
            )
            .width(Length::Fixed(ZOOM_LABEL_WIDTH))
            .into(),
        );
        zooming.push(
            icon_button(Icon::ZoomIn, "Zoom in")
                .on_press_maybe(
                    (pages > 0 && self.zoom.larger(fitted).is_some()).then_some(PdfAction::ZoomIn),
                )
                .into(),
        );
        zooming.push(
            icon_button(Icon::ZoomFit, "Fit to width")
                .selected(self.zoom == Zoom::FitWidth)
                .on_press(PdfAction::FitWidth)
                .into(),
        );
        let inverted = matches!(self.tone, PdfTone::Inverted { .. });
        zooming.push(
            icon_button(
                if inverted {
                    Icon::Brightness
                } else {
                    Icon::Night
                },
                if inverted {
                    "Show original colors"
                } else {
                    "Use dark colors"
                },
            )
            .selected(inverted)
            .on_press(PdfAction::ToggleTone)
            .into(),
        );
        [paging, zooming]
            .into_iter()
            .filter(|group| !group.is_empty())
            .map(|group| {
                widget::row::with_children(group)
                    .spacing(space::XS)
                    .align_y(iced::Alignment::Center)
                    .into()
            })
            .collect()
    }

    /// The scrolling column of pages, which the keyboard scrolls too.
    pub fn view(&self) -> Element<'_, PdfAction> {
        let paper = match self.tone {
            PdfTone::Original => Color::WHITE,
            PdfTone::Inverted { paper: [r, g, b] } => Color::from_rgb8(r, g, b),
        };
        let column = PageColumn {
            sizes: &self.sizes,
            zoom: self.zoom,
            rasters: &self.rasters,
            failed: &self.failed,
            paper,
            current: self.current_page(),
            on_visible: Box::new(PdfAction::Visible),
        };
        let pages = widget::scrollable(column)
            .id(self.scroll.clone())
            .direction(iced::widget::scrollable::Direction::Both {
                vertical: design::scrollbar(),
                horizontal: design::scrollbar(),
            })
            .width(Length::Fill)
            .height(Length::Fill);
        crate::ui_controls::keyboard_scroll::keyboard_scroll(pages, self.focus.clone())
    }
}

/// The tone a page is read in on `theme`: the document's own colors on a
/// light theme, and adapted for a dark one.
pub fn theme_tone(theme: &Theme) -> PdfTone {
    crate::repository_widget::pdf_tone(theme)
}

/// The zoom label's width, fixed because "75%" and "100%" differ and the
/// label sits between the two controls a reader presses repeatedly.
const ZOOM_LABEL_WIDTH: f32 = 48.0;

fn sanitize_scale(scale_factor: f32) -> f32 {
    if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor.clamp(0.25, 8.0)
    } else {
        1.0
    }
}

/// Rounds a raster resolution up to a quarter pixel per point, so the
/// resolutions asked for while a pane is being resized fall on a few values
/// rather than a new one every frame.
fn quantize(pixels_per_point: f32) -> f32 {
    ((pixels_per_point * 4.0).ceil() / 4.0).max(0.25)
}

fn adequate(have: f32, have_tone: PdfTone, wanted: f32, tone: PdfTone) -> bool {
    have_tone == tone
        && have >= wanted * SHARPNESS_TOLERANCE.0
        && have <= wanted * SHARPNESS_TOLERANCE.1
}

/// The fraction of the printed size at which the widest page fills a pane
/// `pane_width` wide, inside the gaps either side.
fn fitted_fraction(sizes: &[PageSize], pane_width: f32) -> f32 {
    let widest = sizes.iter().map(|size| size.width).fold(0.0_f32, f32::max);
    if widest <= 0.0 {
        return 1.0;
    }
    let usable = (pane_width - 2.0 * PAGE_GAP - design::SCROLLBAR_GUTTER).max(1.0);
    (usable / (widest * PDF_LOGICAL_SCALE)).clamp(FIT_BOUNDS.0, FIT_BOUNDS.1)
}

/// Where every page sits in the column, in logical pixels.
#[derive(Debug, Clone)]
struct Geometry {
    gap: f32,
    /// Each page's top, plus the column's full height last.
    tops: Vec<f32>,
    width: f32,
    pane_width: f32,
    heights: Vec<f32>,
    widths: Vec<f32>,
}

impl Geometry {
    fn new(sizes: &[PageSize], zoom: Zoom, pane_width: f32) -> Self {
        let scale = zoom.fraction(fitted_fraction(sizes, pane_width)) * PDF_LOGICAL_SCALE;
        let gap = PAGE_GAP;
        let widths: Vec<f32> = sizes.iter().map(|size| size.width * scale).collect();
        let heights: Vec<f32> = sizes.iter().map(|size| size.height * scale).collect();
        let mut tops = Vec::with_capacity(sizes.len() + 1);
        let mut y = gap;
        for height in &heights {
            tops.push(y);
            y += height + gap;
        }
        tops.push(y);
        let widest = widths.iter().copied().fold(0.0_f32, f32::max);
        let width = (widest + 2.0 * gap + design::SCROLLBAR_GUTTER).max(pane_width);
        Self {
            gap,
            tops,
            width,
            pane_width,
            heights,
            widths,
        }
    }

    fn height(&self) -> f32 {
        self.tops.last().copied().unwrap_or(0.0) + design::SCROLLBAR_GUTTER
    }

    fn page_top(&self, page: usize) -> f32 {
        self.tops
            .get(page.min(self.heights.len().saturating_sub(1)))
            .copied()
            .unwrap_or(0.0)
    }

    fn page_height(&self, page: usize) -> f32 {
        self.heights.get(page).copied().unwrap_or(0.0)
    }

    /// The page's rectangle, relative to the column's origin, centred in the
    /// column's width.
    fn page_rect(&self, page: usize) -> Rectangle {
        let width = self.widths[page];
        let usable = self.width - design::SCROLLBAR_GUTTER;
        Rectangle {
            x: ((usable - width) / 2.0).max(self.gap),
            y: self.tops[page],
            width,
            height: self.heights[page],
        }
    }

    /// The pages a band of the column from `top` to `bottom` touches.
    fn pages_between(&self, top: f32, bottom: f32) -> Option<(usize, usize)> {
        if self.heights.is_empty() {
            return None;
        }
        let first = self.page_at(top);
        let last = self.page_at(bottom).max(first);
        Some((first, last))
    }

    /// The page at height `y`, counting a gap as the page above it.
    fn page_at(&self, y: f32) -> usize {
        let pages = self.heights.len();
        match self.tops[..pages]
            .binary_search_by(|top| top.partial_cmp(&y).unwrap_or(std::cmp::Ordering::Less))
        {
            Ok(page) => page,
            Err(0) => 0,
            Err(next) => (next - 1).min(pages - 1),
        }
    }

    fn reading_line(&self, viewport: f32) -> ReadingLine {
        let end = (self.height() - viewport).max(0.0);
        let tail_span = viewport.min(end);
        // Start on page one, even if it is shorter than the usual eye line.
        let lead = (viewport / 3.0).min(self.page_top(0) + self.page_height(0) / 2.0);
        ReadingLine {
            end,
            lead,
            tail_start: end - tail_span,
            tail_slope: if tail_span > 0.0 {
                (viewport - lead) / tail_span
            } else {
                0.0
            },
        }
    }

    fn offset_for_page(&self, page: usize, line: &ReadingLine) -> f32 {
        if page == 0 {
            return 0.0;
        }
        let within = (self.page_height(page) / 2.0).min(line.lead);
        self.offset_for_anchor(page, within, line)
    }

    fn offset_for_anchor(&self, page: usize, within: f32, line: &ReadingLine) -> f32 {
        // Aim inside the page's band so rounding at its top cannot leave
        // the reading line on the previous page. The band includes its gap.
        let y = self.page_top(page) + within.max(self.gap / 2.0);
        line.offset_for(y)
    }

    /// The offset that shows the line `within` of the way down `page`, as
    /// [`Self::visible`] reports it.
    fn offset_for_place(&self, page: usize, within: f32, pane_height: f32) -> f32 {
        let line = self.reading_line(pane_height);
        self.offset_for_anchor(page, within * self.page_height(page), &line)
    }

    fn visible(&self, top: f32, pane_height: f32, selected: usize) -> Option<Visible> {
        let (first, last) = self.pages_between(top, top + pane_height)?;
        let line = self.reading_line(pane_height);
        let (current, within) = if line.end == 0.0 {
            (selected.min(last), 0.0)
        } else {
            let reading = line.position_at(top);
            let current = self.page_at(reading);
            let height = self.page_height(current).max(1.0);
            let within = ((reading - self.page_top(current)) / height).clamp(0.0, 1.0);
            (current, within)
        };
        Some(Visible {
            first,
            last,
            current,
            // Coarse on purpose: this is only where a zoom re-anchors, and a
            // finer value would send a message on every scrolled pixel.
            within: (within * 50.0).round() / 50.0,
            pane_width: self.pane_width,
            pane_height,
        })
    }
}

/// Maps the scroll offset to a position in the page column. Over the last
/// screenful the line moves down, reaching the bottom of the column when
/// scrolling ends so even the shortest last page becomes current.
struct ReadingLine {
    end: f32,
    lead: f32,
    tail_start: f32,
    tail_slope: f32,
}

impl ReadingLine {
    fn position_at(&self, offset: f32) -> f32 {
        offset + self.lead + (offset - self.tail_start).max(0.0) * self.tail_slope
    }

    /// Inverts the same line for Previous, Next and zoom anchoring.
    fn offset_for(&self, y: f32) -> f32 {
        let distance = y - self.lead;
        let before_tail = distance.min(self.tail_start);
        let in_tail = (distance - self.tail_start).max(0.0) / (1.0 + self.tail_slope);
        (before_tail + in_tail).clamp(0.0, self.end)
    }
}

/// The column of pages: laid out from their sizes, drawn only where seen.
struct PageColumn<'a> {
    sizes: &'a [PageSize],
    zoom: Zoom,
    rasters: &'a HashMap<usize, Raster>,
    failed: &'a HashMap<usize, String>,
    paper: Color,
    current: usize,
    on_visible: Box<dyn Fn(Visible) -> PdfAction + 'a>,
}

struct ColumnState {
    a11y: iced_accessibility::Id,
    /// The width of the pane the column is scrolled in, learned from the
    /// viewport, which a scrollable on both axes does not pass to layout.
    pane_width: Option<f32>,
    published: Option<Visible>,
    geometry: Option<Geometry>,
}

impl Default for ColumnState {
    fn default() -> Self {
        Self {
            a11y: iced_accessibility::Id::unique(),
            pane_width: None,
            published: None,
            geometry: None,
        }
    }
}

impl PageColumn<'_> {
    fn geometry(&self, state: &ColumnState, limits_width: f32) -> Geometry {
        let pane = state.pane_width.unwrap_or(if limits_width.is_finite() {
            limits_width
        } else {
            FIRST_PANE_WIDTH
        });
        Geometry::new(self.sizes, self.zoom, pane)
    }
}

impl Widget<PdfAction, Theme, Renderer> for PageColumn<'_> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<ColumnState>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(ColumnState::default())
    }

    fn size(&self) -> Size<Length> {
        Size::new(Length::Shrink, Length::Shrink)
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        _renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let state = tree.state.downcast_mut::<ColumnState>();
        let geometry = self.geometry(state, limits.max().width);
        let size = Size::new(geometry.width, geometry.height());
        state.geometry = Some(geometry);
        layout::Node::new(size)
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        _event: &Event,
        layout: Layout<'_>,
        _cursor: mouse::Cursor,
        _renderer: &Renderer,
        _clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, PdfAction>,
        viewport: &Rectangle,
    ) {
        let state = tree.state.downcast_mut::<ColumnState>();
        if state.pane_width != Some(viewport.width) && viewport.width > 0.0 {
            state.pane_width = Some(viewport.width);
            shell.invalidate_layout();
            shell.request_redraw();
            return;
        }
        let Some(geometry) = &state.geometry else {
            return;
        };
        // The viewer's scrollable passes the offset directly to its child.
        // Subtracting window coordinates would lose subpixel scroll offsets.
        let top = layout.virtual_offset().y;
        let Some(visible) = geometry.visible(top, viewport.height, self.current) else {
            return;
        };
        if state.published != Some(visible) {
            state.published = Some(visible);
            shell.publish((self.on_visible)(visible));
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
        use iced::advanced::{
            Renderer as _,
            image::Renderer as _,
            text::{self, Renderer as _},
        };
        let state = tree.state.downcast_ref::<ColumnState>();
        let Some(geometry) = &state.geometry else {
            return;
        };
        let bounds = layout.bounds();
        let top = viewport.y - bounds.y;
        let Some((first, last)) = geometry.pages_between(top, top + viewport.height) else {
            return;
        };
        let edge = design::rule(theme);
        for page in first..=last {
            let rect = geometry.page_rect(page);
            let rect = Rectangle {
                x: bounds.x + rect.x,
                y: bounds.y + rect.y,
                ..rect
            };
            if !rect.intersects(viewport) {
                continue;
            }
            // The sheet first, so a page still rendering is paper with an
            // edge rather than a hole in the column.
            renderer.fill_quad(
                renderer::Quad {
                    bounds: rect,
                    border: iced::Border {
                        color: edge,
                        width: design::BORDER_WIDTH,
                        radius: 0.0.into(),
                    },
                    ..renderer::Quad::default()
                },
                self.paper,
            );
            if let Some(raster) = self.rasters.get(&page) {
                renderer.draw_image(
                    iced::advanced::image::Image {
                        handle: raster.handle.clone(),
                        filter_method: iced::advanced::image::FilterMethod::Linear,
                        rotation: iced::Radians(0.0),
                        border_radius: 0.0.into(),
                        opacity: 1.0,
                        snap: true,
                    },
                    rect,
                    *viewport,
                );
            } else if self.failed.contains_key(&page)
                && let Some(seen) = rect.intersection(viewport)
            {
                let ink = if self.paper.relative_luminance() > 0.5 {
                    Color::BLACK
                } else {
                    Color::WHITE
                };
                renderer.fill_text(
                    text::Text {
                        content: "This page couldn't be drawn".to_owned(),
                        bounds: seen.size(),
                        size: renderer.default_size(),
                        line_height: text::LineHeight::default(),
                        font: renderer.default_font(),
                        align_x: text::Alignment::Center,
                        align_y: iced::alignment::Vertical::Center,
                        shaping: text::Shaping::Advanced,
                        wrapping: text::Wrapping::Word,
                        ellipsize: text::Ellipsize::None,
                    },
                    seen.center(),
                    ink,
                    seen,
                );
            }
        }
    }

    fn a11y_nodes(
        &self,
        layout: Layout<'_>,
        tree: &Tree,
        _cursor: mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        use iced_accessibility::accesskit::{Node, Rect, Role};
        let bounds = layout.bounds() - layout.virtual_offset();
        let mut node = Node::new(Role::Document);
        node.set_bounds(Rect::new(
            f64::from(bounds.x),
            f64::from(bounds.y),
            f64::from(bounds.x + bounds.width),
            f64::from(bounds.y + bounds.height),
        ));
        node.set_label(match self.sizes.len() {
            1 => "PDF document, 1 page".to_owned(),
            pages => format!("PDF document, {pages} pages"),
        });
        let mut blank: Vec<usize> = self
            .failed
            .keys()
            .filter(|page| !self.rasters.contains_key(*page))
            .map(|page| page + 1)
            .collect();
        if !blank.is_empty() {
            blank.sort_unstable();
            node.set_description(
                blank
                    .iter()
                    .map(|page| format!("Page {page} couldn't be drawn."))
                    .collect::<Vec<_>>()
                    .join(" "),
            );
        }
        iced_accessibility::A11yTree::leaf(
            node,
            tree.state.downcast_ref::<ColumnState>().a11y.clone(),
        )
    }
}

impl<'a> From<PageColumn<'a>> for Element<'a, PdfAction> {
    fn from(column: PageColumn<'a>) -> Self {
        Element::new(column)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The printed size's place in [`STEPS`].
    const PRINTED_STEP: usize = 4;

    fn letter(pages: usize) -> Vec<PageSize> {
        vec![
            PageSize {
                width: 612.0,
                height: 792.0,
            };
            pages
        ]
    }

    #[test]
    fn a_received_raster_is_handed_to_iced_without_copying_its_pixels() {
        let (mut document, _task) =
            PdfDocument::open(PathBuf::from("report.pdf"), PdfTone::Original, 1.0);
        let request = document.rendering.as_ref().unwrap().request;
        let rgba = vec![255; 16].into();
        let rendered = crate::editor::DocumentPage {
            pages: 1,
            sizes: letter(1).into(),
            page: crate::editor::PdfPage {
                index: 0,
                width: 2,
                height: 2,
                points_wide: 612.0,
                rgba,
            },
        };
        let allocation = rendered.page.rgba.clone();
        drop(document.update(PdfAction::Rendered {
            page: 0,
            request,
            result: Ok(rendered),
        }));
        let iced::widget::image::Handle::Rgba { pixels, .. } = &document.rasters[&0].handle else {
            panic!("expected a decoded image");
        };
        assert_eq!(pixels.as_ptr(), allocation.as_ptr());
    }

    #[test]
    fn jumping_to_an_uncached_page_cancels_the_offscreen_render() {
        let (mut document, _task) =
            PdfDocument::open(PathBuf::from("report.pdf"), PdfTone::Original, 1.0);
        document.sizes = letter(10).into();
        let active = document.rendering.as_ref().unwrap();
        let old_task = active.task.clone();
        let request = active.request;
        drop(document.update(PdfAction::Visible(Visible {
            first: 7,
            last: 7,
            current: 7,
            within: 0.0,
            pane_width: FIRST_PANE_WIDTH,
            pane_height: 900.0,
        })));
        assert!(old_task.is_aborted());
        assert_eq!(document.rendering.as_ref().unwrap().page, 7);

        // A result already queued at cancellation cannot replace the new render.
        drop(document.update(PdfAction::Rendered {
            page: 0,
            request,
            result: Err("stale request".into()),
        }));
        assert_eq!(document.rendering.as_ref().unwrap().page, 7);
        assert!(document.failed.is_empty());
    }

    #[test]
    fn the_last_page_is_current_once_scrolled_to_the_end() {
        // Wide pages in a tall pane: the last page's top never reaches the
        // upper third of the viewport.
        let sizes = vec![
            PageSize {
                width: 612.0,
                height: 300.0,
            };
            5
        ];
        let geometry = Geometry::new(&sizes, Zoom::FitWidth, 600.0);
        let viewport = 900.0;
        let end = geometry.height() - viewport;
        let at = |top: f32| geometry.visible(top, viewport, 0).unwrap().current;
        assert_eq!(at(0.0), 0);
        assert_eq!(
            at(end),
            sizes.len() - 1,
            "the end of the scroll reads the last page"
        );
        // Scrolling on never moves the indicator back.
        let mut previous = 0;
        for step in 0..=100 {
            let page = at(end * step as f32 / 100.0);
            assert!(page >= previous, "page {page} after {previous}");
            previous = page;
        }
    }

    #[test]
    fn page_targets_advance_through_short_and_mixed_pages() {
        for heights in [[40.0; 5], [40.0, 900.0, 35.0, 60.0, 1.0]] {
            let sizes = heights.map(|height| PageSize {
                width: 612.0,
                height,
            });
            let geometry = Geometry::new(&sizes, Zoom::FitWidth, 600.0);
            for viewport in [
                100.0,
                geometry.height() - 1.0,
                geometry.height().next_down(),
            ] {
                let line = geometry.reading_line(viewport);
                let at = |top| geometry.visible(top, viewport, 0).unwrap().current;
                assert_eq!(at(0.0), 0);
                assert_eq!(at(line.end), 4);
                let mut previous_offset = -1.0;
                for page in 0..sizes.len() {
                    let offset = geometry.offset_for_page(page, &line);
                    assert!(offset > previous_offset);
                    assert_eq!(at(offset), page);
                    previous_offset = offset;
                }
            }
        }
    }

    #[test]
    fn a_zoom_from_a_fitted_column_preserves_the_selected_page() {
        let sizes = [PageSize {
            width: 612.0,
            height: 100.0,
        }; 6];
        let viewport = 650.0;
        let fitted = Geometry::new(&sizes, Zoom::Step(1), 900.0);
        let selected = fitted.visible(0.0, viewport, 1).unwrap();
        assert_eq!(selected.current, 1);
        assert_eq!(selected.within, 0.0);

        let zoomed = Geometry::new(&sizes, Zoom::Step(2), 900.0);
        let line = zoomed.reading_line(viewport);
        assert!(line.end > 0.0);
        let within = selected.within * zoomed.page_height(selected.current);
        let offset = zoomed.offset_for_anchor(selected.current, within, &line);
        assert_eq!(zoomed.visible(offset, viewport, 0).unwrap().current, 1);
    }

    /// Lays the viewer out at `size` until it has nothing more to say,
    /// scrolling it as its own tasks ask.
    fn settle(
        document: &mut PdfDocument,
        cache: &mut iced::runtime::user_interface::Cache,
        size: Size,
        mut task: Task<PdfAction>,
    ) {
        use iced::{advanced::clipboard, futures::Stream as _, runtime::UserInterface};
        use std::{pin::Pin, task::Poll};
        let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        // A page's render waits on this runtime, and none of them is run.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _entered = runtime.enter();
        for _ in 0..6 {
            let mut messages = Vec::new();
            let mut ui =
                UserInterface::build(document.view(), size, std::mem::take(cache), &mut renderer);
            if let Some(mut stream) = iced::runtime::task::into_stream(task) {
                let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
                while let Poll::Ready(Some(action)) = Pin::new(&mut stream).poll_next(&mut cx) {
                    if let iced::runtime::Action::Widget(mut operation) = action {
                        ui.operate(&renderer, operation.as_mut());
                    }
                }
            }
            let _ = ui.update(
                &[Event::Window(iced::window::Event::RedrawRequested(
                    iced::time::Instant::now(),
                ))],
                mouse::Cursor::Unavailable,
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            *cache = ui.into_cache();
            task = Task::batch(
                messages
                    .into_iter()
                    .map(|message| document.update(message))
                    .collect::<Vec<_>>(),
            );
        }
    }

    #[test]
    fn a_pane_of_another_width_shows_the_same_place() {
        let (mut document, _task) =
            PdfDocument::open(PathBuf::from("book.pdf"), PdfTone::Original, 1.0);
        document.sizes = letter(40).into();
        let mut cache = iced::runtime::user_interface::Cache::new();
        let at = |width| Size::new(width, 700.0);
        settle(&mut document, &mut cache, at(800.0), Task::none());
        let mut pane_width = document.visible.unwrap().pane_width;

        for width in [1200.0, 800.0] {
            settle(&mut document, &mut cache, at(width), Task::none());
            let now = document.visible.unwrap();
            assert_ne!(now.pane_width, pane_width, "the pane was resized");
            pane_width = now.pane_width;
            let top = document.geometry().visible(0.0, now.pane_height, 0);
            assert_eq!(Some(now), top, "the top stays the top");
        }

        let turn = document.go_to(29);
        settle(&mut document, &mut cache, at(800.0), turn);
        let read = document.visible.unwrap();
        assert_eq!(read.current, 29);
        for width in [1200.0, 1190.0, 1180.0, 500.0, 510.0, 520.0, 800.0] {
            settle(&mut document, &mut cache, at(width), Task::none());
            let now = document.visible.unwrap();
            assert_ne!(now.pane_width, pane_width, "the pane was resized");
            pane_width = now.pane_width;
            assert!(now.is_near(&read), "at {width}: {now:?}, was {read:?}");
        }

        // Turning the page lets go of the place kept.
        let turn = document.go_to(4);
        settle(&mut document, &mut cache, at(800.0), turn);
        settle(&mut document, &mut cache, at(1000.0), Task::none());
        assert_eq!(document.current_page(), 4);
    }

    /// The pages as the reader sees them.
    fn drawn(
        document: &PdfDocument,
        cache: &mut iced::runtime::user_interface::Cache,
        size: Size,
    ) -> Vec<u8> {
        use iced::advanced::renderer::Headless as _;
        let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut ui = iced::runtime::UserInterface::build(
            document.view(),
            size,
            std::mem::take(cache),
            &mut renderer,
        );
        ui.draw(
            &mut renderer,
            &Theme::dark(),
            &renderer::Style::default(),
            mouse::Cursor::Unavailable,
        );
        *cache = ui.into_cache();
        renderer.screenshot(
            Size::new(size.width as u32, size.height as u32),
            1.0,
            Color::BLACK,
        )
    }

    #[test]
    fn a_page_that_could_not_be_drawn_says_so_and_can_be_tried_again() {
        let (mut document, _task) =
            PdfDocument::open(PathBuf::from("report.pdf"), PdfTone::Original, 1.0);
        document.sizes = letter(3).into();
        let mut cache = iced::runtime::user_interface::Cache::new();
        let size = Size::new(800.0, 700.0);
        settle(&mut document, &mut cache, size, Task::none());
        let blank = drawn(&document, &mut cache, size);

        let active = document.rendering.as_ref().unwrap();
        assert_eq!(active.page, 0);
        let request = active.request;
        drop(document.update(PdfAction::Rendered {
            page: 0,
            request,
            result: Err("This document could not be rendered in time.".into()),
        }));
        assert!(
            document.shows_a_failure(),
            "the toolbar offers to try again"
        );
        assert_ne!(
            drawn(&document, &mut cache, size),
            blank,
            "the sheet says why it is empty"
        );

        drop(document.update(PdfAction::TryAgain));
        assert_eq!(document.rendering.as_ref().unwrap().page, 0);
        assert!(!document.shows_a_failure());
        assert_eq!(drawn(&document, &mut cache, size), blank);
    }

    #[test]
    fn page_buttons_select_each_page_when_the_document_fits() {
        let (mut document, _task) =
            PdfDocument::open(PathBuf::from("short.pdf"), PdfTone::Original, 1.0);
        document.sizes = vec![
            PageSize {
                width: 600.0,
                height: 40.0,
            };
            3
        ]
        .into();
        let geometry = document.geometry();
        let viewport = geometry.height() + 10.0;
        document.visible = geometry.visible(0.0, viewport, 0);
        for (action, page) in [
            (PdfAction::NextPage, 1),
            (PdfAction::NextPage, 2),
            (PdfAction::PreviousPage, 1),
            (PdfAction::PreviousPage, 0),
        ] {
            drop(document.update(action));
            assert_eq!(document.current_page(), page);
            let visible = geometry.visible(0.0, viewport, document.current_page());
            drop(document.update(PdfAction::Visible(visible.unwrap())));
            assert_eq!(document.current_page(), page);
        }
    }

    #[test]
    fn a_fitted_page_fills_the_pane_inside_its_gaps() {
        let sizes = letter(3);
        let geometry = Geometry::new(&sizes, Zoom::FitWidth, 900.0);
        let rect = geometry.page_rect(0);
        let usable = 900.0 - 2.0 * PAGE_GAP - design::SCROLLBAR_GUTTER;
        assert!(
            (rect.width - usable).abs() < 0.5,
            "{} against {usable}",
            rect.width
        );
        assert!((rect.x - PAGE_GAP).abs() < 0.5);
        assert_eq!(
            geometry.width, 900.0,
            "a fitted column never scrolls sideways"
        );
    }

    #[test]
    fn pages_stack_with_a_gap_and_are_found_by_height() {
        let sizes = letter(4);
        let geometry = Geometry::new(&sizes, Zoom::Step(PRINTED_STEP), 2000.0);
        let page_height = 792.0 * PDF_LOGICAL_SCALE;
        assert!((geometry.page_height(1) - page_height).abs() < 0.01);
        assert!(
            (geometry.page_top(1) - (PAGE_GAP * 2.0 + page_height)).abs() < 0.01,
            "the second page starts one page and two gaps down"
        );
        assert_eq!(geometry.page_at(0.0), 0);
        assert_eq!(geometry.page_at(geometry.page_top(2) + 1.0), 2);
        // A gap belongs to the page above it.
        assert_eq!(geometry.page_at(geometry.page_top(2) - 1.0), 1);
        assert_eq!(geometry.page_at(f32::MAX), 3);
        assert_eq!(
            geometry.pages_between(geometry.page_top(1) + 5.0, geometry.page_top(3) - 5.0),
            Some((1, 2))
        );
        // A narrow page is centred in a column sized for the widest.
        let mut mixed = letter(2);
        mixed[1].width = 306.0;
        let geometry = Geometry::new(&mixed, Zoom::Step(PRINTED_STEP), 600.0);
        let wide = geometry.page_rect(0);
        let narrow = geometry.page_rect(1);
        assert!(
            geometry.width > 600.0,
            "a page wider than the pane scrolls sideways"
        );
        assert!(
            (narrow.center_x() - wide.center_x()).abs() < 0.5,
            "pages share one centre line"
        );
    }

    #[test]
    fn zoom_steps_move_away_from_the_fitted_size_in_the_direction_asked() {
        // A pane where the page fits at 1.18 of its printed size.
        let fitted = 1.18;
        assert_eq!(Zoom::FitWidth.larger(fitted), Some(Zoom::Step(6)));
        assert_eq!(Zoom::FitWidth.smaller(fitted), Some(Zoom::Step(5)));
        assert_eq!(Zoom::Step(STEPS.len() - 1).larger(fitted), None);
        assert_eq!(Zoom::Step(0).smaller(fitted), None);
        assert_eq!(Zoom::Step(PRINTED_STEP).larger(fitted), Some(Zoom::Step(5)));
    }

    #[test]
    fn a_raster_is_kept_until_it_is_noticeably_too_soft_or_too_large() {
        let tone = PdfTone::Original;
        assert!(adequate(2.0, tone, 2.0, tone));
        assert!(
            adequate(1.8, tone, 2.0, tone),
            "a slightly soft page is drawn scaled"
        );
        assert!(!adequate(1.5, tone, 2.0, tone));
        assert!(
            !adequate(4.0, tone, 2.0, tone),
            "an oversized raster wastes memory"
        );
        assert!(
            !adequate(2.0, tone, 2.0, PdfTone::Inverted { paper: [0, 0, 0] }),
            "a page in the other tone is rendered again"
        );
        assert_eq!(quantize(1.01), 1.25);
        assert_eq!(quantize(1.25), 1.25);
    }
}
