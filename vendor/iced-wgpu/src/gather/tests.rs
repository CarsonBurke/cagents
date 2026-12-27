use super::{COMPARISONS, Comparisons, Pixels, gather, gather_within};
use crate::core::{
    Background, Color, Point, Radians, Rectangle, Shadow, Size, Transformation,
    Vector, border, gradient, image, renderer, svg,
};
use crate::graphics::Viewport;
use crate::layer::{Layer, Stack};

use std::cell::Cell;
use std::sync::LazyLock;

thread_local! {
    /// What [`gather`] is limited to instead of [`COMPARISONS`].
    pub(super) static LIMIT: Cell<Comparisons> = const { Cell::new(COMPARISONS) };
}

/// Leaves every layer apart, to compare what gathering them draws.
const APART: Comparisons = Comparisons { frame: 0, layer: 0 };

const WINDOW: Size<u32> = Size::new(96, 96);

fn rectangle(x: f32, y: f32, width: f32, height: f32) -> Rectangle {
    Rectangle::new(Point::new(x, y), Size::new(width, height))
}

fn stack() -> Stack {
    let mut stack = Stack::new();
    stack.reset(Rectangle::with_size(Size::new(96.0, 96.0)));
    stack
}

fn quad(stack: &mut Stack, bounds: Rectangle) {
    let (layer, transformation) = stack.current_mut();

    layer.draw_quad(
        renderer::Quad {
            bounds,
            snap: true,
            ..renderer::Quad::default()
        },
        Background::Color(Color::WHITE),
        transformation,
    );
}

fn mesh(stack: &mut Stack, clip_bounds: Rectangle) {
    use crate::graphics::mesh::{Indexed, Mesh};

    stack.current_mut().0.draw_mesh(
        Mesh::Solid {
            buffers: Indexed {
                vertices: Vec::new(),
                indices: Vec::new(),
            },
            transformation: Transformation::IDENTITY,
            clip_bounds,
        },
        Transformation::IDENTITY,
    );
}

fn clipped(
    stack: &mut Stack,
    bounds: Rectangle,
    draw: impl FnOnce(&mut Stack),
) {
    stack.push_clip(bounds);
    draw(stack);
    stack.pop_clip();
}

/// Gathers the layers and returns the bounds of those that still draw.
fn gathered(stack: &mut Stack, scale: f32) -> Vec<Rectangle> {
    stack.merge();
    gather(stack.as_mut_slice(), WINDOW, scale);

    stack
        .iter()
        .filter(|layer: &&Layer| !layer.is_empty())
        .map(|layer| layer.bounds)
        .collect()
}

#[test]
fn rows_that_fit_their_clips_are_drawn_in_one_layer() {
    let mut stack = stack();

    for row in 0..4 {
        let bounds = rectangle(8.0, 20.0 * row as f32, 80.0, 16.0);

        clipped(&mut stack, bounds, |stack| {
            quad(stack, bounds);
            mesh(stack, rectangle(bounds.x, bounds.y, 16.0, 16.0));
        });
    }

    assert_eq!(gathered(&mut stack, 1.0), [rectangle(8.0, 0.0, 80.0, 76.0)]);

    let layer = stack.iter().find(|layer| !layer.is_empty()).unwrap();
    assert_eq!(layer.quads.pixels(1.0).count(), 4);
    assert_eq!(layer.quads.draws(), 1, "their quads are one draw");
}

#[test]
fn a_layer_stays_above_what_it_covers() {
    let row = rectangle(0.0, 0.0, 80.0, 16.0);
    let beside = rectangle(40.0, 0.0, 16.0, 16.0);

    for (cover, layers) in [(rectangle(8.0, 0.0, 16.0, 16.0), 2), (beside, 1)] {
        let mut stack = stack();

        clipped(&mut stack, row, |stack| {
            mesh(stack, rectangle(0.0, 0.0, 16.0, 16.0));
        });
        // A quad would go beneath the mesh if both were in one layer.
        clipped(&mut stack, cover, |stack| quad(stack, cover));

        assert_eq!(gathered(&mut stack, 1.0).len(), layers, "{cover:?}");
    }
}

#[test]
fn a_layer_does_not_pass_beneath_one_it_covers() {
    let mut stack = stack();
    let left = rectangle(0.0, 0.0, 16.0, 16.0);
    let right = rectangle(40.0, 0.0, 16.0, 16.0);

    quad(&mut stack, left);
    clipped(&mut stack, right, |stack| {
        mesh(stack, right);
    });
    clipped(&mut stack, right, |stack| quad(stack, right));

    // The last quad fits the first layer, but would then be drawn beneath the
    // mesh it covers.
    assert_eq!(gathered(&mut stack, 1.0).len(), 2);
}

#[test]
fn what_a_clip_cuts_keeps_its_layer() {
    let mut stack = stack();
    let clip = rectangle(8.0, 8.0, 32.0, 32.0);

    quad(&mut stack, rectangle(0.0, 0.0, 96.0, 96.0));
    clipped(&mut stack, clip, |stack| {
        quad(stack, rectangle(8.0, 0.0, 32.0, 24.0));
    });
    clipped(&mut stack, rectangle(8.0, 28.0, 8.0, 8.0), |stack| {
        quad(stack, rectangle(8.0, 28.0, 8.0, 8.0));
    });
    clipped(&mut stack, rectangle(60.0, 60.0, 8.0, 8.0), |stack| {
        quad(stack, rectangle(60.0, 60.0, 8.0, 8.0));
    });

    assert_eq!(
        gathered(&mut stack, 1.0),
        [rectangle(0.0, 0.0, 96.0, 96.0), clip]
    );

    let quads: Vec<_> = stack
        .iter()
        .map(|layer| layer.quads.pixels(1.0).count())
        .collect();
    assert_eq!(quads, [3, 1, 0, 0]);
}

#[test]
fn a_clip_cuts_nothing_off_a_quad_snapped_to_the_same_pixels() {
    let everywhere = rectangle(0.0, 0.0, 96.0, 96.0);
    let snapped = |stack: &mut Stack, bounds| quad(stack, bounds);
    let antialiased = |stack: &mut Stack, bounds| {
        stack.current_mut().0.draw_quad(
            renderer::Quad {
                bounds,
                snap: false,
                ..renderer::Quad::default()
            },
            Background::Color(Color::WHITE),
            Transformation::IDENTITY,
        );
    };

    let layers =
        |scale, clip: Rectangle, draw: &dyn Fn(&mut Stack, Rectangle)| {
            let mut stack = stack();

            quad(&mut stack, everywhere);
            clipped(&mut stack, clip, |stack| draw(stack, clip));
            gathered(&mut stack, scale).len()
        };

    // These edges are halfway between two pixels at some of the scales.
    for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
        for edge in 0..8 {
            let clip = rectangle(edge as f32, 1.0, 10.0, 8.0);

            assert_eq!(layers(scale, clip, &snapped), 1, "{edge} at {scale}");
        }
    }

    // The clip's right edge is just short of halfway, where the shader rounds
    // up but the scissor rounds down.
    let clip = rectangle(6.0, 0.0, 10.9997, 8.0);
    assert_eq!(layers(1.5, clip, &snapped), 2);

    // The clip rounds away an antialiased edge.
    let clip = rectangle(7.0, 0.0, 10.0, 8.0);
    assert_eq!(layers(1.5, clip, &antialiased), 2);
}

#[test]
fn a_mesh_without_a_clip_covers_its_layer() {
    let row = rectangle(8.0, 8.0, 32.0, 16.0);
    let mut stack = stack();

    quad(&mut stack, rectangle(0.0, 0.0, 96.0, 96.0));
    clipped(&mut stack, row, |stack| mesh(stack, Rectangle::INFINITE));
    // It would go beneath the mesh.
    clipped(&mut stack, rectangle(8.0, 8.0, 8.0, 8.0), |stack| {
        quad(stack, rectangle(8.0, 8.0, 8.0, 8.0));
    });

    assert_eq!(gathered(&mut stack, 1.0).len(), 3);
}

#[test]
fn a_mesh_is_clipped_to_the_same_pixels_in_a_larger_layer() {
    let clip = rectangle(144.61774, 0.0, 292.88223, 8.0);
    let own = rectangle(96.65266, 0.0, 195.32286, 8.0) * 1.5;
    let window = Rectangle::with_size(Size::new(960.0, 540.0));

    // Cutting the clip to a layer before rounding would move its right edge.
    let cut = |layer: Rectangle| {
        layer.intersection(&clip).and_then(Rectangle::snap).unwrap()
    };
    assert_ne!(
        cut(own).x + cut(own).width,
        cut(window).x + cut(window).width
    );

    let pixels = Pixels::rounded(clip);
    let drawn = pixels.within(own.snap().unwrap());

    assert!(drawn.is_some());
    assert_eq!(drawn, pixels.within(window.snap().unwrap()));

    // Without a clip it covers any layer, also once transformed.
    for clip in [
        Rectangle::INFINITE,
        Rectangle::INFINITE * Transformation::scale(1.5),
    ] {
        let region = own.snap();
        assert_eq!(Pixels::rounded(clip).within(region.unwrap()), region);
    }
}

#[test]
fn a_snapped_quad_far_outside_the_window_allows_for_its_length() {
    // Its right edge is at 20.4999 or so, and depending on how the shader
    // works that out, rounds to either pixel.
    let start = -100_000.0;
    let bounds = rectangle(start, 0.0, 100_020.49, 8.0);

    assert_eq!(Pixels::snapped(bounds).right, 21);
    assert_eq!(Pixels::snapped(rectangle(0.0, 0.0, 20.49, 8.0)).right, 20);
}

/// Merges and gathers the layers of a window of this size. Returns how many
/// still draw, and how many comparisons that took.
fn dense(stack: &mut Stack, side: u32) -> (usize, usize) {
    stack.merge();
    let made = gather_within(
        COMPARISONS,
        stack.as_mut_slice(),
        Size::new(side, side),
        1.0,
    );

    (stack.iter().filter(|layer| !layer.is_empty()).count(), made)
}

#[test]
fn dense_layers_beside_each_other_take_few_comparisons() {
    let window = rectangle(0.0, 0.0, 2000.0, 2000.0);
    let mut stack = Stack::new();
    stack.reset(window);
    quad(&mut stack, window);

    // Three terminals of 100 rows of 60 background runs each.
    for terminal in 0..3 {
        let bounds = rectangle(650.0 * terminal as f32, 0.0, 600.0, 2000.0);

        clipped(&mut stack, bounds, |stack| {
            for run in 0..6_000 {
                quad(
                    stack,
                    rectangle(
                        bounds.x + (run % 60) as f32 * 10.0,
                        (run / 60) as f32 * 20.0,
                        10.0,
                        20.0,
                    ),
                );
            }
        });
    }

    let (layers, made) = dense(&mut stack, 2000);

    assert_eq!(layers, 1);
    assert!(made < 150_000, "{made} comparisons");
}

#[test]
fn layers_that_take_too_many_comparisons_stay_apart() {
    let window = rectangle(0.0, 0.0, 2000.0, 2000.0);
    let mut stack = Stack::new();
    stack.reset(window);

    // Scattered everywhere without ever sharing a pixel.
    let scattered = |index: usize, column: f32| {
        let cell = index * 7_919 % 10_000;

        rectangle(
            (cell % 100) as f32 * 20.0 + column,
            (cell / 100) as f32 * 19.0,
            4.0,
            4.0,
        )
    };

    clipped(&mut stack, window, |stack| {
        for index in 0..6_000 {
            mesh(stack, scattered(index, 0.0));
        }
    });
    clipped(&mut stack, rectangle(0.0, 0.0, 2000.0, 1999.0), |stack| {
        for index in 0..6_000 {
            quad(stack, scattered(index, 10.0));
        }
    });

    // The rows below them are gathered all the same.
    for row in 0..20 {
        let bounds = rectangle(row as f32 * 50.0, 1950.0, 40.0, 40.0);
        clipped(&mut stack, bounds, |stack| quad(stack, bounds));
    }

    let (layers, made) = dense(&mut stack, 2000);

    assert_eq!(layers, 2);
    assert!(made <= COMPARISONS.frame, "{made} comparisons");
}

#[test]
fn an_image_that_turns_needs_room_for_every_angle() {
    use crate::core::svg::{Handle, Spin, Svg};
    use std::time::{Duration, Instant};

    let icon = rectangle(20.0, 20.0, 16.0, 16.0);
    let beside = rectangle(37.0, 20.0, 8.0, 16.0);
    let everywhere = rectangle(0.0, 0.0, 96.0, 96.0);

    for (spin, layers) in [
        (None, 1),
        (
            Some(Spin {
                since: Instant::now(),
                period: Duration::from_secs(1),
            }),
            2,
        ),
    ] {
        let mut stack = stack();

        stack.current_mut().0.draw_svg(
            Svg::new(Handle::from_memory(&b""[..])).spin(spin),
            icon,
            everywhere,
            Transformation::IDENTITY,
        );
        // A quad is drawn beneath an image of the same layer.
        let cover =
            rectangle(beside.x + 1.5, beside.y, beside.width, beside.height);
        clipped(&mut stack, cover, |stack| {
            stack.current_mut().0.draw_quad(
                renderer::Quad {
                    bounds: rectangle(39.0, 20.0, 4.0, 16.0),
                    snap: true,
                    ..renderer::Quad::default()
                },
                Background::Color(Color::WHITE),
                Transformation::IDENTITY,
            );
        });

        assert_eq!(gathered(&mut stack, 1.0).len(), layers, "{spin:?}");
    }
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
    /// A mesh, and whether it is clipped to its bounds.
    Mesh(Rectangle, Color, bool),
    Svg(Rectangle, Rectangle, Color, f32),
    Image(Rectangle, image::FilterMethod, bool),
    Text(Rectangle, Rectangle, Color, f32),
    Layer(Rectangle, Vec<Draw>),
}

fn scene(random: &mut Random, bounds: Rectangle, depth: usize) -> Vec<Draw> {
    (0..1 + random.below(5))
        .map(|_| {
            let at = random.within(bounds);
            let color = random.color();

            match random.below(if depth < 3 { 9 } else { 5 }) {
                0 => Draw::Quad(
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
                1 => Draw::Mesh(at, color, random.below(4) > 0),
                2 => {
                    let side = at.width.min(at.height).min(16.0);
                    let at = rectangle(at.x, at.y, side, side);
                    let clip = if random.below(3) == 0 {
                        random.within(at)
                    } else {
                        at
                    };
                    let rotation = if random.below(3) == 0 { 0.7 } else { 0.0 };

                    Draw::Svg(at, clip, color, rotation)
                }
                3 => Draw::Image(
                    at,
                    if random.below(2) == 0 {
                        image::FilterMethod::Nearest
                    } else {
                        image::FilterMethod::Linear
                    },
                    random.below(2) == 0,
                ),
                4 => {
                    let clip = if random.below(3) == 0 { bounds } else { at };

                    Draw::Text(at, clip, color, 8.0 + random.below(12) as f32)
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
    use crate::graphics::mesh::{Indexed, Mesh, Renderer as _, SolidVertex2D};

    for draw_ in scene {
        match draw_ {
            Draw::Quad(quad, background) => {
                renderer.fill_quad(*quad, *background);
            }
            Draw::Mesh(at, color, clipped) => renderer.draw_mesh(Mesh::Solid {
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
                clip_bounds: if *clipped { *at } else { Rectangle::INFINITE },
            }),
            Draw::Svg(at, clip, color, rotation) => renderer.draw_svg(
                svg::Svg::new(svg::Handle::from_memory(ICON))
                    .color(*color)
                    .rotation(Radians(*rotation)),
                *at,
                *clip,
            ),
            Draw::Image(at, filter, snap) => renderer.draw_image(
                image::Image::new(PICTURE.clone())
                    .filter_method(*filter)
                    .snap(*snap),
                *at,
                *at,
            ),
            Draw::Text(at, clip, color, size) => renderer.fill_text(
                text::Text {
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
                },
                at.position(),
                *color,
                *clip,
            ),
            Draw::Layer(at, inner) => {
                renderer.with_layer(*at, |renderer| draw(renderer, inner));
            }
        }
    }
}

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

/// Draws a scene with its layers apart and gathered. Returns how many layers
/// each drew, the first pixel that differs, and whether the layers apart drew
/// something else the first time.
fn compare(
    renderer: &mut crate::Renderer,
    scene: &[Draw],
    window: Size<u32>,
    scale: f64,
    limit: Comparisons,
) -> ([usize; 2], Option<String>, bool) {
    use crate::core::Renderer as _;

    let viewport = Viewport::with_physical_size(window, scale);
    let mut layers = [0; 2];
    let mut frame = |limit: Comparisons| {
        LIMIT.set(limit);
        renderer.reset(Rectangle::with_size(viewport.logical_size()));
        draw(renderer, scene);

        let pixels = renderer.screenshot(&viewport, Color::BLACK);
        layers[usize::from(limit != APART)] = renderer
            .layers
            .iter()
            .filter(|layer| !layer.is_empty())
            .count();

        LIMIT.set(COMPARISONS);
        pixels
    };

    // The first frame uploads the images to the atlas, where the next two
    // then find them in the same place.
    let first = frame(APART);
    let (apart, together) = (frame(APART), frame(limit));
    let difference = apart
        .chunks(4)
        .zip(together.chunks(4))
        .enumerate()
        .find(|(_, (apart, together))| apart != together)
        .map(|(pixel, (apart, together))| {
            let width = window.width as usize;

            format!(
                "({}, {}) is {apart:?} apart and {together:?} gathered",
                pixel % width,
                pixel / width
            )
        });

    (layers, difference, first != apart)
}

#[test]
fn gathering_layers_changes_no_pixel() {
    let _gpu = crate::gpu_test();
    let Some(mut renderer) = renderer() else {
        eprintln!("skipped: no wgpu adapter to render with");
        return;
    };

    let (mut apart, mut together, mut first) = (0, 0, 0);

    for seed in 1..=440_u64 {
        let scale = [1.0, 1.25, 1.5, 1.75, 2.0][seed as usize % 5];
        // Coordinates lose precision far from the window's corner.
        let size = if seed > 400 {
            Size::new(4096, 48)
        } else {
            WINDOW
        };
        let window = Rectangle::with_size(Size::new(
            size.width as f32 / scale as f32,
            size.height as f32 / scale as f32,
        ));
        // Neighbouring seeds would otherwise start alike.
        let mut random = Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let mut drawn: Vec<_> =
            (0..4).flat_map(|_| scene(&mut random, window, 0)).collect();

        // Layers of more than one block.
        if seed % 8 == 0 {
            for _ in 0..3 {
                let bounds = random.within(window);
                let inner = (0..25)
                    .flat_map(|_| scene(&mut random, bounds, 3))
                    .collect();

                drawn.push(Draw::Layer(bounds, inner));
            }
        }

        let limit = if seed % 7 == 0 {
            Comparisons {
                frame: random.below(400) as usize,
                layer: 100,
            }
        } else {
            COMPARISONS
        };

        let (layers, difference, unsteady) =
            compare(&mut renderer, &drawn, size, scale, limit);
        apart += layers[0];
        together += layers[1];
        first += usize::from(unsteady);

        let Some(mut difference) = difference else {
            continue;
        };

        while let Some((scene, found)) =
            smaller(&drawn).into_iter().find_map(|scene| {
                let (_, difference, _) =
                    compare(&mut renderer, &scene, size, scale, limit);
                difference.map(|difference| (scene, difference))
            })
        {
            drawn = scene;
            difference = found;
        }

        panic!("seed {seed} at {scale}: {difference} in {drawn:#?}");
    }

    eprintln!(
        "{apart} layers drawn as {together}; {first} scenes drew something \
         else in their first frame"
    );
    assert!(together < apart, "the scenes have layers to gather");
}

fn renderer() -> Option<crate::Renderer> {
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
        wgpu::TextureFormat::Rgba8UnormSrgb,
        Some(Antialiasing::MSAAx4),
        Shell::headless(),
    );

    Some(crate::Renderer::new(engine, Font::DEFAULT, Pixels(16.0)))
}
