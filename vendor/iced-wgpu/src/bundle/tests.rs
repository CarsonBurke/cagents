use crate::core::Renderer as _;
use crate::core::svg::Renderer as _;
use crate::core::text::Renderer as _;
use crate::core::{Svg, svg};
use crate::graphics::mesh::{Indexed, Mesh, SolidVertex2D};
use crate::*;

use std::future::Future;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

#[derive(Debug)]
struct PrepareProbe(Arc<AtomicUsize>);

struct ProbePipeline(wgpu::RenderPipeline);

const SPIN_PERIOD: Duration = Duration::from_secs(1);

impl primitive::Pipeline for ProbePipeline {
    fn new(
        device: &wgpu::Device,
        _queue: &wgpu::Queue,
        format: wgpu::TextureFormat,
    ) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("bundle test custom primitive"),
            source: wgpu::ShaderSource::Wgsl(
                r#"
                @vertex
                fn vs(@builtin(vertex_index) vertex: u32) -> @builtin(position) vec4f {
                    let positions = array(vec2f(-1, -1), vec2f(3, -1), vec2f(-1, 3));
                    return vec4f(positions[vertex], 0, 1);
                }

                @fragment
                fn fs() -> @location(0) vec4f {
                    return vec4f(1, 0, 1, 1);
                }
                "#.into(),
            ),
        });

        Self(
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("bundle test custom primitive"),
                layout: None,
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vs"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some("fs"),
                    compilation_options: Default::default(),
                    targets: &[Some(format.into())],
                }),
                primitive: Default::default(),
                depth_stencil: None,
                multisample: Default::default(),
                multiview_mask: None,
                cache: None,
            }),
        )
    }
}

impl Primitive for PrepareProbe {
    type Pipeline = ProbePipeline;

    fn prepare(
        &self,
        _pipeline: &mut Self::Pipeline,
        _device: &wgpu::Device,
        _queue: &wgpu::Queue,
        _bounds: &Rectangle,
        _viewport: &Viewport,
    ) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }

    fn draw(
        &self,
        pipeline: &Self::Pipeline,
        render_pass: &mut wgpu::RenderPass<'_>,
    ) -> bool {
        render_pass.set_pipeline(&pipeline.0);
        render_pass.draw(0..3, 0..1);
        true
    }
}

fn native_ready<T>(future: impl Future<Output = T>) -> T {
    let mut future = pin!(future);
    let mut context = Context::from_waker(Waker::noop());

    match future.as_mut().poll(&mut context) {
        Poll::Ready(result) => result,
        Poll::Pending => {
            panic!("native adapter and device requests should resolve on poll")
        }
    }
}

fn bounds(x: f32, y: f32, width: f32, height: f32) -> Rectangle {
    Rectangle::new(Point::new(x, y), Size::new(width, height))
}

fn quad(renderer: &mut Renderer, bounds: Rectangle, color: Color) {
    renderer.fill_quad(
        renderer::Quad {
            bounds,
            ..Default::default()
        },
        color,
    );
}

fn label(
    renderer: &mut Renderer,
    text: &str,
    position: Point,
    clip: Rectangle,
) {
    renderer.fill_text(
        crate::core::Text {
            content: text.into(),
            bounds: Size::new(40.0, 30.0),
            size: Pixels(12.0),
            line_height: crate::core::text::LineHeight::default(),
            font: Font::DEFAULT,
            align_x: crate::core::text::Alignment::Left,
            align_y: crate::core::alignment::Vertical::Top,
            shaping: crate::core::text::Shaping::Advanced,
            wrapping: crate::core::text::Wrapping::Word,
            ellipsize: crate::core::text::Ellipsize::None,
        },
        position,
        Color::WHITE,
        clip,
    );
}

fn fill_scene(
    renderer: &mut Renderer,
    viewport: &Viewport,
    show_text: bool,
    probe: &Arc<AtomicUsize>,
    since: core::time::Instant,
) {
    let whole = Rectangle::with_size(viewport.logical_size());
    renderer.reset(whole);
    quad(renderer, whole, Color::from_rgb(0.12, 0.22, 0.32));

    let svg = Svg::new(svg::Handle::from_memory(
        &br#"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16">
            <rect width="7" height="10" fill="yellow"/>
        </svg>"#[..],
    ));
    let clip = bounds(8.0, 6.0, 40.0, 34.0);

    // The image and quad (recorded before text) and the overlaid text
    // use the same scissor as the following layer's quad.
    renderer.with_layer(clip, |renderer| {
        quad(renderer, whole, Color::from_rgb(0.45, 0.14, 0.16));
        renderer.draw_svg(svg.clone(), bounds(22.0, 12.0, 16.0, 16.0), whole);
        if show_text {
            label(renderer, "Replay", Point::new(10.0, 11.0), whole);
        }
    });

    renderer.with_layer(bounds(-9.0, -9.0, 3.0, 3.0), |renderer| {
        quad(renderer, whole, Color::BLACK);
        label(renderer, "Clipped", Point::ORIGIN, whole);
    });

    // At 125%, the different logical clips snap to the same physical clip.
    renderer.with_layer(bounds(8.12, 6.05, 39.88, 33.95), |renderer| {
        quad(renderer, bounds(34.0, 22.0, 8.0, 22.0), Color::WHITE);
        renderer.draw_svg(svg.clone(), bounds(27.0, 21.0, 16.0, 16.0), whole);
    });

    renderer.with_layer(bounds(7.0, 5.0, 40.0, 34.0), |renderer| {
        quad(renderer, bounds(6.0, 5.0, 8.0, 8.0), Color::WHITE);

        // This mesh starts a separate pass before images and text.
        let mesh = Mesh::Solid {
            buffers: Indexed {
                vertices: [[10.0, 11.0], [40.0, 11.0], [10.0, 37.0]]
                    .into_iter()
                    .map(|position| SolidVertex2D {
                        position,
                        color: graphics::color::pack(Color::from_rgb(
                            0.13, 0.84, 0.45,
                        )),
                    })
                    .collect(),
                indices: vec![0, 1, 2],
            },
            transformation: Transformation::IDENTITY,
            clip_bounds: whole,
        };
        mesh::Renderer::draw_mesh(renderer, mesh);

        primitive::Renderer::draw_primitive(
            renderer,
            bounds(10.0, 7.0, 14.0, 10.0),
            PrepareProbe(Arc::clone(probe)),
        );

        renderer.draw_svg(
            svg.spin(svg::Spin {
                since,
                period: SPIN_PERIOD,
            }),
            bounds(8.0, 21.0, 16.0, 16.0),
            whole,
        );

        label(renderer, "Inline", Point::new(8.0, 29.0), whole);
    });

    // A different clip covers part of the first layer in painter order.
    renderer.with_layer(bounds(20.0, 16.0, 31.0, 25.0), |renderer| {
        quad(renderer, whole, Color::from_rgba(0.12, 0.19, 0.85, 0.73));
    });
}

#[test]
#[ignore = "requires a headless WGPU adapter"]
fn retained_commands_match_direct_drawing_and_invalidate_after_prepare() {
    let mut renderer = native_ready(<Renderer as renderer::Headless>::new(
        Font::DEFAULT,
        Pixels(12.0),
        None,
    ))
    .expect("headless WGPU adapter for the bundle pixel test");

    let viewport = Viewport::with_physical_size(Size::new(112, 80), 1.25);
    let probe = Arc::new(AtomicUsize::new(0));
    let now = core::time::Instant::now();
    let same_pose = now + SPIN_PERIOD;
    fill_scene(&mut renderer, &viewport, false, &probe, now);
    let without_text = renderer.screenshot_at(&viewport, Color::BLACK, now);
    fill_scene(&mut renderer, &viewport, true, &probe, now);
    let direct = renderer.screenshot_at(&viewport, Color::BLACK, now);
    assert!(direct != without_text, "the fixture must paint its text");
    let pixel = 4 * (12 * viewport.physical_width() as usize + 16);
    assert_eq!(&direct[pixel..pixel + 4], &[255, 0, 255, 255]);
    assert!(matches!(renderer.bundles, Bundles::Cold));

    let before_prepare = probe.load(Ordering::Relaxed);
    assert_eq!(
        direct,
        renderer.screenshot_at(&viewport, Color::BLACK, same_pose)
    );
    assert!(matches!(renderer.bundles, Bundles::Repeated));

    let replay = renderer.screenshot_at(&viewport, Color::BLACK, same_pose);
    let Bundles::Recorded(bundles) = &renderer.bundles else {
        panic!("the second retained frame should record bundles");
    };
    assert_eq!(bundles.len(), 1);
    assert_eq!(
        bundles[0].layers,
        1..4,
        "only the two visible, stable layers with the same scissor share a bundle"
    );
    assert!(direct == replay, "bundling must preserve order and clips");
    assert_eq!(probe.load(Ordering::Relaxed), before_prepare + 2);

    let commands = bundles[0].commands.clone();
    let turned_pose = same_pose + SPIN_PERIOD / 4;
    let turned = renderer.screenshot_at(&viewport, Color::BLACK, turned_pose);
    assert_ne!(
        replay, turned,
        "the retained frame should advance the spinner"
    );
    assert_eq!(probe.load(Ordering::Relaxed), before_prepare + 3);
    let Bundles::Recorded(bundles) = &renderer.bundles else {
        panic!("the new spinner pose should reuse the existing bundle");
    };
    assert_eq!(commands, bundles[0].commands);

    // Another window's full prepare and trim invalidate this renderer's
    // shared atlas resources without changing its own layer stack.
    let mut peer =
        Renderer::new(renderer.engine.clone(), Font::DEFAULT, Pixels(12.0));
    fill_scene(&mut peer, &viewport, true, &probe, now);
    assert_eq!(
        turned,
        peer.screenshot_at(&viewport, Color::BLACK, turned_pose),
        "the reused bundle must match a fresh draw at the turned pose",
    );
    assert_eq!(direct, renderer.screenshot_at(&viewport, Color::BLACK, now));
    assert!(matches!(renderer.bundles, Bundles::Cold));
    assert_eq!(direct, renderer.screenshot_at(&viewport, Color::BLACK, now));
    assert!(matches!(renderer.bundles, Bundles::Repeated));
    assert_eq!(direct, renderer.screenshot_at(&viewport, Color::BLACK, now));
    assert!(matches!(renderer.bundles, Bundles::Recorded(_)));

    let scaled = Viewport::with_physical_size(Size::new(112, 80), 1.5);
    let scaled_direct = renderer.screenshot_at(&scaled, Color::BLACK, now);
    assert!(matches!(renderer.bundles, Bundles::Cold));
    assert_eq!(
        scaled_direct,
        renderer.screenshot_at(&scaled, Color::BLACK, now)
    );
    assert_eq!(
        scaled_direct,
        renderer.screenshot_at(&scaled, Color::BLACK, now),
        "the same physical target at a new scale needs new commands",
    );
    assert!(
        matches!(renderer.bundles, Bundles::Recorded(ref runs) if !runs.is_empty())
    );

    let resized = Viewport::with_physical_size(Size::new(96, 72), 1.5);
    let resized_direct = renderer.screenshot_at(&resized, Color::BLACK, now);
    assert!(matches!(renderer.bundles, Bundles::Cold));
    assert_eq!(
        resized_direct,
        renderer.screenshot_at(&resized, Color::BLACK, now)
    );
    assert_eq!(
        resized_direct,
        renderer.screenshot_at(&resized, Color::BLACK, now),
        "a resized and rescaled target must record its own commands",
    );
    assert!(
        matches!(renderer.bundles, Bundles::Recorded(ref runs) if !runs.is_empty())
    );

    renderer.reset(Rectangle::with_size(resized.logical_size()));
    let cleared = renderer.screenshot_at(&resized, Color::BLACK, now);
    assert!(matches!(renderer.bundles, Bundles::Cold));
    assert_ne!(resized_direct, cleared);
    assert_eq!(cleared, renderer.screenshot_at(&resized, Color::BLACK, now));
}
