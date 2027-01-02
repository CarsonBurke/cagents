//! The rounded corners of a page that reaches the foot of a tiled pane.
//!
//! A page's surface lies above the window, so the frame the window draws
//! around the pane is under it. What the page covers of that frame, a corner
//! at either end of its bottom edge, is drawn again on small surfaces above
//! the page.

use cosmic::iced::Color;

/// How a pane's corners look, in the widget's logical pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CornerStyle {
    /// Of the curve the page is cut to, inside the outline.
    pub radius: f32,
    pub outline: f32,
    pub edge: Color,
    /// What the pane lies on, seen past its corners.
    pub ground: Color,
}

/// The corners drawn over a page, one picture for the left and its mirror
/// image for the right.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PageCorners {
    pub left: bool,
    pub right: bool,
    /// The side of a corner's square, in the parent surface's logical pixels.
    pub side: i32,
    /// The same in physical pixels.
    pub pixels: u32,
    /// In physical pixels.
    radius: f32,
    outline: f32,
    edge: Color,
    ground: Color,
}

impl PageCorners {
    /// `scale` is the physical pixels to one of the widget's logical ones, of
    /// which `ui_scale` is the person's own share. `None` when no corner of
    /// the page is round.
    pub fn new(
        style: CornerStyle,
        (left, right): (bool, bool),
        scale: f32,
        ui_scale: f32,
    ) -> Option<Self> {
        if !(left || right) || style.radius <= 0.0 {
            return None;
        }
        // On whole pixels, as the pane's own frame draws it.
        let outline = if style.outline > 0.0 {
            (style.outline * scale).round().max(1.0)
        } else {
            0.0
        };
        let side = (style.radius * ui_scale).ceil().max(1.0);
        Some(Self {
            left,
            right,
            side: side as i32,
            pixels: (side * scale / ui_scale).round().max(1.0) as u32,
            radius: style.radius * scale,
            outline,
            edge: style.edge,
            ground: style.ground,
        })
    }

    /// Whether `other` draws the same picture, wherever it shows it.
    pub fn same_picture(&self, other: &Self) -> bool {
        Self {
            left: self.left,
            right: self.right,
            ..*other
        } == *self
    }

    /// The bottom left corner, or its mirror image, as premultiplied
    /// little-endian ARGB: clear over the page, then the outline, then the
    /// ground.
    pub fn draw(&self, mirrored: bool) -> Vec<u8> {
        let side = self.pixels;
        let [edge, ground] = [self.edge, self.ground]
            .map(|color| [color.r, color.g, color.b].map(|channel| channel * 255.0));
        let mut pixels = Vec::with_capacity((side * side * 4) as usize);
        for y in 0..side {
            for x in 0..side {
                let x = if mirrored { side - 1 - x } else { x };
                // From the middle of the curve, none of it where the curve
                // has ended.
                let across = (self.radius - (x as f32 + 0.5)).max(0.0);
                let down = (y as f32 + 0.5 - (side as f32 - self.radius)).max(0.0);
                let distance = across.hypot(down);
                let cover = (distance - self.radius + 0.5).clamp(0.0, 1.0);
                let past = if self.outline > 0.0 {
                    (distance - self.radius - self.outline + 0.5).clamp(0.0, 1.0)
                } else {
                    1.0
                };
                let channel = |index: usize| {
                    let color = edge[index] + (ground[index] - edge[index]) * past;
                    (color * cover).round() as u8
                };
                pixels.extend([
                    channel(2),
                    channel(1),
                    channel(0),
                    (cover * 255.0).round() as u8,
                ]);
            }
        }
        pixels
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STYLE: CornerStyle = CornerStyle {
        radius: 9.0,
        outline: 1.0,
        edge: Color::from_rgb(1.0, 0.0, 0.0),
        ground: Color::from_rgb(0.0, 0.0, 1.0),
    };

    fn pixel(picture: &[u8], side: u32, x: u32, y: u32) -> [u8; 4] {
        let at = ((y * side + x) * 4) as usize;
        picture[at..at + 4].try_into().unwrap()
    }

    #[test]
    fn a_corner_is_clear_over_the_page_and_the_ground_past_the_outline() {
        let corners = PageCorners::new(STYLE, (true, true), 2.0, 1.0).unwrap();
        assert_eq!((corners.side, corners.pixels), (9, 18));
        let (left, right) = (corners.draw(false), corners.draw(true));
        assert_eq!(left.len(), 18 * 18 * 4);
        assert_eq!(pixel(&left, 18, 17, 0), [0; 4], "the page");
        assert_eq!(pixel(&left, 18, 0, 17), [255, 0, 0, 255], "the ground");
        assert!(
            left.chunks_exact(4).any(|pixel| pixel == [0, 0, 255, 255]),
            "the outline"
        );
        for y in 0..18 {
            for x in 0..18 {
                let drawn = pixel(&left, 18, x, y);
                assert_eq!(drawn, pixel(&right, 18, 17 - x, y));
                assert!(drawn[..3].iter().all(|channel| *channel <= drawn[3]));
            }
        }
    }

    #[test]
    fn a_corner_without_an_outline_is_the_ground_alone() {
        let style = CornerStyle {
            outline: 0.0,
            ..STYLE
        };
        let corners = PageCorners::new(style, (true, true), 2.0, 1.0).unwrap();
        for pixel in corners.draw(false).chunks_exact(4) {
            assert_eq!(pixel, [pixel[3], 0, 0, pixel[3]]);
        }
    }

    #[test]
    fn a_corner_covers_whole_logical_pixels_at_any_scale() {
        let corners = PageCorners::new(STYLE, (true, false), 1.5 * 1.25, 1.25).unwrap();
        assert_eq!((corners.side, corners.pixels), (12, 18));
    }

    #[test]
    fn a_square_or_hidden_corner_needs_no_picture() {
        let square = CornerStyle {
            radius: 0.0,
            ..STYLE
        };
        assert_eq!(PageCorners::new(square, (true, true), 1.0, 1.0), None);
        assert_eq!(PageCorners::new(STYLE, (false, false), 1.0, 1.0), None);
    }

    #[test]
    fn which_corners_show_does_not_change_their_picture() {
        let both = PageCorners::new(STYLE, (true, true), 1.0, 1.0).unwrap();
        let left = PageCorners::new(STYLE, (true, false), 1.0, 1.0).unwrap();
        let larger = PageCorners::new(STYLE, (true, true), 2.0, 1.0).unwrap();
        assert!(both.same_picture(&left));
        assert!(!both.same_picture(&larger));
    }
}
