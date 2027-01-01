//! The tile every checkbox is drawn as: its fills, its marks, its focus ring
//! and its one motion, laid on the screen's own pixels.

use std::{sync::LazyLock, time::Instant};

use cosmic::{
    Renderer, Theme,
    iced::{
        Animation, Border, Color, Event, Rectangle, Shadow, Vector,
        advanced::{Renderer as _, Shell, renderer, svg},
        core::animation::reduced_motion,
        window,
    },
};

use super::CheckState;
use crate::{design, interaction::HOVER_DURATION, ui_controls::FOCUS_RING_REACH};

/// The tile's side: a row's icon, under which it can stand.
pub const SIZE: f32 = design::ROW_ICON_SIZE as f32;

/// The corner's radius as a share of the side, 5 px on the usual tile: round
/// enough to sit with the shell's buttons, short of a radio button's circle.
const CORNER: f32 = 5.0 / 16.0;

/// Far less than a physical pixel, and far more than a rounding error in one.
const HAIR: f32 = 1.0 / 64.0;

/// The check and the dash fill their tile, so they are drawn here, half as
/// bold again as the shell's icons, whose line would thin out on the accent.
static CHECK: LazyLock<svg::Handle> = LazyLock::new(|| {
    svg::Handle::from_memory(
        br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" fill="none" stroke="#000" stroke-width="2.1" stroke-linecap="round" stroke-linejoin="round"><path d="m4.4 8.4 2.4 2.4 4.8-5.4"/></svg>"##.as_slice(),
    )
});
static DASH: LazyLock<svg::Handle> = LazyLock::new(|| {
    svg::Handle::from_memory(
        br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" fill="none" stroke="#000" stroke-width="2.1" stroke-linecap="round"><path d="M4.8 8h6.4"/></svg>"##.as_slice(),
    )
});

/// What can be done with a checkbox.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    /// A press changes it.
    Ready,
    /// Nothing, until something else changes.
    Disabled,
    /// Nothing ever: it reports a state set elsewhere.
    ReadOnly,
}

/// Where the pointer is on a checkbox.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pointer {
    Away,
    Over,
    /// Over it and held down since a press on it.
    Down,
}

/// All that decides how a tile is painted, but for its focus ring.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Look {
    pub state: CheckState,
    pub access: Access,
    pub pointer: Pointer,
    /// Whether what is checked keeps to the surface's ink instead of taking
    /// the accent.
    pub quiet: bool,
}

impl Look {
    fn fill(self, theme: &Theme) -> Color {
        if self.access == Access::Disabled {
            return design::tile_fill_disabled(theme);
        }
        if self.state == CheckState::Unchecked || self.quiet {
            return match self.pointer {
                Pointer::Away => design::tile_fill(theme),
                Pointer::Over => design::tile_fill_hovered(theme),
                Pointer::Down => design::tile_fill_pressed(theme),
            };
        }
        // The fills of a primary button, so the two are one accent. But a
        // button held down goes halfway to the window's own shade, where the
        // mark would fade into some accents, so a tile takes the step of the
        // hovered one again.
        let accent = &theme.cosmic().accent_button;
        match self.pointer {
            Pointer::Away => accent.base.into(),
            Pointer::Over => accent.hover.into(),
            Pointer::Down => design::mix(accent.base.into(), accent.hover.into(), 2.0),
        }
    }

    /// The line around an empty tile, where the theme draws one.
    fn edge(self, theme: &Theme) -> Option<Color> {
        (self.state == CheckState::Unchecked && self.access != Access::Disabled)
            .then(|| design::tile_edge(theme))
            .flatten()
    }

    fn mark_color(self, theme: &Theme) -> Color {
        if self.access == Access::Disabled {
            design::disabled_color(theme)
        } else if self.state == CheckState::Unchecked {
            // The check a press would leave, sunk into the tile.
            design::base(theme)
        } else if self.quiet && theme.cosmic().is_high_contrast {
            // The tile there is too strong for a muted mark to show on it.
            theme.current_container().on.into()
        } else if self.quiet {
            design::muted_icon_color(theme)
        } else {
            theme.cosmic().accent_button.on.into()
        }
    }

    /// How strongly the mark shows. An empty tile under the pointer shows a
    /// faint check, so it reads as something to press.
    fn mark_opacity(self) -> f32 {
        match (self.state, self.pointer) {
            (CheckState::Checked | CheckState::Mixed, _) => 1.0,
            (CheckState::Unchecked, Pointer::Away) => 0.0,
            (CheckState::Unchecked, Pointer::Over) => 0.5,
            (CheckState::Unchecked, Pointer::Down) => 0.75,
        }
    }
}

/// The one thing about a tile that takes time: its mark coming up, over the
/// shell's usual hover time.
///
/// A mark that goes does so at once, so a dash is never left behind as a
/// fading check. So does every change where motion is reduced, and in a tile
/// that is only now drawn.
#[derive(Debug, Default)]
pub struct Motion {
    /// The last frame's look, and how strongly its mark showed.
    drawn: Option<Look>,
    opacity: f32,
    rise: Option<Animation<f32>>,
}

impl Motion {
    /// Follows the tile's `look` once `event` has been handled, `None` while
    /// something else is drawn in its place, and asks for the frames that
    /// show it.
    pub fn follow<Message>(
        &mut self,
        look: Option<Look>,
        event: &Event,
        shell: &mut Shell<'_, Message>,
    ) {
        let unsettled = match (event, look) {
            (Event::Window(window::Event::RedrawRequested(now)), Some(look)) => {
                self.advance(look, *now, reduced_motion())
            }
            (Event::Window(window::Event::RedrawRequested(_)), None) => {
                *self = Self::default();
                false
            }
            _ => self.drawn != look,
        };
        if unsettled {
            shell.request_redraw();
        }
    }

    /// The last frame's look.
    #[cfg(test)]
    pub(super) fn drawn(&self) -> Option<Look> {
        self.drawn
    }

    /// Takes on `look` for the frame drawn at `now`. Returns whether its mark
    /// has further to come up in the next one.
    fn advance(&mut self, look: Look, now: Instant, reduced: bool) -> bool {
        let opacity = look.mark_opacity();
        let first = self.drawn.replace(look).is_none();
        if !first && !reduced && opacity > self.opacity {
            let rise = self
                .rise
                .get_or_insert_with(|| Animation::new(self.opacity).duration(HOVER_DURATION));
            rise.go_mut(opacity, now);
            if rise.is_animating(now) {
                self.opacity = rise.interpolate_with(|opacity| opacity, now);
                return true;
            }
        }
        self.rise = None;
        self.opacity = opacity;
        false
    }

    /// How strongly to draw the mark of `look`: as far as it has come up,
    /// unless the tile changed with no frame of its own to follow.
    fn opacity(&self, look: Look) -> f32 {
        if self.drawn == Some(look) {
            self.opacity
        } else {
            look.mark_opacity()
        }
    }
}

/// Where a tile is drawn, and on what screen.
#[derive(Clone, Copy, Debug)]
pub struct Place {
    /// The square it was laid out in.
    pub bounds: Rectangle,
    /// How far what holds it is scrolled, which the renderer takes off.
    pub offset: Vector,
    /// How many physical pixels a logical one is.
    pub scale: f32,
}

impl Place {
    /// The tile's square on whole physical pixels, the nearest to where it was
    /// laid out, with `reach` more of them on every side. A soft fill without
    /// an edge shows a side that falls between two pixels as a blur.
    fn square(self, reach: f32) -> Rectangle {
        let scale = self.scale();
        let side = (self.bounds.width * scale).round().max(1.0);
        let corner = |middle: f32, offset: f32| {
            let first = ((middle - offset) * scale - side / 2.0).round() - reach;
            first / scale + offset
        };
        let extent = whole(side + 2.0 * reach, scale);
        Rectangle {
            x: corner(self.bounds.center_x(), self.offset.x),
            y: corner(self.bounds.center_y(), self.offset.y),
            width: extent,
            height: extent,
        }
    }

    /// The corner's radius for [`Self::square`] at `reach`.
    fn radius(self, reach: f32) -> f32 {
        self.bounds.width * CORNER + reach / self.scale()
    }

    fn scale(self) -> f32 {
        if self.scale.is_finite() && self.scale > 0.0 {
            self.scale
        } else {
            1.0
        }
    }
}

/// `pixels` physical pixels in logical ones, so that `scale` makes them whole
/// again to the last bit: a glyph a hair larger is drawn a pixel larger, and
/// in the software renderer one a hair smaller loses a pixel.
fn whole(pixels: f32, scale: f32) -> f32 {
    let logical = pixels / scale;
    [logical, logical.next_down(), logical.next_up()]
        .into_iter()
        .find(|logical| logical * scale == pixels)
        .unwrap_or(logical)
}

/// Draws a tile as `look`, its mark as far as `motion` has brought it, with
/// the shell's focus ring around it when `focused`.
pub fn draw(
    renderer: &mut Renderer,
    theme: &Theme,
    place: Place,
    look: Look,
    motion: &Motion,
    focused: bool,
    viewport: &Rectangle,
) {
    let tile = place.square(0.0);
    let line = (design::BORDER_WIDTH * place.scale()).round().max(1.0);
    renderer.fill_quad(
        renderer::Quad {
            bounds: tile,
            border: look.edge(theme).map_or_else(
                || Border {
                    radius: place.radius(0.0).into(),
                    ..Border::default()
                },
                |color| Border {
                    color,
                    width: whole(line, place.scale()),
                    radius: place.radius(0.0).into(),
                },
            ),
            shadow: Shadow::default(),
            snap: true,
        },
        look.fill(theme),
    );
    if focused && !crate::interaction::pointer_pressed_last() {
        // The neutral edge stands off the tile so it reads clearly around
        // both checked and empty tiles without an accent outline.
        let scale = place.scale();
        let reach = (FOCUS_RING_REACH * scale).floor().max(line + 1.0);
        renderer.fill_quad(
            renderer::Quad {
                bounds: place.square(reach),
                border: Border {
                    color: design::focus_edge(theme),
                    width: whole(line, scale),
                    radius: place.radius(reach).into(),
                },
                shadow: Shadow::default(),
                snap: true,
            },
            Color::TRANSPARENT,
        );
    }
    let opacity = motion.opacity(look);
    if opacity > 0.0 {
        let mark = match look.state {
            CheckState::Mixed => &DASH,
            CheckState::Unchecked | CheckState::Checked => &CHECK,
        };
        // The mark is made for the tile's own pixels and laid on them. Only
        // its opacity changes, so one drawing serves every frame.
        svg::Renderer::draw_svg(
            renderer,
            svg::Svg::new(LazyLock::force(mark).clone())
                .color(look.mark_color(theme))
                .opacity(opacity),
            Rectangle {
                // The software renderer drops the fraction of a glyph's
                // corner, which would take one a rounding error short of its
                // pixel to the pixel before.
                x: tile.x + HAIR / place.scale(),
                y: tile.y + HAIR / place.scale(),
                ..tile
            },
            *viewport,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui_controls::accessibility_probe::headless_renderer;
    use cosmic::iced::{Point, Size, advanced::renderer::Headless};
    use std::time::Duration;

    const SCALES: [f32; 5] = [1.0, 1.25, 1.5, 1.75, 2.0];
    const PHASES: [f32; 5] = [0.0, 0.125, 0.4, 0.5, 0.875];
    /// How many of a pixel's 255 levels rounding can turn, where a curve
    /// covers part of it: one of the renderer's sixteen samples. A filled
    /// tile's edge an eighth of a pixel off is twice that. An empty one is too
    /// faint to tell so finely, but is laid out the same.
    const ROUNDING: u8 = 16;

    fn look(state: CheckState, pointer: Pointer) -> Look {
        Look {
            state,
            access: Access::Ready,
            pointer,
            quiet: false,
        }
    }

    /// The pixels a tile paints, from its first to its last in each
    /// direction, drawn at `scale` with what holds it scrolled by `phase`.
    fn painted(
        renderer: &mut Renderer,
        look: Look,
        focused: bool,
        side: f32,
        scale: f32,
        phase: f32,
    ) -> Vec<Vec<[u8; 3]>> {
        const GROUND: [u8; 3] = [255, 0, 255];
        let extent = Size::new(48.0, 48.0);
        let shift = Vector::new(phase, phase);
        let place = Place {
            bounds: Rectangle::new(Point::new(12.0, 13.0), Size::new(side, side)),
            offset: shift,
            scale,
        };
        renderer.reset(Rectangle::with_size(extent));
        let window = Rectangle::with_size(extent);
        renderer.with_layer(window, |renderer| {
            renderer.with_translation(-shift, |renderer| {
                draw(
                    renderer,
                    &Theme::dark(),
                    place,
                    look,
                    &Motion::default(),
                    focused,
                    &(window + shift),
                );
            });
        });
        let side = (extent.width * scale).ceil() as u32;
        let pixels = renderer.screenshot(
            Size::new(side, side),
            scale,
            Color::from_rgb8(GROUND[0], GROUND[1], GROUND[2]),
        );
        let rows: Vec<Vec<[u8; 3]>> = pixels
            .chunks_exact(side as usize * 4)
            .map(|row| row.chunks_exact(4).map(|p| [p[0], p[1], p[2]]).collect())
            .collect();
        let mark = |pixel: &[u8; 3]| {
            let turned = pixel.iter().zip(GROUND).map(|(a, b)| a.abs_diff(b));
            turned.max() > Some(ROUNDING)
        };
        let drawn: Vec<_> = rows.iter().filter(|row| row.iter().any(mark)).collect();
        let first = |row: &&Vec<[u8; 3]>| row.iter().position(mark);
        let last = |row: &&Vec<[u8; 3]>| row.iter().rposition(mark);
        let left = drawn.iter().filter_map(first).min().expect("it is drawn");
        let right = drawn.iter().filter_map(last).max().expect("it is drawn");
        drawn.iter().map(|row| row[left..=right].to_vec()).collect()
    }

    /// The mark is all that tells a checked tile from a mixed one, and with an
    /// accent close to the surface it is all there is to see. An accent is
    /// whatever the desktop's settings say.
    #[test]
    fn a_mark_reads_on_its_tile_in_every_theme_and_accent() {
        use cosmic::cosmic_theme::{ThemeBuilder, palette::Srgb};
        let levels: &[f32] = &[0.0, 0.35, 0.7, 1.0];
        let accents = levels.iter().flat_map(|red| {
            levels
                .iter()
                .flat_map(move |green| levels.iter().map(move |blue| (*red, *green, *blue)))
        });
        let chosen = accents.flat_map(|(red, green, blue)| {
            [ThemeBuilder::dark(), ThemeBuilder::light()].map(|builder| {
                let builder = builder.accent(Srgb::new(red, green, blue));
                let theme = crate::theme::shell_palette(builder.build());
                (
                    format!("an accent of {red} {green} {blue}"),
                    Theme::custom(std::sync::Arc::new(theme)),
                )
            })
        });
        for (name, theme) in design::every_theme().into_iter().chain(chosen) {
            for state in [CheckState::Mixed, CheckState::Checked] {
                for pointer in [Pointer::Away, Pointer::Over, Pointer::Down] {
                    let look = look(state, pointer);
                    let reads = design::contrast(look.mark_color(&theme), look.fill(&theme));
                    assert!(reads >= 3.0, "{name}, {look:?}: {reads}");
                }
            }
            // A quiet mark is seen as well, if not told by its accent.
            let quiet = Look {
                quiet: true,
                ..look(CheckState::Mixed, Pointer::Away)
            };
            let (tint, ground) = (quiet.fill(&theme), design::base(&theme));
            let fill = design::mix(ground, Color { a: 1.0, ..tint }, tint.a);
            let reads = design::contrast(quiet.mark_color(&theme), fill);
            assert!(reads >= 3.0, "{name}, {quiet:?}: {reads}");
        }
    }

    /// An edge between two pixels would show as a paler row or column, and a
    /// glyph between two as a blur, so a tile is the same whole pixels
    /// wherever a list is scrolled to.
    #[test]
    fn a_tile_is_the_same_whole_pixels_at_every_scroll_position() {
        let mut renderer = headless_renderer();
        for scale in SCALES {
            for side in [SIZE, 14.0] {
                for (look, focused) in [
                    (look(CheckState::Unchecked, Pointer::Away), false),
                    (look(CheckState::Unchecked, Pointer::Over), false),
                    (look(CheckState::Mixed, Pointer::Away), false),
                    (look(CheckState::Checked, Pointer::Away), true),
                ] {
                    let still = painted(&mut renderer, look, focused, side, scale, 0.0);
                    let whole = (side * scale).round() as usize;
                    let ring = if focused { still.len() - whole } else { 0 };
                    assert_eq!((still.len(), still[0].len()), (whole + ring, whole + ring));
                    if !focused && look.mark_opacity() == 0.0 {
                        let middle = whole / 2;
                        for along in 0..whole {
                            assert_eq!(still[middle][along], still[middle][middle]);
                            assert_eq!(still[along][middle], still[middle][middle]);
                        }
                    }
                    for phase in PHASES {
                        let scrolled = painted(&mut renderer, look, focused, side, scale, phase);
                        let apart = still
                            .iter()
                            .flatten()
                            .flatten()
                            .zip(scrolled.iter().flatten().flatten())
                            .map(|(a, b)| a.abs_diff(*b))
                            .max();
                        assert_eq!(
                            (scrolled.len(), scrolled[0].len()),
                            (still.len(), still[0].len()),
                            "{look:?} of {side} at {scale}, scrolled {phase}"
                        );
                        assert!(
                            apart <= Some(ROUNDING),
                            "{look:?} of {side} at {scale}, scrolled {phase}: {apart:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn a_tile_stays_within_half_a_pixel_of_where_it_was_laid_out() {
        for scale in SCALES {
            for phase in PHASES {
                let place = Place {
                    bounds: Rectangle::new(Point::new(7.3, 41.9), Size::new(SIZE, SIZE)),
                    offset: Vector::new(phase, 100.0 + phase),
                    scale,
                };
                let tile = place.square(0.0);
                let apart = tile.center() - place.bounds.center();
                let half = 0.5 / scale + 1e-3;
                assert!(apart.x.abs() <= half && apart.y.abs() <= half);
                assert_eq!(tile.width * scale, (SIZE * scale).round());
                let ring = place.square(3.0);
                assert_eq!(ring.width * scale, (SIZE * scale).round() + 6.0);
                assert!((ring.center() - tile.center()).x.abs() < 1e-3);
            }
        }
    }

    #[test]
    fn a_mark_comes_up_in_steps_and_goes_at_once() {
        let away = look(CheckState::Unchecked, Pointer::Away);
        let over = look(CheckState::Unchecked, Pointer::Over);
        let checked = look(CheckState::Checked, Pointer::Over);
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let end = HOVER_DURATION.as_millis() as u64;

        let mut motion = Motion::default();
        assert!(!motion.advance(away, at(0), false));
        assert_eq!(motion.opacity(away), 0.0);
        assert!(motion.advance(over, at(10), false), "it has only begun");
        assert_eq!(motion.opacity(over), 0.0);
        assert!(motion.advance(over, at(10 + end / 2), false));
        let faint = motion.opacity(over);
        assert!(0.0 < faint && faint < 0.5, "{faint}");
        // Checked before the faint check was all there, it goes on from it.
        assert!(motion.advance(checked, at(11 + end / 2), false));
        let sooner = motion.opacity(checked);
        assert!(faint <= sooner && sooner < 1.0, "{faint} then {sooner}");
        assert!(!motion.advance(checked, at(12 + 2 * end), false));
        assert_eq!(motion.opacity(checked), 1.0);
        assert!(!motion.advance(away, at(13 + 2 * end), false));
        assert_eq!(motion.opacity(away), 0.0, "nothing is left to fade");

        // Motion reduced, or drawn for the first time, it is there at once.
        assert!(!motion.advance(checked, at(14 + 2 * end), true));
        assert_eq!(motion.opacity(checked), 1.0);
        let mut first = Motion::default();
        assert!(!first.advance(checked, at(0), false));
        assert_eq!(first.opacity(checked), 1.0);
        // A frame drawn as something no frame has followed shows its end.
        assert_eq!(first.opacity(over), 0.5);
    }
}
