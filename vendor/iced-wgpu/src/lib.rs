//! A [`wgpu`] renderer for [Iced].
//!
//! ![The native path of the Iced ecosystem](https://github.com/iced-rs/iced/blob/0525d76ff94e828b7b21634fa94a747022001c83/docs/graphs/native.png?raw=true)
//!
//! [`wgpu`] supports most modern graphics backends: Vulkan, Metal, DX11, and
//! DX12 (OpenGL and WebGL are still WIP). Additionally, it will support the
//! incoming [WebGPU API].
//!
//! Currently, `iced_wgpu` supports the following primitives:
//! - Text, which is rendered using [`glyphon`].
//! - Quads or rectangles, with rounded borders and a solid background color.
//! - Clip areas, useful to implement scrollables or hide overflowing content.
//! - Images and SVG, loaded from memory or the file system.
//! - Meshes of triangles, useful to draw geometry freely.
//!
//! [Iced]: https://github.com/iced-rs/iced
//! [`wgpu`]: https://github.com/gfx-rs/wgpu-rs
//! [WebGPU API]: https://gpuweb.github.io/gpuweb/
//! [`glyphon`]: https://github.com/grovesNL/glyphon
#![doc(
    html_logo_url = "https://raw.githubusercontent.com/iced-rs/iced/9ab6923e943f784985e9ef9ca28b10278297225d/docs/logo.svg"
)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![allow(missing_docs)]
// Keep this local patch fresh when worktrees share Cargo artifacts.
const _: Option<&str> = option_env!("CAGENTS_CHECKOUT_ROOT");
pub mod layer;
pub mod primitive;
pub mod settings;
pub mod window;

#[cfg(feature = "geometry")]
pub mod geometry;

mod backdrop;
mod buffer;
mod color;
mod engine;
mod quad;
mod text;
mod triangle;

#[cfg(any(feature = "image", feature = "svg"))]
#[path = "image/mod.rs"]
mod image;

#[cfg(not(any(feature = "image", feature = "svg")))]
#[path = "image/null.rs"]
mod image;

use backdrop::{Parts, Piece, Region};
use buffer::Buffer;

use iced_debug as debug;
pub use iced_graphics as graphics;
pub use iced_graphics::core;
use iced_graphics::text::Raw;

pub use wgpu;

/// Held by each test that opens a graphics device, for as long as it has one.
/// The Vulkan loader (1.4.341) crashes when two threads ask it for its
/// instance extensions at once, as `wgpu::Instance::new` does.
#[cfg(test)]
fn gpu_test() -> std::sync::MutexGuard<'static, ()> {
    static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    ONE.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub use engine::Engine;
pub use layer::Layer;
pub use primitive::Primitive;
pub use settings::Settings;

#[cfg(feature = "geometry")]
pub use geometry::Geometry;

use crate::core::renderer;
use crate::core::time::Instant;
use crate::core::{
    Background, Color, Font, Pixels, Point, Radians, Rectangle, Size,
    Transformation, Vector, image::FilterMethod,
};
use crate::graphics::mesh;
use crate::graphics::text::{Editor, Paragraph};
use crate::graphics::{Shell, Viewport};

/// A [`wgpu`] graphics renderer for [`iced`].
///
/// [`wgpu`]: https://github.com/gfx-rs/wgpu-rs
/// [`iced`]: https://github.com/iced-rs/iced
pub struct Renderer {
    engine: Engine,

    default_font: Font,
    default_text_size: Pixels,
    layers: layer::Stack,

    quad: quad::State,
    triangle: triangle::State,
    text: text::State,
    text_viewport: text::Viewport,

    #[cfg(any(feature = "svg", feature = "image"))]
    image: image::State,

    // TODO: Centralize all the image feature handling
    #[cfg(any(feature = "svg", feature = "image"))]
    image_cache: std::cell::RefCell<image::Cache>,

    staging_belt: wgpu::util::StagingBelt,

    /// What the layers were last prepared for. Presenting them again,
    /// unchanged, for the same target prepares only what changes with time.
    prepared: Option<Prepared>,
    /// The layers that were prepared then, from the lowest up.
    placed: Vec<Placed>,
    /// What stands still in them, for as long as they are presented again.
    backdrop: backdrop::State,
}

/// A layer that has something to draw in the window, and where each of its
/// batches was prepared.
#[derive(Debug, Clone, Copy)]
struct Placed {
    /// Its index in the stack.
    layer: usize,
    /// Its bounds within the window, in physical pixels.
    bounds: Rectangle,
    /// The whole pixels it is clipped to.
    region: Region,
    quads: usize,
    meshes: usize,
    #[cfg(any(feature = "svg", feature = "image"))]
    images: usize,
    text: usize,
}

/// What a frame is drawn over.
#[derive(Debug, Clone, Copy)]
enum Beneath {
    /// This color, or else what the target holds.
    Color(Option<Color>),
    /// What stands still in the window.
    Backdrop,
}

/// The target a layer stack was prepared for.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Prepared {
    physical_size: Size<u32>,
    scale_factor: f64,
    clear_color: Option<Color>,
    revision: u64,
    /// The shared text atlas's trim count once this renderer had trimmed.
    /// Another renderer's trim may let glyphs these layers draw be evicted.
    text_atlas_trims: u64,
    /// The size of the multisampled targets every window shares, which
    /// meshes were projected onto. Another window may grow them.
    msaa_size: Option<Size<u32>>,
    /// How many background raster uploads had landed in this renderer's image
    /// cache before these layers were prepared. A completed upload means a
    /// retained layer that skipped an uploading image must prepare again.
    #[cfg(any(feature = "svg", feature = "image"))]
    image_uploads: u64,
}

impl Prepared {
    /// Whether both show the same at any one time. What windows share decides
    /// only whether their layers can be drawn as they were prepared.
    fn shows_same(&self, other: &Self) -> bool {
        Self {
            text_atlas_trims: other.text_atlas_trims,
            msaa_size: other.msaa_size,
            ..*self
        } == *other
    }
}

impl Renderer {
    pub fn new(
        engine: Engine,
        default_font: Font,
        default_text_size: Pixels,
    ) -> Self {
        Self {
            default_font,
            default_text_size,
            layers: layer::Stack::new(),

            quad: quad::State::new(),
            triangle: triangle::State::new(
                &engine.device,
                &engine.triangle_pipeline,
            ),
            text: text::State::new(),
            text_viewport: engine.text_pipeline.create_viewport(&engine.device),

            #[cfg(any(feature = "svg", feature = "image"))]
            image: image::State::new(&engine.device),

            #[cfg(any(feature = "svg", feature = "image"))]
            image_cache: std::cell::RefCell::new(engine.create_image_cache()),

            // TODO: Resize belt smartly (?)
            // It would be great if the `StagingBelt` API exposed methods
            // for introspection to detect when a resize may be worth it.
            staging_belt: wgpu::util::StagingBelt::new(
                engine.device.clone(),
                buffer::MAX_WRITE_SIZE as u64,
            ),

            prepared: None,
            placed: Vec::new(),
            backdrop: backdrop::State::default(),

            engine,
        }
    }

    fn draw(
        &mut self,
        clear_color: Option<Color>,
        target: &wgpu::TextureView,
        viewport: &Viewport,
        now: Instant,
    ) -> wgpu::CommandEncoder {
        let mut encoder = self.engine.device.create_command_encoder(
            &wgpu::CommandEncoderDescriptor {
                label: Some("iced_wgpu encoder"),
            },
        );

        #[cfg(any(feature = "svg", feature = "image"))]
        let image_uploads = self.image_cache.borrow_mut().completed_uploads();

        let prepared = Prepared {
            physical_size: viewport.physical_size(),
            scale_factor: viewport.scale_factor(),
            clear_color,
            revision: self.layers.revision(),
            text_atlas_trims: self.engine.text_pipeline.trims(),
            msaa_size: self.engine.triangle_pipeline.msaa_size(),
            #[cfg(any(feature = "svg", feature = "image"))]
            image_uploads,
        };

        // Layers presented again for the same target keep everything they
        // uploaded last time, so only what changes with time is prepared
        // again. They are not merged again either: merging merged layers
        // can still move primitives between them. Nothing was left unused,
        // so nothing is trimmed: a trim would evict what they still draw.
        let again = self.prepared.is_some_and(|last| {
            // The backdrop needs nothing of what windows share. Only text
            // drawn over it does.
            let is_kept = || {
                self.backdrop.turning().is_some_and(|pieces| {
                    !pieces
                        .iter()
                        .any(|piece| piece.parts.contains(Parts::TEXT))
                })
            };

            last == prepared || (last.shows_same(&prepared) && is_kept())
        });

        if !again {
            self.layers.merge();
            self.prepare(&mut encoder, viewport);
        }

        self.prepare_primitives(viewport);

        #[cfg(any(feature = "svg", feature = "image"))]
        self.image.turn(
            &self.engine.device,
            &mut self.staging_belt,
            &mut encoder,
            now,
        );
        graphics::present::lap(graphics::present::Stage::Prepare);

        self.draw_layers(&mut encoder, target, clear_color, viewport, again);
        debug::layers_rendered(|| self.placed.len());
        graphics::present::lap(graphics::present::Stage::Render);

        if again {
            return encoder;
        }

        self.quad.trim();
        self.triangle.trim();
        self.text.trim();

        // TODO: Provide window id (?)
        self.engine.trim();

        #[cfg(any(feature = "svg", feature = "image"))]
        {
            self.image.trim();
            self.image_cache.borrow_mut().trim();
        }
        graphics::present::lap(graphics::present::Stage::Trim);

        // Merging and trimming leave the revision alone; the trim count is
        // taken once this renderer's own trim has counted, and the targets'
        // size once preparing has grown them for this frame.
        self.prepared = Some(Prepared {
            text_atlas_trims: self.engine.text_pipeline.trims(),
            msaa_size: self.engine.triangle_pipeline.msaa_size(),
            ..prepared
        });

        encoder
    }

    pub fn present(
        &mut self,
        clear_color: Option<Color>,
        _format: wgpu::TextureFormat,
        frame: &wgpu::TextureView,
        viewport: &Viewport,
    ) -> wgpu::SubmissionIndex {
        // Drawings that change with time alone, such as a spinning SVG, are
        // worked out for this instant. A window may present the same layers
        // again for their next frame without drawing its widgets.
        let encoder = self.draw(clear_color, frame, viewport, Instant::now());

        self.staging_belt.finish();
        let commands = encoder.finish();
        graphics::present::lap(graphics::present::Stage::Finish);
        let submission = self.engine.queue.submit([commands]);
        self.staging_belt.recall();
        graphics::present::lap(graphics::present::Stage::Submit);
        submission
    }

    /// Renders the current surface to an offscreen buffer.
    ///
    /// Returns RGBA bytes of the texture data.
    pub fn screenshot(
        &mut self,
        viewport: &Viewport,
        background_color: Color,
    ) -> Vec<u8> {
        self.screenshot_at(viewport, background_color, Instant::now())
    }

    fn screenshot_at(
        &mut self,
        viewport: &Viewport,
        background_color: Color,
        now: Instant,
    ) -> Vec<u8> {
        #[derive(Clone, Copy, Debug)]
        struct BufferDimensions {
            width: u32,
            height: u32,
            unpadded_bytes_per_row: usize,
            padded_bytes_per_row: usize,
        }

        impl BufferDimensions {
            fn new(size: Size<u32>) -> Self {
                let unpadded_bytes_per_row = size.width as usize * 4; //slice of buffer per row; always RGBA
                let alignment = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT as usize; //256
                let padded_bytes_per_row_padding = (alignment
                    - unpadded_bytes_per_row % alignment)
                    % alignment;
                let padded_bytes_per_row =
                    unpadded_bytes_per_row + padded_bytes_per_row_padding;

                Self {
                    width: size.width,
                    height: size.height,
                    unpadded_bytes_per_row,
                    padded_bytes_per_row,
                }
            }
        }

        let dimensions = BufferDimensions::new(viewport.physical_size());

        let texture_extent = wgpu::Extent3d {
            width: dimensions.width,
            height: dimensions.height,
            depth_or_array_layers: 1,
        };

        let texture =
            self.engine.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("iced_wgpu.offscreen.source_texture"),
                size: texture_extent,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: self.engine.format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::COPY_SRC
                    | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            });

        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());

        let mut encoder =
            self.draw(Some(background_color), &view, viewport, now);

        let texture = crate::color::convert(
            &self.engine.device,
            &mut encoder,
            texture,
            if graphics::color::GAMMA_CORRECTION {
                wgpu::TextureFormat::Rgba8UnormSrgb
            } else {
                wgpu::TextureFormat::Rgba8Unorm
            },
        );

        let output_buffer =
            self.engine.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("iced_wgpu.offscreen.output_texture_buffer"),
                size: (dimensions.padded_bytes_per_row
                    * dimensions.height as usize) as u64,
                usage: wgpu::BufferUsages::MAP_READ
                    | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });

        encoder.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &output_buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(dimensions.padded_bytes_per_row as u32),
                    rows_per_image: None,
                },
            },
            texture_extent,
        );

        self.staging_belt.finish();
        let index = self.engine.queue.submit([encoder.finish()]);
        self.staging_belt.recall();

        let slice = output_buffer.slice(..);
        slice.map_async(wgpu::MapMode::Read, |_| {});

        let _ = self.engine.device.poll(wgpu::PollType::Wait {
            submission_index: Some(index),
            timeout: None,
        });

        let mapped_buffer = slice.get_mapped_range();

        mapped_buffer.chunks(dimensions.padded_bytes_per_row).fold(
            vec![],
            |mut acc, row| {
                acc.extend(&row[..dimensions.unpadded_bytes_per_row]);
                acc
            },
        )
    }

    fn prepare(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        viewport: &Viewport,
    ) {
        let scale_factor = viewport.scale_factor();

        self.text_viewport
            .update(&self.engine.queue, viewport.physical_size());

        let physical_bounds = Rectangle::<f32>::from(Rectangle::with_size(
            viewport.physical_size(),
        ));

        self.placed.clear();

        #[cfg(any(feature = "svg", feature = "image"))]
        self.image.begin();

        for (index, layer) in self.layers.iter().enumerate() {
            if layer.is_empty() {
                continue;
            }

            let Some(bounds) = physical_bounds
                .intersection(&(layer.bounds * scale_factor as f32))
            else {
                continue;
            };

            let Some(region) = bounds.snap() else {
                continue;
            };

            let mut placed = Placed {
                layer: index,
                bounds,
                region: region.into(),
                quads: 0,
                meshes: 0,
                #[cfg(any(feature = "svg", feature = "image"))]
                images: 0,
                text: 0,
            };

            if !layer.quads.is_empty() {
                let prepare_span = debug::prepare(debug::Primitive::Quad);

                placed.quads = self.quad.prepare(
                    &self.engine.quad_pipeline,
                    &self.engine.device,
                    &mut self.staging_belt,
                    encoder,
                    &layer.quads,
                    viewport.projection(),
                    scale_factor as f32,
                );

                prepare_span.finish();
            }

            if !layer.triangles.is_empty() {
                let prepare_span = debug::prepare(debug::Primitive::Triangle);

                placed.meshes = self.triangle.prepare(
                    &self.engine.triangle_pipeline,
                    &self.engine.device,
                    &mut self.staging_belt,
                    encoder,
                    &layer.triangles,
                    Transformation::scale(scale_factor as f32),
                    viewport.physical_size(),
                );

                prepare_span.finish();
            }

            #[cfg(any(feature = "svg", feature = "image"))]
            if !layer.images.is_empty() {
                let prepare_span = debug::prepare(debug::Primitive::Image);

                placed.images = self.image.prepare(
                    &self.engine.image_pipeline,
                    &self.engine.device,
                    &self.engine.queue,
                    &mut self.staging_belt,
                    encoder,
                    &mut self.image_cache.borrow_mut(),
                    &layer.images,
                    viewport.projection(),
                    scale_factor as f32,
                );

                prepare_span.finish();
            }

            if !layer.text.is_empty() {
                let prepare_span = debug::prepare(debug::Primitive::Text);

                placed.text = self.text.prepare(
                    &self.engine.text_pipeline,
                    &self.engine.device,
                    &self.engine.queue,
                    &self.text_viewport,
                    encoder,
                    &layer.text,
                    layer.bounds,
                    Transformation::scale(scale_factor as f32),
                );

                prepare_span.finish();
            }

            self.placed.push(placed);
        }
    }

    /// Prepares the custom primitives, which may expect that for each frame.
    fn prepare_primitives(&self, viewport: &Viewport) {
        for placed in &self.placed {
            let layer = &self.layers.as_slice()[placed.layer];

            if layer.primitives.is_empty() {
                continue;
            }

            let prepare_span = debug::prepare(debug::Primitive::Shader);

            let mut primitive_storage = self
                .engine
                .primitive_storage
                .write()
                .expect("Write primitive storage");

            for instance in &layer.primitives {
                instance.primitive.prepare(
                    &mut primitive_storage,
                    &self.engine.device,
                    &self.engine.queue,
                    self.engine.format,
                    &instance.bounds,
                    viewport,
                );
            }

            prepare_span.finish();
        }
    }

    /// Draws the prepared layers. Those of the last frame are presented
    /// `again` for the images that turn in them, so then only these are drawn,
    /// over a picture of the rest.
    fn draw_layers(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        clear_color: Option<Color>,
        viewport: &Viewport,
        again: bool,
    ) {
        #[cfg(any(feature = "svg", feature = "image"))]
        if !self.image.is_turning() {
            self.backdrop = backdrop::State::default();
        } else if self.backdrop.begin(again) {
            // Without a color there is something beneath the layers, which the
            // picture would hide.
            let plan = clear_color
                .and_then(|_| self.plan(viewport.scale_factor() as f32));

            if let Some(plan) = plan {
                let picture = self.backdrop.target(
                    self.engine.backdrop_pipeline(),
                    &self.engine.device,
                    viewport.physical_size(),
                );

                self.render(
                    encoder,
                    &picture,
                    Beneath::Color(clear_color),
                    viewport,
                    plan.still,
                );

                self.backdrop.keep(plan.turning);
            } else {
                self.backdrop.refuse();
            }
        }

        if let Some(turning) = self.backdrop.turning() {
            self.render(
                encoder,
                target,
                Beneath::Backdrop,
                viewport,
                turning.iter().copied(),
            );
        } else {
            self.render(
                encoder,
                target,
                Beneath::Color(clear_color),
                viewport,
                self.placed.iter().enumerate().map(|(layer, placed)| Piece {
                    layer,
                    parts: Parts::all(),
                    region: placed.region,
                }),
            );
        }
    }

    /// Finds out how to draw the images that turn over a picture of the rest.
    #[cfg(any(feature = "svg", feature = "image"))]
    fn plan(&self, scale: f32) -> Option<backdrop::Plan> {
        let layer = |placed: &Placed| &self.layers.as_slice()[placed.layer];

        // A custom primitive may look different in each frame, and it alone
        // knows where it draws.
        if self
            .placed
            .iter()
            .any(|placed| !layer(placed).primitives.is_empty())
        {
            return None;
        }

        let regions: Vec<_> =
            self.placed.iter().map(|placed| placed.region).collect();

        let turning =
            self.placed.iter().enumerate().flat_map(|(index, placed)| {
                image::turning(&layer(placed).images, placed.region, scale)
                    .map(move |region| (index, region))
            });

        backdrop::plan(&regions, turning, |below, index, region| {
            let placed = &self.placed[index];
            let layer = layer(placed);
            let has_text = self.text.meets(placed.text, &layer.text, region);

            let mut parts = Parts::empty();
            parts.set(Parts::TEXT, has_text);

            if index == below {
                // Images are drawn in one go, those that turn among them.
                return (!image::meet_above_turning(
                    &layer.images,
                    region,
                    scale,
                ))
                .then_some(parts);
            }

            // Meshes are smoothed in a texture of their own and then drawn all
            // together, clipped to their layer.
            if triangle::meet(
                &layer.triangles,
                region,
                Transformation::scale(scale),
            ) {
                return None;
            }

            parts.set(Parts::QUADS, layer.quads.meet(region, scale));
            parts.set(Parts::IMAGES, image::meet(&layer.images, region, scale));

            Some(parts)
        })
    }

    /// Draws pieces of the prepared layers in the given order.
    fn render(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        frame: &wgpu::TextureView,
        beneath: Beneath,
        viewport: &Viewport,
        pieces: impl IntoIterator<Item = Piece>,
    ) {
        use std::mem::ManuallyDrop;

        let mut render_pass = ManuallyDrop::new(encoder.begin_render_pass(
            &wgpu::RenderPassDescriptor {
                label: Some("iced_wgpu render pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: frame,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: match beneath {
                            Beneath::Color(Some(background_color)) => {
                                wgpu::LoadOp::Clear({
                                    let [r, g, b, a] =
                                        graphics::color::pack(background_color)
                                            .components();

                                    wgpu::Color {
                                        r: f64::from(r),
                                        g: f64::from(g),
                                        b: f64::from(b),
                                        a: f64::from(a),
                                    }
                                })
                            }
                            Beneath::Color(None) => wgpu::LoadOp::Load,
                            // Every pixel is about to be drawn over.
                            Beneath::Backdrop => {
                                wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
                            }
                        },
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            },
        ));

        if let Beneath::Backdrop = beneath {
            self.backdrop
                .render(self.engine.backdrop_pipeline(), &mut render_pass);
        }

        let scale = Transformation::scale(viewport.scale_factor() as f32);
        let mut drawn_pieces = 0;

        for Piece {
            layer,
            parts,
            region,
        } in pieces
        {
            let placed = &self.placed[layer];
            let layer = &self.layers.as_slice()[placed.layer];
            let physical_bounds = placed.bounds;
            let scissor_rect = Rectangle::from(region);

            drawn_pieces += 1;

            if parts.contains(Parts::QUADS) && !layer.quads.is_empty() {
                let render_span = debug::render(debug::Primitive::Quad);
                self.quad.render(
                    &self.engine.quad_pipeline,
                    placed.quads,
                    scissor_rect,
                    &layer.quads,
                    &mut render_pass,
                );
                render_span.finish();
            }

            if parts.contains(Parts::MESHES) && !layer.triangles.is_empty() {
                let _ = ManuallyDrop::into_inner(render_pass);

                let render_span = debug::render(debug::Primitive::Triangle);
                self.triangle.render(
                    &self.engine.triangle_pipeline,
                    encoder,
                    frame,
                    placed.meshes,
                    &layer.triangles,
                    physical_bounds,
                    scale,
                );
                render_span.finish();

                render_pass = ManuallyDrop::new(encoder.begin_render_pass(
                    &wgpu::RenderPassDescriptor {
                        label: Some("iced_wgpu render pass"),
                        color_attachments: &[Some(
                            wgpu::RenderPassColorAttachment {
                                view: frame,
                                depth_slice: None,
                                resolve_target: None,
                                ops: wgpu::Operations {
                                    load: wgpu::LoadOp::Load,
                                    store: wgpu::StoreOp::Store,
                                },
                            },
                        )],
                        depth_stencil_attachment: None,
                        timestamp_writes: None,
                        occlusion_query_set: None,
                        multiview_mask: None,
                    },
                ));
            }

            if parts.contains(Parts::PRIMITIVES) && !layer.primitives.is_empty()
            {
                let render_span = debug::render(debug::Primitive::Shader);

                let primitive_storage = self
                    .engine
                    .primitive_storage
                    .read()
                    .expect("Read primitive storage");

                let mut need_render = Vec::new();

                for instance in &layer.primitives {
                    let bounds = instance.bounds * scale;

                    if let Some(clip_bounds) = (instance.bounds * scale)
                        .intersection(&physical_bounds)
                        .and_then(Rectangle::snap)
                    {
                        render_pass.set_viewport(
                            bounds.x,
                            bounds.y,
                            bounds.width,
                            bounds.height,
                            0.0,
                            1.0,
                        );

                        render_pass.set_scissor_rect(
                            clip_bounds.x,
                            clip_bounds.y,
                            clip_bounds.width,
                            clip_bounds.height,
                        );

                        let drawn = instance
                            .primitive
                            .draw(&primitive_storage, &mut render_pass);

                        if !drawn {
                            need_render.push((instance, clip_bounds));
                        }
                    }
                }

                render_pass.set_viewport(
                    0.0,
                    0.0,
                    viewport.physical_width() as f32,
                    viewport.physical_height() as f32,
                    0.0,
                    1.0,
                );

                render_pass.set_scissor_rect(
                    0,
                    0,
                    viewport.physical_width(),
                    viewport.physical_height(),
                );

                if !need_render.is_empty() {
                    let _ = ManuallyDrop::into_inner(render_pass);

                    for (instance, clip_bounds) in need_render {
                        instance.primitive.render(
                            &primitive_storage,
                            encoder,
                            frame,
                            &clip_bounds,
                        );
                    }

                    render_pass = ManuallyDrop::new(encoder.begin_render_pass(
                        &wgpu::RenderPassDescriptor {
                            label: Some("iced_wgpu render pass"),
                            color_attachments: &[Some(
                                wgpu::RenderPassColorAttachment {
                                    view: frame,
                                    depth_slice: None,
                                    resolve_target: None,
                                    ops: wgpu::Operations {
                                        load: wgpu::LoadOp::Load,
                                        store: wgpu::StoreOp::Store,
                                    },
                                },
                            )],
                            depth_stencil_attachment: None,
                            timestamp_writes: None,
                            occlusion_query_set: None,
                            multiview_mask: None,
                        },
                    ));
                }

                render_span.finish();
            }

            #[cfg(any(feature = "svg", feature = "image"))]
            if parts.intersects(Parts::IMAGES | Parts::TURNING)
                && !layer.images.is_empty()
            {
                let render_span = debug::render(debug::Primitive::Image);
                self.image.render(
                    &self.engine.image_pipeline,
                    placed.images,
                    scissor_rect,
                    parts,
                    &mut render_pass,
                );
                render_span.finish();
            }

            if parts.contains(Parts::TEXT) && !layer.text.is_empty() {
                let render_span = debug::render(debug::Primitive::Text);
                self.text.render(
                    &self.engine.text_pipeline,
                    &self.text_viewport,
                    placed.text,
                    &layer.text,
                    scissor_rect,
                    &mut render_pass,
                );
                render_span.finish();
            }
        }

        let _ = ManuallyDrop::into_inner(render_pass);

        graphics::present::layers(drawn_pieces);
    }

    fn draw_overlay(
        &mut self,
        overlay: &[impl AsRef<str>],
        viewport: &Viewport,
    ) {
        use crate::core::Renderer as _;
        use crate::core::alignment;
        use crate::core::text::Renderer as _;

        self.with_layer(
            Rectangle::with_size(viewport.logical_size()),
            |renderer| {
                for (i, line) in overlay.iter().enumerate() {
                    let text = crate::core::Text {
                        content: line.as_ref().to_owned(),
                        bounds: viewport.logical_size(),
                        size: Pixels(20.0),
                        line_height: core::text::LineHeight::default(),
                        font: Font::MONOSPACE,
                        align_x: core::text::Alignment::Left,
                        align_y: alignment::Vertical::Top,
                        shaping: core::text::Shaping::Advanced,
                        wrapping: core::text::Wrapping::Word,
                        ellipsize: core::text::Ellipsize::None,
                    };

                    renderer.fill_text(
                        text.clone(),
                        Point::new(11.0, 11.0 + 25.0 * i as f32),
                        Color::from_rgba(0.9, 0.9, 0.9, 1.0),
                        Rectangle::with_size(Size::INFINITE),
                    );

                    renderer.fill_text(
                        text,
                        Point::new(11.0, 11.0 + 25.0 * i as f32)
                            + Vector::new(-1.0, -1.0),
                        Color::BLACK,
                        Rectangle::with_size(Size::INFINITE),
                    );
                }
            },
        );
    }
}

impl core::Renderer for Renderer {
    fn start_layer(&mut self, bounds: Rectangle) {
        self.layers.push_clip(bounds);
    }

    fn end_layer(&mut self) {
        self.layers.pop_clip();
    }

    fn start_transformation(&mut self, transformation: Transformation) {
        self.layers.push_transformation(transformation);
    }

    fn end_transformation(&mut self) {
        self.layers.pop_transformation();
    }

    fn fill_quad(
        &mut self,
        quad: core::renderer::Quad,
        background: impl Into<Background>,
    ) {
        let (layer, transformation) = self.layers.current_mut();
        layer.draw_quad(quad, background.into(), transformation);
    }

    fn reset(&mut self, new_bounds: Rectangle) {
        self.layers.reset(new_bounds);
    }

    fn allocate_image(
        &mut self,
        _handle: &core::image::Handle,
        _callback: impl FnOnce(Result<core::image::Allocation, core::image::Error>)
        + Send
        + 'static,
    ) {
        #[cfg(feature = "image")]
        self.image_cache
            .get_mut()
            .allocate_image(_handle, _callback);
    }
}

impl core::text::Renderer for Renderer {
    type Font = Font;
    type Paragraph = Paragraph;
    type Editor = Editor;
    type Raw = Raw;

    const ICON_FONT: Font = Font::with_name("Iced-Icons");
    const CHECKMARK_ICON: char = '\u{f00c}';
    const ARROW_DOWN_ICON: char = '\u{e800}';
    const ICED_LOGO: char = '\u{e801}';
    const SCROLL_UP_ICON: char = '\u{e802}';
    const SCROLL_DOWN_ICON: char = '\u{e803}';
    const SCROLL_LEFT_ICON: char = '\u{e804}';
    const SCROLL_RIGHT_ICON: char = '\u{e805}';

    fn default_font(&self) -> Self::Font {
        self.default_font
    }

    fn default_size(&self) -> Pixels {
        self.default_text_size
    }

    fn fill_paragraph(
        &mut self,
        text: &Self::Paragraph,
        position: Point,
        color: Color,
        clip_bounds: Rectangle,
    ) {
        let (layer, transformation) = self.layers.current_mut();

        layer.draw_paragraph(
            text,
            position,
            color,
            clip_bounds,
            transformation,
        );
    }

    fn fill_editor(
        &mut self,
        editor: &Self::Editor,
        position: Point,
        color: Color,
        clip_bounds: Rectangle,
    ) {
        let (layer, transformation) = self.layers.current_mut();
        layer.draw_editor(editor, position, color, clip_bounds, transformation);
    }

    fn fill_text(
        &mut self,
        text: core::Text,
        position: Point,
        color: Color,
        clip_bounds: Rectangle,
    ) {
        let (layer, transformation) = self.layers.current_mut();
        layer.draw_text(text, position, color, clip_bounds, transformation);
    }

    fn fill_raw(&mut self, raw: Self::Raw) {
        let (layer, transformation) = self.layers.current_mut();
        layer.draw_text_raw(raw, transformation);
    }
}

impl graphics::text::Renderer for Renderer {
    fn fill_raw(&mut self, raw: graphics::text::Raw) {
        let (layer, transformation) = self.layers.current_mut();
        layer.draw_text_raw(raw, transformation);
    }
}

#[cfg(feature = "image")]
impl core::image::Renderer for Renderer {
    type Handle = core::image::Handle;

    fn load_image(
        &self,
        handle: &Self::Handle,
    ) -> Result<core::image::Allocation, core::image::Error> {
        self.image_cache.borrow_mut().load_image(
            &self.engine.device,
            &self.engine.queue,
            handle,
        )
    }

    fn measure_image(&self, handle: &Self::Handle) -> Option<core::Size<u32>> {
        self.image_cache.borrow_mut().measure_image(handle)
    }

    fn draw_image(
        &mut self,
        image: core::Image,
        bounds: Rectangle,
        clip_bounds: Rectangle,
    ) {
        let (layer, transformation) = self.layers.current_mut();
        layer.draw_raster(image, bounds, clip_bounds, transformation);
    }
}

#[cfg(feature = "svg")]
impl core::svg::Renderer for Renderer {
    fn measure_svg(&self, handle: &core::svg::Handle) -> core::Size<u32> {
        self.image_cache.borrow_mut().measure_svg(handle)
    }

    fn draw_svg(
        &mut self,
        svg: core::Svg,
        bounds: Rectangle,
        clip_bounds: Rectangle,
    ) {
        let (layer, transformation) = self.layers.current_mut();
        layer.draw_svg(svg, bounds, clip_bounds, transformation);
    }
}

impl graphics::mesh::Renderer for Renderer {
    fn draw_mesh(&mut self, mesh: graphics::Mesh) {
        debug_assert!(
            !mesh.indices().is_empty(),
            "Mesh must not have empty indices"
        );

        debug_assert!(
            mesh.indices().len().is_multiple_of(3),
            "Mesh indices length must be a multiple of 3"
        );

        let (layer, transformation) = self.layers.current_mut();
        layer.draw_mesh(mesh, transformation);
    }

    fn draw_mesh_cache(&mut self, cache: mesh::Cache) {
        let (layer, transformation) = self.layers.current_mut();
        layer.draw_mesh_cache(cache, transformation);
    }
}

#[cfg(feature = "geometry")]
impl graphics::geometry::Renderer for Renderer {
    type Geometry = Geometry;
    type Frame = geometry::Frame;

    fn new_frame(&self, bounds: Rectangle) -> Self::Frame {
        geometry::Frame::new(bounds)
    }

    fn draw_geometry(&mut self, geometry: Self::Geometry) {
        let (layer, transformation) = self.layers.current_mut();

        match geometry {
            Geometry::Live {
                meshes,
                images,
                text,
            } => {
                layer.draw_mesh_group(meshes, transformation);

                for image in images {
                    layer.draw_image(image, transformation);
                }

                layer.draw_text_group(text, transformation);
            }
            Geometry::Cached(cache) => {
                if let Some(meshes) = cache.meshes {
                    layer.draw_mesh_cache(meshes, transformation);
                }

                if let Some(images) = cache.images {
                    for image in images.iter().cloned() {
                        layer.draw_image(image, transformation);
                    }
                }

                if let Some(text) = cache.text {
                    layer.draw_text_cache(text, transformation);
                }
            }
        }
    }
}

impl primitive::Renderer for Renderer {
    fn draw_primitive(&mut self, bounds: Rectangle, primitive: impl Primitive) {
        let (layer, transformation) = self.layers.current_mut();
        layer.draw_primitive(bounds, primitive, transformation);
    }
}

impl graphics::compositor::Default for crate::Renderer {
    type Compositor = window::Compositor;
}

impl renderer::Headless for Renderer {
    async fn new(
        default_font: Font,
        default_text_size: Pixels,
        backend: Option<&str>,
    ) -> Option<Self> {
        if backend.is_some_and(|backend| backend != "wgpu") {
            return None;
        }

        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
            backends: wgpu::Backends::from_env()
                .unwrap_or(wgpu::Backends::PRIMARY),
            flags: wgpu::InstanceFlags::empty(),
            ..wgpu::InstanceDescriptor::default()
        });

        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                force_fallback_adapter: false,
                compatible_surface: None,
            })
            .await
            .ok()?;

        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor {
                label: Some("iced_wgpu [headless]"),
                required_features: wgpu::Features::empty(),
                required_limits: wgpu::Limits {
                    max_bind_groups: 2,
                    ..wgpu::Limits::default()
                },
                memory_hints: wgpu::MemoryHints::MemoryUsage,
                trace: wgpu::Trace::Off,
                experimental_features: wgpu::ExperimentalFeatures::disabled(),
            })
            .await
            .ok()?;

        let engine = Engine::new(
            &adapter,
            device,
            queue,
            if graphics::color::GAMMA_CORRECTION {
                wgpu::TextureFormat::Rgba8UnormSrgb
            } else {
                wgpu::TextureFormat::Rgba8Unorm
            },
            Some(graphics::Antialiasing::MSAAx4),
            Shell::headless(),
        );

        Some(Self::new(engine, default_font, default_text_size))
    }

    fn name(&self) -> String {
        "wgpu".to_owned()
    }

    fn screenshot(
        &mut self,
        size: Size<u32>,
        scale_factor: f32,
        background_color: Color,
    ) -> Vec<u8> {
        self.screenshot(
            &Viewport::with_physical_size(size, scale_factor as f64),
            background_color,
        )
    }
}
