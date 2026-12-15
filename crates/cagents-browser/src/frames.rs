//! Which buffer a pane's next frame goes into, and what to copy and damage.
//!
//! CEF hands the host each frame in a buffer of its own that it reuses for a
//! later frame as soon as the paint callback returns, so the host copies what
//! changed into a buffer of a small pool it shares with the compositor. A
//! buffer the compositor still holds cannot be written; when every buffer is
//! held, the frame is dropped and its changes wait for the next one.
//!
//! Each buffer remembers what changed since it was last written, so a copy
//! brings it fully up to date. Separately, the pane remembers what changed
//! since the last frame it presented, which is the damage that frame reports,
//! so a dropped frame's changes still reach the screen.

use crate::protocol::{Rect, Size};

/// Buffers in a pane's pool: one on screen, one queued, one being written.
pub const POOL_BUFFERS: usize = 3;

/// Pools are sized in steps of this many pixels, so resizing a pane a pixel
/// at a time does not reallocate its buffers each time.
const STEP: u32 = 128;

/// More separate rectangles than this are copied as their bounding box.
const MAX_RECTS: usize = 8;

/// The pool size for frames of `size`: the next step up in each dimension.
pub fn pool_size(size: Size) -> Size {
    let up = |extent: u32| extent.max(1).div_ceil(STEP).saturating_mul(STEP);
    Size::new(up(size.width), up(size.height))
}

/// Confines rectangles to `bounds`, dropping any left empty.
pub fn clip(rects: &[Rect], bounds: Size) -> Vec<Rect> {
    rects
        .iter()
        .filter_map(|rect| {
            let x1 = rect.x.saturating_add(rect.width).min(bounds.width);
            let y1 = rect.y.saturating_add(rect.height).min(bounds.height);
            (x1 > rect.x && y1 > rect.y).then(|| Rect {
                x: rect.x,
                y: rect.y,
                width: x1 - rect.x,
                height: y1 - rect.y,
            })
        })
        .collect()
}

/// Adds `add` to `into`. Many rectangles, or rectangles that cover most of
/// their bounding box, become that box: one larger copy is cheaper than many
/// small ones, and overlapping damage from several frames is common.
pub fn merge(into: &mut Vec<Rect>, add: &[Rect]) {
    into.extend_from_slice(add);
    if into.len() < 2 {
        return;
    }
    let x0 = into.iter().map(|r| r.x).min().unwrap_or(0);
    let y0 = into.iter().map(|r| r.y).min().unwrap_or(0);
    let x1 = into.iter().map(|r| r.x + r.width).max().unwrap_or(0);
    let y1 = into.iter().map(|r| r.y + r.height).max().unwrap_or(0);
    let area: u64 = into
        .iter()
        .map(|r| u64::from(r.width) * u64::from(r.height))
        .sum();
    let bounding = u64::from(x1 - x0) * u64::from(y1 - y0);
    if into.len() > MAX_RECTS || area * 4 >= bounding * 3 {
        into.clear();
        into.push(Rect {
            x: x0,
            y: y0,
            width: x1 - x0,
            height: y1 - y0,
        });
    }
}

fn whole(size: Size) -> Vec<Rect> {
    vec![Rect {
        x: 0,
        y: 0,
        width: size.width,
        height: size.height,
    }]
}

#[derive(Debug)]
struct Pool {
    generation: u32,
    size: Size,
    held: [bool; POOL_BUFFERS],
    /// What changed since each buffer was last written.
    stale: [Vec<Rect>; POOL_BUFFERS],
}

/// A copy to make: which buffer, which regions of the frame, and the damage
/// the frame reports.
#[derive(Debug, PartialEq, Eq)]
pub struct Copy {
    pub index: usize,
    pub regions: Vec<Rect>,
    pub damage: Vec<Rect>,
}

/// One pane's pool and damage bookkeeping.
#[derive(Debug, Default)]
pub struct Frames {
    pool: Option<Pool>,
    generations: u32,
    /// What changed since the last frame this pane presented.
    unpresented: Vec<Rect>,
    /// A frame was dropped for want of a buffer, so a release should ask for
    /// another paint: the dropped frame may have been the last.
    repaint: bool,
}

impl Frames {
    /// The pool size frames of `coded` need, if the current pool does not
    /// fit them: none yet, too small, or more than twice the area needed.
    pub fn needs_pool(&self, coded: Size) -> Option<Size> {
        let wanted = pool_size(coded);
        match &self.pool {
            Some(pool)
                if pool.size.width >= coded.width
                    && pool.size.height >= coded.height
                    && u64::from(pool.size.width) * u64::from(pool.size.height)
                        <= 2 * u64::from(wanted.width) * u64::from(wanted.height) =>
            {
                None
            }
            _ => Some(wanted),
        }
    }

    /// Starts a new pool of `size`. Returns its generation and the one it
    /// retires, if any.
    pub fn replace_pool(&mut self, size: Size) -> (u32, Option<u32>) {
        self.generations += 1;
        let generation = self.generations;
        let retired = self.pool.replace(Pool {
            generation,
            size,
            held: [false; POOL_BUFFERS],
            stale: std::array::from_fn(|_| whole(size)),
        });
        // Nothing on screen came from this pool.
        self.unpresented = whole(size);
        self.repaint = false;
        (generation, retired.map(|pool| pool.generation))
    }

    /// Gives up the pool, as a hidden pane does. Returns its generation.
    pub fn retire(&mut self) -> Option<u32> {
        self.repaint = false;
        self.pool.take().map(|pool| pool.generation)
    }

    pub fn generation(&self) -> Option<u32> {
        self.pool.as_ref().map(|pool| pool.generation)
    }

    /// Plans a frame of `coded` pixels whose `dirty` rectangles changed. The
    /// pool must fit it. `None` means every buffer is held and the frame is
    /// dropped; its changes are kept for the next one.
    pub fn paint(&mut self, coded: Size, dirty: &[Rect]) -> Option<Copy> {
        let pool = self.pool.as_mut()?;
        let dirty = clip(dirty, coded);
        for stale in &mut pool.stale {
            merge(stale, &dirty);
        }
        merge(&mut self.unpresented, &dirty);
        let Some(index) = pool.held.iter().position(|held| !held) else {
            self.repaint = true;
            return None;
        };
        pool.held[index] = true;
        let regions = clip(&std::mem::take(&mut pool.stale[index]), coded);
        let damage = clip(&std::mem::take(&mut self.unpresented), coded);
        Some(Copy {
            index,
            regions,
            damage,
        })
    }

    /// The copy into `index` failed, so the buffer is free again and its
    /// contents unknown.
    pub fn abandon(&mut self, index: usize, damage: Vec<Rect>) {
        if let Some(pool) = self.pool.as_mut()
            && let Some(held) = pool.held.get_mut(index)
        {
            *held = false;
            pool.stale[index] = whole(pool.size);
            merge(&mut self.unpresented, &damage);
        }
    }

    /// The compositor released a buffer. Returns whether to ask for another
    /// paint, because a frame was dropped while every buffer was held.
    pub fn release(&mut self, generation: u32, index: usize) -> bool {
        let Some(pool) = self
            .pool
            .as_mut()
            .filter(|pool| pool.generation == generation)
        else {
            return false;
        };
        let Some(held) = pool.held.get_mut(index) else {
            return false;
        };
        *held = false;
        std::mem::take(&mut self.repaint)
    }
}

/// Bytes per pixel of the frames CEF paints, BGRA.
pub const BYTES_PER_PIXEL: usize = 4;

/// A frame in memory: BGRA rows `stride` bytes apart, as CEF paints in
/// software and as a buffer in shared memory holds.
pub struct Pixels<'a> {
    pub bytes: &'a [u8],
    pub stride: usize,
    pub size: Size,
}

impl Pixels<'_> {
    /// Whether `bytes` holds every row of `size` at `stride`.
    fn complete(&self) -> bool {
        let row = self.size.width as usize * BYTES_PER_PIXEL;
        self.stride >= row
            && (self.size.height as usize)
                .checked_sub(1)
                .and_then(|rows| rows.checked_mul(self.stride))
                .and_then(|start| start.checked_add(row))
                .is_none_or(|end| end <= self.bytes.len())
    }
}

/// The rows of `rect` from `from` into `into` at `at`, both confined to
/// their sizes.
fn copy_rect(from: &Pixels<'_>, rect: Rect, into: &mut [u8], stride: usize, at: (u32, u32)) {
    let width = rect.width.min(from.size.width.saturating_sub(rect.x)) as usize;
    let height = rect.height.min(from.size.height.saturating_sub(rect.y)) as usize;
    let bytes = width * BYTES_PER_PIXEL;
    for row in 0..height {
        let source = (rect.y as usize + row) * from.stride + rect.x as usize * BYTES_PER_PIXEL;
        let target = (at.1 as usize + row) * stride + at.0 as usize * BYTES_PER_PIXEL;
        into[target..target + bytes].copy_from_slice(&from.bytes[source..source + bytes]);
    }
}

/// Copies `regions` of `frame` into `target`, a buffer of `size` pixels
/// with rows `stride` bytes apart, then `overlay` over it at its rectangle,
/// as a popup widget lies over the view it opened from: the software
/// counterpart of the host's GPU copy. What lies outside either image is
/// left out. Returns `false`, copying nothing, if an image is smaller than
/// its size and stride say.
pub fn blit(
    frame: &Pixels<'_>,
    target: &mut [u8],
    stride: usize,
    size: Size,
    regions: &[Rect],
    overlay: Option<(&Pixels<'_>, Rect)>,
) -> bool {
    let whole = Pixels {
        bytes: target,
        stride,
        size,
    };
    if !frame.complete() || !whole.complete() || overlay.is_some_and(|(image, _)| !image.complete())
    {
        return false;
    }
    let bounds = Size::new(
        frame.size.width.min(size.width),
        frame.size.height.min(size.height),
    );
    for rect in clip(regions, bounds) {
        copy_rect(frame, rect, target, stride, (rect.x, rect.y));
    }
    if let Some((image, at)) = overlay {
        for placed in clip(&[at], size) {
            let shown = Rect {
                x: 0,
                y: 0,
                width: placed.width,
                height: placed.height,
            };
            copy_rect(image, shown, target, stride, (placed.x, placed.y));
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: u32, y: u32, width: u32, height: u32) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn pools_grow_in_steps_and_shrink_only_when_far_too_big() {
        let mut frames = Frames::default();
        assert_eq!(
            frames.needs_pool(Size::new(2561, 1601)),
            Some(Size::new(2688, 1664))
        );
        frames.replace_pool(Size::new(2688, 1664));
        assert_eq!(frames.needs_pool(Size::new(2600, 1650)), None);
        assert_eq!(
            frames.needs_pool(Size::new(2700, 1650)),
            Some(Size::new(2816, 1664))
        );
        // Half the width still fits within twice the area.
        assert_eq!(frames.needs_pool(Size::new(1400, 1600)), None);
        assert_eq!(
            frames.needs_pool(Size::new(800, 600)),
            Some(Size::new(896, 640))
        );
    }

    #[test]
    fn a_new_pool_copies_and_damages_the_whole_frame_once_per_buffer() {
        let mut frames = Frames::default();
        let coded = Size::new(100, 50);
        frames.replace_pool(pool_size(coded));
        let first = frames.paint(coded, &[rect(0, 0, 10, 10)]).unwrap();
        assert_eq!(first.index, 0);
        assert_eq!(first.regions, vec![rect(0, 0, 100, 50)]);
        assert_eq!(first.damage, vec![rect(0, 0, 100, 50)]);
        let second = frames.paint(coded, &[rect(5, 5, 10, 10)]).unwrap();
        assert_eq!(second.index, 1);
        // The second buffer was never written, so it takes the whole frame.
        assert_eq!(second.regions, vec![rect(0, 0, 100, 50)]);
        // But only the new change is damage.
        assert_eq!(second.damage, vec![rect(5, 5, 10, 10)]);
    }

    #[test]
    fn a_dropped_frame_s_changes_reach_the_next_frame_and_a_release_repaints() {
        let mut frames = Frames::default();
        let coded = Size::new(100, 100);
        let (generation, _) = frames.replace_pool(pool_size(coded));
        for _ in 0..POOL_BUFFERS {
            frames.paint(coded, &[]).unwrap();
        }
        assert_eq!(frames.paint(coded, &[rect(90, 90, 10, 10)]), None);
        assert!(frames.release(generation, 0));
        // Only the first release after a drop asks for a paint.
        assert!(!frames.release(generation, 1));
        let next = frames.paint(coded, &[rect(0, 0, 1, 1)]).unwrap();
        assert_eq!(next.index, 0);
        assert!(next.damage.contains(&rect(90, 90, 10, 10)));
        assert!(next.regions.contains(&rect(90, 90, 10, 10)));
    }

    #[test]
    fn releases_from_a_retired_pool_are_ignored() {
        let mut frames = Frames::default();
        let coded = Size::new(100, 100);
        let (old, _) = frames.replace_pool(pool_size(coded));
        frames.paint(coded, &[]).unwrap();
        let (new, retired) = frames.replace_pool(pool_size(Size::new(300, 300)));
        assert_eq!(retired, Some(old));
        assert_ne!(old, new);
        assert!(!frames.release(old, 0));
        assert_eq!(frames.retire(), Some(new));
        assert_eq!(frames.paint(coded, &[]), None);
    }

    #[test]
    fn rectangles_merge_into_their_box_when_many_or_dense() {
        let mut regions = vec![rect(0, 0, 10, 10)];
        merge(&mut regions, &[rect(100, 100, 10, 10)]);
        assert_eq!(regions.len(), 2, "sparse rectangles stay apart");
        merge(&mut regions, &[rect(0, 0, 110, 110)]);
        assert_eq!(regions, vec![rect(0, 0, 110, 110)]);
        let mut many = Vec::new();
        for i in 0..=MAX_RECTS as u32 {
            merge(&mut many, &[rect(i * 20, 0, 1, 1)]);
        }
        assert_eq!(many.len(), 1);
    }

    #[test]
    fn clipping_drops_what_lies_outside() {
        let bounds = Size::new(10, 10);
        assert_eq!(
            clip(&[rect(5, 5, 10, 10), rect(20, 0, 5, 5)], bounds),
            vec![rect(5, 5, 5, 5)]
        );
    }

    /// An image whose every pixel's bytes are its value.
    fn filled(size: Size, stride: usize, value: u8) -> Vec<u8> {
        let mut bytes = vec![0; stride * size.height as usize];
        for row in bytes.chunks_mut(stride) {
            row[..size.width as usize * BYTES_PER_PIXEL].fill(value);
        }
        bytes
    }

    fn pixel(bytes: &[u8], stride: usize, x: usize, y: usize) -> u8 {
        bytes[y * stride + x * BYTES_PER_PIXEL]
    }

    #[test]
    fn a_software_frame_copies_only_its_regions_then_the_popup_over_them() {
        let frame_size = Size::new(8, 6);
        let frame_bytes = filled(frame_size, 32, 1);
        let frame = Pixels {
            bytes: &frame_bytes,
            stride: 32,
            size: frame_size,
        };
        // The pool's buffer is wider than the frame, with padded rows.
        let size = Size::new(10, 8);
        let stride = 48;
        let mut target = vec![0; stride * 8];
        let popup_bytes = filled(Size::new(3, 3), 12, 2);
        let popup = Pixels {
            bytes: &popup_bytes,
            stride: 12,
            size: Size::new(3, 3),
        };
        assert!(blit(
            &frame,
            &mut target,
            stride,
            size,
            &[rect(0, 0, 2, 2), rect(6, 4, 10, 10)],
            Some((&popup, rect(8, 6, 3, 3))),
        ));
        assert_eq!(pixel(&target, stride, 1, 1), 1);
        assert_eq!(pixel(&target, stride, 2, 2), 0, "outside the regions");
        // A region past the frame's edge stops at it.
        assert_eq!(pixel(&target, stride, 7, 5), 1);
        assert_eq!(pixel(&target, stride, 7, 4), 1);
        assert_eq!(pixel(&target, stride, 5, 5), 0);
        // The popup lies over the frame, cut at the buffer's edge.
        assert_eq!(pixel(&target, stride, 8, 6), 2);
        assert_eq!(pixel(&target, stride, 9, 7), 2);
        assert_eq!(pixel(&target, stride, 7, 6), 0);
    }

    #[test]
    fn an_image_shorter_than_its_size_says_is_not_copied() {
        let size = Size::new(4, 4);
        let short = vec![1; 4 * 4 * BYTES_PER_PIXEL - 1];
        let frame = Pixels {
            bytes: &short,
            stride: 16,
            size,
        };
        let mut target = vec![0; 64];
        assert!(!blit(
            &frame,
            &mut target,
            16,
            size,
            &[rect(0, 0, 4, 4)],
            None
        ));
        assert!(target.iter().all(|byte| *byte == 0));
        // Rows narrower than the stride says can't be either.
        let frame_bytes = vec![1; 64];
        let frame = Pixels {
            bytes: &frame_bytes,
            stride: 8,
            size,
        };
        assert!(!blit(&frame, &mut target, 16, size, &[], None));
    }
}
