use crate::core::alignment;
use crate::core::text::Alignment;
use crate::core::{Rectangle, Size, Transformation};
use crate::graphics::cache;
use crate::graphics::color;
use crate::graphics::text::cache::{self as text_cache, Cache as BufferCache};
use crate::graphics::text::{Editor, Paragraph, font_system, to_color};

use rustc_hash::FxHashMap;
use std::collections::hash_map;
use std::sync::atomic::{self, AtomicU64};
use std::sync::{self, Arc, RwLock};

pub use crate::graphics::Text;

const COLOR_MODE: cryoglyph::ColorMode = if color::GAMMA_CORRECTION {
    cryoglyph::ColorMode::Accurate
} else {
    cryoglyph::ColorMode::Web
};

pub type Batch = Vec<Item>;

#[derive(Debug)]
pub enum Item {
    Group {
        transformation: Transformation,
        text: Vec<Text>,
    },
    Cached {
        transformation: Transformation,
        cache: Cache,
    },
}

#[derive(Debug, Clone)]
pub struct Cache {
    id: Id,
    group: cache::Group,
    text: Arc<[Text]>,
    version: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Id(u64);

impl Cache {
    pub fn new(group: cache::Group, text: Vec<Text>) -> Option<Self> {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);

        if text.is_empty() {
            return None;
        }

        Some(Self {
            id: Id(NEXT_ID.fetch_add(1, atomic::Ordering::Relaxed)),
            group,
            text: Arc::from(text),
            version: 0,
        })
    }

    pub fn update(&mut self, text: Vec<Text>) {
        if self.text.is_empty() && text.is_empty() {
            return;
        }

        self.text = Arc::from(text);
        self.version += 1;
    }
}

struct Upload {
    renderer: cryoglyph::TextRenderer,
    buffer_cache: BufferCache,
    transformation: Transformation,
    version: usize,
    group_version: usize,
    /// Whether the atlas had room for all of it.
    fits: bool,
    text: sync::Weak<[Text]>,
    _atlas: sync::Weak<()>,
}

#[derive(Default)]
pub struct Storage {
    groups: FxHashMap<cache::Group, Group>,
    uploads: FxHashMap<Id, Upload>,
}

struct Group {
    atlas: cryoglyph::TextAtlas,
    version: usize,
    should_trim: bool,
    handle: Arc<()>, // Keeps track of active uploads
}

impl Storage {
    fn get(&self, cache: &Cache) -> Option<(&cryoglyph::TextAtlas, &Upload)> {
        if cache.text.is_empty() {
            return None;
        }

        self.groups
            .get(&cache.group)
            .map(|group| &group.atlas)
            .zip(self.uploads.get(&cache.id))
    }

    /// Returns whether the atlas had room for all of the text.
    fn prepare(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        viewport: &cryoglyph::Viewport,
        encoder: &mut wgpu::CommandEncoder,
        format: wgpu::TextureFormat,
        state: &cryoglyph::Cache,
        cache: &Cache,
        new_transformation: Transformation,
        bounds: Rectangle,
    ) -> bool {
        let group_count = self.groups.len();

        let group = self.groups.entry(cache.group).or_insert_with(|| {
            log::debug!(
                "New text atlas: {:?} (total: {})",
                cache.group,
                group_count + 1
            );

            Group {
                atlas: cryoglyph::TextAtlas::with_color_mode(
                    device, queue, state, format, COLOR_MODE,
                ),
                version: 0,
                should_trim: false,
                handle: Arc::new(()),
            }
        });

        match self.uploads.entry(cache.id) {
            hash_map::Entry::Occupied(entry) => {
                let upload = entry.into_mut();

                if upload.version != cache.version
                    || upload.group_version != group.version
                    || upload.transformation != new_transformation
                    || !upload.fits
                {
                    upload.fits = cache.text.is_empty()
                        || prepare(
                            device,
                            queue,
                            viewport,
                            encoder,
                            &mut upload.renderer,
                            &mut group.atlas,
                            &mut upload.buffer_cache,
                            &cache.text,
                            bounds,
                            new_transformation,
                        )
                        .is_ok();

                    // Only trim if glyphs have changed, or need the room
                    group.should_trim = group.should_trim
                        || upload.version != cache.version
                        || !upload.fits;

                    upload.text = Arc::downgrade(&cache.text);
                    upload.version = cache.version;
                    upload.group_version = group.version;
                    upload.transformation = new_transformation;

                    upload.buffer_cache.trim();
                }

                upload.fits
            }
            hash_map::Entry::Vacant(entry) => {
                let mut renderer = cryoglyph::TextRenderer::new(
                    &mut group.atlas,
                    device,
                    wgpu::MultisampleState::default(),
                    None,
                );

                let mut buffer_cache = BufferCache::new();

                let fits = cache.text.is_empty()
                    || prepare(
                        device,
                        queue,
                        viewport,
                        encoder,
                        &mut renderer,
                        &mut group.atlas,
                        &mut buffer_cache,
                        &cache.text,
                        bounds,
                        new_transformation,
                    )
                    .is_ok();

                let _ = entry.insert(Upload {
                    renderer,
                    buffer_cache,
                    transformation: new_transformation,
                    version: 0,
                    group_version: group.version,
                    fits,
                    text: Arc::downgrade(&cache.text),
                    _atlas: Arc::downgrade(&group.handle),
                });

                group.should_trim = cache.group.is_singleton() || !fits;

                log::debug!(
                    "New text upload: {} (total: {})",
                    cache.id.0,
                    self.uploads.len()
                );

                fits
            }
        }
    }

    pub fn trim(&mut self) {
        self.uploads
            .retain(|_id, upload| upload.text.strong_count() > 0);

        self.groups.retain(|id, group| {
            let active_uploads = Arc::weak_count(&group.handle);

            if active_uploads == 0 {
                log::debug!("Dropping text atlas: {id:?}");

                return false;
            }

            if group.should_trim {
                log::trace!("Trimming text atlas: {id:?}");

                group.atlas.trim();
                group.should_trim = false;

                // We only need to worry about glyph fighting
                // when the atlas may be shared by multiple
                // uploads.
                if !id.is_singleton() {
                    log::debug!(
                        "Invalidating text atlas: {id:?} \
                        (uploads: {active_uploads})"
                    );

                    group.version += 1;
                }
            }

            true
        });
    }
}

pub struct Viewport(cryoglyph::Viewport);

impl Viewport {
    pub fn update(&mut self, queue: &wgpu::Queue, resolution: Size<u32>) {
        self.0.update(
            queue,
            cryoglyph::Resolution {
                width: resolution.width,
                height: resolution.height,
            },
        );
    }
}

#[derive(Clone)]
pub struct Pipeline {
    format: wgpu::TextureFormat,
    cache: cryoglyph::Cache,
    atlas: Arc<RwLock<cryoglyph::TextAtlas>>,
}

impl Pipeline {
    pub fn new(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        format: wgpu::TextureFormat,
    ) -> Self {
        let cache = cryoglyph::Cache::new(device);
        let atlas = cryoglyph::TextAtlas::with_color_mode(
            device, queue, &cache, format, COLOR_MODE,
        );

        Pipeline {
            format,
            cache,
            atlas: Arc::new(RwLock::new(atlas)),
        }
    }

    pub fn create_viewport(&self, device: &wgpu::Device) -> Viewport {
        Viewport(cryoglyph::Viewport::new(device, &self.cache))
    }

    pub fn trim(&self) {
        self.atlas.write().expect("Write text atlas").trim();
    }

    /// Returns how many glyphs the shared atlas has evicted. Once a renderer
    /// has trimmed, the next prepare of any other may evict glyphs that the
    /// first is presenting again without preparing them.
    pub fn evictions(&self) -> u64 {
        self.atlas.read().expect("Read text atlas").evictions()
    }
}

#[derive(Default)]
pub struct State {
    renderers: Vec<cryoglyph::TextRenderer>,
    /// What each of `renderers` last prepared, while it may be reused.
    prepared: Vec<Option<Prepared>>,
    prepare_layer: usize,
    cache: BufferCache,
    storage: Storage,
}

/// The inputs of a group's last `prepare`. A frame that draws the same group
/// again, such as one that only turns a spinner elsewhere, reuses its glyphs
/// instead of walking every glyph of its text again.
struct Prepared {
    text: Vec<Text>,
    bounds: Rectangle,
    transformation: Transformation,
    resolution: cryoglyph::Resolution,
    /// The shaped cached text it drew, kept while the group is reused.
    cached: Vec<text_cache::KeyHash>,
}

impl Prepared {
    fn matches(
        &self,
        text: &[Text],
        bounds: Rectangle,
        transformation: Transformation,
        resolution: cryoglyph::Resolution,
    ) -> bool {
        self.bounds == bounds
            && self.transformation == transformation
            && self.resolution == resolution
            && self.text.len() == text.len()
            && self
                .text
                .iter()
                .zip(text)
                .all(|(old, new)| same_text(old, new))
    }
}

/// Whether `new` draws exactly what `old` drew. Paragraphs, editors and raw
/// buffers are compared by identity: they are replaced rather than changed in
/// place while a frame refers to them.
fn same_text(old: &Text, new: &Text) -> bool {
    match (old, new) {
        (
            Text::Paragraph {
                paragraph: old,
                position: old_position,
                color: old_color,
                clip_bounds: old_clip,
                transformation: old_transformation,
            },
            Text::Paragraph {
                paragraph: new,
                position,
                color,
                clip_bounds,
                transformation,
            },
        ) => {
            new.is_same_live(old)
                && (old_position, old_color, old_clip, old_transformation)
                    == (position, color, clip_bounds, transformation)
        }
        (
            Text::Editor {
                editor: old,
                position: old_position,
                color: old_color,
                clip_bounds: old_clip,
                transformation: old_transformation,
            },
            Text::Editor {
                editor: new,
                position,
                color,
                clip_bounds,
                transformation,
            },
        ) => {
            new.is_same_live(old)
                && (old_position, old_color, old_clip, old_transformation)
                    == (position, color, clip_bounds, transformation)
        }
        (Text::Cached { .. }, Text::Cached { .. }) => old == new,
        (
            Text::Raw {
                raw: old,
                transformation: old_transformation,
            },
            Text::Raw {
                raw: new,
                transformation,
            },
        ) => {
            new.buffer.strong_count() > 0
                && sync::Weak::ptr_eq(&old.buffer, &new.buffer)
                && (
                    old.position,
                    old.color,
                    old.clip_bounds,
                    old_transformation,
                ) == (
                    new.position,
                    new.color,
                    new.clip_bounds,
                    transformation,
                )
        }
        _ => false,
    }
}

impl State {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns whether the atlases had room for all of the text. What didn't
    /// fit isn't drawn as it should be, and has to be prepared again.
    pub fn prepare(
        &mut self,
        pipeline: &Pipeline,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        viewport: &Viewport,
        encoder: &mut wgpu::CommandEncoder,
        batch: &Batch,
        layer_bounds: Rectangle,
        layer_transformation: Transformation,
    ) -> bool {
        let mut atlas = pipeline.atlas.write().expect("Write to text atlas");
        let mut fits = true;

        for item in batch {
            match item {
                Item::Group {
                    transformation,
                    text,
                } => {
                    if self.renderers.len() <= self.prepare_layer {
                        self.renderers.push(cryoglyph::TextRenderer::new(
                            &mut atlas,
                            device,
                            wgpu::MultisampleState::default(),
                            None,
                        ));
                        self.prepared.push(None);
                    }

                    let renderer = &mut self.renderers[self.prepare_layer];
                    let prepared = &mut self.prepared[self.prepare_layer];
                    let bounds = layer_bounds * layer_transformation;
                    let transformation = layer_transformation * *transformation;
                    let resolution = viewport.0.resolution();

                    if let Some(prepared) =
                        prepared.as_ref().filter(|prepared| {
                            prepared.matches(
                                text,
                                bounds,
                                transformation,
                                resolution,
                            )
                        })
                        && renderer.reuse(&mut atlas)
                    {
                        for &key in &prepared.cached {
                            self.cache.keep(key);
                        }

                        self.prepare_layer += 1;
                        continue;
                    }

                    *prepared = match prepare(
                        device,
                        queue,
                        &viewport.0,
                        encoder,
                        renderer,
                        &mut atlas,
                        &mut self.cache,
                        text,
                        bounds,
                        transformation,
                    ) {
                        Ok(cached) => Some(Prepared {
                            text: text.clone(),
                            bounds,
                            transformation,
                            resolution,
                            cached,
                        }),
                        Err(cryoglyph::PrepareError::AtlasFull) => {
                            // If the atlas cannot grow, then all bets are off.
                            // Instead of panicking, we will just pray that the result
                            // will be somewhat readable...
                            fits = false;
                            None
                        }
                    };

                    // `render` counts every group, also one that didn't fit.
                    self.prepare_layer += 1;
                }
                Item::Cached {
                    transformation,
                    cache,
                } => {
                    fits &= self.storage.prepare(
                        device,
                        queue,
                        &viewport.0,
                        encoder,
                        pipeline.format,
                        &pipeline.cache,
                        cache,
                        layer_transformation * *transformation,
                        layer_bounds * layer_transformation,
                    );
                }
            }
        }

        fits
    }

    pub fn render<'a>(
        &'a self,
        pipeline: &'a Pipeline,
        viewport: &'a Viewport,
        start: usize,
        batch: &'a Batch,
        bounds: Rectangle<u32>,
        render_pass: &mut wgpu::RenderPass<'a>,
    ) -> usize {
        let atlas = pipeline.atlas.read().expect("Read text atlas");
        let mut layer_count = 0;

        render_pass.set_scissor_rect(
            bounds.x,
            bounds.y,
            bounds.width,
            bounds.height,
        );

        for item in batch {
            match item {
                Item::Group { .. } => {
                    let renderer = &self.renderers[start + layer_count];

                    renderer
                        .render(&atlas, &viewport.0, render_pass)
                        .expect("Render text");

                    layer_count += 1;
                }
                Item::Cached { cache, .. } => {
                    if let Some((atlas, upload)) = self.storage.get(cache) {
                        upload
                            .renderer
                            .render(atlas, &viewport.0, render_pass)
                            .expect("Render cached text");
                    }
                }
            }
        }

        layer_count
    }

    pub fn trim(&mut self) {
        self.cache.trim();
        self.storage.trim();

        // Release what renderers left unused this frame last prepared.
        for prepared in &mut self.prepared[self.prepare_layer..] {
            *prepared = None;
        }

        self.prepare_layer = 0;
    }
}

fn prepare(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    viewport: &cryoglyph::Viewport,
    encoder: &mut wgpu::CommandEncoder,
    renderer: &mut cryoglyph::TextRenderer,
    atlas: &mut cryoglyph::TextAtlas,
    buffer_cache: &mut BufferCache,
    sections: &[Text],
    layer_bounds: Rectangle,
    layer_transformation: Transformation,
) -> Result<Vec<text_cache::KeyHash>, cryoglyph::PrepareError> {
    let mut font_system = font_system().write().expect("Write font system");
    let font_system = font_system.raw();

    enum Allocation {
        Paragraph(Paragraph),
        Editor(Editor),
        Cache(text_cache::KeyHash),
        Raw(Arc<cryoglyph::Buffer>),
    }

    let allocations: Vec<_> = sections
        .iter()
        .map(|section| match section {
            Text::Paragraph { paragraph, .. } => {
                paragraph.upgrade().map(Allocation::Paragraph)
            }
            Text::Editor { editor, .. } => {
                editor.upgrade().map(Allocation::Editor)
            }
            Text::Cached {
                content,
                bounds,
                size,
                line_height,
                font,
                shaping,
                align_x,
                ..
            } => {
                let (key, _) = buffer_cache.allocate(
                    font_system,
                    text_cache::Key {
                        content,
                        size: f32::from(*size),
                        line_height: f32::from(*line_height),
                        font: *font,
                        align_x: *align_x,
                        bounds: Size {
                            width: bounds.width,
                            height: bounds.height,
                        },
                        shaping: *shaping,
                    },
                );

                Some(Allocation::Cache(key))
            }
            Text::Raw { raw, .. } => raw.buffer.upgrade().map(Allocation::Raw),
        })
        .collect();

    let cached = allocations
        .iter()
        .filter_map(|allocation| match allocation {
            Some(Allocation::Cache(key)) => Some(*key),
            _ => None,
        })
        .collect();

    let text_areas = sections.iter().zip(allocations.iter()).filter_map(
        |(section, allocation)| {
            let (buffer, position, color, clip_bounds, transformation) =
                match section {
                    Text::Paragraph {
                        position,
                        color,
                        clip_bounds,
                        transformation,
                        ..
                    } => {
                        let Some(Allocation::Paragraph(paragraph)) = allocation
                        else {
                            return None;
                        };

                        (
                            paragraph.buffer(),
                            *position,
                            *color,
                            *clip_bounds,
                            *transformation,
                        )
                    }
                    Text::Editor {
                        position,
                        color,
                        clip_bounds,
                        transformation,
                        ..
                    } => {
                        let Some(Allocation::Editor(editor)) = allocation
                        else {
                            return None;
                        };

                        (
                            editor.buffer(),
                            *position,
                            *color,
                            *clip_bounds,
                            *transformation,
                        )
                    }
                    Text::Cached {
                        bounds,
                        align_x,
                        align_y,
                        color,
                        clip_bounds,
                        ..
                    } => {
                        let Some(Allocation::Cache(key)) = allocation else {
                            return None;
                        };

                        let entry =
                            buffer_cache.get(key).expect("Get cached buffer");

                        let mut position = bounds.position();

                        position.x = match align_x {
                            Alignment::Default
                            | Alignment::Left
                            | Alignment::Justified => position.x,
                            Alignment::Center => {
                                position.x - entry.min_bounds.width / 2.0
                            }
                            Alignment::Right => {
                                position.x - entry.min_bounds.width
                            }
                        };

                        position.y = match align_y {
                            alignment::Vertical::Top => position.y,
                            alignment::Vertical::Center => {
                                position.y - entry.min_bounds.height / 2.0
                            }
                            alignment::Vertical::Bottom => {
                                position.y - entry.min_bounds.height
                            }
                        };

                        (
                            &entry.buffer,
                            position,
                            *color,
                            *clip_bounds,
                            Transformation::IDENTITY,
                        )
                    }
                    Text::Raw {
                        raw,
                        transformation,
                    } => {
                        let Some(Allocation::Raw(buffer)) = allocation else {
                            return None;
                        };

                        (
                            buffer.as_ref(),
                            raw.position,
                            raw.color,
                            raw.clip_bounds,
                            *transformation,
                        )
                    }
                };

            let position = position * transformation * layer_transformation;

            let clip_bounds = layer_bounds.intersection(
                &(clip_bounds * transformation * layer_transformation),
            )?;

            Some(cryoglyph::TextArea {
                // cagents: an editor's overscan is drawn too.
                text: buffer.draw_runs(),
                left: position.x,
                top: position.y,
                scale: transformation.scale_factor()
                    * layer_transformation.scale_factor(),
                bounds: cryoglyph::TextBounds {
                    left: clip_bounds.x.round() as i32,
                    top: clip_bounds.y.round() as i32,
                    right: (clip_bounds.x + clip_bounds.width).round() as i32,
                    bottom: (clip_bounds.y + clip_bounds.height).round() as i32,
                },
                default_color: to_color(color),
            })
        },
    );

    renderer
        .prepare(
            device,
            queue,
            encoder,
            font_system,
            atlas,
            viewport,
            text_areas,
            &mut cryoglyph::SwashCache::new(),
        )
        .map(|()| cached)
}

#[cfg(test)]
mod tests {
    use crate::core::alignment;
    use crate::core::text::{
        Alignment, Ellipsize, LineHeight, Renderer as _, Shaping, Wrapping,
    };
    use crate::core::{
        Color, Font, Pixels, Point, Rectangle, Renderer as _, Size, Text,
    };
    use crate::graphics::{Shell, Viewport};
    use crate::{Engine, Renderer};

    use std::future::Future;
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    const SIZE: u32 = 128;

    /// Native wgpu resolves these futures when they are first polled.
    fn ready<T>(future: impl Future<Output = T>) -> T {
        let mut future = pin!(future);
        let mut context = Context::from_waker(Waker::noop());

        loop {
            if let Poll::Ready(value) = future.as_mut().poll(&mut context) {
                return value;
            }
        }
    }

    /// The renderers of a window and of a dialog over it, which share an
    /// engine, or `None` without an adapter.
    fn window_and_dialog(
        required_limits: wgpu::Limits,
    ) -> Option<[Renderer; 2]> {
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
            backends: wgpu::Backends::from_env()
                .unwrap_or(wgpu::Backends::PRIMARY | wgpu::Backends::GL),
            ..Default::default()
        });
        let adapter = ready(
            instance.request_adapter(&wgpu::RequestAdapterOptions::default()),
        )
        .ok()?;
        let (device, queue) =
            ready(adapter.request_device(&wgpu::DeviceDescriptor {
                required_limits,
                ..Default::default()
            }))
            .ok()?;
        let engine = Engine::new(
            &adapter,
            device,
            queue,
            wgpu::TextureFormat::Rgba8UnormSrgb,
            None,
            Shell::headless(),
        );

        Some(
            [engine.clone(), engine].map(|engine| {
                Renderer::new(engine, Font::DEFAULT, Pixels(16.0))
            }),
        )
    }

    fn write(renderer: &mut Renderer, content: &str, size: f32) {
        let bounds = Rectangle::with_size(Size::new(SIZE as f32, SIZE as f32));

        renderer.reset(bounds);
        fill(renderer, content, size);
    }

    fn fill(renderer: &mut Renderer, content: &str, size: f32) {
        let bounds = Rectangle::with_size(Size::new(SIZE as f32, SIZE as f32));

        renderer.fill_text(
            Text {
                content: content.to_owned(),
                bounds: bounds.size(),
                size: Pixels(size),
                line_height: LineHeight::default(),
                font: Font::DEFAULT,
                align_x: Alignment::Left,
                align_y: alignment::Vertical::Top,
                shaping: Shaping::Advanced,
                wrapping: Wrapping::None,
                ellipsize: Ellipsize::None,
            },
            Point::ORIGIN,
            Color::WHITE,
            bounds,
        );
    }

    #[test]
    fn a_window_and_its_dialog_both_present_unchanged_layers_again() {
        let _gpu = crate::gpu_test();
        let Some([mut window, mut dialog]) =
            window_and_dialog(wgpu::Limits::default())
        else {
            eprintln!("skipped: no wgpu adapter to render with");
            return;
        };
        let viewport = Viewport::with_physical_size(Size::new(SIZE, SIZE), 1.0);

        write(&mut window, "Working", 16.0);
        write(&mut dialog, "Checking", 16.0);
        let shown = window.screenshot(&viewport, Color::BLACK);
        let _ = dialog.screenshot(&viewport, Color::BLACK);
        assert!(shown.chunks(4).any(|pixel| pixel[0] > 0), "no text drawn");

        // As both do while each turns a spinner. A frame prepared in full
        // would note what had changed since the last.
        let prepared = [window.prepared, dialog.prepared];
        for _ in 0..2 {
            let _ = window.screenshot(&viewport, Color::BLACK);
            let _ = dialog.screenshot(&viewport, Color::BLACK);
        }
        assert_eq!([window.prepared, dialog.prepared], prepared);

        // Text that takes the place of the window's in the atlas has the
        // window prepare its own again.
        for size in 40..60 {
            write(&mut dialog, "abcdefghijklmnopqrstuvwxyz", size as f32);
            let _ = dialog.screenshot(&viewport, Color::BLACK);
        }
        assert!(
            window.screenshot(&viewport, Color::BLACK) == shown,
            "the window's text is drawn from glyphs that are gone"
        );
        assert_ne!(window.prepared, prepared[0], "nothing was evicted");
    }

    #[test]
    fn a_frame_whose_text_did_not_fit_is_prepared_again() {
        let _gpu = crate::gpu_test();
        // The atlas grows no further than a texture may.
        let Some([mut window, mut dialog]) = window_and_dialog(wgpu::Limits {
            max_texture_dimension_2d: 2048,
            ..wgpu::Limits::default()
        }) else {
            eprintln!("skipped: no wgpu adapter to render with");
            return;
        };
        let viewport = Viewport::with_physical_size(Size::new(SIZE, SIZE), 1.0);

        write(&mut dialog, "Working", 16.0);
        let shown = dialog.screenshot(&viewport, Color::BLACK);
        assert!(dialog.prepared.is_some());

        // More text follows the text that doesn't fit.
        write(
            &mut window,
            "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz",
            800.0,
        );
        let bounds = Rectangle::with_size(Size::new(SIZE as f32, SIZE as f32));
        window.with_layer(bounds, |window| fill(window, "Working", 16.0));
        let _ = window.screenshot(&viewport, Color::BLACK);
        assert_eq!(window.prepared, None, "a frame that didn't fit is kept");

        write(&mut window, "Working", 16.0);
        assert!(window.screenshot(&viewport, Color::BLACK) == shown);
        assert!(window.prepared.is_some());
    }
}
