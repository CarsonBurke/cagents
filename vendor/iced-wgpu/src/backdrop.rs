//! Draw images that turn over a picture of everything else in the window.
//!
//! A window at rest but for its spinners presents the same layers for each of
//! their steps, and drawing them again takes about as long as it did the first
//! time. So what stands still is drawn once, into a texture of the window's
//! size. A step copies that and draws only the images that turn.
//!
//! What lies above such an image, be it a menu or the text of its own layer, is
//! left out of the texture where the image may turn, and drawn there after it
//! in every step. That way each pixel is blended from the same primitives in
//! the same order as when the layers are simply drawn one after the other, and
//! nothing tells the two apart. [`plan`] finds out where that is possible.
use crate::core::{Rectangle, Size};

use std::mem;

#[cfg(all(test, feature = "image", feature = "svg"))]
mod tests;

bitflags::bitflags! {
    /// The kinds of primitives in a layer, in the order it draws them. Images
    /// that turn are drawn among the still ones that are filtered too.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Parts: u8 {
        const QUADS = 1;
        const MESHES = 1 << 1;
        const PRIMITIVES = 1 << 2;
        /// The images that stand still.
        const IMAGES = 1 << 3;
        /// The images that turn.
        const TURNING = 1 << 4;
        const TEXT = 1 << 5;
    }
}

/// Some whole pixels of a window, at least one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Region {
    left: u32,
    top: u32,
    right: u32,
    bottom: u32,
}

impl Region {
    /// How far the GPU's rounding may move an edge, and then some.
    const SLACK: f32 = 1.0 / 32.0;

    fn new(left: u32, top: u32, right: u32, bottom: u32) -> Option<Self> {
        (left < right && top < bottom).then_some(Self {
            left,
            top,
            right,
            bottom,
        })
    }

    /// The pixels of this region that something drawn within `bounds` may
    /// cover, which are those whose center lies within them.
    pub fn within(self, bounds: Rectangle) -> Option<Self> {
        let start = |start: f32| (start - 0.5 - Self::SLACK).ceil() as u32;
        let end = |start: f32, length: f32| match start + length {
            // Bounds without limits have no number for their end.
            end if end.is_nan() => u32::MAX,
            end => (end + 0.5 + Self::SLACK).floor() as u32,
        };

        Self::new(
            start(bounds.x).max(self.left),
            start(bounds.y).max(self.top),
            end(bounds.x, bounds.width).min(self.right),
            end(bounds.y, bounds.height).min(self.bottom),
        )
    }

    /// Whether something drawn within `bounds`, in physical pixels, may touch
    /// this region.
    pub fn meets(self, bounds: Rectangle) -> bool {
        // Written so that bounds without limits, whose end is not a number,
        // meet every region.
        let apart = bounds.x >= self.right as f32
            || bounds.y >= self.bottom as f32
            || bounds.x + bounds.width <= self.left as f32
            || bounds.y + bounds.height <= self.top as f32;

        !apart
    }

    fn intersection(self, other: Self) -> Option<Self> {
        Self::new(
            self.left.max(other.left),
            self.top.max(other.top),
            self.right.min(other.right),
            self.bottom.min(other.bottom),
        )
    }

    /// The smallest region that holds both.
    fn union(self, other: Self) -> Self {
        Self {
            left: self.left.min(other.left),
            top: self.top.min(other.top),
            right: self.right.max(other.right),
            bottom: self.bottom.max(other.bottom),
        }
    }

    /// This region but for `hole`: what is above, below, left and right of it.
    fn without(self, hole: Self) -> impl Iterator<Item = Self> {
        let parts = match self.intersection(hole) {
            Some(hole) => [
                Self::new(self.left, self.top, self.right, hole.top),
                Self::new(self.left, hole.bottom, self.right, self.bottom),
                Self::new(self.left, hole.top, hole.left, hole.bottom),
                Self::new(hole.right, hole.top, self.right, hole.bottom),
            ],
            None => [Some(self), None, None, None],
        };

        parts.into_iter().flatten()
    }
}

impl From<Rectangle<u32>> for Region {
    fn from(rectangle: Rectangle<u32>) -> Self {
        Self {
            left: rectangle.x,
            top: rectangle.y,
            right: rectangle.x + rectangle.width,
            bottom: rectangle.y + rectangle.height,
        }
    }
}

impl From<Region> for Rectangle<u32> {
    fn from(region: Region) -> Self {
        Self {
            x: region.left,
            y: region.top,
            width: region.right - region.left,
            height: region.bottom - region.top,
        }
    }
}

/// Some of what a layer draws, in some of its pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Piece {
    /// The layer, counting only those with pixels in the window.
    pub layer: usize,
    pub parts: Parts,
    pub region: Region,
}

/// How to draw a window whose images turn over a picture of the rest.
#[derive(Debug, PartialEq, Eq)]
pub struct Plan {
    /// What to draw once.
    pub still: Vec<Piece>,
    /// What to draw over that for every step: the images that turn, then what
    /// lies above them.
    pub turning: Vec<Piece>,
}

/// Works out how to draw the images that turn apart from the rest.
///
/// `layers` are the pixels of each layer, from the lowest up, and `turning`
/// has the layer of each image that turns and the pixels it may cover at any
/// angle. `above` answers what a layer draws in a region over such images
/// there: it is given their layer, then the one in question, which can be the
/// same one. It answers `None` if that can't be drawn on its own.
///
/// There is no plan then, nor where images of different layers may cover the
/// same pixels.
pub fn plan(
    layers: &[Region],
    turning: impl IntoIterator<Item = (usize, Region)>,
    above: impl Fn(usize, usize, Region) -> Option<Parts>,
) -> Option<Plan> {
    let mut regions: Vec<(usize, Region)> = Vec::new();

    for (layer, mut region) in turning {
        // No pixel is in two regions, so what is above can be drawn for one
        // after the other.
        while let Some(index) = regions
            .iter()
            .position(|(_, other)| other.intersection(region).is_some())
        {
            let (other, shared) = regions.swap_remove(index);

            if other != layer {
                return None;
            }

            region = region.union(shared);
        }

        regions.push((layer, region));
    }

    let mut covers = Vec::new();

    for &(below, region) in &regions {
        for (layer, bounds) in layers.iter().enumerate().skip(below) {
            let Some(region) = region.intersection(*bounds) else {
                continue;
            };

            let parts = above(below, layer, region)?;

            if !parts.is_empty() {
                covers.push(Piece {
                    layer,
                    parts,
                    region,
                });
            }
        }
    }

    let mut still: Vec<Piece> = Vec::with_capacity(layers.len());

    for (layer, bounds) in layers.iter().enumerate() {
        let holes: Vec<_> =
            covers.iter().filter(|cover| cover.layer == layer).collect();

        for parts in [Parts::QUADS, Parts::MESHES, Parts::IMAGES, Parts::TEXT] {
            let mut around = vec![*bounds];

            for hole in holes.iter().filter(|hole| hole.parts.contains(parts)) {
                around = around
                    .into_iter()
                    .flat_map(|region| region.without(hole.region))
                    .collect();
            }

            for region in around {
                match still.last_mut() {
                    Some(last)
                        if last.layer == layer && last.region == region =>
                    {
                        last.parts |= parts;
                    }
                    _ => still.push(Piece {
                        layer,
                        parts,
                        region,
                    }),
                }
            }
        }
    }

    let turning = (0..layers.len())
        .filter(|layer| regions.iter().any(|(other, _)| other == layer))
        .map(|layer| Piece {
            layer,
            parts: Parts::TURNING,
            region: layers[layer],
        })
        .chain(covers.iter().copied())
        .collect();

    Some(Plan { still, turning })
}

#[derive(Debug)]
pub struct Pipeline {
    raw: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    format: wgpu::TextureFormat,
}

impl Pipeline {
    pub fn new(device: &wgpu::Device, format: wgpu::TextureFormat) -> Self {
        let layout =
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("iced_wgpu::backdrop texture layout"),
                entries: &[wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float {
                            filterable: false,
                        },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                }],
            });

        let pipeline_layout =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("iced_wgpu::backdrop pipeline layout"),
                bind_group_layouts: &[&layout],
                immediate_size: 0,
            });

        let shader =
            device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("iced_wgpu backdrop shader"),
                source: wgpu::ShaderSource::Wgsl(std::borrow::Cow::Borrowed(
                    include_str!("shader/backdrop.wgsl"),
                )),
            });

        let raw =
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("iced_wgpu::backdrop pipeline"),
                layout: Some(&pipeline_layout),
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vs_main"),
                    buffers: &[],
                    compilation_options:
                        wgpu::PipelineCompilationOptions::default(),
                },
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some("fs_main"),
                    // A copy, its transparency included.
                    targets: &[Some(format.into())],
                    compilation_options:
                        wgpu::PipelineCompilationOptions::default(),
                }),
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                multiview_mask: None,
                cache: None,
            });

        Self {
            raw,
            layout,
            format,
        }
    }
}

/// What a renderer keeps from one frame to the next.
#[derive(Debug, Default)]
pub struct State {
    texture: Option<Texture>,
    content: Content,
    /// Whether the last frame presented the layers of the one before it.
    repeated: bool,
}

/// What the texture holds of the layers being presented.
#[derive(Debug, Default)]
enum Content {
    /// Nothing yet.
    #[default]
    Outdated,
    /// Nothing, as there is no plan to draw them apart.
    Refused,
    /// All that stands still, but for what these pieces draw over it.
    Still(Vec<Piece>),
}

#[derive(Debug)]
struct Texture {
    view: wgpu::TextureView,
    bind_group: wgpu::BindGroup,
    size: Size<u32>,
}

impl State {
    /// Begins a frame that presents new layers, or those of the last frame
    /// `again`. Returns whether what stands still in them is to be drawn into
    /// the texture now.
    ///
    /// That doesn't pay for layers presented only once, as while scrolling. So
    /// it is done when they are presented again, or at once if the ones before
    /// them were.
    pub fn begin(&mut self, again: bool) -> bool {
        let repeated = mem::replace(&mut self.repeated, again);

        if !again {
            self.content = Content::Outdated;
        }

        (again || repeated) && matches!(self.content, Content::Outdated)
    }

    /// Notes that there is no plan for these layers.
    pub fn refuse(&mut self) {
        self.content = Content::Refused;
        self.texture = None;
    }

    /// Makes sure that the texture has the size of the window, and returns it
    /// to be drawn on.
    pub fn target(
        &mut self,
        pipeline: &Pipeline,
        device: &wgpu::Device,
        size: Size<u32>,
    ) -> wgpu::TextureView {
        if let Some(texture) = &self.texture
            && texture.size == size
        {
            return texture.view.clone();
        }

        let view = device
            .create_texture(&wgpu::TextureDescriptor {
                label: Some("iced_wgpu::backdrop texture"),
                size: wgpu::Extent3d {
                    width: size.width,
                    height: size.height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: pipeline.format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            })
            .create_view(&wgpu::TextureViewDescriptor::default());

        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("iced_wgpu::backdrop texture bind group"),
            layout: &pipeline.layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&view),
            }],
        });

        self.texture = Some(Texture {
            view: view.clone(),
            bind_group,
            size,
        });

        view
    }

    /// Notes that the texture holds what stands still in these layers, but for
    /// what `turning` draws over it.
    pub fn keep(&mut self, turning: Vec<Piece>) {
        self.content = Content::Still(turning);
    }

    /// What to draw over the texture, if it holds these layers.
    pub fn turning(&self) -> Option<&[Piece]> {
        match &self.content {
            Content::Still(turning) => Some(turning),
            Content::Outdated | Content::Refused => None,
        }
    }

    /// Copies the texture onto the target of `render_pass`, which must have the
    /// same size.
    pub fn render(
        &self,
        pipeline: &Pipeline,
        render_pass: &mut wgpu::RenderPass<'_>,
    ) {
        if let Some(texture) = &self.texture {
            render_pass.set_pipeline(&pipeline.raw);
            render_pass.set_bind_group(0, &texture.bind_group, &[]);
            render_pass.draw(0..3, 0..1);
        }
    }
}
