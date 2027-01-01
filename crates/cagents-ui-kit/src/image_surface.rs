//! GPU-safe tiled image surface and viewport-culled renderer.
//!
//! Large images (such as full-page screenshots, panoramas, or high-resolution
//! photographs) are sliced into RGBA tiles no larger than [`IMAGE_TILE_SIZE`]
//! on either axis so every tile fits into a single GPU atlas allocation and
//! offscreen tiles are skipped during draw.

use std::sync::Arc;

use cosmic::Element;
use cosmic::iced::{
    self, Border, Color, Length, Radians, Rectangle, Size,
    advanced::{
        Clipboard, Layout, Shell, Widget,
        graphics::core::Bytes,
        layout, mouse,
        renderer::{self, Quad, Renderer as _},
        widget::{Tree, tree},
    },
    border,
    widget::image::{FilterMethod, Handle},
};

use crate::editor::{IMAGE_TILE_SIZE, ImageTile, ImageZoom};

/// One GPU-safe RGBA tile backed by an iced image [`Handle`].
#[derive(Debug, Clone)]
pub struct TileHandle {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub handle: Handle,
}

/// A decoded image ready for GPU-safe tiled rendering.
///
/// Images that fit within [`IMAGE_TILE_SIZE`] on both axes stay a single tile
/// with zero extra copying. Taller or wider images are partitioned into
/// contiguous `<= IMAGE_TILE_SIZE` tiles.
#[derive(Debug, Clone)]
pub struct TiledImage {
    pub width: u32,
    pub height: u32,
    pub has_transparency: bool,
    pub tiles: Arc<[TileHandle]>,
}

impl TiledImage {
    /// Builds GPU-safe tile handles from decoded [`ImageTile`] buffers.
    pub fn from_tiles(
        width: u32,
        height: u32,
        has_transparency: bool,
        tiles: Vec<ImageTile>,
    ) -> Self {
        let handles: Vec<TileHandle> = tiles
            .into_iter()
            .map(|tile| TileHandle {
                x: tile.x,
                y: tile.y,
                width: tile.width,
                height: tile.height,
                handle: Handle::from_rgba(tile.width, tile.height, Bytes::from_owner(tile.rgba)),
            })
            .collect();
        Self {
            width,
            height,
            has_transparency,
            tiles: handles.into(),
        }
    }

    /// Slices an existing RGBA [`Handle`] into GPU-safe `<= IMAGE_TILE_SIZE`
    /// tiles.
    ///
    /// - Single-tile images (`width <= IMAGE_TILE_SIZE && height <= IMAGE_TILE_SIZE`)
    ///   reuse `handle` directly with zero allocation.
    /// - Tall single-column images (`width <= IMAGE_TILE_SIZE`, such as full-page
    ///   screenshots) slice `pixels` zero-copy via [`Bytes::slice`], sharing the
    ///   original buffer and any attached budget lease.
    /// - Multi-column images copy each tile's scanlines into a bounded buffer.
    pub fn from_handle(handle: &Handle) -> Option<Self> {
        let Handle::Rgba {
            width,
            height,
            pixels,
            ..
        } = handle
        else {
            return None;
        };
        let (width, height) = (*width, *height);
        if width == 0 || height == 0 {
            return None;
        }
        let expected_len = usize::try_from(u64::from(width) * u64::from(height) * 4).ok()?;
        if pixels.len() != expected_len {
            return None;
        }
        if width <= IMAGE_TILE_SIZE && height <= IMAGE_TILE_SIZE {
            return Some(Self {
                width,
                height,
                has_transparency: false,
                tiles: Arc::from([TileHandle {
                    x: 0,
                    y: 0,
                    width,
                    height,
                    handle: handle.clone(),
                }]),
            });
        }
        let row_stride = width as usize * 4;
        let rows = height.div_ceil(IMAGE_TILE_SIZE);
        let cols = width.div_ceil(IMAGE_TILE_SIZE);
        let mut tiles = Vec::with_capacity((rows as usize).saturating_mul(cols as usize));
        if cols == 1 {
            // Vertical strips are contiguous in RGBA memory: slice zero-copy.
            for row in 0..rows {
                let y = row * IMAGE_TILE_SIZE;
                let tile_h = IMAGE_TILE_SIZE.min(height - y);
                let start = y as usize * row_stride;
                let end = start + tile_h as usize * row_stride;
                let slice = pixels.slice(start..end);
                tiles.push(TileHandle {
                    x: 0,
                    y,
                    width,
                    height: tile_h,
                    handle: Handle::from_rgba(width, tile_h, slice),
                });
            }
        } else {
            let raw = pixels.as_ref();
            for row in 0..rows {
                let y = row * IMAGE_TILE_SIZE;
                let tile_h = IMAGE_TILE_SIZE.min(height - y);
                for col in 0..cols {
                    let x = col * IMAGE_TILE_SIZE;
                    let tile_w = IMAGE_TILE_SIZE.min(width - x);
                    let tile_stride = tile_w as usize * 4;
                    let mut buf = Vec::with_capacity(tile_stride * tile_h as usize);
                    for dy in 0..tile_h {
                        let src_offset = (y + dy) as usize * row_stride + x as usize * 4;
                        buf.extend_from_slice(&raw[src_offset..src_offset + tile_stride]);
                    }
                    tiles.push(TileHandle {
                        x,
                        y,
                        width: tile_w,
                        height: tile_h,
                        handle: Handle::from_rgba(tile_w, tile_h, buf),
                    });
                }
            }
        }
        Some(Self {
            width,
            height,
            has_transparency: false,
            tiles: tiles.into(),
        })
    }

    /// Whether this image spans multiple GPU tiles.
    pub fn is_tiled(&self) -> bool {
        self.tiles.len() > 1
    }

    /// Draws all tiles that intersect `clip_bounds` into `drawing_bounds`.
    ///
    /// Adjacent tiles share the exact same boundary formula so `snap: true`
    /// snaps shared edges to identical physical pixels without seams or gaps.
    pub fn draw_into<Renderer>(
        &self,
        renderer: &mut Renderer,
        drawing_bounds: Rectangle,
        clip_bounds: Rectangle,
        filter_method: FilterMethod,
    ) where
        Renderer: iced::advanced::image::Renderer<Handle = Handle>,
    {
        if self.width == 0
            || self.height == 0
            || drawing_bounds.width <= 0.0
            || drawing_bounds.height <= 0.0
        {
            return;
        }
        let total_w = self.width as f32;
        let total_h = self.height as f32;
        let edge_x = |px: u32| drawing_bounds.x + (px as f32 / total_w) * drawing_bounds.width;
        let edge_y = |px: u32| drawing_bounds.y + (px as f32 / total_h) * drawing_bounds.height;

        for tile in self.tiles.iter() {
            let x0 = edge_x(tile.x);
            let x1 = edge_x(tile.x + tile.width);
            let y0 = edge_y(tile.y);
            let y1 = edge_y(tile.y + tile.height);
            let tile_bounds = Rectangle {
                x: x0,
                y: y0,
                width: (x1 - x0).max(0.0),
                height: (y1 - y0).max(0.0),
            };
            if tile_bounds.width <= 0.0 || tile_bounds.height <= 0.0 {
                continue;
            }
            if tile_bounds.intersection(&clip_bounds).is_none() {
                continue;
            }
            renderer.draw_image(
                iced::advanced::image::Image {
                    handle: tile.handle.clone(),
                    border_radius: border::Radius::default(),
                    filter_method,
                    rotation: Radians(0.0),
                    opacity: 1.0,
                    snap: true,
                },
                tile_bounds,
                clip_bounds,
            );
        }
    }
}

/// Computes the drawn logical dimensions of an image `(width, height)` for a
/// given [`ImageZoom`] inside `available` bounds.
pub fn layout_size(width: u32, height: u32, zoom: ImageZoom, available: Size) -> Size {
    let w = width.max(1) as f32;
    let h = height.max(1) as f32;
    match zoom {
        ImageZoom::Fit => {
            let max_w = if available.width.is_finite() && available.width > 0.0 {
                available.width
            } else {
                w
            };
            let max_h = if available.height.is_finite() && available.height > 0.0 {
                available.height
            } else {
                h
            };
            // Scale to fit inside the viewport preserving aspect ratio (matching
            // `ContentFit::Contain`); users can click `100%` for actual pixel size.
            let scale = (max_w / w).min(max_h / h);
            Size::new((w * scale).max(1.0), (h * scale).max(1.0))
        }
        ImageZoom::FitWidth => {
            let target_w = if available.width.is_finite() && available.width > 0.0 {
                available.width
            } else {
                w
            };
            let scale = target_w / w;
            Size::new(target_w.max(1.0), (h * scale).max(1.0))
        }
        ImageZoom::Scaled(_) => {
            let factor = zoom.factor();
            Size::new((w * factor).max(1.0), (h * factor).max(1.0))
        }
    }
}

/// A native image viewer surface that draws a [`TiledImage`] seamlessly with
/// viewport culling, a subtle transparency checkerboard (when needed), and a
/// crisp 1 px hairline frame.
pub struct TiledImageSurface {
    image: TiledImage,
    zoom: ImageZoom,
}

impl TiledImageSurface {
    pub fn new(image: TiledImage, zoom: ImageZoom) -> Self {
        Self { image, zoom }
    }
}

impl<Message> Widget<Message, cosmic::Theme, cosmic::Renderer> for TiledImageSurface {
    fn tag(&self) -> tree::Tag {
        tree::Tag::stateless()
    }

    fn state(&self) -> tree::State {
        tree::State::None
    }

    fn size(&self) -> Size<Length> {
        match self.zoom {
            ImageZoom::Fit => Size::new(Length::Fill, Length::Fill),
            ImageZoom::FitWidth => Size::new(Length::Fill, Length::Shrink),
            ImageZoom::Scaled(_) => Size::new(Length::Shrink, Length::Shrink),
        }
    }

    fn layout(
        &mut self,
        _tree: &mut Tree,
        _renderer: &cosmic::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let max = limits.max();
        match self.zoom {
            ImageZoom::Fit => {
                // Occupy the full viewport so we can center the fitted image
                // without an extra layout wrapper.
                let size = limits.resolve(Length::Fill, Length::Fill, Size::ZERO);
                layout::Node::new(size)
            }
            ImageZoom::FitWidth => {
                let drawn = layout_size(self.image.width, self.image.height, self.zoom, max);
                layout::Node::new(drawn)
            }
            ImageZoom::Scaled(_) => {
                let drawn = layout_size(self.image.width, self.image.height, self.zoom, max);
                layout::Node::new(drawn)
            }
        }
    }

    fn mouse_interaction(
        &self,
        _tree: &Tree,
        _layout: Layout<'_>,
        _cursor: mouse::Cursor,
        _viewport: &Rectangle,
        _renderer: &cosmic::Renderer,
    ) -> mouse::Interaction {
        mouse::Interaction::None
    }

    fn update(
        &mut self,
        _tree: &mut Tree,
        _event: &iced::Event,
        _layout: Layout<'_>,
        _cursor: mouse::Cursor,
        _renderer: &cosmic::Renderer,
        _clipboard: &mut dyn Clipboard,
        _shell: &mut Shell<'_, Message>,
        _viewport: &Rectangle,
    ) {
    }

    fn draw(
        &self,
        _tree: &Tree,
        renderer: &mut cosmic::Renderer,
        theme: &cosmic::Theme,
        _style: &renderer::Style,
        layout: Layout<'_>,
        _cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let bounds = layout.bounds();
        let drawing_bounds = match self.zoom {
            ImageZoom::Fit => {
                let drawn = layout_size(
                    self.image.width,
                    self.image.height,
                    ImageZoom::Fit,
                    bounds.size(),
                );
                Rectangle {
                    x: bounds.x + ((bounds.width - drawn.width) * 0.5).max(0.0),
                    y: bounds.y + ((bounds.height - drawn.height) * 0.5).max(0.0),
                    width: drawn.width,
                    height: drawn.height,
                }
            }
            ImageZoom::FitWidth | ImageZoom::Scaled(_) => bounds,
        };

        let Some(visible) = drawing_bounds.intersection(viewport) else {
            return;
        };

        // Transparent images get a subtle neutral checkerboard behind their
        // visible region so edges and alpha channels stay legible on both dark
        // and light themes.
        if self.image.has_transparency {
            draw_checkerboard(renderer, theme, drawing_bounds, visible);
        }

        self.image
            .draw_into(renderer, drawing_bounds, visible, FilterMethod::default());

        // A crisp hairline border outside the image edges so it never covers
        // the outermost pixels of small icons or screenshots.
        let bw = crate::design::BORDER_WIDTH;
        renderer.fill_quad(
            Quad {
                bounds: Rectangle {
                    x: drawing_bounds.x - bw,
                    y: drawing_bounds.y - bw,
                    width: drawing_bounds.width + bw * 2.0,
                    height: drawing_bounds.height + bw * 2.0,
                },
                border: Border {
                    color: crate::design::rule(theme),
                    width: bw,
                    radius: 0.0.into(),
                },
                shadow: Default::default(),
                snap: true,
            },
            Color::TRANSPARENT,
        );
    }
}

impl<'a, Message: 'a> From<TiledImageSurface> for Element<'a, Message> {
    fn from(surface: TiledImageSurface) -> Self {
        Element::new(surface)
    }
}

fn draw_checkerboard(
    renderer: &mut cosmic::Renderer,
    theme: &cosmic::Theme,
    image_bounds: Rectangle,
    visible: Rectangle,
) {
    let dark = theme.cosmic().is_dark;
    let light_cell = if dark {
        Color::from_rgb8(0x2a, 0x2a, 0x2e)
    } else {
        Color::from_rgb8(0xf2, 0xf2, 0xf4)
    };
    let dark_cell = if dark {
        Color::from_rgb8(0x1f, 0x1f, 0x23)
    } else {
        Color::from_rgb8(0xe2, 0xe2, 0xe6)
    };
    // Fill the base visible rectangle with the lighter tone, then paint only
    // the alternating squares inside `visible` to halve quad count.
    renderer.fill_quad(
        Quad {
            bounds: visible,
            border: Border::default(),
            shadow: Default::default(),
            snap: true,
        },
        light_cell,
    );
    let mut cell: f32 = 12.0;
    while ((visible.width / cell).ceil() * (visible.height / cell).ceil()) > 1_200.0 {
        cell *= 2.0;
    }
    let start_col = ((visible.x - image_bounds.x) / cell).floor().max(0.0) as u32;
    let end_col = ((visible.x + visible.width - image_bounds.x) / cell)
        .ceil()
        .max(0.0) as u32;
    let start_row = ((visible.y - image_bounds.y) / cell).floor().max(0.0) as u32;
    let end_row = ((visible.y + visible.height - image_bounds.y) / cell)
        .ceil()
        .max(0.0) as u32;
    let vis_right = visible.x + visible.width;
    let vis_bottom = visible.y + visible.height;
    for row in start_row..end_row {
        let y0 = (image_bounds.y + row as f32 * cell).max(visible.y);
        let y1 = (image_bounds.y + (row + 1) as f32 * cell).min(vis_bottom);
        if y1 <= y0 {
            continue;
        }
        for col in start_col..end_col {
            if (row + col) % 2 == 0 {
                continue;
            }
            let x0 = (image_bounds.x + col as f32 * cell).max(visible.x);
            let x1 = (image_bounds.x + (col + 1) as f32 * cell).min(vis_right);
            if x1 <= x0 {
                continue;
            }
            renderer.fill_quad(
                Quad {
                    bounds: Rectangle {
                        x: x0,
                        y: y0,
                        width: x1 - x0,
                        height: y1 - y0,
                    },
                    border: Border::default(),
                    shadow: Default::default(),
                    snap: true,
                },
                dark_cell,
            );
        }
    }
}

/// Formats a byte count cleanly for compact UI metadata (e.g. `428 KiB`, `1.4 MiB`,
/// `2.0 GiB`).
pub fn format_byte_size(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    if bytes >= 1024 * 1024 * 1024 {
        format!("{:.1} GiB", bytes as f64 / GIB)
    } else if bytes >= 1024 * 1024 {
        format!("{:.1} MiB", bytes as f64 / MIB)
    } else if bytes >= 1024 {
        format!("{:.0} KiB", bytes as f64 / KIB)
    } else {
        format!("{bytes} B")
    }
}
