use super::*;
use cosmic::iced::advanced::renderer::Headless;

const GAP: u16 = 8;
const RADIUS: u16 = 10;
const SLOT: Size = Size::new(120.0, 80.0);
/// What the pane holds: a color of no part of the frame, drawn in a layer of
/// its own as a scrollable or a terminal does.
const CONTENT: Color = Color::from_rgb(1.0, 0.0, 1.0);
const DESKTOP: Color = Color::from_rgb(0.0, 1.0, 1.0);

const TILING: Tiling = Tiling {
    gap: GAP,
    radius: RADIUS,
    outline: 1,
};

struct Filled;

impl Widget<(), Theme, Renderer> for Filled {
    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Fill)
    }

    fn layout(&mut self, _: &mut Tree, _: &Renderer, limits: &layout::Limits) -> layout::Node {
        layout::Node::new(limits.max())
    }

    fn draw(
        &self,
        _: &Tree,
        renderer: &mut Renderer,
        _: &Theme,
        _: &renderer::Style,
        layout: Layout<'_>,
        _: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let Some(seen) = layout.bounds().intersection(viewport) else {
            return;
        };
        renderer.with_layer(seen, |renderer| {
            renderer.fill_quad(
                renderer::Quad {
                    bounds: layout.bounds(),
                    ..Default::default()
                },
                CONTENT,
            );
        });
    }
}

struct Picture {
    pixels: Vec<u8>,
    size: Size<u32>,
}

impl Picture {
    /// The pane in a slot at the origin, as far as `seen` of it is in view.
    fn draw(tiling: Option<Tiling>, seen: Rectangle, scale: f32) -> Self {
        let mut renderer = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(Renderer::new(
                cosmic::iced::Font::default(),
                cosmic::iced::Pixels(14.0),
                Some("tiny-skia"),
            ))
            .unwrap();
        let mut pane = pane_frame(Element::<()>::new(Filled), tiling, true);
        let mut tree = Tree::new(&pane);
        let node =
            pane.as_widget_mut()
                .layout(&mut tree, &renderer, &layout::Limits::new(SLOT, SLOT));
        pane.as_widget().draw(
            &tree,
            &mut renderer,
            &Theme::dark(),
            &renderer::Style {
                scale_factor: f64::from(scale),
                ..Default::default()
            },
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &seen,
        );
        let size = Size::new(
            (SLOT.width * scale).round() as u32,
            (SLOT.height * scale).round() as u32,
        );
        Self {
            pixels: renderer.screenshot(size, scale, DESKTOP),
            size,
        }
    }

    fn at(&self, x: u32, y: u32) -> [u8; 3] {
        let at = ((y * self.size.width + x) * 4) as usize;
        self.pixels[at..at + 3].try_into().unwrap()
    }

    fn content_at(&self, x: u32, y: u32) -> bool {
        self.at(x, y) == bytes(CONTENT)
    }
}

fn bytes(color: Color) -> [u8; 3] {
    let [r, g, b, _] = color.into_rgba8();
    [r, g, b]
}

/// How much of the content's color, which neither the ground nor the outline
/// has any of, is mixed into a pixel.
fn content_in([r, g, b]: [u8; 3]) -> u8 {
    r.min(b).saturating_sub(g)
}

fn whole() -> Rectangle {
    Rectangle::with_size(SLOT)
}

/// The corners are cut exactly: nothing of the content shows outside the
/// curve, or through the outline's soft edge, at any scale.
#[test]
fn content_never_shows_past_the_rounded_outline() {
    for scale in [1.0, 1.25, 1.5, 2.0] {
        for outline in [0, 1, 2, 4] {
            let tiling = Tiling { outline, ..TILING };
            let picture = Picture::draw(Some(tiling), whole(), scale);
            let right = (SLOT.width - f32::from(GAP)) * scale;
            let radius = f32::from(RADIUS) * scale;
            for y in 0..(radius as u32) {
                for x in 0..picture.size.width {
                    let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
                    let across = if px < right / 2.0 { px } else { right - px };
                    // How far the pixel is outside the outline's curve.
                    let outside = if across >= radius {
                        continue;
                    } else if across < 0.0 {
                        f32::MAX
                    } else {
                        (radius - across).hypot(radius - py) - radius
                    };
                    // A pixel the curve crosses is a soft one; with an
                    // outline, that is where the outline meets the ground.
                    let limit = if outline == 0 { 0.75 } else { -0.25 };
                    if outside > limit {
                        let seen = content_in(picture.at(x, y));
                        assert!(
                            seen <= 2,
                            "{seen} of the content at {x},{y}, {outside} out, \
                             scale {scale}, outline {outline}"
                        );
                    }
                }
            }
            assert!(picture.content_at(picture.size.width / 2, picture.size.height / 2));
        }
    }
}

/// A pane the strip cuts off is a narrower tile, round at both edges, and
/// keeps its gap.
#[test]
fn a_pane_partly_out_of_view_is_a_whole_narrower_tile() {
    let uncut = Picture::draw(Some(TILING), whole(), 1.0);
    for seen in [
        Rectangle {
            x: 50.0,
            width: 70.0,
            ..whole()
        },
        Rectangle {
            width: 70.0,
            ..whole()
        },
    ] {
        let cut = Picture::draw(Some(TILING), seen, 1.0);
        let left = seen.x as u32;
        let right = (seen.x + seen.width) as u32 - u32::from(GAP);
        let uncut_right = SLOT.width as u32 - u32::from(GAP);
        for y in 0..SLOT.height as u32 {
            for inward in 0..u32::from(RADIUS) + 4 {
                assert_eq!(cut.at(left + inward, y), uncut.at(inward, y));
                assert_eq!(
                    cut.at(right - 1 - inward, y),
                    uncut.at(uncut_right - 1 - inward, y)
                );
            }
            for x in right..right + u32::from(GAP) {
                assert_eq!(cut.at(x, y), bytes(DESKTOP), "the gap is the ground's");
            }
        }
    }
}

#[test]
fn a_pane_alone_fills_its_slot() {
    let picture = Picture::draw(None, whole(), 1.0);
    for (x, y) in [(0, 0), (119, 0), (0, 79), (119, 79)] {
        assert!(picture.content_at(x, y), "{x},{y}");
    }
}

/// A scrolled strip puts the tile's edges between pixels; they are drawn on
/// them, and the tile keeps its width as it moves.
#[test]
fn edges_land_on_whole_pixels() {
    for step in 0..20 {
        let offset = Vector::new(step as f32 * 0.13, 0.0);
        let tile = on_pixels(
            Rectangle {
                x: 3.3,
                y: 1.0,
                width: 60.0,
                height: 40.0,
            },
            offset,
            1.25,
        );
        for edge in [tile.x - offset.x, tile.x + tile.width - offset.x] {
            let physical = edge * 1.25;
            assert!((physical - physical.round()).abs() < 1e-3, "{physical}");
        }
        assert!((tile.width * 1.25 - 75.0).abs() < 1e-3);
    }
}

#[test]
fn a_sliver_narrower_than_the_gap_draws_nothing() {
    let seen = Rectangle {
        width: 6.0,
        ..whole()
    };
    assert_eq!(TILING.tile(whole(), &seen), None);
    let picture = Picture::draw(Some(TILING), seen, 1.0);
    assert_eq!(picture.at(2, 40), bytes(DESKTOP));
}
