//! Draws layers together where that changes no pixel.
//!
//! A widget that clips what it draws gets a layer of its own, and rendering
//! sets up a pipeline again for every kind of primitive in every layer. Most
//! of those clips cut nothing off: a list row, an icon or a button fits the
//! bounds it is drawn in. Such a layer can be drawn as part of an earlier one
//! as long as it shares no pixel with anything it is then drawn before.
use crate::core::{Rectangle, Size};
use crate::graphics::Layer as _;
use crate::layer::Layer;

/// The kinds of primitives of a layer, in the order it draws them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Level {
    Quads,
    Triangles,
    Primitives,
    Images,
    Text,
}

impl Level {
    /// Whether a layer draws primitives of this level in the order they were
    /// added. It groups images by sampler and atlas, and blends its meshes
    /// onto the frame as one picture.
    fn keeps_order(self) -> bool {
        matches!(self, Self::Quads | Self::Text)
    }
}

/// A rectangle of physical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pixels {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

/// How far an edge may be from where it was worked out to be. It exceeds the
/// rasterizer's subpixel precision and what rounding a coordinate loses.
const TOLERANCE: f32 = 1.0 / 32.0;

impl Pixels {
    /// The pixels whose centers lie in `bounds`: those a rasterized rectangle
    /// covers, whether or not its edges are rounded to whole pixels first.
    pub fn covered(bounds: Rectangle) -> Self {
        Self {
            left: (bounds.x - 0.5 - TOLERANCE).ceil() as i32,
            top: (bounds.y - 0.5 - TOLERANCE).ceil() as i32,
            right: (bounds.x + bounds.width - 0.5 + TOLERANCE).ceil() as i32,
            bottom: (bounds.y + bounds.height - 0.5 + TOLERANCE).ceil() as i32,
        }
    }

    /// Every pixel `bounds` reaches into.
    pub fn touched(bounds: Rectangle) -> Self {
        Self {
            left: (bounds.x - TOLERANCE).floor() as i32,
            top: (bounds.y - TOLERANCE).floor() as i32,
            right: (bounds.x + bounds.width + TOLERANCE).ceil() as i32,
            bottom: (bounds.y + bounds.height + TOLERANCE).ceil() as i32,
        }
    }

    /// The pixels between the rounded edges of `bounds`, which is how a layer
    /// is scissored and text is clipped.
    pub fn rounded(bounds: Rectangle) -> Self {
        Self {
            left: bounds.x.round() as i32,
            top: bounds.y.round() as i32,
            right: (bounds.x + bounds.width).round() as i32,
            bottom: (bounds.y + bounds.height).round() as i32,
        }
    }

    fn is_empty(&self) -> bool {
        self.left >= self.right || self.top >= self.bottom
    }

    fn overlaps(&self, other: &Self) -> bool {
        self.left < other.right
            && other.left < self.right
            && self.top < other.bottom
            && other.top < self.bottom
    }

    fn contains(&self, other: &Self) -> bool {
        self.left <= other.left
            && self.top <= other.top
            && self.right >= other.right
            && self.bottom >= other.bottom
    }

    fn intersection(&self, other: &Self) -> Self {
        Self {
            left: self.left.max(other.left),
            top: self.top.max(other.top),
            right: self.right.min(other.right),
            bottom: self.bottom.min(other.bottom),
        }
    }

    fn union(&self, other: &Self) -> Self {
        Self {
            left: self.left.min(other.left),
            top: self.top.min(other.top),
            right: self.right.max(other.right),
            bottom: self.bottom.max(other.bottom),
        }
    }
}

/// Which pixels a layer may change.
#[derive(Debug)]
struct Ink {
    scissor: Pixels,
    /// The pixels each primitive may change.
    drawn: Vec<(Level, Pixels)>,
    /// All of `drawn`.
    extent: Pixels,
    /// Whether the layer's clip cuts nothing off, so a larger one would leave
    /// what it draws as it is.
    unclipped: bool,
}

/// How a later layer's pixels relate to those of an earlier one that would
/// draw it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Overlap {
    None,
    /// They share pixels, and what is on top there stays on top.
    InOrder,
    /// Something would be drawn over what it is now beneath.
    Reordered,
}

impl Ink {
    /// Returns `None` for a layer that changes no pixel.
    fn new(layer: &Layer, window: Rectangle, scale: f32) -> Option<Self> {
        if layer.is_empty() {
            return None;
        }

        let scissor = scissor(layer.bounds, window, scale)?;
        // A custom primitive is drawn to fit the layer's clip.
        let mut unclipped = layer.primitives.is_empty();
        let mut drawn: Vec<(Level, Pixels)> = Vec::new();

        let mut add = |level, pixels: Pixels| {
            if pixels.is_empty() {
                return;
            }

            unclipped &= scissor.contains(&pixels);
            let pixels = pixels.intersection(&scissor);

            // Neighbouring texts are often clipped to the same bounds.
            if !pixels.is_empty() && drawn.last() != Some(&(level, pixels)) {
                drawn.push((level, pixels));
            }
        };

        for pixels in layer.quads.pixels(scale) {
            add(Level::Quads, pixels);
        }

        for item in &layer.triangles {
            item.pixels(scale, |pixels| add(Level::Triangles, pixels));
        }

        if !layer.primitives.is_empty() {
            add(Level::Primitives, scissor);
        }

        #[cfg(any(feature = "svg", feature = "image"))]
        for image in &layer.images {
            add(Level::Images, crate::image::pixels(image, scale));
        }

        for item in &layer.text {
            item.pixels(scale, |pixels| add(Level::Text, pixels));
        }

        let extent = drawn
            .iter()
            .map(|(_, pixels)| *pixels)
            .reduce(|extent, pixels| extent.union(&pixels))?;

        Some(Self {
            scissor,
            drawn,
            extent,
            unclipped,
        })
    }

    /// How `later` overlaps this layer if this layer also draws it.
    fn overlap(&self, later: &Self) -> Overlap {
        if !self.extent.overlaps(&later.extent) {
            return Overlap::None;
        }

        let mut overlap = Overlap::None;

        for (above, pixels) in &later.drawn {
            if !self.extent.overlaps(pixels) {
                continue;
            }

            for (below, others) in &self.drawn {
                if !others.overlaps(pixels) {
                    continue;
                }

                if below < above || (below == above && below.keeps_order()) {
                    overlap = Overlap::InOrder;
                } else {
                    return Overlap::Reordered;
                }
            }
        }

        overlap
    }
}

/// The pixels a layer of these bounds is scissored to.
fn scissor(
    bounds: Rectangle,
    window: Rectangle,
    scale: f32,
) -> Option<Pixels> {
    let visible = window.intersection(&(bounds * scale))?;
    let _ = visible.snap()?;

    Some(Pixels::rounded(visible))
}

/// The layer that can draw another.
struct Target {
    /// Its position among the layers kept.
    position: usize,
    /// The larger clip it needs for that, and the pixels that covers.
    grown: Option<(Rectangle, Pixels)>,
}

/// Moves what each layer draws into the earliest layer that can draw it
/// without changing a pixel, and leaves the layer it came from empty.
///
/// The layers must be ready to be prepared for a window of this physical size
/// and scale factor.
pub fn gather(layers: &mut [Layer], window: Size<u32>, scale: f32) {
    #[cfg(all(
        test,
        feature = "svg",
        feature = "image",
        feature = "geometry"
    ))]
    if tests::APART.get() {
        return;
    }

    let window = Rectangle::<f32>::from(Rectangle::with_size(window));

    // The layers that still draw something, by their index.
    let mut kept: Vec<(usize, Ink)> = Vec::new();

    for index in 0..layers.len() {
        let Some(ink) = Ink::new(&layers[index], window, scale) else {
            continue;
        };

        let Some(Target { position, grown }) =
            target(&kept, layers, index, &ink, window, scale)
        else {
            kept.push((index, ink));
            continue;
        };

        let (into, gathered) = &mut kept[position];
        let (head, tail) = layers.split_at_mut(index);
        let layer = &mut head[*into];

        layer.merge(&mut tail[0]);

        if let Some((bounds, scissor)) = grown {
            layer.bounds = bounds;
            gathered.scissor = scissor;
        }

        gathered.extent = gathered.extent.union(&ink.extent);
        gathered.drawn.extend(ink.drawn);
    }
}

/// The earliest of the kept layers that can draw the layer at `index`.
fn target(
    kept: &[(usize, Ink)],
    layers: &[Layer],
    index: usize,
    ink: &Ink,
    window: Rectangle,
    scale: f32,
) -> Option<Target> {
    if !ink.unclipped {
        return None;
    }

    let mut target = None;

    for (position, (candidate_index, candidate)) in
        kept.iter().enumerate().rev()
    {
        let overlap = candidate.overlap(ink);

        if overlap == Overlap::Reordered {
            break;
        }

        if candidate.scissor.contains(&ink.extent) {
            target = Some(Target {
                position,
                grown: None,
            });
        } else if candidate.unclipped {
            let bounds =
                layers[*candidate_index].bounds.union(&layers[index].bounds);

            // Rounding could leave the union a pixel short of either.
            if let Some(scissor) = scissor(bounds, window, scale)
                && scissor.contains(&candidate.extent)
                && scissor.contains(&ink.extent)
            {
                target = Some(Target {
                    position,
                    grown: Some((bounds, scissor)),
                });
            }
        }

        // An even earlier layer would draw it beneath this one.
        if overlap == Overlap::InOrder {
            break;
        }
    }

    target
}

#[cfg(all(test, feature = "svg", feature = "image", feature = "geometry"))]
mod tests;
