pub(crate) mod cache;
pub(crate) use cache::Cache;

mod atlas;

#[cfg(feature = "image")]
mod raster;

#[cfg(feature = "svg")]
mod vector;

use crate::Buffer;
use crate::backdrop::{Parts, Region};
use crate::core::border;
use crate::core::image::FilterMethod;
use crate::core::svg::Spin;
use crate::core::time::Instant;
use crate::core::{Rectangle, Size, Transformation};
use crate::graphics::Shell;

use bytemuck::{Pod, Zeroable};

use std::mem;
use std::ops::Range;
use std::sync::Arc;

pub use crate::graphics::Image;

pub type Batch = Vec<Image>;

/// How an [`Image`] is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// From the nearest texels, beneath all that are filtered.
    Nearest,
    /// Filtered.
    Linear,
    /// Filtered, and at another angle from one instant to the next.
    Turning,
}

impl Kind {
    fn of(image: &Image) -> Self {
        match image {
            Image::Raster { image, .. } => match image.filter_method {
                FilterMethod::Nearest => Self::Nearest,
                FilterMethod::Linear => Self::Linear,
            },
            // A vector's raster is made for its bounds at this scale, so an
            // upright one maps one texel to one physical pixel: nearest
            // sampling keeps it exact as long as the quad covers exactly the
            // raster's pixels. A rotated raster no longer lines up with the
            // pixel grid at all; nearest sampling turns its antialiased edges
            // into steps, so it is filtered instead. A spinning vector passes
            // upright for a single frame per turn, so it stays filtered
            // throughout.
            Image::Vector { svg, .. } => {
                if svg.spin.is_some() {
                    Self::Turning
                } else if f32::from(svg.rotation) == 0.0 {
                    Self::Nearest
                } else {
                    Self::Linear
                }
            }
        }
    }
}

/// The pixels of `region` that each image that turns may cover, at any angle.
pub fn turning(
    images: &Batch,
    region: Region,
    scale: f32,
) -> impl Iterator<Item = Region> + '_ {
    images
        .iter()
        .filter(|image| Kind::of(image) == Kind::Turning)
        .filter_map(move |image| {
            let (bounds, clip_bounds) = extent(image, scale);

            region.within(clip_bounds)?.within(bounds)
        })
}

/// Whether an image that stands still may be drawn in `region`.
pub fn meet(images: &Batch, region: Region, scale: f32) -> bool {
    images.iter().any(|image| {
        Kind::of(image) != Kind::Turning && meets(image, region, scale)
    })
}

/// Whether an image that stands still may be drawn in `region` over one that
/// turns.
pub fn meet_above_turning(images: &Batch, region: Region, scale: f32) -> bool {
    images
        .iter()
        .skip_while(|image| Kind::of(image) != Kind::Turning)
        .any(|image| {
            Kind::of(image) == Kind::Linear && meets(image, region, scale)
        })
}

fn meets(image: &Image, region: Region, scale: f32) -> bool {
    let (bounds, clip_bounds) = extent(image, scale);

    // Aligning a vector with the pixel grid moves it by up to half a pixel and
    // makes it up to one longer. Snapping moves any edge by up to a half.
    region.meets(bounds.expand(2.0)) && region.meets(clip_bounds.expand(1.0))
}

/// The bounds that hold an [`Image`] at any angle, and those it is clipped to,
/// in physical pixels.
fn extent(image: &Image, scale: f32) -> (Rectangle, Rectangle) {
    let (bounds, clip_bounds, is_upright) = match image {
        Image::Raster {
            image,
            bounds,
            clip_bounds,
        } => (bounds, clip_bounds, f32::from(image.rotation) == 0.0),
        Image::Vector {
            svg,
            bounds,
            clip_bounds,
        } => (
            bounds,
            clip_bounds,
            f32::from(svg.rotation) == 0.0 && svg.spin.is_none(),
        ),
    };

    let bounds = if is_upright {
        *bounds
    } else {
        // The corners stay on a circle around the center. The shader may round
        // them to a little outside of it.
        let center = bounds.center();
        let radius = bounds.width.hypot(bounds.height) / 2.0 * 1.001;

        Rectangle {
            x: center.x - radius,
            y: center.y - radius,
            width: 2.0 * radius,
            height: 2.0 * radius,
        }
    };

    (bounds * scale, *clip_bounds * scale)
}

#[derive(Debug, Clone)]
pub struct Pipeline {
    raw: wgpu::RenderPipeline,
    backend: wgpu::Backend,
    nearest_sampler: wgpu::Sampler,
    linear_sampler: wgpu::Sampler,
    texture_layout: wgpu::BindGroupLayout,
    constant_layout: wgpu::BindGroupLayout,
}

impl Pipeline {
    pub fn new(
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
        backend: wgpu::Backend,
    ) -> Self {
        let nearest_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            min_filter: wgpu::FilterMode::Nearest,
            mag_filter: wgpu::FilterMode::Nearest,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });

        let linear_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            min_filter: wgpu::FilterMode::Linear,
            mag_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Linear,
            ..Default::default()
        });

        let constant_layout =
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("iced_wgpu::image constants layout"),
                entries: &[
                    wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: wgpu::ShaderStages::VERTEX,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Uniform,
                            has_dynamic_offset: false,
                            min_binding_size: wgpu::BufferSize::new(
                                mem::size_of::<Uniforms>() as u64,
                            ),
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 1,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Sampler(
                            wgpu::SamplerBindingType::Filtering,
                        ),
                        count: None,
                    },
                ],
            });

        let texture_layout =
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("iced_wgpu::image texture atlas layout"),
                entries: &[wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float {
                            filterable: true,
                        },
                        view_dimension: wgpu::TextureViewDimension::D2Array,
                        multisampled: false,
                    },
                    count: None,
                }],
            });

        let layout =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("iced_wgpu::image pipeline layout"),
                bind_group_layouts: &[&constant_layout, &texture_layout],
                immediate_size: 0,
            });

        let shader =
            device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("iced_wgpu image shader"),
                source: wgpu::ShaderSource::Wgsl(std::borrow::Cow::Borrowed(
                    concat!(
                        include_str!("../shader/vertex.wgsl"),
                        "\n",
                        include_str!("../shader/image.wgsl"),
                    ),
                )),
            });

        let pipeline =
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("iced_wgpu::image pipeline"),
                layout: Some(&layout),
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vs_main"),
                    buffers: &[wgpu::VertexBufferLayout {
                        array_stride: mem::size_of::<Instance>() as u64,
                        step_mode: wgpu::VertexStepMode::Instance,
                        attributes: &wgpu::vertex_attr_array!(
                            // Center
                            0 => Float32x2,
                            // Clip bounds
                            1 => Float32x4,
                            // Border radius
                            2 => Float32x4,
                            // Tile
                            3 => Float32x4,
                            // Rotation
                            4 => Float32,
                            // Opacity
                            5 => Float32,
                            // Atlas position
                            6 => Float32x2,
                            // Atlas scale
                            7 => Float32x2,
                            // Layer
                            8 => Sint32,
                            // Snap
                            9 => Uint32,
                        ),
                    }],
                    compilation_options:
                        wgpu::PipelineCompilationOptions::default(),
                },
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some("fs_main"),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: Some(wgpu::BlendState {
                            color: wgpu::BlendComponent {
                                src_factor: wgpu::BlendFactor::SrcAlpha,
                                dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
                                operation: wgpu::BlendOperation::Add,
                            },
                            alpha: wgpu::BlendComponent {
                                src_factor: wgpu::BlendFactor::One,
                                dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
                                operation: wgpu::BlendOperation::Add,
                            },
                        }),
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                    compilation_options:
                        wgpu::PipelineCompilationOptions::default(),
                }),
                primitive: wgpu::PrimitiveState {
                    topology: wgpu::PrimitiveTopology::TriangleList,
                    front_face: wgpu::FrontFace::Cw,
                    ..Default::default()
                },
                depth_stencil: None,
                multisample: wgpu::MultisampleState {
                    count: 1,
                    mask: !0,
                    alpha_to_coverage_enabled: false,
                },
                multiview_mask: None,
                cache: None,
            });

        Pipeline {
            raw: pipeline,
            backend,
            nearest_sampler,
            linear_sampler,
            texture_layout,
            constant_layout,
        }
    }

    pub fn create_cache(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        shell: &Shell,
    ) -> Cache {
        Cache::new(
            device,
            queue,
            self.backend,
            self.texture_layout.clone(),
            shell,
        )
    }
}

pub struct State {
    layers: Vec<Layer>,
    prepare_layer: usize,
    nearest_instances: Vec<Instance>,
    linear_instances: Vec<Instance>,
    turning: Turning,
}

/// The images that turn, of every layer. Only they need to be uploaded again
/// to present the same layers at another instant.
struct Turning {
    instances: Vec<Instance>,
    /// The rotation each instance turns from, and how it turns.
    spins: Vec<(f32, Spin)>,
    buffer: Buffer<Instance>,
}

impl State {
    pub fn new(device: &wgpu::Device) -> Self {
        Self {
            layers: Vec::new(),
            prepare_layer: 0,
            nearest_instances: Vec::new(),
            linear_instances: Vec::new(),
            turning: Turning {
                instances: Vec::new(),
                spins: Vec::new(),
                buffer: Buffer::new(
                    device,
                    "iced_wgpu::image turning instance buffer",
                    Instance::INITIAL,
                    wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                ),
            },
        }
    }

    /// Forgets the images that turn, before the layers of a frame are
    /// prepared.
    pub fn begin(&mut self) {
        self.turning.instances.clear();
        self.turning.spins.clear();
    }

    /// Prepares the next layer of the frame. Returns where, for [`render`].
    ///
    /// [`render`]: Self::render
    pub fn prepare(
        &mut self,
        pipeline: &Pipeline,
        device: &wgpu::Device,
        belt: &mut wgpu::util::StagingBelt,
        encoder: &mut wgpu::CommandEncoder,
        cache: &mut Cache,
        images: &Batch,
        transformation: Transformation,
        scale: f32,
    ) -> usize {
        let index = self.prepare_layer;

        if self.layers.len() <= index {
            self.layers.push(Layer::new(
                device,
                &pipeline.constant_layout,
                &pipeline.nearest_sampler,
                &pipeline.linear_sampler,
            ));
        }

        let layer = &mut self.layers[index];
        layer.clear();

        for image in images {
            let kind = Kind::of(image);

            let instances = match kind {
                Kind::Nearest => &mut self.nearest_instances,
                Kind::Linear => &mut self.linear_instances,
                Kind::Turning => &mut self.turning.instances,
            };

            let start = instances.len();

            let atlas = match image {
                #[cfg(feature = "image")]
                Image::Raster {
                    image,
                    bounds,
                    clip_bounds,
                } => {
                    let Some((atlas_entry, bind_group)) = cache.upload_raster(
                        device,
                        encoder,
                        belt,
                        &image.handle,
                    ) else {
                        continue;
                    };

                    add_instances(
                        *bounds,
                        *clip_bounds,
                        image.border_radius,
                        f32::from(image.rotation),
                        image.opacity,
                        image.snap,
                        atlas_entry,
                        instances,
                    );

                    bind_group
                }
                #[cfg(not(feature = "image"))]
                Image::Raster { .. } => continue,

                #[cfg(feature = "svg")]
                Image::Vector {
                    svg,
                    bounds,
                    clip_bounds,
                } => {
                    let Some((atlas_entry, bind_group)) = cache.upload_vector(
                        device,
                        encoder,
                        belt,
                        &svg.handle,
                        svg.color,
                        bounds.size(),
                        scale,
                    ) else {
                        continue;
                    };

                    let rotation = f32::from(svg.rotation);
                    let is_aligned = kind == Kind::Nearest;

                    add_instances(
                        if is_aligned {
                            // Snapping each corner on its own makes a
                            // fractional extent one pixel short, which skips a
                            // row or column of texels.
                            pixel_aligned(*bounds, atlas_entry.size(), scale)
                        } else {
                            *bounds
                        },
                        *clip_bounds,
                        border::radius(0),
                        rotation,
                        svg.opacity,
                        is_aligned,
                        atlas_entry,
                        instances,
                    );

                    if let Some(spin) = svg.spin {
                        self.turning
                            .spins
                            .resize(instances.len(), (rotation, spin));
                    }

                    bind_group
                }
                #[cfg(not(feature = "svg"))]
                Image::Vector { .. } => continue,
            };

            layer.push(kind, atlas, start as u32..instances.len() as u32);
        }

        layer.prepare(
            device,
            encoder,
            belt,
            transformation,
            scale,
            &self.nearest_instances,
            &self.linear_instances,
        );

        self.nearest_instances.clear();
        self.linear_instances.clear();
        self.prepare_layer += 1;

        index
    }

    /// Uploads the images that turn as they are at an instant.
    pub fn turn(
        &mut self,
        device: &wgpu::Device,
        belt: &mut wgpu::util::StagingBelt,
        encoder: &mut wgpu::CommandEncoder,
        now: Instant,
    ) {
        let Turning {
            instances,
            spins,
            buffer,
        } = &mut self.turning;

        if instances.is_empty() {
            return;
        }

        for (instance, (rotation, spin)) in instances.iter_mut().zip(spins) {
            instance._rotation = *rotation + f32::from(spin.angle(now));
        }

        let _ = buffer.resize(device, instances.len());
        let _ = buffer.write(encoder, belt, 0, instances);
    }

    /// Whether the last frame prepared has an image that turns.
    pub fn is_turning(&self) -> bool {
        !self.turning.instances.is_empty()
    }

    /// Draws the images of a layer that `parts` has.
    pub fn render<'a>(
        &'a self,
        pipeline: &'a Pipeline,
        layer: usize,
        bounds: Rectangle<u32>,
        parts: Parts,
        render_pass: &mut wgpu::RenderPass<'a>,
    ) {
        if let Some(layer) = self.layers.get(layer) {
            render_pass.set_pipeline(&pipeline.raw);

            render_pass.set_scissor_rect(
                bounds.x,
                bounds.y,
                bounds.width,
                bounds.height,
            );

            layer.render(&self.turning.buffer, parts, render_pass);
        }
    }

    /// Ends a frame. Prepared layers keep their instances, so a frame that
    /// presents the same layers again can render them without preparing
    /// them; each is cleared when it is next prepared. Layers this frame
    /// left unused are cleared now, releasing their atlases.
    pub fn trim(&mut self) {
        for layer in &mut self.layers[self.prepare_layer..] {
            layer.clear();
        }

        self.prepare_layer = 0;
    }
}

#[derive(Debug)]
struct Layer {
    uniforms: wgpu::Buffer,
    instances: Buffer<Instance>,
    nearest: Vec<Group>,
    nearest_layout: wgpu::BindGroup,
    nearest_total: usize,
    linear: Vec<Group>,
    linear_layout: wgpu::BindGroup,
    linear_total: usize,
}

/// Instances of one kind in a row that are drawn from the same atlas.
#[derive(Debug)]
struct Group {
    kind: Kind,
    atlas: Arc<wgpu::BindGroup>,
    instances: Range<u32>,
}

impl Layer {
    fn new(
        device: &wgpu::Device,
        constant_layout: &wgpu::BindGroupLayout,
        nearest_sampler: &wgpu::Sampler,
        linear_sampler: &wgpu::Sampler,
    ) -> Self {
        let uniforms = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("iced_wgpu::image uniforms buffer"),
            size: mem::size_of::<Uniforms>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let instances = Buffer::new(
            device,
            "iced_wgpu::image instance buffer",
            Instance::INITIAL,
            wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
        );

        let nearest_layout =
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("iced_wgpu::image constants bind group"),
                layout: constant_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::Buffer(
                            wgpu::BufferBinding {
                                buffer: &uniforms,
                                offset: 0,
                                size: None,
                            },
                        ),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(
                            nearest_sampler,
                        ),
                    },
                ],
            });

        let linear_layout =
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("iced_wgpu::image constants bind group"),
                layout: constant_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::Buffer(
                            wgpu::BufferBinding {
                                buffer: &uniforms,
                                offset: 0,
                                size: None,
                            },
                        ),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(
                            linear_sampler,
                        ),
                    },
                ],
            });

        Self {
            uniforms,
            instances,
            nearest: Vec::new(),
            nearest_layout,
            nearest_total: 0,
            linear: Vec::new(),
            linear_layout,
            linear_total: 0,
        }
    }

    fn prepare(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        belt: &mut wgpu::util::StagingBelt,
        transformation: Transformation,
        scale_factor: f32,
        nearest: &[Instance],
        linear: &[Instance],
    ) {
        let uniforms = Uniforms {
            transform: transformation.into(),
            scale_factor,
            _padding: [0.0; 3],
        };

        let bytes = bytemuck::bytes_of(&uniforms);

        belt.write_buffer(
            encoder,
            &self.uniforms,
            0,
            (bytes.len() as u64).try_into().expect("Sized uniforms"),
        )
        .copy_from_slice(bytes);

        self.nearest_total = nearest.len();
        self.linear_total = linear.len();

        let _ = self
            .instances
            .resize(device, self.nearest_total + self.linear_total);

        let mut offset = 0;

        if !nearest.is_empty() {
            offset += self.instances.write(encoder, belt, 0, nearest);
        }

        if !linear.is_empty() {
            let _ = self.instances.write(encoder, belt, offset, linear);
        }
    }

    /// Has instances drawn from `atlas`, given where they are in the list of
    /// their kind.
    fn push(
        &mut self,
        kind: Kind,
        atlas: &Arc<wgpu::BindGroup>,
        instances: Range<u32>,
    ) {
        // An image without pixels has none.
        if instances.is_empty() {
            return;
        }

        let groups = match kind {
            Kind::Nearest => &mut self.nearest,
            Kind::Linear | Kind::Turning => &mut self.linear,
        };

        match groups.last_mut() {
            Some(last) if last.kind == kind && last.atlas == *atlas => {
                last.instances.end = instances.end;
            }
            _ => groups.push(Group {
                kind,
                atlas: Arc::clone(atlas),
                instances,
            }),
        }
    }

    fn render<'a>(
        &'a self,
        turning: &'a Buffer<Instance>,
        parts: Parts,
        render_pass: &mut wgpu::RenderPass<'a>,
    ) {
        let mut current = None;

        for group in self.nearest.iter().chain(&self.linear) {
            if !parts.contains(match group.kind {
                Kind::Nearest | Kind::Linear => Parts::IMAGES,
                Kind::Turning => Parts::TURNING,
            }) {
                continue;
            }

            if current != Some(group.kind) {
                current = Some(group.kind);

                let filtered = self.nearest_total + self.linear_total;
                let (layout, instances) = match group.kind {
                    Kind::Nearest => (
                        &self.nearest_layout,
                        self.instances.range(0, self.nearest_total),
                    ),
                    Kind::Linear => (
                        &self.linear_layout,
                        self.instances.range(self.nearest_total, filtered),
                    ),
                    Kind::Turning => (&self.linear_layout, turning.slice(..)),
                };

                render_pass.set_bind_group(0, layout, &[]);
                render_pass.set_vertex_buffer(0, instances);
            }

            render_pass.set_bind_group(1, group.atlas.as_ref(), &[]);
            render_pass.draw(0..6, group.instances.clone());
        }
    }

    fn clear(&mut self) {
        self.nearest.clear();
        self.nearest_total = 0;

        self.linear.clear();
        self.linear_total = 0;
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Zeroable, Pod)]
struct Instance {
    _center: [f32; 2],
    _clip_bounds: [f32; 4],
    _border_radius: [f32; 4],
    _tile: [f32; 4],
    _rotation: f32,
    _opacity: f32,
    _position_in_atlas: [f32; 2],
    _size_in_atlas: [f32; 2],
    _layer: u32,
    _snap: u32,
}

impl Instance {
    pub const INITIAL: usize = 20;
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Zeroable, Pod)]
struct Uniforms {
    transform: [f32; 16],
    scale_factor: f32,
    // Uniforms must be aligned to their largest member,
    // this uses a mat4x4<f32> which aligns to 16, so align to that
    _padding: [f32; 3],
}

/// The logical bounds whose physical extent is exactly `raster`, from the
/// physical pixel nearest to the top-left corner of `bounds`.
#[cfg(feature = "svg")]
fn pixel_aligned(
    bounds: Rectangle,
    raster: Size<u32>,
    scale: f32,
) -> Rectangle {
    Rectangle {
        x: (bounds.x * scale).round() / scale,
        y: (bounds.y * scale).round() / scale,
        width: raster.width as f32 / scale,
        height: raster.height as f32 / scale,
    }
}

fn add_instances(
    bounds: Rectangle,
    clip_bounds: Rectangle,
    border_radius: border::Radius,
    rotation: f32,
    opacity: f32,
    snap: bool,
    entry: &atlas::Entry,
    instances: &mut Vec<Instance>,
) {
    let center = [
        bounds.x + bounds.width / 2.0,
        bounds.y + bounds.height / 2.0,
    ];

    let clip_bounds = [
        clip_bounds.x,
        clip_bounds.y,
        clip_bounds.width,
        clip_bounds.height,
    ];

    let border_radius = border_radius.into();

    match entry {
        atlas::Entry::Contiguous(allocation) => {
            add_instance(
                center,
                clip_bounds,
                border_radius,
                [bounds.x, bounds.y, bounds.width, bounds.height],
                rotation,
                opacity,
                snap,
                allocation,
                instances,
            );
        }
        atlas::Entry::Fragmented { fragments, size } => {
            let scaling_x = bounds.width / size.width as f32;
            let scaling_y = bounds.height / size.height as f32;

            for fragment in fragments {
                let allocation = &fragment.allocation;
                let (fragment_x, fragment_y) = fragment.position;

                let Size {
                    width: fragment_width,
                    height: fragment_height,
                } = allocation.size();

                let tile = [
                    bounds.x + fragment_x as f32 * scaling_x,
                    bounds.y + fragment_y as f32 * scaling_y,
                    fragment_width as f32 * scaling_x,
                    fragment_height as f32 * scaling_y,
                ];

                add_instance(
                    center,
                    clip_bounds,
                    border_radius,
                    tile,
                    rotation,
                    opacity,
                    snap,
                    allocation,
                    instances,
                );
            }
        }
    }
}

#[inline]
fn add_instance(
    center: [f32; 2],
    clip_bounds: [f32; 4],
    border_radius: [f32; 4],
    tile: [f32; 4],
    rotation: f32,
    opacity: f32,
    snap: bool,
    allocation: &atlas::Allocation,
    instances: &mut Vec<Instance>,
) {
    let (x, y) = allocation.position();
    let Size { width, height } = allocation.size();
    let layer = allocation.layer();
    let atlas_size = allocation.atlas_size();

    let instance = Instance {
        _center: center,
        _clip_bounds: clip_bounds,
        _border_radius: border_radius,
        _tile: tile,
        _rotation: rotation,
        _opacity: opacity,
        _position_in_atlas: [
            x as f32 / atlas_size as f32,
            y as f32 / atlas_size as f32,
        ],
        _size_in_atlas: [
            width as f32 / atlas_size as f32,
            height as f32 / atlas_size as f32,
        ],
        _layer: layer as u32,
        _snap: snap as u32,
    };

    instances.push(instance);
}

#[cfg(all(test, feature = "svg"))]
mod tests {
    use super::pixel_aligned;
    use crate::core::{Rectangle, Size};

    #[test]
    fn an_upright_vector_covers_exactly_its_raster() {
        // A 14 px icon at 125% is 17.5 physical pixels, rasterized as 18.
        // Snapping its corners on their own gives 17 or 18 depending on where
        // it sits; aligned, it is always the raster's 18 from a whole pixel.
        for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
            for x in [0.0, 3.3, 7.6, 10.5] {
                let bounds =
                    Rectangle::new((x, x / 2.0).into(), Size::new(14.0, 14.0));
                let raster = Size::new(
                    (14.0 * scale as f32).ceil() as u32,
                    (14.0 * scale as f32).ceil() as u32,
                );
                let aligned = pixel_aligned(bounds, raster, scale);
                for (origin, extent, texels) in [
                    (aligned.x, aligned.width, raster.width),
                    (aligned.y, aligned.height, raster.height),
                ] {
                    let start = origin * scale;
                    assert!(
                        (start - start.round()).abs() < 1e-4,
                        "{scale} {x}"
                    );
                    let end = (origin + extent) * scale;
                    assert_eq!(
                        end.round() - start.round(),
                        texels as f32,
                        "{scale} {x}"
                    );
                }
                assert!((aligned.x * scale - bounds.x * scale).abs() <= 0.5);
            }
        }
    }
}
