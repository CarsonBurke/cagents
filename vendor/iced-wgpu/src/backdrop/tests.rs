use super::{Parts, Piece, Plan, Region, State, plan};
use crate::core::time::{Duration, Instant};
use crate::core::{
    Background, Color, Point, Radians, Rectangle, Shadow, Size, Transformation,
    Vector, border, gradient, image, renderer, svg,
};
use crate::graphics::{Viewport, cache};
use crate::primitive::{self, Primitive};

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};

fn rectangle(x: f32, y: f32, width: f32, height: f32) -> Rectangle {
    Rectangle::new(Point::new(x, y), Size::new(width, height))
}

const fn region(left: u32, top: u32, right: u32, bottom: u32) -> Region {
    Region {
        left,
        top,
        right,
        bottom,
    }
}

fn piece(layer: usize, parts: Parts, region: Region) -> Piece {
    Piece {
        layer,
        parts,
        region,
    }
}

const WHOLE: Region = region(0, 0, 100, 100);

/// All that a layer draws but for the images that turn.
const STILL: Parts = Parts::QUADS
    .union(Parts::MESHES)
    .union(Parts::IMAGES)
    .union(Parts::TEXT);

#[test]
fn a_region_holds_the_pixels_whose_center_may_be_drawn() {
    let drawn = |start: f32, end: f32| {
        WHOLE
            .within(rectangle(start, 0.0, end - start, 1.0))
            .map(|region| (region.left, region.right))
    };

    assert_eq!(drawn(1.0, 3.0), Some((1, 3)));
    assert_eq!(drawn(1.6, 2.6), Some((2, 3)));
    assert_eq!(drawn(1.6, 2.4), None);
    // With a center on each edge, rounding decides whether they are drawn.
    assert_eq!(drawn(1.5, 3.5), Some((1, 4)));
    // Nothing is drawn outside of the region it starts from.
    assert_eq!(drawn(-5.0, 1.0), Some((0, 1)));
    assert_eq!(drawn(98.0, 120.0), Some((98, 100)));
    assert_eq!(drawn(-5.0, -1.0), None);
    assert_eq!(WHOLE.within(Rectangle::INFINITE), Some(WHOLE));
}

#[test]
fn a_region_meets_what_reaches_into_it() {
    let icon = region(20, 20, 30, 30);

    assert!(icon.meets(rectangle(29.5, 0.0, 9.0, 90.0)));
    assert!(icon.meets(Rectangle::INFINITE));
    assert!(!icon.meets(rectangle(30.0, 0.0, 9.0, 90.0)));
    assert!(!icon.meets(rectangle(0.0, 0.0, 90.0, 20.0)));
}

#[test]
fn layers_stand_still_whole_where_nothing_lies_above() {
    let row = region(10, 10, 50, 50);
    let icon = region(20, 20, 30, 30);

    assert_eq!(
        plan(&[WHOLE, row], [(1, icon)], |_, _, _| Some(Parts::empty())),
        Some(Plan {
            still: vec![piece(0, STILL, WHOLE), piece(1, STILL, row)],
            turning: vec![piece(1, Parts::TURNING, row)],
        })
    );
}

#[test]
fn what_lies_above_is_drawn_around_the_icon_and_then_over_it() {
    let icon = region(20, 20, 30, 30);
    let menu = region(25, 0, 100, 100);

    let plan = plan(&[WHOLE, menu], [(0, icon)], |below, layer, region| {
        assert_eq!(below, 0);

        match layer {
            0 => {
                assert_eq!(region, icon);
                Some(Parts::TEXT)
            }
            _ => {
                assert_eq!(region, self::region(25, 20, 30, 30));
                Some(Parts::QUADS)
            }
        }
    });

    assert_eq!(
        plan,
        Some(Plan {
            still: vec![
                piece(0, STILL - Parts::TEXT, WHOLE),
                piece(0, Parts::TEXT, region(0, 0, 100, 20)),
                piece(0, Parts::TEXT, region(0, 30, 100, 100)),
                piece(0, Parts::TEXT, region(0, 20, 20, 30)),
                piece(0, Parts::TEXT, region(30, 20, 100, 30)),
                piece(1, Parts::QUADS, region(25, 0, 100, 20)),
                piece(1, Parts::QUADS, region(25, 30, 100, 100)),
                piece(1, Parts::QUADS, region(30, 20, 100, 30)),
                piece(1, STILL - Parts::QUADS, menu),
            ],
            turning: vec![
                piece(0, Parts::TURNING, WHOLE),
                piece(0, Parts::TEXT, icon),
                piece(1, Parts::QUADS, region(25, 20, 30, 30)),
            ],
        })
    );
}

#[test]
fn icons_of_one_layer_that_share_pixels_are_covered_once() {
    let icons = [
        (0, region(10, 10, 20, 20)),
        (0, region(40, 10, 50, 20)),
        (0, region(18, 18, 42, 30)),
    ];

    let plan = plan(&[WHOLE], icons, |_, _, _| Some(Parts::TEXT)).unwrap();

    assert_eq!(
        plan.turning,
        [
            piece(0, Parts::TURNING, WHOLE),
            piece(0, Parts::TEXT, region(10, 10, 50, 30)),
        ]
    );
}

#[test]
fn there_is_no_plan_where_the_order_can_not_be_kept() {
    let icon = region(20, 20, 30, 30);
    let beside = region(30, 20, 40, 30);
    let layers = [WHOLE, WHOLE];
    let nothing = |_, _, _| Some(Parts::empty());

    assert!(plan(&layers, [(0, icon), (1, beside)], nothing).is_some());
    assert!(plan(&layers, [(0, icon), (1, icon)], nothing).is_none());
    assert!(plan(&layers, [(0, icon)], |_, _, _| None).is_none());
}

#[test]
fn layers_are_kept_once_they_are_presented_again() {
    let mut state = State::default();

    // Presented once each, as while scrolling.
    assert!(!state.begin(false));
    assert!(!state.begin(false));

    assert!(state.begin(true));
    state.keep(Vec::new());
    assert!(!state.begin(true));
    assert!(state.turning().is_some());

    // The next are likely to be presented again too, until they aren't.
    assert!(state.begin(false));
    assert!(state.turning().is_none());
    state.keep(Vec::new());
    assert!(!state.begin(false));
    assert!(state.turning().is_none());

    // There is no plan for these, and won't be before they change.
    assert!(state.begin(true));
    state.refuse();
    assert!(!state.begin(true));
    assert!(state.begin(false));
}

/// A pseudorandom number generator, so that a failing scene can be drawn
/// again from its seed.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, limit: u64) -> u64 {
        (self.next() >> 16) % limit
    }

    /// A coordinate on a whole, half or arbitrary logical pixel.
    fn coordinate(&mut self, limit: f32) -> f32 {
        let value = self.below(10_000) as f32 / 10_000.0 * limit;

        match self.below(3) {
            0 => value.round(),
            1 => (value * 2.0).round() / 2.0,
            _ => value,
        }
    }

    fn color(&mut self) -> Color {
        let mut channel = || self.below(256) as f32 / 255.0;

        Color::from_rgba(channel(), channel(), channel(), 0.6)
    }

    /// Bounds that mostly lie within `outer`.
    fn within(&mut self, outer: Rectangle) -> Rectangle {
        let x = self.coordinate(outer.width);
        let y = self.coordinate(outer.height);
        let room = if self.below(4) == 0 { 20.0 } else { 0.0 };

        rectangle(
            outer.x + x,
            outer.y + y,
            self.coordinate(outer.width - x + room).max(1.0),
            self.coordinate(outer.height - y + room).max(1.0),
        )
    }
}

/// What a scene draws, in order.
#[derive(Debug, Clone)]
enum Draw {
    Quad(renderer::Quad, Background),
    /// A mesh, whether it is clipped to its bounds, and whether it comes from
    /// a cache.
    Mesh(Rectangle, Color, bool, bool),
    Icon(Icon),
    Image(Rectangle, image::FilterMethod, f32, bool),
    /// A text, and whether it comes from a cache.
    Text(Rectangle, Rectangle, Color, f32, bool),
    Layer(Rectangle, Vec<Draw>),
}

#[derive(Debug, Clone, Copy)]
struct Icon {
    bounds: Rectangle,
    clip_bounds: Rectangle,
    color: Color,
    rotation: f32,
    turns: bool,
}

fn scene(random: &mut Random, bounds: Rectangle, depth: usize) -> Vec<Draw> {
    (0..1 + random.below(5))
        .map(|_| {
            let at = random.within(bounds);
            let color = random.color();

            match random.below(if depth < 3 { 26 } else { 16 }) {
                0..=3 => Draw::Quad(
                    renderer::Quad {
                        bounds: at,
                        border: border::rounded(random.below(6) as f32)
                            .width(random.below(3) as f32)
                            .color(random.color()),
                        shadow: if random.below(4) == 0 {
                            Shadow {
                                color: random.color(),
                                offset: Vector::new(1.0, -2.0),
                                blur_radius: random.below(5) as f32,
                            }
                        } else {
                            Shadow::default()
                        },
                        snap: random.below(3) > 0,
                    },
                    if random.below(4) == 0 {
                        gradient::Linear::new(Radians(0.5))
                            .add_stop(0.0, color)
                            .add_stop(1.0, random.color())
                            .into()
                    } else {
                        color.into()
                    },
                ),
                4 => Draw::Mesh(
                    at,
                    color,
                    random.below(8) > 0,
                    random.below(2) == 0,
                ),
                5..=8 => {
                    let side = at.width.min(at.height).min(16.0);
                    let bounds = rectangle(at.x, at.y, side, side);

                    Draw::Icon(Icon {
                        bounds,
                        clip_bounds: if random.below(3) == 0 {
                            random.within(bounds)
                        } else {
                            bounds
                        },
                        color,
                        rotation: if random.below(3) == 0 { 0.7 } else { 0.0 },
                        turns: random.below(2) == 0,
                    })
                }
                9..=10 => Draw::Image(
                    at,
                    if random.below(2) == 0 {
                        image::FilterMethod::Nearest
                    } else {
                        image::FilterMethod::Linear
                    },
                    if random.below(4) == 0 { 0.4 } else { 0.0 },
                    random.below(2) == 0,
                ),
                11..=15 => {
                    let clip = if random.below(3) == 0 { bounds } else { at };
                    let size = 8.0 + random.below(12) as f32;

                    Draw::Text(at, clip, color, size, random.below(3) == 0)
                }
                _ => Draw::Layer(at, scene(random, at, depth + 1)),
            }
        })
        .collect()
}

fn draw(renderer: &mut crate::Renderer, scene: &[Draw]) {
    use crate::core::image::Renderer as _;
    use crate::core::svg::Renderer as _;
    use crate::core::text::{self, Renderer as _};
    use crate::core::{Font, Pixels, Renderer as _, alignment};
    use crate::graphics::mesh::{
        self, Indexed, Mesh, Renderer as _, SolidVertex2D,
    };

    for draw_ in scene {
        match draw_ {
            Draw::Quad(quad, background) => {
                renderer.fill_quad(*quad, *background);
            }
            Draw::Mesh(at, color, is_clipped, is_cached) => {
                let mesh = Mesh::Solid {
                    buffers: Indexed {
                        vertices: [(0.0, 0.0), (1.0, 0.2), (0.3, 1.0)]
                            .map(|(x, y)| SolidVertex2D {
                                position: [
                                    at.x + x * at.width,
                                    at.y + y * at.height,
                                ],
                                color: crate::graphics::color::pack(*color),
                            })
                            .to_vec(),
                        indices: vec![0, 1, 2],
                    },
                    transformation: Transformation::IDENTITY,
                    clip_bounds: if *is_clipped {
                        *at
                    } else {
                        Rectangle::INFINITE
                    },
                };

                if *is_cached {
                    renderer
                        .draw_mesh_cache(mesh::Cache::new(Arc::from([mesh])));
                } else {
                    renderer.draw_mesh(mesh);
                }
            }
            Draw::Icon(icon) => renderer.draw_svg(
                svg::Svg::new(svg::Handle::from_memory(ICON))
                    .color(icon.color)
                    .rotation(Radians(icon.rotation))
                    .spin(icon.turns.then(|| svg::Spin {
                        since: *SINCE,
                        period: Duration::from_secs(1),
                    })),
                icon.bounds,
                icon.clip_bounds,
            ),
            Draw::Image(at, filter, rotation, snap) => renderer.draw_image(
                image::Image::new(PICTURE.clone())
                    .filter_method(*filter)
                    .rotation(Radians(*rotation))
                    .snap(*snap),
                *at,
                *at,
            ),
            Draw::Text(at, clip, color, size, is_cached) => {
                let text = text::Text {
                    content: String::from("Wj\nfg"),
                    bounds: at.size(),
                    size: Pixels(*size),
                    line_height: text::LineHeight::default(),
                    font: Font::DEFAULT,
                    align_x: text::Alignment::Left,
                    align_y: alignment::Vertical::Top,
                    shaping: text::Shaping::Basic,
                    wrapping: text::Wrapping::None,
                    ellipsize: text::Ellipsize::None,
                };

                if *is_cached {
                    let text = crate::graphics::Text::Cached {
                        content: text.content,
                        bounds: *at,
                        color: *color,
                        size: text.size,
                        line_height: text.line_height.to_absolute(text.size),
                        font: text.font,
                        align_x: text.align_x,
                        align_y: text.align_y,
                        shaping: text.shaping,
                        clip_bounds: *clip,
                    };
                    let cache = crate::text::Cache::new(*CACHES, vec![text])
                        .expect("The cache holds a text");

                    let (layer, transformation) = renderer.layers.current_mut();
                    layer.draw_text_cache(cache, transformation);
                } else {
                    renderer.fill_text(text, at.position(), *color, *clip);
                }
            }
            Draw::Layer(at, inner) => {
                renderer.with_layer(*at, |renderer| draw(renderer, inner));
            }
        }
    }
}

/// When the icons that turn are upright.
static SINCE: LazyLock<Instant> = LazyLock::new(Instant::now);

/// Shared by every frame: a handle of its own would get another place in the
/// atlas, and a sample halfway between two texels then rounds to either.
static PICTURE: LazyLock<image::Handle> = LazyLock::new(|| {
    image::Handle::from_rgba(
        2,
        2,
        vec![
            200, 30, 30, 160, 30, 200, 30, 160, 30, 30, 200, 160, 200, 200, 30,
            160,
        ],
    )
});

/// Texts from a cache have an atlas of their own for each group of caches.
static CACHES: LazyLock<cache::Group> = LazyLock::new(cache::Group::unique);

const ICON: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><circle cx="8" cy="8" r="7"/><path d="M0 0h6v6H0z"/></svg>"#;

/// Every scene that leaves out one draw of this one, or replaces a layer by
/// what it draws.
fn smaller(scene: &[Draw]) -> Vec<Vec<Draw>> {
    let mut scenes = Vec::new();

    for (index, draw) in scene.iter().enumerate() {
        let with = |replacement: Vec<Draw>| {
            let mut scene = scene.to_vec();
            let _ = scene.splice(index..=index, replacement);
            scene
        };

        scenes.push(with(Vec::new()));

        if let Draw::Layer(bounds, inner) = draw {
            scenes.push(with(inner.clone()));
            scenes.extend(
                smaller(inner)
                    .into_iter()
                    .map(|inner| with(vec![Draw::Layer(*bounds, inner)])),
            );
        }
    }

    scenes
}

/// What a window of this size shows of a scene at an instant, whose layers are
/// new unless they are presented `again`.
fn present(
    renderer: &mut crate::Renderer,
    scene: &[Draw],
    viewport: &Viewport,
    again: bool,
    now: Instant,
) -> Vec<u8> {
    use crate::core::Renderer as _;

    if !again {
        renderer.reset(Rectangle::with_size(viewport.logical_size()));
        draw(renderer, scene);
    }

    // Part of a window may be left transparent.
    let background = Color::from_rgba(0.1, 0.2, 0.3, 0.5);

    renderer.screenshot_at(viewport, background, now)
}

/// The first pixel that `drawn` has otherwise than `expected`.
fn difference(
    expected: &[u8],
    drawn: &[u8],
    window: Size<u32>,
) -> Option<String> {
    let (pixel, (expected, drawn)) = expected
        .chunks(4)
        .zip(drawn.chunks(4))
        .enumerate()
        .find(|(_, (expected, drawn))| expected != drawn)?;
    let width = window.width as usize;

    Some(format!(
        "({}, {}) is {drawn:?} instead of {expected:?}",
        pixel % width,
        pixel / width
    ))
}

/// Draws a scene over a backdrop and without one. Returns what differs, and
/// what is drawn over the backdrop if there is one.
fn compare(
    renderer: &mut crate::Renderer,
    scene: &[Draw],
    window: Size<u32>,
    scale: f64,
) -> (Option<String>, Option<Parts>) {
    let viewport = Viewport::with_physical_size(window, scale);
    let [soon, later] =
        [130, 610].map(|elapsed| *SINCE + Duration::from_millis(elapsed));

    // The first frame uploads the images to the atlas, where the others then
    // find them in the same place.
    let _ = present(renderer, scene, &viewport, false, soon);

    let mut frame = |again, now| {
        let pixels = present(renderer, scene, &viewport, again, now);

        (pixels, renderer.backdrop.turning().map(<[Piece]>::to_vec))
    };

    let (direct, without) = frame(false, soon);
    let (filled, over) = frame(true, soon);
    let (turned, _) = frame(true, later);
    let (at_once, _) = frame(false, later);
    let (direct_later, without_later) = frame(false, later);

    // New layers have no backdrop unless the last were presented again, so
    // these two frames show what the others should.
    assert_eq!((without, without_later), (None, None));

    let difference = [
        ("presented again", &direct, &filled),
        ("turned", &direct_later, &turned),
        ("new after others that turned", &direct_later, &at_once),
    ]
    .into_iter()
    .find_map(|(when, expected, drawn)| {
        difference(expected, drawn, window)
            .map(|difference| format!("{when}, {difference}"))
    });

    let over = over.map(|pieces| {
        pieces
            .iter()
            .fold(Parts::empty(), |parts, piece| parts | piece.parts)
    });

    (difference, over)
}

#[test]
fn a_backdrop_changes_no_pixel() {
    let _gpu = crate::gpu_test();

    for format in [
        wgpu::TextureFormat::Rgba8UnormSrgb,
        wgpu::TextureFormat::Rgba8Unorm,
    ] {
        let Some(mut renderer) = renderer(format) else {
            eprintln!("skipped: no wgpu adapter to render with");
            return;
        };

        let mut backdrops = Vec::new();

        for seed in 1..=320_u64 {
            compare_seed(&mut renderer, seed, &mut backdrops);
        }

        let with = |parts: Parts| {
            backdrops.iter().filter(|over| over.contains(parts)).count()
        };

        eprintln!(
            "{format:?}: {} scenes had a backdrop, with quads over an icon \
             that turns in {}, images in {} and text in {}",
            backdrops.len(),
            with(Parts::QUADS),
            with(Parts::IMAGES),
            with(Parts::TEXT),
        );

        for parts in [Parts::QUADS, Parts::IMAGES, Parts::TEXT] {
            assert!(with(parts) >= 10, "few scenes draw {parts:?} over one");
        }
    }
}

/// Compares the scene of a seed, and adds what it draws over its backdrop.
fn compare_seed(
    renderer: &mut crate::Renderer,
    seed: u64,
    backdrops: &mut Vec<Parts>,
) {
    let scale = [1.0, 1.25, 1.5, 1.75, 2.0][seed as usize % 5];
    // Coordinates lose precision far from the window's corner.
    let size = if seed > 280 {
        Size::new(4096, 48)
    } else {
        Size::new(96, 96)
    };
    let window = Rectangle::with_size(Size::new(
        size.width as f32 / scale as f32,
        size.height as f32 / scale as f32,
    ));

    // Neighbouring seeds would otherwise start alike.
    let mut random = Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
    let mut drawn: Vec<_> =
        (0..3).flat_map(|_| scene(&mut random, window, 0)).collect();

    let (difference, over) = compare(renderer, &drawn, size, scale);
    backdrops.extend(over);

    let Some(mut difference) = difference else {
        return;
    };

    while let Some((scene, found)) =
        smaller(&drawn).into_iter().find_map(|scene| {
            let (difference, _) = compare(renderer, &scene, size, scale);
            difference.map(|difference| (scene, difference))
        })
    {
        drawn = scene;
        difference = found;
    }

    panic!("seed {seed} at {scale}: {difference} in {drawn:#?}");
}

/// An icon that turns, and text at `text`.
fn icon_and_text(text: Rectangle) -> [Draw; 2] {
    let bounds = rectangle(20.0, 20.0, 16.0, 16.0);

    [
        Draw::Icon(Icon {
            bounds,
            clip_bounds: bounds,
            color: Color::WHITE,
            rotation: 0.0,
            turns: true,
        }),
        Draw::Text(text, text, Color::BLACK, 14.0, false),
    ]
}

#[test]
fn glyphs_another_window_let_go_of_are_prepared_again_if_they_lie_above() {
    use crate::core::{Font, Pixels};

    let _gpu = crate::gpu_test();
    let Some(mut window) = renderer(wgpu::TextureFormat::Rgba8Unorm) else {
        eprintln!("skipped: no wgpu adapter to render with");
        return;
    };
    let mut other = crate::Renderer::new(
        window.engine.clone(),
        Font::DEFAULT,
        Pixels(16.0),
    );

    let size = Size::new(96, 96);
    let viewport = Viewport::with_physical_size(size, 1.0);
    let [now, later] =
        [130, 610].map(|elapsed| *SINCE + Duration::from_millis(elapsed));

    for (text, is_above) in [
        (rectangle(50.0, 50.0, 40.0, 40.0), false),
        (rectangle(20.0, 16.0, 40.0, 40.0), true),
    ] {
        let scene = icon_and_text(text);
        let frame = |renderer: &mut crate::Renderer, again, now| {
            present(renderer, &scene, &viewport, again, now)
        };

        let _ = frame(&mut window, false, later);
        let expected = frame(&mut window, false, later);
        let _ = frame(&mut window, true, now);

        // Whenever a window draws its widgets, it lets go of the glyphs in the
        // shared atlas that nobody drew since.
        let before = window.prepared;
        let _ = frame(&mut other, false, now);
        let _ = frame(&mut other, false, now);

        let turned = frame(&mut window, true, later);

        assert_eq!(difference(&expected, &turned, size), None);
        assert_eq!(window.prepared != before, is_above, "text at {text:?}");
    }
}

/// Draws nothing, and counts for how many frames it was prepared.
#[derive(Debug)]
struct Custom(Arc<AtomicUsize>);

struct CustomPipeline;

impl primitive::Pipeline for CustomPipeline {
    fn new(
        _device: &wgpu::Device,
        _queue: &wgpu::Queue,
        _format: wgpu::TextureFormat,
    ) -> Self {
        Self
    }
}

impl Primitive for Custom {
    type Pipeline = CustomPipeline;

    fn prepare(
        &self,
        _pipeline: &mut CustomPipeline,
        _device: &wgpu::Device,
        _queue: &wgpu::Queue,
        _bounds: &Rectangle,
        _viewport: &Viewport,
    ) {
        let _ = self.0.fetch_add(1, Ordering::Relaxed);
    }
}

#[test]
fn a_custom_primitive_is_prepared_and_drawn_for_each_frame() {
    use crate::primitive::Renderer as _;

    let _gpu = crate::gpu_test();
    let Some(mut renderer) = renderer(wgpu::TextureFormat::Rgba8Unorm) else {
        eprintln!("skipped: no wgpu adapter to render with");
        return;
    };

    let viewport = Viewport::with_physical_size(Size::new(96, 96), 1.0);
    let scene = icon_and_text(rectangle(50.0, 50.0, 40.0, 40.0));
    let frames = Arc::new(AtomicUsize::new(0));

    let _ = present(&mut renderer, &scene, &viewport, false, *SINCE);
    renderer.draw_primitive(
        rectangle(0.0, 0.0, 8.0, 8.0),
        Custom(Arc::clone(&frames)),
    );

    for frame in 1..=3 {
        let _ = present(&mut renderer, &scene, &viewport, true, *SINCE);

        assert_eq!(frames.load(Ordering::Relaxed), frame);
        assert_eq!(renderer.backdrop.turning(), None);
    }
}

#[test]
fn another_background_replaces_the_one_in_the_texture() {
    let _gpu = crate::gpu_test();
    let Some(mut renderer) = renderer(wgpu::TextureFormat::Rgba8Unorm) else {
        eprintln!("skipped: no wgpu adapter to render with");
        return;
    };

    let viewport = Viewport::with_physical_size(Size::new(96, 96), 1.0);
    let scene = icon_and_text(rectangle(50.0, 50.0, 40.0, 40.0));

    let _ = present(&mut renderer, &scene, &viewport, false, *SINCE);
    let _ = present(&mut renderer, &scene, &viewport, true, *SINCE);
    assert!(renderer.backdrop.turning().is_some());

    for (color, corner) in [
        (Color::from_rgb(1.0, 0.0, 0.0), [255, 0, 0, 255]),
        (Color::WHITE, [255; 4]),
    ] {
        let pixels = renderer.screenshot_at(&viewport, color, *SINCE);

        assert_eq!(pixels[..4], corner);
    }
}

#[test]
fn an_image_without_pixels_draws_nothing() {
    use crate::core::Renderer as _;
    use crate::core::image::Renderer as _;

    let _gpu = crate::gpu_test();
    let Some(mut renderer) = renderer(wgpu::TextureFormat::Rgba8Unorm) else {
        eprintln!("skipped: no wgpu adapter to render with");
        return;
    };

    let viewport = Viewport::with_physical_size(Size::new(96, 96), 1.0);
    let bounds = rectangle(0.0, 0.0, 96.0, 96.0);
    // The atlas splits an image as wide as this into parts, here into none.
    let empty = image::Handle::from_rgba(4096, 0, Vec::new());

    for filter in [image::FilterMethod::Nearest, image::FilterMethod::Linear] {
        renderer.reset(bounds);
        renderer.draw_image(
            image::Image::new(empty.clone()).filter_method(filter),
            bounds,
            bounds,
        );

        let pixels = renderer.screenshot_at(&viewport, Color::WHITE, *SINCE);

        assert!(pixels.iter().all(|channel| *channel == 255));
    }
}

#[test]
fn a_window_in_which_nothing_turns_keeps_no_texture() {
    let _gpu = crate::gpu_test();
    let Some(mut renderer) = renderer(wgpu::TextureFormat::Rgba8Unorm) else {
        eprintln!("skipped: no wgpu adapter to render with");
        return;
    };

    let viewport = Viewport::with_physical_size(Size::new(96, 96), 1.0);
    let [icon, text] = icon_and_text(rectangle(50.0, 50.0, 40.0, 40.0));
    let turning = [icon, text.clone()];
    let still = [text];

    for (scene, again, has_texture) in [
        (&turning[..], false, false),
        (&turning[..], true, true),
        (&still[..], false, false),
        (&still[..], true, false),
    ] {
        let _ = present(&mut renderer, scene, &viewport, again, *SINCE);

        assert_eq!(renderer.backdrop.texture.is_some(), has_texture);
    }
}

fn renderer(format: wgpu::TextureFormat) -> Option<crate::Renderer> {
    use crate::core::{Font, Pixels};
    use crate::graphics::{Antialiasing, Shell};

    use std::future::Future;
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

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
        ready(adapter.request_device(&wgpu::DeviceDescriptor::default()))
            .ok()?;
    let engine = crate::Engine::new(
        &adapter,
        device,
        queue,
        format,
        Some(Antialiasing::MSAAx4),
        Shell::headless(),
    );

    Some(crate::Renderer::new(engine, Font::DEFAULT, Pixels(16.0)))
}
