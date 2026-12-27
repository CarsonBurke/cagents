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

use std::ops::Range;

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

/// How many comparisons gathering the layers of one frame may take, and how
/// many of those one layer may. Past either, a layer is drawn on its own. A
/// comparison takes well under a nanosecond, and drawing a layer apart tens of
/// microseconds.
const COMPARISONS: Comparisons = Comparisons {
    frame: 1 << 18,
    layer: 1 << 17,
};

/// How many primitives drawn in a row are skipped at once where another layer
/// does not reach them.
const BLOCK: usize = 32;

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

    /// The pixels between the edges of `bounds` as the quad shader snaps them:
    /// `round(edge + 0.001)`, so an edge halfway between two pixels rounds up,
    /// as it does for a scissor.
    pub fn snapped(bounds: Rectangle) -> Self {
        // Working out an edge takes two products and two sums, and each may
        // round it by half the space between two floats. A driver may also
        // fuse them, so what counts is how large the parts are, not the edge.
        let error = |start: f32, length: f32| {
            (start.abs() + length.abs()) * 2.0 * f32::EPSILON
        };
        let first = |start: f32, length: f32| {
            (start + 0.001 - error(start, length) - 0.5).ceil() as i32
        };
        let last = |start: f32, length: f32| {
            (start + length + 0.001 + error(start, length) + 0.5).floor() as i32
        };

        Self {
            left: first(bounds.x, bounds.width),
            top: first(bounds.y, bounds.height),
            right: last(bounds.x, bounds.width),
            bottom: last(bounds.y, bounds.height),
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
        // Infinite bounds have edges that are infinite or, once transformed,
        // not a number. They reach everywhere.
        let start = |start: f32| {
            if start.is_nan() {
                i32::MIN
            } else {
                start.round() as i32
            }
        };
        let end = |start: f32, length: f32| {
            let end = start + length;

            if end.is_nan() {
                i32::MAX
            } else {
                end.round() as i32
            }
        };

        Self {
            left: start(bounds.x),
            top: start(bounds.y),
            right: end(bounds.x, bounds.width),
            bottom: end(bounds.y, bounds.height),
        }
    }

    /// The part of `region` these pixels cover.
    pub fn within(&self, region: Rectangle<u32>) -> Option<Rectangle<u32>> {
        let pixels = self.intersection(&Self {
            left: region.x as i32,
            top: region.y as i32,
            right: (region.x + region.width) as i32,
            bottom: (region.y + region.height) as i32,
        });

        (!pixels.is_empty()).then(|| Rectangle {
            x: pixels.left as u32,
            y: pixels.top as u32,
            width: (pixels.right - pixels.left) as u32,
            height: (pixels.bottom - pixels.top) as u32,
        })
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

/// How many comparisons may still be made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Comparisons {
    /// For all layers.
    frame: usize,
    /// For each layer.
    layer: usize,
}

impl Comparisons {
    /// Takes `count` comparisons, unless that many are not left.
    fn take(&mut self, count: usize) -> bool {
        if count > self.layer.min(self.frame) {
            return false;
        }

        self.layer -= count;
        self.frame -= count;
        true
    }
}

/// Which pixels a layer may change.
#[derive(Debug)]
struct Ink {
    scissor: Pixels,
    /// The pixels each primitive may change.
    drawn: Vec<(Level, Pixels)>,
    /// All of `drawn`, in runs of at most [`BLOCK`]. What a widget draws in a
    /// row is mostly close together, so a block covers little of the window.
    blocks: Vec<Block>,
    /// All of `drawn`.
    extent: Pixels,
    /// Whether the layer's clip cuts nothing off, so a larger one would leave
    /// what it draws as it is.
    unclipped: bool,
}

/// Primitives a layer draws in a row.
#[derive(Debug, Clone)]
struct Block {
    /// Where they are in [`Ink::drawn`].
    drawn: Range<usize>,
    /// The pixels they may change.
    extent: Pixels,
    lowest: Level,
    highest: Level,
}

impl Block {
    fn new(start: usize, drawn: &[(Level, Pixels)]) -> Option<Self> {
        let (&(level, extent), rest) = drawn.split_first()?;
        let block = Self {
            drawn: start..start + drawn.len(),
            extent,
            lowest: level,
            highest: level,
        };

        Some(rest.iter().fold(block, |block, (level, pixels)| Self {
            extent: block.extent.union(pixels),
            lowest: block.lowest.min(*level),
            highest: block.highest.max(*level),
            ..block
        }))
    }
}

/// How a later layer's pixels relate to those of an earlier one that would
/// draw it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Overlap {
    None,
    /// They share pixels, and what is on top there stays on top.
    InOrder,
    /// Something would be drawn over what it is now beneath, or ruling that
    /// out takes too many comparisons.
    Reordered,
}

/// Whether a layer draws a primitive of level `below` before any later one of
/// level `above`.
fn in_order(below: Level, above: Level) -> bool {
    below < above || (below == above && below.keeps_order())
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

        let blocks: Vec<_> = drawn
            .chunks(BLOCK)
            .enumerate()
            .filter_map(|(index, drawn)| Block::new(index * BLOCK, drawn))
            .collect();

        let extent = blocks
            .iter()
            .map(|block| block.extent)
            .reduce(|extent, block| extent.union(&block))?;

        Some(Self {
            scissor,
            drawn,
            blocks,
            extent,
            unclipped,
        })
    }

    /// Adds what a later layer draws to this one.
    fn append(&mut self, later: Self) {
        let start = self.drawn.len();

        self.extent = self.extent.union(&later.extent);
        self.drawn.extend(later.drawn);
        self.blocks
            .extend(later.blocks.into_iter().map(|block| Block {
                drawn: start + block.drawn.start..start + block.drawn.end,
                ..block
            }));
    }

    /// How `later` overlaps this layer if this layer also draws it.
    fn overlap(&self, later: &Self, left: &mut Comparisons) -> Overlap {
        if !left.take(1) {
            return Overlap::Reordered;
        }

        if !self.extent.overlaps(&later.extent) {
            return Overlap::None;
        }

        let mut overlap = Overlap::None;

        for above in &later.blocks {
            if !left.take(1 + self.blocks.len()) {
                return Overlap::Reordered;
            }

            if !self.extent.overlaps(&above.extent) {
                continue;
            }

            for below in &self.blocks {
                if !below.extent.overlaps(&above.extent) {
                    continue;
                }

                // Once anything overlaps, only a wrong order matters.
                let ordered = in_order(below.highest, above.lowest);

                if ordered && overlap == Overlap::InOrder {
                    continue;
                }

                if !left.take(below.drawn.len() * above.drawn.len()) {
                    return Overlap::Reordered;
                }

                match self.overlap_blocks(below, later, above) {
                    Overlap::None => {}
                    Overlap::InOrder => overlap = Overlap::InOrder,
                    Overlap::Reordered => return Overlap::Reordered,
                }
            }
        }

        overlap
    }

    /// How a block of `later` overlaps one of this layer.
    fn overlap_blocks(
        &self,
        below: &Block,
        later: &Self,
        above: &Block,
    ) -> Overlap {
        let mut overlap = Overlap::None;

        for (above, pixels) in &later.drawn[above.drawn.clone()] {
            for (below, others) in &self.drawn[below.drawn.clone()] {
                if !others.overlaps(pixels) {
                    continue;
                }

                if !in_order(*below, *above) {
                    return Overlap::Reordered;
                }

                overlap = Overlap::InOrder;
            }
        }

        overlap
    }
}

/// The pixels a layer of these bounds is scissored to.
fn scissor(bounds: Rectangle, window: Rectangle, scale: f32) -> Option<Pixels> {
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
    #[cfg(not(all(
        test,
        feature = "svg",
        feature = "image",
        feature = "geometry"
    )))]
    let limit = COMPARISONS;
    #[cfg(all(test, feature = "svg", feature = "image", feature = "geometry"))]
    let limit = tests::LIMIT.get();

    let _ = gather_within(limit, layers, window, scale);
}

/// Gathers the layers in at most so many comparisons, and returns how many it
/// made.
fn gather_within(
    limit: Comparisons,
    layers: &mut [Layer],
    window: Size<u32>,
    scale: f32,
) -> usize {
    let window = Rectangle::<f32>::from(Rectangle::with_size(window));

    // The layers that still draw something, by their index.
    let mut kept: Vec<(usize, Ink)> = Vec::new();
    let mut frame = limit.frame;

    for index in 0..layers.len() {
        let Some(ink) = Ink::new(&layers[index], window, scale) else {
            continue;
        };

        let mut left = Comparisons { frame, ..limit };
        let target =
            target(&kept, layers, index, &ink, window, scale, &mut left);
        frame = left.frame;

        let Some(Target { position, grown }) = target else {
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

        gathered.append(ink);
    }

    limit.frame - frame
}

/// The earliest of the kept layers that can draw the layer at `index`.
fn target(
    kept: &[(usize, Ink)],
    layers: &[Layer],
    index: usize,
    ink: &Ink,
    window: Rectangle,
    scale: f32,
    left: &mut Comparisons,
) -> Option<Target> {
    if !ink.unclipped {
        return None;
    }

    let mut target = None;

    for (position, (candidate_index, candidate)) in
        kept.iter().enumerate().rev()
    {
        let overlap = candidate.overlap(ink, left);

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
