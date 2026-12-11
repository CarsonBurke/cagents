use std::{
    collections::{HashMap, HashSet},
    fmt,
    sync::Arc,
    time::Duration,
};

use serde::{Deserialize, Serialize};

use crate::model::CardId;

const POSITION_EPSILON: f32 = 0.25;
const VELOCITY_EPSILON: f32 = 0.5;
/// Where the camera stops approaching its target and takes it.
///
/// A spring only ever nears its target, and every frame it is still moving
/// rebuilds the strip. Within half a logical pixel, and slow enough to cover
/// less than that again in a 60 Hz frame, what is left cannot be seen, so
/// finishing it there costs nothing visible. The speed bound is what keeps a
/// camera that is merely passing its target from being stopped on it.
const SETTLE_DISTANCE: f32 = 0.5;
const SETTLE_SPEED: f32 = 30.0;
const SCROLL_SYNC_EPSILON: f32 = 0.5;
const LAYOUT_DURATION: Duration = Duration::from_millis(220);

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum CardWidth {
    Fraction(f32),
    Fixed(f32),
}

impl CardWidth {
    pub fn fraction(fraction: f32) -> Result<Self, WorkspaceError> {
        validate_positive_finite(fraction, "width fraction")?;
        Ok(Self::Fraction(fraction))
    }

    pub fn fixed(logical_pixels: f32) -> Result<Self, WorkspaceError> {
        validate_positive_finite(logical_pixels, "fixed width")?;
        Ok(Self::Fixed(logical_pixels))
    }

    pub fn resolve(self, viewport_width: f32, limits: WidthLimits) -> f32 {
        match self {
            // Fractions describe the actual strip viewport, including the full
            // width preset. Drag bounds are enforced before storing a fraction.
            Self::Fraction(fraction) if viewport_width > 0.0 => viewport_width * fraction,
            Self::Fraction(_) => limits.minimum,
            Self::Fixed(logical_pixels) => logical_pixels.clamp(limits.minimum, limits.maximum),
        }
    }

    /// The first of `presets`, fractions narrowest first, wider than this
    /// width; past the widest, or from a fixed width, the narrowest.
    pub fn next_preset(self, presets: &[f32]) -> Self {
        let narrowest = presets.first().copied().unwrap_or(1.0);
        let next = match self {
            Self::Fraction(fraction) => presets
                .iter()
                .copied()
                .find(|preset| *preset > fraction + f32::EPSILON)
                .unwrap_or(narrowest),
            Self::Fixed(_) => narrowest,
        };
        Self::Fraction(next)
    }

    fn validate(self) -> Result<Self, WorkspaceError> {
        match self {
            Self::Fraction(value) => Self::fraction(value),
            Self::Fixed(value) => Self::fixed(value),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct WidthLimits {
    pub minimum: f32,
    pub maximum: f32,
}

impl WidthLimits {
    pub fn new(minimum: f32, maximum: f32) -> Result<Self, WorkspaceError> {
        validate_positive_finite(minimum, "minimum card width")?;
        validate_positive_finite(maximum, "maximum card width")?;
        if minimum > maximum {
            return Err(WorkspaceError::InvalidWidthLimits { minimum, maximum });
        }
        Ok(Self { minimum, maximum })
    }
}

impl Default for WidthLimits {
    fn default() -> Self {
        Self {
            minimum: READABLE_PANE_WIDTH,
            maximum: 1_920.0,
        }
    }
}

/// The narrowest a pane is laid out beside others, which also bounds how
/// many fit side by side: a 2560 px window with the sidebar open fits four,
/// and a workspace 2880 px or wider fits six.
pub const READABLE_PANE_WIDTH: f32 = 480.0;

/// The fractions Cycle pane width offers that every layout has: a third,
/// a half, two thirds and the whole workspace.
const BASE_PRESETS: [f32; 4] = [1.0 / 3.0, 0.5, 2.0 / 3.0, 1.0];

/// How many panes fit side by side in a strip `viewport_width` wide: as many
/// as stay at least the minimum width with the gaps between them, and no
/// more than `most`, the person's own limit. Never less than one.
pub fn panes_side_by_side(viewport_width: f32, config: WorkspaceConfig, most: usize) -> usize {
    let inner =
        (finite_nonnegative(viewport_width) - config.leading_padding - config.trailing_padding)
            .max(0.0);
    let minimum = config.width_limits.minimum;
    let pane = |count: usize| (inner - config.gap * (count - 1) as f32) / count as f32;
    // Each pane after the first also costs a gap. The small allowance keeps
    // a viewport an exact multiple of the minimum from rounding a pane down;
    // the loop below takes back any that went under it.
    let capacity = ((inner + config.gap) / (minimum + config.gap) + 1e-3)
        .floor()
        .max(1.0) as usize;
    let mut count = capacity.min(most).max(1);
    while count > 1 && pane(count) < minimum {
        count -= 1;
    }
    count
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceCard {
    pub id: CardId,
    pub accessible_name: String,
    pub width: CardWidth,
}

pub use crate::names::{MAX_CARD_NAME_CHARS, normalize_card_name};

impl WorkspaceCard {
    pub fn new(
        id: CardId,
        accessible_name: impl Into<String>,
        width: CardWidth,
    ) -> Result<Self, WorkspaceError> {
        let accessible_name = normalize_card_name(&accessible_name.into())
            .ok_or(WorkspaceError::EmptyAccessibleName)?;

        Ok(Self {
            id,
            accessible_name,
            width: width.validate()?,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceConfig {
    pub gap: f32,
    pub leading_padding: f32,
    pub trailing_padding: f32,
    pub overscan: f32,
    pub reveal_margin: f32,
    pub animation_omega: f32,
    pub width_limits: WidthLimits,
}

impl Default for WorkspaceConfig {
    fn default() -> Self {
        Self {
            gap: 0.0,
            leading_padding: 0.0,
            trailing_padding: 0.0,
            overscan: 360.0,
            reveal_margin: 12.0,
            animation_omega: 30.0,
            width_limits: WidthLimits::default(),
        }
    }
}

impl WorkspaceConfig {
    pub fn validate(self) -> Result<Self, WorkspaceError> {
        validate_nonnegative_finite(self.gap, "card gap")?;
        validate_nonnegative_finite(self.leading_padding, "leading padding")?;
        validate_nonnegative_finite(self.trailing_padding, "trailing padding")?;
        validate_nonnegative_finite(self.overscan, "overscan")?;
        validate_nonnegative_finite(self.reveal_margin, "reveal margin")?;
        validate_positive_finite(self.animation_omega, "animation frequency")?;
        WidthLimits::new(self.width_limits.minimum, self.width_limits.maximum)?;
        Ok(self)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CardGeometry {
    pub id: CardId,
    pub index: usize,
    pub start: f32,
    pub end: f32,
}

impl CardGeometry {
    pub fn width(self) -> f32 {
        self.end - self.start
    }

    fn width_within_boundaries(self) -> f32 {
        let width = self.width();
        // Layout widgets reconstruct the right edge as start + width. The
        // subtraction above can round upward, so its inverse addition may
        // exceed our canonical edge. Correct only that one-unit overshoot;
        // changing the disjointness tolerance would hide real overlaps.
        if width.is_finite() && width > 0.0 && self.start + width > self.end {
            width.next_down()
        } else {
            width
        }
    }
}

/// How far two panes' widths may overshoot the viewport and still count as
/// fitting it side by side, absorbing fractions such as 1/2 + 1/2 rounding up.
const WIDTH_TOLERANCE: f32 = 0.5;

#[derive(Debug, Clone, PartialEq)]
pub struct StripGeometry {
    cards: Vec<CardGeometry>,
    prefix_ends: Vec<f32>,
    total_width: f32,
    /// Panes drawn across the viewport although they prefer to be narrower.
    filled: Vec<CardId>,
}

impl StripGeometry {
    pub fn build(cards: &[WorkspaceCard], viewport_width: f32, config: WorkspaceConfig) -> Self {
        Self::build_holding(cards, viewport_width, config, None, |_| false)
    }

    /// Builds the strip, keeping the panes in `held` filled and every other
    /// pane at its own width, instead of deciding afresh which panes fill.
    /// A resize gesture holds the decision it started with, so dragging one
    /// divider never makes a neighbour jump between its width and the
    /// viewport's halfway through the drag.
    ///
    /// A `hidden` pane keeps its slot, so every pane keeps its index, but
    /// takes no width and no gap: the strip is laid out as if it were gone.
    fn build_holding(
        cards: &[WorkspaceCard],
        viewport_width: f32,
        config: WorkspaceConfig,
        held: Option<&HashSet<CardId>>,
        hidden: impl Fn(CardId) -> bool,
    ) -> Self {
        let viewport_width = finite_nonnegative(viewport_width);
        let shown = |index: usize| !hidden(cards[index].id);
        let count = (0..cards.len()).filter(|&index| shown(index)).count();
        let mut cursor = config.leading_padding;
        let mut geometry = Vec::with_capacity(cards.len());
        let mut prefix_ends = Vec::with_capacity(cards.len());
        let available = (viewport_width
            - config.leading_padding
            - config.trailing_padding
            - config.gap * count.saturating_sub(1) as f32)
            .max(0.0);
        let preferred: Vec<f32> = cards
            .iter()
            .enumerate()
            .map(|(index, card)| {
                if shown(index) {
                    card.width.resolve(viewport_width, config.width_limits)
                } else {
                    0.0
                }
            })
            .collect();
        let preferred_total = preferred.iter().sum::<f32>();
        let expand = count > 1 && preferred_total > 0.0 && preferred_total < available;
        // Panes that overflow the viewport scroll. A pane too narrow to read
        // there, which cannot share the viewport whole with either neighbour,
        // fills the viewport instead: the strip then pages one pane at a time
        // rather than resting with that pane beside the start of one laid out
        // wider than the part of it that shows. Narrow panes that pair up,
        // such as three half-width terminals, keep their widths and page two
        // at a time. Stored preferences are untouched, so the narrow width
        // returns once everything fits again.
        let overflow = count > 1 && preferred_total > available;
        let readable = config.width_limits.minimum.min(available);
        let inner = (viewport_width - config.leading_padding - config.trailing_padding).max(0.0);
        let pairs = |index: usize, other: Option<usize>| {
            other
                .and_then(|other| preferred.get(other))
                .is_some_and(|other| {
                    preferred[index] + config.gap + other <= inner + WIDTH_TOLERANCE
                })
        };
        let previous_shown = |index: usize| (0..index).rev().find(|&other| shown(other));
        let next_shown = |index: usize| (index + 1..cards.len()).find(|&other| shown(other));
        let last_shown = (0..cards.len()).rev().find(|&index| shown(index));
        let fills = |index: usize| match held {
            Some(held) => held.contains(&cards[index].id),
            None => {
                overflow
                    && preferred[index] < readable
                    && !pairs(index, previous_shown(index))
                    && !pairs(index, next_shown(index))
            }
        };
        let mut filled = Vec::new();
        let mut placed = false;

        for (index, card) in cards.iter().enumerate() {
            if !shown(index) {
                geometry.push(CardGeometry {
                    id: card.id,
                    index,
                    start: cursor,
                    end: cursor,
                });
                prefix_ends.push(cursor);
                continue;
            }
            if placed {
                cursor += config.gap;
            }
            placed = true;
            let start = cursor;
            let width = if count == 1 && viewport_width > 0.0 {
                available
            } else if expand {
                // Fill spare space proportionally without changing the user's
                // preferences. Adding another pane can restore those widths.
                preferred[index] / preferred_total * available
            } else if fills(index) {
                filled.push(card.id);
                available
            } else {
                preferred[index]
            };
            let end = if expand && Some(index) == last_shown {
                // Absorb rounding at the outer edge, avoiding a fractional
                // scroll range when the panes exactly fill the viewport.
                viewport_width - config.trailing_padding
            } else {
                start + width
            };
            geometry.push(CardGeometry {
                id: card.id,
                index,
                start,
                end,
            });
            prefix_ends.push(end);
            cursor = end;
        }

        let total_width = if count == 0 {
            config.leading_padding + config.trailing_padding
        } else {
            cursor + config.trailing_padding
        };
        // An empty strip still owns the viewport.
        let total_width = total_width.max(viewport_width);

        Self {
            cards: geometry,
            prefix_ends,
            total_width,
            filled,
        }
    }

    pub fn cards(&self) -> &[CardGeometry] {
        &self.cards
    }

    pub fn total_width(&self) -> f32 {
        self.total_width
    }

    pub fn card(&self, id: CardId) -> Option<CardGeometry> {
        self.cards.iter().copied().find(|card| card.id == id)
    }

    pub fn card_at(&self, index: usize) -> Option<CardGeometry> {
        self.cards.get(index).copied()
    }

    pub fn intersecting_range(&self, start: f32, end: f32) -> std::ops::Range<usize> {
        if self.cards.is_empty() || end <= start {
            return 0..0;
        }

        let first = self
            .prefix_ends
            .partition_point(|card_end| *card_end <= start);
        let count = self.cards[first..].partition_point(|card| card.start < end);
        first..first + count
    }

    pub fn max_offset(&self, viewport_width: f32) -> f32 {
        (self.total_width - finite_nonnegative(viewport_width)).max(0.0)
    }

    pub fn focus_offset(
        &self,
        id: CardId,
        viewport_width: f32,
        current_offset: f32,
    ) -> Option<f32> {
        let card = self.card(id)?;
        let viewport_width = finite_nonnegative(viewport_width);
        // A pane as wide as the viewport can still end an ulp past
        // `start + viewport_width`, so the lower bound is capped at `start`
        // rather than trusting `width() <= viewport_width` to order them.
        let lowest = (card.end - viewport_width).min(card.start);
        let target = if card.width() > viewport_width || !current_offset.is_finite() {
            card.start
        } else {
            // Keep a fully visible pane stationary; otherwise expose only its
            // hidden edge, preserving as much of its neighbor as possible.
            current_offset.clamp(lowest, card.start)
        };
        Some(target.clamp(0.0, self.max_offset(viewport_width)))
    }

    /// Where the camera comes to rest when `id` takes focus: as near the
    /// [minimal movement](Self::focus_offset) as it can be without showing
    /// part of a pane.
    ///
    /// Moving as little as possible can rest with a neighbour cut at the
    /// viewport edge: a half-width pane focused between its partner and a
    /// full-width pane shows half of a page laid out for the whole strip.
    /// Where some offset shows the focused pane and only whole panes beside
    /// it, the nearest such offset wins; panes whose widths cannot tile the
    /// viewport keep the minimal movement. A viewport reflow keeps using
    /// [`Self::focus_offset`], so resizing the window never snaps the strip.
    pub fn rest_offset(&self, id: CardId, viewport_width: f32, current_offset: f32) -> Option<f32> {
        let target = self.focus_offset(id, viewport_width, current_offset)?;
        let card = self.card(id)?;
        let viewport_width = finite_nonnegative(viewport_width);
        let max_offset = self.max_offset(viewport_width);
        if !self.cuts_a_pane(target, viewport_width) {
            return Some(target);
        }
        let window = self.intersecting_range(
            (card.end - viewport_width).max(0.0),
            card.start + viewport_width,
        );
        self.cards[window]
            .iter()
            .flat_map(|other| [other.start, other.end - viewport_width])
            .map(|offset| offset.clamp(0.0, max_offset))
            .filter(|offset| {
                *offset <= card.start + WIDTH_TOLERANCE
                    && offset + viewport_width + WIDTH_TOLERANCE >= card.end
                    && !self.cuts_a_pane(*offset, viewport_width)
            })
            .min_by(|a, b| (a - target).abs().total_cmp(&(b - target).abs()))
            .or(Some(target))
    }

    /// Whether a viewport at `offset` shows only part of some pane.
    fn cuts_a_pane(&self, offset: f32, viewport_width: f32) -> bool {
        let end = offset + viewport_width;
        self.cards[self.intersecting_range(offset, end)]
            .iter()
            .any(|card| card.start < offset - WIDTH_TOLERANCE || card.end > end + WIDTH_TOLERANCE)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VisibilityClass {
    Visible,
    Overscan,
    Offscreen,
}

impl VisibilityClass {
    pub fn is_mounted(self) -> bool {
        matches!(self, Self::Visible | Self::Overscan)
    }

    pub fn keeps_visual_resources_hot(self) -> bool {
        self.is_mounted()
    }

    pub fn hibernation_directive(self) -> HibernationDirective {
        match self {
            Self::Visible => HibernationDirective::KeepInteractive,
            Self::Overscan => HibernationDirective::KeepWarm,
            Self::Offscreen => HibernationDirective::MayHibernate,
        }
    }
}

impl From<VisibilityClass> for crate::model::Exposure {
    fn from(visibility: VisibilityClass) -> Self {
        match visibility {
            VisibilityClass::Visible => Self::Visible,
            VisibilityClass::Overscan => Self::Prefetch,
            VisibilityClass::Offscreen => Self::Offscreen,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HibernationDirective {
    KeepInteractive,
    KeepWarm,
    MayHibernate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VisibilityTransition {
    pub id: CardId,
    pub from: VisibilityClass,
    pub to: VisibilityClass,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MountedCard {
    pub id: CardId,
    pub start: f32,
    /// The slot the card occupies in the strip right now.
    pub width: f32,
    /// The width its contents are laid out at. A pane that is still opening
    /// has its final width here while `width` grows towards it, so the strip
    /// reveals finished contents instead of reflowing cramped ones.
    pub content_width: f32,
    pub visibility: VisibilityClass,
}

impl MountedCard {
    pub fn end(self) -> f32 {
        self.start + self.width
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ViewportProjection {
    pub viewport_width: f32,
    pub offset: f32,
    pub total_width: f32,
    pub mounted: Vec<MountedCard>,
}

impl ViewportProjection {
    pub fn mounted_ids(&self) -> impl Iterator<Item = CardId> + '_ {
        self.mounted.iter().map(|card| card.id)
    }

    pub fn mounted_are_disjoint(&self) -> bool {
        self.mounted.iter().all(|card| {
            card.start.is_finite()
                && card.width.is_finite()
                && card.start >= 0.0
                && card.width > 0.0
                && card.end() <= self.total_width
        }) && self
            .mounted
            .windows(2)
            .all(|pair| pair[0].end() <= pair[1].start)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FocusDirection {
    Left,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusTarget {
    Card(CardId),
    WorkspaceToolbar,
    Unchanged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FocusHandoff {
    pub unmounting: CardId,
    pub target: FocusTarget,
}

/// Allocation-free ring of exact programmatic scroll offsets that the native
/// scrollable may report after a later camera frame has already been issued.
/// Exact samples avoid mistaking a real scrollbar drag through the animated
/// range for delayed programmatic feedback.
#[derive(Debug, Clone, Copy, PartialEq)]
struct ScrollSync {
    offsets: [f32; 32],
    len: usize,
    next: usize,
    latest: f32,
}

impl ScrollSync {
    fn new(offset: f32) -> Self {
        let mut sync = Self {
            offsets: [f32::NAN; 32],
            len: 0,
            next: 0,
            latest: offset,
        };
        sync.record(offset);
        sync
    }

    fn record(&mut self, offset: f32) {
        self.offsets[self.next] = offset;
        self.next = (self.next + 1) % self.offsets.len();
        self.len = (self.len + 1).min(self.offsets.len());
        self.latest = offset;
    }

    fn take_recognized(&mut self, offset: f32) -> bool {
        let Some(index) = self.offsets[..self.len]
            .iter()
            .position(|issued| (offset - issued).abs() <= SCROLL_SYNC_EPSILON)
        else {
            return false;
        };
        self.offsets[index] = f32::NAN;
        true
    }

    fn is_latest(self, offset: f32) -> bool {
        (offset - self.latest).abs() <= SCROLL_SYNC_EPSILON
    }

    fn take_recognized_after_clamp(&mut self, offset: f32, maximum: f32) -> bool {
        if (offset - maximum).abs() > SCROLL_SYNC_EPSILON {
            return false;
        }
        let Some(index) = self.offsets[..self.len]
            .iter()
            .position(|issued| *issued > maximum)
        else {
            return false;
        };
        self.offsets[index] = f32::NAN;
        true
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Camera {
    offset: f32,
    target: f32,
    velocity: f32,
    omega: f32,
    animating: bool,
}

impl Camera {
    pub fn new(omega: f32) -> Result<Self, WorkspaceError> {
        validate_positive_finite(omega, "animation frequency")?;
        Ok(Self {
            offset: 0.0,
            target: 0.0,
            velocity: 0.0,
            omega,
            animating: false,
        })
    }

    pub fn offset(self) -> f32 {
        self.offset
    }

    pub fn target(self) -> f32 {
        self.target
    }

    pub fn velocity(self) -> f32 {
        self.velocity
    }

    pub fn is_animating(self) -> bool {
        self.animating
    }

    pub fn jump_to(&mut self, offset: f32) {
        self.offset = finite_nonnegative(offset);
        self.target = self.offset;
        self.velocity = 0.0;
        self.animating = false;
    }

    pub fn animate_to(&mut self, target: f32) {
        let target = finite_nonnegative(target);
        self.animating = (target - self.offset).abs() > POSITION_EPSILON
            || self.velocity.abs() > VELOCITY_EPSILON;
        // Too near to animate is there already. A target left a hair away
        // would never be reached, and a card whose edge fell in between would
        // stay a destination.
        self.target = if self.animating { target } else { self.offset };
    }

    pub fn interrupt(&mut self) {
        self.target = self.offset;
        self.velocity = 0.0;
        self.animating = false;
    }

    pub fn clamp(&mut self, maximum: f32) {
        let maximum = finite_nonnegative(maximum);
        self.offset = self.offset.clamp(0.0, maximum);
        self.target = self.target.clamp(0.0, maximum);
        if self.offset == self.target && self.velocity.abs() <= VELOCITY_EPSILON {
            self.velocity = 0.0;
            self.animating = false;
        }
    }

    pub fn step(&mut self, elapsed: Duration) -> bool {
        if !self.animating {
            return false;
        }

        let before = self.offset;
        let seconds = elapsed.as_secs_f32().max(0.0);
        if !seconds.is_finite() || seconds == 0.0 {
            return false;
        }

        let displacement = self.offset - self.target;
        let coefficient = self.velocity + self.omega * displacement;
        let decay = (-self.omega * seconds).exp();
        self.offset = self.target + (displacement + coefficient * seconds) * decay;
        self.velocity = (self.velocity - self.omega * coefficient * seconds) * decay;

        if (self.offset - self.target).abs() <= SETTLE_DISTANCE
            && self.velocity.abs() <= SETTLE_SPEED
        {
            self.offset = self.target;
            self.velocity = 0.0;
            self.animating = false;
        }

        (self.offset - before).abs() > f32::EPSILON
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ViewportUpdate {
    pub offset_changed: bool,
    pub transitions: Vec<VisibilityTransition>,
}

impl ViewportUpdate {
    pub fn unchanged() -> Self {
        Self {
            offset_changed: false,
            transitions: Vec::new(),
        }
    }
}

/// The view and any navigation already in flight before a passive strip edit.
/// This preserves pane identities rather than raw offsets, which can point at
/// different content after a peer inserts, resizes, or reorders panes.
#[derive(Debug, Clone)]
pub struct ViewportAnchor {
    /// The leftmost visible pane at its reading position.
    position: Option<ViewportPoint>,
    /// The selected pane, when it begins inside the viewport. It is where the
    /// reader types, so it keeps its place before the reading edge does.
    selection: Option<ViewportPoint>,
    destination: Option<ViewportPoint>,
    destination_reveals_focus: bool,
    camera: Camera,
    geometry_revision: u64,
    visibility: HashMap<CardId, VisibilityClass>,
}

#[derive(Debug, Clone, Copy)]
struct ViewportPoint {
    card: CardGeometry,
    offset: f32,
    fraction: f32,
}

impl ViewportPoint {
    fn capture(
        geometry: &StripGeometry,
        offset: f32,
        viewport_width: f32,
        preferred: Option<CardId>,
    ) -> Option<Self> {
        let end = offset + viewport_width;
        let card = preferred
            .and_then(|id| geometry.card(id))
            .filter(|card| card.start < end && card.end > offset)
            .or_else(|| {
                let index = geometry.intersecting_range(offset, end).next()?;
                geometry.card_at(index)
            })?;
        Some(Self {
            card,
            offset,
            fraction: (offset - card.start) / card.width(),
        })
    }

    fn resolve(self, geometry: &StripGeometry) -> Option<f32> {
        let card = geometry.card(self.card.id)?;
        // Avoid rounding a running spring's coordinates on a no-op projection.
        Some(
            if card.start == self.card.start && card.end == self.card.end {
                self.offset
            } else if card.width() == self.card.width() || self.fraction < 0.0 {
                // A pane that begins inside the viewport keeps its on-screen
                // start; scaling a negative fraction would move it away.
                self.offset + (card.start - self.card.start)
            } else {
                card.start + self.fraction * card.width()
            },
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PendingClose {
    id: CardId,
    handoff: FocusHandoff,
    /// The pane the keyboard goes back to once the close lands, when it was
    /// out of view as the close began and so could not take it then.
    back: Option<CardId>,
}

/// A pane taken out of the strip while whatever decides its removal runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HiddenCard {
    /// The pane had the keyboard, which goes back to it if it returns.
    was_focused: bool,
    /// The pane given the keyboard in its place; while it still has it, the
    /// keyboard comes back with the pane.
    successor: Option<CardId>,
}

/// Transient presentation geometry. Durable cards and `geometry()` always hold
/// the target widths, so saving or switching worktrees cannot persist a frame.
#[derive(Debug, Clone)]
struct LayoutTransition {
    from_total_width: f32,
    from_bounds: Option<Vec<(f32, f32)>>,
    from_widths: Vec<f32>,
    geometry: StripGeometry,
    elapsed: Duration,
}

/// A geometry revision no workspace in this process has used: a rebuilt
/// workspace never repeats one its predecessor reported.
fn next_geometry_revision() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// How many panes the user chose that the workspace remembers, for
/// [`Workspace::arrived_from`]: enough to step back through a few closes.
const CHOSEN_PANES: usize = 16;

#[derive(Debug, Clone)]
pub struct Workspace {
    cards: Vec<WorkspaceCard>,
    card_indices: Arc<HashMap<CardId, usize>>,
    focused: Option<CardId>,
    /// The panes the user chose, by asking for them rather than passing the
    /// pointer over them, or by closing the pane they were on, most recent
    /// last and each once. A closed pane leaves it. See
    /// [`Workspace::arrived_from`].
    chosen: Vec<CardId>,
    viewport_width: f32,
    geometry: StripGeometry,
    geometry_revision: u64,
    layout_transition: Option<LayoutTransition>,
    /// New panes whose slot is still growing. Their contents mount at once at
    /// the final width and are revealed through the slot. This survives
    /// retargeting so rapid insertions never lay contents out in a partial one.
    opening: HashSet<CardId>,
    camera: Camera,
    scroll_sync: Option<ScrollSync>,
    visibility: HashMap<CardId, VisibilityClass>,
    visibility_bands: Option<VisibilityBands>,
    pending_widget_focus: Option<CardId>,
    pending_close: Option<PendingClose>,
    /// The pane an [`Workspace::arrange`] handed focus to because it removed
    /// the focused one. The [`Workspace::restore_viewport_anchor`] that ends
    /// the passive edit brings it into view if the restored camera does not.
    focus_handoff: Option<CardId>,
    /// Panes out of sight: they keep their place in the order but take no
    /// room, mount nothing and take no keyboard. See [`Self::hide_card`].
    hidden: HashMap<CardId, HiddenCard>,
    resize_limits: Option<(CardId, WidthLimits)>,
    /// The panes a resize gesture keeps filled until it ends; see
    /// [`StripGeometry::build_holding`].
    held_fill: Option<HashSet<CardId>>,
    config: WorkspaceConfig,
}

impl Workspace {
    pub fn new(config: WorkspaceConfig) -> Result<Self, WorkspaceError> {
        let config = config.validate()?;
        Ok(Self {
            cards: Vec::new(),
            card_indices: Arc::default(),
            focused: None,
            chosen: Vec::new(),
            viewport_width: 0.0,
            geometry: StripGeometry::build(&[], 0.0, config),
            geometry_revision: next_geometry_revision(),
            layout_transition: None,
            opening: HashSet::new(),
            camera: Camera::new(config.animation_omega)?,
            scroll_sync: None,
            visibility: HashMap::new(),
            visibility_bands: None,
            pending_widget_focus: None,
            pending_close: None,
            focus_handoff: None,
            hidden: HashMap::new(),
            resize_limits: None,
            held_fill: None,
            config,
        })
    }

    /// A strip holding `cards` in order, focused on the first, as adding them
    /// one at a time unfocused would leave it. The indices, geometry and
    /// visibility are built once for the whole strip rather than once per
    /// card, so restoring a scope costs time in proportion to its panes.
    pub fn with_cards(
        config: WorkspaceConfig,
        cards: impl IntoIterator<Item = WorkspaceCard>,
    ) -> Result<Self, WorkspaceError> {
        let mut workspace = Self::new(config)?;
        workspace.cards = cards
            .into_iter()
            .map(|card| WorkspaceCard::new(card.id, card.accessible_name, card.width))
            .collect::<Result<_, _>>()?;
        workspace.rebuild_card_indices();
        if workspace.card_indices.len() != workspace.cards.len() {
            let duplicate = workspace
                .cards
                .iter()
                .enumerate()
                .find(|(index, card)| workspace.card_indices[&card.id] != *index)
                .map(|(_, card)| card.id)
                .expect("a lost index belongs to a repeated card");
            return Err(WorkspaceError::DuplicateCard(duplicate));
        }
        workspace.focused = workspace.cards.first().map(|card| card.id);
        workspace.pending_widget_focus = workspace.focused;
        workspace.rebuild_geometry();
        workspace.refresh_visibility(false);
        Ok(workspace)
    }

    pub fn cards(&self) -> &[WorkspaceCard] {
        &self.cards
    }

    /// Changes whenever the strip's geometry does, and differs between
    /// workspaces, so a caller can tell that pane widths it derived still
    /// hold.
    pub fn geometry_revision(&self) -> u64 {
        self.geometry_revision
    }

    pub fn order(&self) -> impl ExactSizeIterator<Item = CardId> + '_ {
        self.cards.iter().map(|card| card.id)
    }

    /// The panes in sight, in order: every pane but those hidden while they
    /// close.
    pub fn shown(&self) -> impl Iterator<Item = CardId> + '_ {
        self.order().filter(|id| !self.is_hidden(*id))
    }

    /// Whether `id` is out of sight while whatever decides its removal runs.
    pub fn is_hidden(&self, id: CardId) -> bool {
        self.hidden.contains_key(&id)
    }

    pub fn focused(&self) -> Option<CardId> {
        self.focused
    }

    pub fn focused_index(&self) -> Option<usize> {
        let focused = self.focused?;
        self.index_of(focused)
    }

    pub fn card(&self, id: CardId) -> Option<&WorkspaceCard> {
        self.cards.get(*self.card_indices.get(&id)?)
    }

    pub fn geometry(&self) -> &StripGeometry {
        &self.geometry
    }

    /// The card's place in the strip, found through the card index rather
    /// than by searching the strip.
    pub fn card_geometry(&self, id: CardId) -> Option<CardGeometry> {
        let index = *self.card_indices.get(&id)?;
        self.geometry
            .card_at(index)
            .filter(|card| card.id == id)
            .or_else(|| self.geometry.card(id))
    }

    /// The card whose trailing edge currently sits on the viewport's own
    /// trailing edge, if any.
    ///
    /// That is where whatever is docked beside the strip draws its edge, so a
    /// rule of the card's own there would double it. It follows the camera:
    /// any card can be scrolled against the edge, and the last card of a strip
    /// that does not fill the viewport never is.
    pub fn card_at_viewport_edge(&self) -> Option<CardId> {
        let edge = self.camera.offset() + self.viewport_width;
        self.presentation_geometry()
            .cards()
            .iter()
            .find(|card| (card.end - edge).abs() < 0.5)
            .map(|card| card.id)
    }

    pub fn camera(&self) -> Camera {
        self.camera
    }

    pub fn is_animating(&self) -> bool {
        self.camera.is_animating() || self.layout_transition.is_some()
    }

    /// Whether the card's contents are laid out at the width they will keep.
    /// An opening card's are, while its slot is still growing.
    pub fn width_is_settled(&self, id: CardId) -> bool {
        self.layout_transition.is_none() || self.opening.contains(&id)
    }

    pub fn presentation_geometry(&self) -> &StripGeometry {
        self.layout_transition
            .as_ref()
            .map_or(&self.geometry, |transition| &transition.geometry)
    }

    pub fn viewport_width(&self) -> f32 {
        self.viewport_width
    }

    /// Convert a drag's rendered width back into a preference. Underfilled
    /// strips expand proportionally, so storing the visible width directly
    /// would expand it again and make the divider jump ahead of the pointer.
    /// A pane out of sight takes no room, so only the shown ones count.
    pub fn preferred_width_for_resize(&self, id: CardId, visible_width: f32) -> f32 {
        let shown = self
            .cards
            .iter()
            .filter(|card| !self.is_hidden(card.id))
            .collect::<Vec<_>>();
        if shown.len() < 2 {
            return visible_width;
        }
        let available = (self.viewport_width
            - self.config.leading_padding
            - self.config.trailing_padding
            - self.config.gap * shown.len().saturating_sub(1) as f32)
            .max(0.0);
        let others = shown
            .iter()
            .filter(|card| card.id != id)
            .map(|card| {
                card.width
                    .resolve(self.viewport_width, self.config.width_limits)
            })
            .sum::<f32>();
        if others > 0.0 && visible_width + others < available {
            visible_width * (others / (available - visible_width))
        } else {
            visible_width
        }
    }
    /// The next width preset for `id` that changes how wide it is drawn.
    ///
    /// A preset is judged by the width the strip would draw, not the width it
    /// stores: beside panes that overflow the viewport, a narrow preset fills
    /// it, so pressing for it would visibly do nothing. When no preset changes
    /// what is drawn, such as for a lone pane, which always fills, the stored
    /// preference still advances for when the pane has company.
    pub fn next_width_preset(&self, id: CardId, most: usize) -> Option<CardWidth> {
        let index = *self.card_indices.get(&id)?;
        let current = self.cards[index].width;
        let drawn = self.geometry.card(id)?.width();
        let presets = self.width_presets(most);
        let mut cards = self.cards.clone();
        let mut next = current.next_preset(&presets);
        for _ in 0..presets.len() {
            cards[index].width = next;
            let width = self
                .build_geometry_for(&cards)
                .card(id)
                .map_or(drawn, |card| card.width());
            if (width - drawn).abs() > WIDTH_TOLERANCE {
                return Some(next);
            }
            next = next.next_preset(&presets);
        }
        Some(current.next_preset(&presets))
    }

    /// The fractions [`Self::next_width_preset`] steps through, narrowest
    /// first: a quarter, a fifth and so on down to one of `most`, each only
    /// while that many panes [fit side by side](panes_side_by_side) here, then
    /// the [base presets](BASE_PRESETS). A third goes too when `most` is
    /// fewer than three.
    pub fn width_presets(&self, most: usize) -> Vec<f32> {
        let fit = panes_side_by_side(self.viewport_width, self.config, most);
        (4..=fit)
            .rev()
            .map(|count| 1.0 / count as f32)
            .chain(
                BASE_PRESETS
                    .into_iter()
                    .filter(|preset| most >= 3 || *preset > 1.0 / 3.0),
            )
            .collect()
    }

    pub fn fractional_width_limits(&self) -> WidthLimits {
        let available = self.viewport_width;
        let maximum = if available > 0.0 {
            // Fractional panes can exceed the fixed-card maximum on wide
            // screens. Keep their rendered width reachable by the splitter.
            available
        } else {
            self.config.width_limits.minimum
        };
        WidthLimits {
            minimum: self.config.width_limits.minimum.min(maximum),
            maximum,
        }
    }

    /// Existing presets can render below the drag minimum on a compact
    /// viewport. Let a gesture grow from that size without jumping to the
    /// minimum, while refusing to shrink it further.
    pub fn card_resize_limits(&self, id: CardId) -> WidthLimits {
        if let Some((resizing, limits)) = self.resize_limits
            && resizing == id
        {
            return limits;
        }
        let limits = self.fractional_width_limits();
        self.geometry.card(id).map_or(limits, |card| WidthLimits {
            minimum: limits.minimum.min(card.width()),
            maximum: limits.maximum.max(card.width()),
        })
    }

    pub fn begin_card_resize(&mut self, id: CardId) -> WidthLimits {
        if let Some((resizing, limits)) = self.resize_limits
            && resizing == id
        {
            return limits;
        }
        let limits = self.card_resize_limits(id);
        self.resize_limits = Some((id, limits));
        // The neighbours keep whether they fill for the length of the drag;
        // the dragged pane is drawn at the width it is being given.
        self.held_fill = Some(
            self.geometry
                .filled
                .iter()
                .copied()
                .filter(|card| *card != id)
                .collect(),
        );
        limits
    }

    /// Ends a resize of `id`. The strip then decides again which panes fill,
    /// so a neighbour the new width leaves unable to share the viewport fills
    /// it once the pointer lets go.
    pub fn finish_card_resize(&mut self, id: CardId) -> ViewportUpdate {
        if self
            .resize_limits
            .is_none_or(|(resizing, _)| resizing != id)
        {
            return ViewportUpdate::unchanged();
        }
        self.resize_limits = None;
        let held = self.held_fill.take();
        if held.is_some_and(|held| {
            let filled = self.build_geometry(self.viewport_width).filled;
            filled.len() == held.len() && filled.iter().all(|card| held.contains(card))
        }) {
            return ViewportUpdate::unchanged();
        }
        self.rebuild_geometry();
        self.reveal_focused();
        self.refresh_visibility(false)
    }

    pub fn visibility(&self, id: CardId) -> Option<VisibilityClass> {
        self.card(id).map(|_| {
            self.visibility
                .get(&id)
                .copied()
                .unwrap_or(VisibilityClass::Offscreen)
        })
    }

    /// Whether the card intersects the current viewport. A destination
    /// can be mounted and marked Visible before the camera reaches it.
    pub fn is_in_viewport(&self, id: CardId) -> bool {
        !self.hidden.contains_key(&id)
            && self
                .visibility_bands
                .as_ref()
                .zip(self.card_indices.get(&id))
                .is_some_and(|(bands, index)| bands.visible.contains(index))
    }

    /// Whether a card on screen is one the camera is leaving or crossing on
    /// its way somewhere else, rather than one it is heading for.
    pub fn is_passing(&self, id: CardId) -> bool {
        if !self.camera.is_animating() {
            return false;
        }
        let (Some(bands), Some(index)) = (&self.visibility_bands, self.card_indices.get(&id))
        else {
            return false;
        };
        bands.visible.contains(index) && !bands.arriving.contains(index)
    }

    /// Only cards in the visible/overscan band, without scanning the strip.
    pub fn mounted_visibility(&self) -> impl Iterator<Item = (CardId, VisibilityClass)> + '_ {
        self.visibility.iter().map(|(&id, &class)| (id, class))
    }

    pub(crate) fn card_indices(&self) -> &Arc<HashMap<CardId, usize>> {
        &self.card_indices
    }

    pub fn pending_close(&self) -> Option<FocusHandoff> {
        self.pending_close.map(|pending| pending.handoff)
    }

    pub fn add_card(
        &mut self,
        card: WorkspaceCard,
        index: usize,
        focus: bool,
    ) -> Result<ViewportUpdate, WorkspaceError> {
        if self.index_of(card.id).is_some() {
            return Err(WorkspaceError::DuplicateCard(card.id));
        }
        if index > self.cards.len() {
            return Err(WorkspaceError::IndexOutOfBounds {
                index,
                len: self.cards.len(),
            });
        }

        let animate = focus && !self.cards.is_empty() && self.viewport_width > 0.0;
        let previous = animate.then(|| self.presentation_geometry().clone());
        let id = card.id;
        self.cards.insert(
            index,
            WorkspaceCard::new(card.id, card.accessible_name, card.width)?,
        );
        self.rebuild_card_indices();
        if self.focused.is_none() || focus {
            self.focused = Some(id);
            self.pending_widget_focus = Some(id);
        }
        if focus {
            self.choose(id);
        }
        self.rebuild_geometry();
        if let Some(previous) = previous {
            self.begin_layout_transition(previous);
        }
        if focus {
            self.reveal_focused();
        }
        Ok(self.refresh_visibility(false))
    }

    pub fn set_card_width(
        &mut self,
        id: CardId,
        width: CardWidth,
    ) -> Result<ViewportUpdate, WorkspaceError> {
        let index = self.index_of(id).ok_or(WorkspaceError::UnknownCard(id))?;
        self.cards[index].width = width.validate()?;
        self.rebuild_geometry();
        self.reveal_focused();
        Ok(self.refresh_visibility(false))
    }

    /// The width [`Self::fit_panes`] gives every shown pane: the share of the
    /// viewport that puts as many panes [side by side](panes_side_by_side)
    /// as fit at the minimum width, no more than `most`, and never more than
    /// there are. `None` without a shown pane or a measured viewport.
    pub fn fitted_width(&self, most: usize) -> Option<CardWidth> {
        self.fit(most).map(|(_, width)| width)
    }

    /// How many panes [`Self::fit_panes`] puts side by side, and their width.
    fn fit(&self, most: usize) -> Option<(usize, CardWidth)> {
        let shown = self.shown().count();
        if shown == 0 || self.viewport_width <= 0.0 {
            return None;
        }
        let config = self.config;
        let inner =
            (self.viewport_width - config.leading_padding - config.trailing_padding).max(0.0);
        let count = shown.min(panes_side_by_side(self.viewport_width, config, most));
        let pane = (inner - config.gap * (count - 1) as f32) / count as f32;
        Some((count, CardWidth::Fraction(pane / self.viewport_width)))
    }

    /// Gives every shown pane the [fitted width](Self::fitted_width), so as
    /// many panes as fit sit side by side and the rest follow at the same
    /// width, reachable by scrolling. The panes resize in one animation.
    ///
    /// The camera then rests on whole panes with the focused one among them:
    /// the leftmost pane in view stays leftmost while that keeps the focused
    /// pane in view; otherwise the view moves just far enough to bring the
    /// focused pane to its nearer edge. `None` when there is nothing to fit.
    pub fn fit_panes(&mut self, most: usize) -> Option<ViewportUpdate> {
        self.fit_panes_keeping(most, |_| false)
    }

    /// [Fits](Self::fit_panes) every shown pane but those `keep` names,
    /// which keep the width they have, as a pane someone sized does where
    /// the fitted width is only a default.
    pub fn fit_panes_keeping(
        &mut self,
        most: usize,
        keep: impl Fn(CardId) -> bool,
    ) -> Option<ViewportUpdate> {
        let (fitting, width) = self.fit(most)?;
        let shown: Vec<usize> = (0..self.cards.len())
            .filter(|&index| !self.is_hidden(self.cards[index].id))
            .collect();
        // The shown pane leftmost in view now, judged by what is drawn.
        let offset = self.camera.target();
        let leftmost = shown
            .iter()
            .position(|&index| {
                self.presentation_geometry()
                    .card_at(index)
                    .is_some_and(|card| card.end > offset + WIDTH_TOLERANCE)
            })
            .unwrap_or(0);
        let focused = self
            .focused
            .and_then(|id| self.index_of(id))
            .and_then(|index| shown.iter().position(|&shown| shown == index))
            .unwrap_or(leftmost);
        let first = if focused < leftmost {
            focused
        } else if focused >= leftmost + fitting {
            focused + 1 - fitting
        } else {
            leftmost
        }
        .min(shown.len() - fitting);

        let previous = self.presentation_geometry().clone();
        let camera = self.camera;
        let mut changed = false;
        for &index in &shown {
            if !keep(self.cards[index].id) && self.cards[index].width != width {
                self.cards[index].width = width;
                changed = true;
            }
        }
        if changed {
            self.rebuild_geometry();
            self.camera = camera;
            self.begin_layout_transition(previous);
        }
        // The window takes the viewport less its padding, as the strip's
        // first panes do from its start: it begins that padding before its
        // first pane. With padding no wider than the gap between panes, no
        // pane beside the window shows.
        let target = self
            .geometry
            .card_at(shown[first])
            .map_or(0.0, |card| card.start - self.config.leading_padding)
            .clamp(0.0, self.geometry.max_offset(self.viewport_width));
        if !changed && (self.camera.target() - target).abs() <= POSITION_EPSILON {
            return Some(ViewportUpdate::unchanged());
        }
        self.camera.animate_to(target);
        Some(self.refresh_visibility(false))
    }

    /// Width presets animate; direct drag updates use `set_card_width` so the
    /// boundary continues to follow the pointer without a trailing animation.
    pub fn animate_card_width(
        &mut self,
        id: CardId,
        width: CardWidth,
    ) -> Result<ViewportUpdate, WorkspaceError> {
        let index = self.index_of(id).ok_or(WorkspaceError::UnknownCard(id))?;
        let width = width.validate()?;
        if self.cards[index].width == width {
            return Ok(ViewportUpdate::unchanged());
        }
        let previous = self.presentation_geometry().clone();
        let camera = self.camera;
        self.cards[index].width = width;
        self.rebuild_geometry();
        self.camera = camera;
        self.begin_layout_transition(previous);
        self.reveal_focused();
        Ok(self.refresh_visibility(false))
    }

    pub fn rename_card(
        &mut self,
        id: CardId,
        accessible_name: impl Into<String>,
    ) -> Result<(), WorkspaceError> {
        let accessible_name = normalize_card_name(&accessible_name.into())
            .ok_or(WorkspaceError::EmptyAccessibleName)?;
        let index = self.index_of(id).ok_or(WorkspaceError::UnknownCard(id))?;
        self.cards[index].accessible_name = accessible_name;
        Ok(())
    }

    pub fn reorder(
        &mut self,
        id: CardId,
        destination: usize,
    ) -> Result<ViewportUpdate, WorkspaceError> {
        let source = self.index_of(id).ok_or(WorkspaceError::UnknownCard(id))?;
        if destination >= self.cards.len() {
            return Err(WorkspaceError::IndexOutOfBounds {
                index: destination,
                len: self.cards.len(),
            });
        }
        if source != destination {
            let card = self.cards.remove(source);
            self.cards.insert(destination, card);
            self.rebuild_card_indices();
            self.rebuild_geometry();
            self.reveal_focused();
        }
        Ok(self.refresh_visibility(false))
    }

    /// Edits the live strip, in one step, to hold `cards` in this order.
    ///
    /// Cards it no longer holds are closed, new ones are inserted without
    /// focus, and the ones it keeps take the given names and widths. The
    /// indices, geometry and visibility are rebuilt once for the whole edit,
    /// so mirroring a strip costs time in proportion to its panes rather than
    /// to their square, as one call per pane would.
    ///
    /// The result is the strip's final state, never an intermediate one. A
    /// focused card that stays keeps focus. A focused card that goes hands it
    /// to the card that followed it, or failing that the one before it, among
    /// the cards that stay; with none staying, the first card. A hidden card
    /// never takes focus, so with every card hidden nothing has it. That
    /// handoff asks once for keyboard focus, and [`Self::restore_viewport_anchor`]
    /// brings the card into view if the restored camera leaves it unmounted.
    pub fn arrange(
        &mut self,
        cards: impl IntoIterator<Item = WorkspaceCard>,
    ) -> Result<ViewportUpdate, WorkspaceError> {
        let cards = cards
            .into_iter()
            .map(|card| WorkspaceCard::new(card.id, card.accessible_name, card.width))
            .collect::<Result<Vec<_>, _>>()?;
        let mut kept = HashSet::with_capacity(cards.len());
        if let Some(card) = cards.iter().find(|card| !kept.insert(card.id)) {
            return Err(WorkspaceError::DuplicateCard(card.id));
        }
        let unchanged_layout = cards.len() == self.cards.len()
            && cards
                .iter()
                .zip(&self.cards)
                .all(|(card, current)| card.id == current.id && card.width == current.width);
        if unchanged_layout {
            // Only names can differ, and they lay nothing out.
            self.cards = cards;
            return Ok(ViewportUpdate::unchanged());
        }

        // A kept card that moves relative to the other kept cards, or changes
        // width, moves the focused one as a reorder or resize would. Cards
        // that are only inserted around the focused one do not.
        let mut survivors = self.cards.iter().filter(|card| kept.contains(&card.id));
        let mut resized_or_moved = false;
        for card in cards
            .iter()
            .filter(|card| self.card_indices.contains_key(&card.id))
        {
            let current = survivors
                .next()
                .expect("every kept card is a survivor in some order");
            resized_or_moved |= current.id != card.id || current.width != card.width;
        }
        let removed = self
            .cards
            .iter()
            .enumerate()
            .filter(|(_, card)| !kept.contains(&card.id))
            .map(|(index, card)| (index, card.id))
            .collect::<Vec<_>>();
        let handoff = self.focused.and_then(|focused| {
            let index = removed
                .iter()
                .find(|(_, id)| *id == focused)
                .map(|(index, _)| *index)?;
            // A pane already closing cannot take focus it would then leave
            // behind, unless nothing else is left to take it.
            let closing = self.pending_close.map(|pending| pending.id);
            let shown = |card: &&WorkspaceCard| !self.is_hidden(card.id);
            let survivor = |card: &&WorkspaceCard| {
                kept.contains(&card.id) && Some(card.id) != closing && shown(card)
            };
            Some(
                self.cards[index + 1..]
                    .iter()
                    .find(survivor)
                    .or_else(|| self.cards[..index].iter().rev().find(survivor))
                    .or_else(|| {
                        cards
                            .iter()
                            .find(|card| Some(card.id) != closing && shown(card))
                    })
                    .or_else(|| cards.iter().find(shown))
                    .map(|card| card.id),
            )
        });

        for &(_, id) in &removed {
            // The ordinary close bookkeeping, without its per-card rebuild.
            self.hidden.remove(&id);
            self.visibility.remove(&id);
            if self.pending_widget_focus == Some(id) {
                self.pending_widget_focus = None;
            }
            if self.pending_close.is_some_and(|pending| pending.id == id) {
                self.pending_close = None;
            }
            if self
                .resize_limits
                .is_some_and(|(resizing, _)| resizing == id)
            {
                self.resize_limits = None;
                self.held_fill = None;
            }
        }
        if !removed.is_empty() {
            self.chosen.retain(|chosen| kept.contains(chosen));
        }
        self.cards = cards;
        self.rebuild_card_indices();
        if let Some(target) = handoff {
            self.focused = target;
            self.pending_widget_focus = target;
            self.focus_handoff = target;
        } else if self.focused.is_none() {
            // Like the first card added to an empty strip.
            let first = self.shown().next();
            self.focused = first;
            self.pending_widget_focus = first;
        }
        self.rebuild_geometry();
        if !removed.is_empty() || resized_or_moved {
            self.reveal_focused();
        }
        Ok(self.refresh_visibility(false))
    }

    /// [`Self::arrange`] without the cards in `removed`.
    pub fn remove_cards(&mut self, removed: &HashSet<CardId>) -> ViewportUpdate {
        if !self.cards.iter().any(|card| removed.contains(&card.id)) {
            return ViewportUpdate::unchanged();
        }
        let cards = self
            .cards
            .iter()
            .filter(|card| !removed.contains(&card.id))
            .cloned()
            .collect::<Vec<_>>();
        self.arrange(cards)
            .expect("the strip's own cards are valid and distinct")
    }

    pub fn move_focused(
        &mut self,
        direction: FocusDirection,
    ) -> Result<ViewportUpdate, WorkspaceError> {
        let focused = self.focused.ok_or(WorkspaceError::NoFocusedCard)?;
        let source = self
            .index_of(focused)
            .ok_or(WorkspaceError::UnknownCard(focused))?;
        let destination = self.next_shown(source, direction);
        self.reorder(focused, destination)
    }

    /// The index of the pane beside `index` in `direction`, passing over
    /// hidden panes, or `index` itself at an end of the strip.
    fn next_shown(&self, index: usize, direction: FocusDirection) -> usize {
        self.shown_beside(index, direction).unwrap_or(index)
    }

    fn shown_beside(&self, index: usize, direction: FocusDirection) -> Option<usize> {
        let shown = |other: &usize| !self.is_hidden(self.cards[*other].id);
        match direction {
            FocusDirection::Left => (0..index).rev().find(shown),
            FocusDirection::Right => (index + 1..self.cards.len()).find(shown),
        }
    }

    /// The shown pane that takes over from the pane at `index`: the one after
    /// it, or else the one before.
    fn shown_neighbour(&self, index: usize) -> Option<CardId> {
        self.shown_beside(index, FocusDirection::Right)
            .or_else(|| self.shown_beside(index, FocusDirection::Left))
            .map(|other| self.cards[other].id)
    }

    /// Gives `id` the keyboard as the user's choice. See
    /// [`Self::focus_without_scrolling`] for a pane the pointer only rests on.
    pub fn focus(&mut self, id: CardId) -> Result<ViewportUpdate, WorkspaceError> {
        let update = self.focus_card(id, true)?;
        self.choose(id);
        Ok(update)
    }

    pub fn focus_without_scrolling(
        &mut self,
        id: CardId,
    ) -> Result<ViewportUpdate, WorkspaceError> {
        if self.focused == Some(id) {
            return Ok(ViewportUpdate::unchanged());
        }
        self.focus_card(id, false)
    }

    fn focus_card(&mut self, id: CardId, reveal: bool) -> Result<ViewportUpdate, WorkspaceError> {
        if self.index_of(id).is_none() {
            return Err(WorkspaceError::UnknownCard(id));
        }
        if self.pending_close.is_some_and(|pending| pending.id == id) || self.is_hidden(id) {
            return Err(WorkspaceError::CardClosing(id));
        }

        // Retarget the running spring without restarting on held-key repeats.
        self.focused = Some(id);
        self.pending_widget_focus = Some(id);
        if reveal {
            self.reveal_focused();
        }
        Ok(self.refresh_visibility(false))
    }

    pub fn focus_adjacent(
        &mut self,
        direction: FocusDirection,
    ) -> Result<ViewportUpdate, WorkspaceError> {
        if self.cards.is_empty() {
            self.focused = None;
            return Ok(ViewportUpdate::unchanged());
        }

        // Nothing has the keyboard only while every pane is hidden, and a
        // hidden pane is no place to go.
        let Some(current) = self.focused_index() else {
            return Ok(ViewportUpdate::unchanged());
        };
        let id = self.cards[self.next_shown(current, direction)].id;
        if self.focused == Some(id) {
            // There is no neighbour past an end of the strip. The pane is
            // still brought back into view, as any navigation would, but the
            // keyboard stays where it is: asking for it again would pull it
            // out of a find bar and back to the pane's default control.
            self.reveal_focused();
            return Ok(self.refresh_visibility(false));
        }
        self.focus(id)
    }

    /// Leaves an existing keyboard owner in place when this card became the
    /// strip's selection as a side effect of a background update.
    pub fn discard_widget_focus_request(&mut self, card: CardId) {
        if self.pending_widget_focus == Some(card) {
            self.pending_widget_focus = None;
        }
        if self.focus_handoff == Some(card) {
            self.focus_handoff = None;
        }
    }

    pub fn take_widget_focus_request(&mut self) -> Option<CardId> {
        let id = self.pending_widget_focus?;
        if self.visibility(id).is_some_and(VisibilityClass::is_mounted) {
            self.pending_widget_focus = None;
            Some(id)
        } else {
            None
        }
    }

    fn choose(&mut self, id: CardId) {
        if self.chosen.last() == Some(&id) {
            return;
        }
        self.chosen.retain(|chosen| *chosen != id);
        if self.chosen.len() == CHOSEN_PANES {
            self.chosen.remove(0);
        }
        self.chosen.push(id);
    }

    /// Where the user was before they came to `id`, while `id` has the
    /// keyboard: the pane they chose most recently before it that is still
    /// shown, or the one they chose last when the pointer only rests on `id`.
    pub fn arrived_from(&self, id: CardId) -> Option<CardId> {
        if self.focused != Some(id) {
            return None;
        }
        self.chosen.iter().rev().copied().find(|chosen| {
            *chosen != id && self.index_of(*chosen).is_some() && !self.is_hidden(*chosen)
        })
    }

    pub fn request_close(&mut self, id: CardId) -> Result<FocusHandoff, WorkspaceError> {
        self.request_close_returning_to(id, None)
    }

    /// Reserves `id`'s removal as [`Self::request_close`] does, except that
    /// a focused `id` hands the keyboard back to `back`, such as the pane
    /// [`Self::arrived_from`] names, while that pane is still shown in the
    /// strip; one out of view takes it once the close lands and the strip
    /// brings it into view. Otherwise it goes to a neighbour as usual.
    pub fn request_close_returning_to(
        &mut self,
        id: CardId,
        back: Option<CardId>,
    ) -> Result<FocusHandoff, WorkspaceError> {
        if self.pending_close.is_some() {
            return Err(WorkspaceError::CloseAlreadyPending);
        }
        let index = self.index_of(id).ok_or(WorkspaceError::UnknownCard(id))?;
        let mounted = |card: &CardId| {
            self.visibility(*card)
                .is_some_and(VisibilityClass::is_mounted)
        };
        let focused = self.focused == Some(id);
        let back = back.filter(|back| {
            focused && *back != id && self.index_of(*back).is_some() && !self.is_hidden(*back)
        });
        let target = if focused {
            // Out of view, the pane cannot take the keyboard until the close
            // has brought it back, so the toolbar holds it meanwhile.
            back.or_else(|| self.shown_neighbour(index))
                .filter(mounted)
                .map(FocusTarget::Card)
                .unwrap_or(FocusTarget::WorkspaceToolbar)
        } else {
            FocusTarget::Unchanged
        };
        let handoff = FocusHandoff {
            unmounting: id,
            target,
        };
        self.pending_close = Some(PendingClose {
            id,
            handoff,
            back: back.filter(|back| target != FocusTarget::Card(*back)),
        });
        Ok(handoff)
    }

    pub fn commit_close(&mut self, id: CardId) -> Result<ViewportUpdate, WorkspaceError> {
        // The pane is going, and the close rebuilds the strip below.
        let _ = self.finish_card_resize(id);
        let pending = self.pending_close.ok_or(WorkspaceError::NoClosePending)?;
        if pending.id != id {
            return Err(WorkspaceError::WrongPendingClose {
                expected: pending.id,
                received: id,
            });
        }

        let previous = self.presentation_geometry().clone();
        let index = self.index_of(id).ok_or(WorkspaceError::UnknownCard(id))?;
        let previous_camera = self.camera;
        self.cards.remove(index);
        self.rebuild_card_indices();
        self.pending_close = None;
        self.hidden.remove(&id);
        self.visibility.remove(&id);
        self.chosen.retain(|chosen| *chosen != id);
        if self.pending_widget_focus == Some(id) {
            self.pending_widget_focus = None;
        }
        if self.focused == Some(id) {
            let back = pending
                .back
                .filter(|back| self.index_of(*back).is_some() && !self.is_hidden(*back));
            self.focused = match pending.handoff.target {
                FocusTarget::Card(next) if self.index_of(next).is_some() => Some(next),
                _ if back.is_some() => back,
                // The pane now at its index is the one after it; a hidden
                // pane is passed over while any other is shown. A close
                // requested while another pane was focused, which then gave
                // this one focus (a passive arrange can, when nothing else is
                // left), hands focus on like any other.
                _ => (index..self.cards.len())
                    .chain((0..index.min(self.cards.len())).rev())
                    .find(|&other| !self.is_hidden(self.cards[other].id))
                    .map(|other| self.cards[other].id),
            };
            if !matches!(pending.handoff.target, FocusTarget::Card(_)) {
                self.pending_widget_focus = self.focused;
            }
            // Closing the pane they were on puts the user on the next one,
            // as much their choice as asking for it.
            if let Some(next) = self.focused {
                self.choose(next);
            }
        }
        if self.cards.is_empty() {
            self.focused = None;
            self.pending_widget_focus = None;
        }
        self.rebuild_geometry();
        self.slide_from(previous, previous_camera);
        self.reveal_focused();
        Ok(self.refresh_visibility(false))
    }

    /// Animates the strip from `previous` to its current geometry, each pane
    /// moving from where it was drawn. `camera` is where the camera stood.
    fn slide_from(&mut self, previous: StripGeometry, camera: Camera) {
        if self.cards.is_empty() || self.viewport_width <= 0.0 {
            return;
        }
        let mut transition = LayoutTransition {
            from_total_width: previous.total_width(),
            from_widths: self
                .geometry
                .cards()
                .iter()
                .map(|card| {
                    previous
                        .card(card.id)
                        .map_or(card.width(), CardGeometry::width)
                })
                .collect(),
            from_bounds: Some(
                self.geometry
                    .cards()
                    .iter()
                    .map(|card| {
                        let old = previous.card(card.id).unwrap_or(*card);
                        (old.start, old.end)
                    })
                    .collect(),
            ),
            geometry: self.geometry.clone(),
            elapsed: Duration::ZERO,
        };
        Self::interpolate_layout(
            &mut transition,
            &self.geometry,
            self.viewport_width,
            self.config,
        );
        self.layout_transition = Some(transition);
        self.visibility_bands = None;
        self.camera = camera;
    }

    pub fn cancel_close(&mut self, id: CardId) -> Result<(), WorkspaceError> {
        let pending = self.pending_close.ok_or(WorkspaceError::NoClosePending)?;
        if pending.id != id {
            return Err(WorkspaceError::WrongPendingClose {
                expected: pending.id,
                received: id,
            });
        }
        self.pending_close = None;
        Ok(())
    }

    /// Takes `id` out of the strip while whatever decides its removal runs:
    /// its neighbours close over its slot and the keyboard moves on to the
    /// shown pane beside it, which the strip brings into view. The pane keeps
    /// its place in the order. [`Self::show_card`] puts it back; removing it
    /// still goes through [`Self::request_close`] and [`Self::commit_close`].
    pub fn hide_card(&mut self, id: CardId) -> Result<ViewportUpdate, WorkspaceError> {
        let index = self.index_of(id).ok_or(WorkspaceError::UnknownCard(id))?;
        if self.is_hidden(id) {
            return Ok(ViewportUpdate::unchanged());
        }
        let _ = self.finish_card_resize(id);
        let previous = self.presentation_geometry().clone();
        let camera = self.camera;
        let was_focused = self.focused == Some(id);
        let successor = was_focused.then(|| self.shown_neighbour(index)).flatten();
        self.hidden.insert(
            id,
            HiddenCard {
                was_focused,
                successor,
            },
        );
        if self.pending_widget_focus == Some(id) {
            self.pending_widget_focus = None;
        }
        if was_focused {
            // With no pane left in sight, nothing in the strip has the keyboard.
            self.focused = successor;
            self.pending_widget_focus = successor;
        }
        self.rebuild_geometry();
        self.slide_from(previous, camera);
        self.reveal_focused();
        // Its slot may still meet the viewport; what is mounted changes anyway.
        self.visibility_bands = None;
        Ok(self.refresh_visibility(false))
    }

    /// Puts a hidden pane back where it was, with the keyboard if it had it
    /// and nothing has taken it since. `None` when `id` is not hidden.
    pub fn show_card(&mut self, id: CardId) -> Option<ViewportUpdate> {
        let hidden = self.hidden.remove(&id)?;
        self.index_of(id)?;
        let previous = self.presentation_geometry().clone();
        let camera = self.camera;
        let untouched = self.focused == hidden.successor;
        if (hidden.was_focused && untouched) || self.focused.is_none() {
            self.focused = Some(id);
            self.pending_widget_focus = Some(id);
        }
        self.rebuild_geometry();
        self.slide_from(previous, camera);
        self.reveal_focused();
        self.visibility_bands = None;
        Some(self.refresh_visibility(false))
    }

    pub fn resize_viewport(&mut self, width: f32) -> ViewportUpdate {
        let width = finite_nonnegative(width);
        if self.viewport_width == width {
            return ViewportUpdate::unchanged();
        }
        self.reflow_viewport(width, None, false);
        self.refresh_visibility(false)
    }

    /// Capture the pane actually being read, independently of selection. An
    /// active camera destination follows its intended pane in target geometry;
    /// the current position follows the visible pane in presentation geometry.
    pub fn capture_viewport_anchor(&self) -> ViewportAnchor {
        let destination = self
            .camera
            .is_animating()
            .then(|| {
                ViewportPoint::capture(
                    &self.geometry,
                    self.camera.target(),
                    self.viewport_width,
                    self.focused,
                )
            })
            .flatten();
        ViewportAnchor {
            position: ViewportPoint::capture(
                self.presentation_geometry(),
                self.camera.offset(),
                self.viewport_width,
                None,
            ),
            selection: ViewportPoint::capture(
                self.presentation_geometry(),
                self.camera.offset(),
                self.viewport_width,
                self.focused,
            )
            .filter(|point| Some(point.card.id) == self.focused && point.fraction < 0.0),
            destination,
            destination_reveals_focus: destination
                .is_some_and(|point| Some(point.card.id) == self.focused),
            camera: self.camera,
            geometry_revision: self.geometry_revision,
            visibility: self.visibility.clone(),
        }
    }

    /// Restore a passive projection's view without asking for keyboard focus
    /// or treating the new coordinate as native scroll feedback. The caller
    /// must synchronize the returned final offset with its native scrollable.
    /// Changed passive geometry is committed as one layout, so an incidental
    /// close animation cannot move the restored reading pane away afterwards.
    /// Reading position and navigation destination survive independently; a
    /// removed anchor keeps the close operation's fallback for that coordinate.
    /// A pane an [`Self::arrange`] gave focus to, because it removed the
    /// focused one, is brought into view if the restored camera leaves it
    /// unmounted.
    pub fn restore_viewport_anchor(&mut self, anchor: ViewportAnchor) -> ViewportUpdate {
        if self.geometry_revision != anchor.geometry_revision {
            self.layout_transition = None;
            // The original destination may have been removed. Its close
            // handoff can precede another insertion/reorder in this batch, so
            // resolve that fallback focus against the final bounds as well.
            let mut fallback = self.camera;
            if let Some(target) = self.focused.and_then(|id| {
                self.geometry
                    .focus_offset(id, self.viewport_width, fallback.target())
            }) {
                if fallback.is_animating() {
                    fallback.target = target;
                } else {
                    fallback.jump_to(target);
                }
            }
            let selection = anchor
                .selection
                .filter(|point| Some(point.card.id) == self.focused)
                .and_then(|point| {
                    let offset = point.resolve(&self.geometry)?;
                    let resized = self
                        .geometry
                        .card(point.card.id)
                        .is_some_and(|card| card.width() != point.card.width());
                    // A selection that grew past the viewport's edge is
                    // revealed whole; an unrelated edit moves nothing.
                    if resized {
                        self.geometry
                            .focus_offset(point.card.id, self.viewport_width, offset)
                    } else {
                        Some(offset)
                    }
                });
            let position = selection.or_else(|| {
                anchor
                    .position
                    .and_then(|point| point.resolve(&self.geometry))
            });
            let destination = anchor.destination.and_then(|point| {
                let target = point.resolve(&self.geometry)?;
                if anchor.destination_reveals_focus {
                    // A navigation destination reveals its selected pane.
                    // Scaling a negative reading fraction after that pane
                    // grows can otherwise leave most of it offscreen.
                    self.geometry
                        .focus_offset(point.card.id, self.viewport_width, target)
                } else {
                    Some(target)
                }
            });
            self.camera = if anchor.camera.is_animating() {
                if let Some(target) = destination {
                    Camera {
                        offset: position.unwrap_or(fallback.offset()),
                        target,
                        ..anchor.camera
                    }
                } else {
                    let mut fallback = Camera {
                        offset: position.unwrap_or(fallback.offset()),
                        ..fallback
                    };
                    if !fallback.is_animating() {
                        fallback.jump_to(fallback.offset());
                    }
                    fallback
                }
            } else if let Some(offset) = position {
                Camera {
                    offset,
                    target: offset,
                    ..anchor.camera
                }
            } else {
                fallback
            };
            self.camera
                .clamp(self.geometry.max_offset(self.viewport_width));
        } else {
            // A changed width preference can leave resolved geometry intact
            // (for example the sole pane filling the viewport). Its incidental
            // reveal must not retarget a running local camera or layout.
            self.camera = anchor.camera;
        }
        // A pane given focus because the batch removed the focused one is
        // where the keyboard goes next, so it must be on screen to take it.
        if let Some(id) = self
            .focus_handoff
            .take()
            .filter(|id| self.focused == Some(*id))
            && let Some(&index) = self.card_indices.get(&id)
            && !self
                .bands(
                    self.presentation_geometry(),
                    &self.geometry,
                    self.camera.offset(),
                    self.viewport_width,
                )
                .is_mounted(index)
        {
            self.reveal_focused();
        }
        // Intermediate add/remove/resize operations update the model's mounted
        // map, but their native effects must not escape this passive batch.
        // Diff the final layout against the surfaces visible before the batch.
        self.visibility = anchor.visibility;
        self.visibility_bands = None;
        self.refresh_visibility(
            (self.camera.offset() - anchor.camera.offset()).abs() > f32::EPSILON,
        )
    }

    /// Geometry resizing is already animated by its owner (for example the
    /// docked inspector). Keep a settled camera anchored to the same point in
    /// the leading pane instead of adding a second, lagging scroll animation.
    /// Deliberate navigation and startup reveals keep their existing spring.
    fn reflow_viewport(&mut self, width: f32, acknowledged_offset: Option<f32>, user_input: bool) {
        let animate = self.camera.is_animating() || self.viewport_width <= 0.0 || user_input;
        let anchor = (!animate)
            .then(|| {
                let offset = self.camera.offset();
                let geometry = self.presentation_geometry();
                let index = geometry.intersecting_range(offset, offset + 1.0).start;
                geometry
                    .card_at(index)
                    .map(|card| (card.id, (offset - card.start) / card.width()))
            })
            .flatten();
        self.viewport_width = width;
        self.rebuild_geometry();
        if let Some((id, fraction)) = anchor
            && let Some(card) = self.geometry.card(id)
        {
            self.camera.jump_to(card.start + fraction * card.width());
        } else if let Some(offset) = acknowledged_offset {
            self.camera.jump_to(offset);
        }
        if animate {
            self.reveal_focused();
        } else if let Some(target) = self
            .focused
            .and_then(|id| self.geometry.focus_offset(id, width, self.camera.offset()))
        {
            self.camera.jump_to(target);
        }
        self.camera.clamp(self.geometry.max_offset(width));
    }

    /// Records an exact offset sent to the native scrollable. A bounded ring
    /// recognizes delayed `on_scroll` feedback without allocating per frame.
    pub fn record_programmatic_scroll(&mut self, offset: f32) {
        let offset = finite_nonnegative(offset);
        match &mut self.scroll_sync {
            Some(sync) => sync.record(offset),
            None => self.scroll_sync = Some(ScrollSync::new(offset)),
        }
    }

    pub fn native_scroll(&mut self, offset: f32, viewport_width: f32) -> ViewportUpdate {
        self.native_scroll_sample(offset, viewport_width, true)
    }

    /// Native layout/clamping acknowledges geometry, not a decision to scroll
    /// away from the focused pane. Only real input may interrupt its reveal.
    pub fn native_layout_scroll(&mut self, offset: f32, viewport_width: f32) -> ViewportUpdate {
        self.native_scroll_sample(offset, viewport_width, false)
    }

    fn native_scroll_sample(
        &mut self,
        offset: f32,
        viewport_width: f32,
        user_input: bool,
    ) -> ViewportUpdate {
        let old_offset = self.camera.offset();
        let offset = finite_nonnegative(offset);
        let viewport_width = finite_nonnegative(viewport_width);
        let width_changed = (self.viewport_width - viewport_width).abs() > f32::EPSILON;
        // The first layout uses the previous content geometry with the newly
        // measured viewport. Native scrolling may clamp an issued offset to
        // that temporary maximum before reporting either Scrolled or Resized.
        // Recognize this acknowledgement before replacing the old geometry.
        let previous_maximum = self.presentation_geometry().max_offset(viewport_width);
        let clamped_programmatic = width_changed
            && self
                .scroll_sync
                .as_mut()
                .is_some_and(|sync| sync.take_recognized_after_clamp(offset, previous_maximum));
        if width_changed {
            // Native layout feedback can report the measured width before
            // Resized. Retarget fractional panes here too; the later resize
            // sees an equal width and deliberately performs no further work.
            self.reflow_viewport(
                viewport_width,
                clamped_programmatic.then_some(offset),
                user_input,
            );
        }

        if clamped_programmatic {
            return self
                .refresh_visibility((self.camera.offset() - old_offset).abs() > f32::EPSILON);
        }

        let offset = offset.min(self.presentation_geometry().max_offset(self.viewport_width));
        let recognized = self
            .scroll_sync
            .as_mut()
            .is_some_and(|sync| sync.take_recognized(offset));
        if recognized {
            if self
                .scroll_sync
                .is_some_and(|sync| sync.is_latest(offset) && !self.camera.is_animating())
            {
                self.scroll_sync = None;
            }
            return self
                .refresh_visibility((self.camera.offset() - old_offset).abs() > f32::EPSILON);
        }

        // Iced also reports the current offset when content bounds change.
        // Layout feedback without movement must not cancel a focused-card reveal.
        if !user_input || (offset - self.camera.offset()).abs() <= f32::EPSILON {
            return self
                .refresh_visibility((self.camera.offset() - old_offset).abs() > f32::EPSILON);
        }

        self.scroll_sync = None;
        self.camera.interrupt();
        self.camera.jump_to(offset);
        self.refresh_visibility((self.camera.offset() - old_offset).abs() > f32::EPSILON)
    }

    pub fn tick(&mut self, elapsed: Duration) -> ViewportUpdate {
        if let Some(transition) = &mut self.layout_transition {
            transition.elapsed = transition.elapsed.saturating_add(elapsed);
            if transition.elapsed >= LAYOUT_DURATION {
                self.layout_transition = None;
            } else {
                Self::interpolate_layout(
                    transition,
                    &self.geometry,
                    self.viewport_width,
                    self.config,
                );
            }
            self.visibility_bands = None;
        }
        let changed = self.camera.step(elapsed);
        self.camera.clamp(
            self.presentation_geometry()
                .max_offset(self.viewport_width)
                .max(self.geometry.max_offset(self.viewport_width)),
        );
        self.refresh_visibility(changed)
    }

    pub fn projection(&self, viewport_width: f32) -> ViewportProjection {
        let viewport_width = finite_nonnegative(viewport_width);
        let rebuilt_geometry;
        let (geometry, target) = if (viewport_width - self.viewport_width).abs() <= f32::EPSILON {
            (self.presentation_geometry(), &self.geometry)
        } else {
            rebuilt_geometry = self.build_geometry(viewport_width);
            (&rebuilt_geometry, &rebuilt_geometry)
        };
        let offset = self
            .camera
            .offset()
            .clamp(0.0, geometry.max_offset(viewport_width));
        let bands = self.bands(geometry, target, offset, viewport_width);
        let mounted = bands
            .mounted()
            .filter_map(|index| {
                let card = geometry.card_at(index)?;
                if self.is_hidden(card.id) {
                    return None;
                }
                let opening = self.opening.contains(&card.id);
                let visibility = bands.class(index);
                let width = card.width_within_boundaries();
                let content_width = if opening {
                    self.geometry
                        .card_at(index)
                        .map_or(width, |target| target.width_within_boundaries().max(width))
                } else {
                    width
                };
                Some(MountedCard {
                    id: card.id,
                    start: card.start,
                    width,
                    content_width,
                    visibility,
                })
            })
            .collect();

        let projection = ViewportProjection {
            viewport_width,
            offset,
            total_width: geometry.total_width(),
            mounted,
        };
        debug_assert!(projection.mounted_are_disjoint());
        projection
    }

    pub fn check_invariants(&self) -> Result<(), WorkspaceError> {
        let mut seen = std::collections::HashSet::with_capacity(self.cards.len());
        for card in &self.cards {
            if !seen.insert(card.id) {
                return Err(WorkspaceError::DuplicateCard(card.id));
            }
            if card.accessible_name.trim().is_empty() {
                return Err(WorkspaceError::EmptyAccessibleName);
            }
            card.width.validate()?;
        }

        if let Some(focused) = self.focused
            && self.index_of(focused).is_none()
        {
            return Err(WorkspaceError::UnknownCard(focused));
        }
        if self.cards.is_empty() && self.focused.is_some() {
            return Err(WorkspaceError::FocusInvariant);
        }
        // Only panes hidden while they close may leave nothing focused.
        if self.shown().next().is_some() && self.focused.is_none() {
            return Err(WorkspaceError::FocusInvariant);
        }
        if self.focused.is_some_and(|focused| self.is_hidden(focused)) {
            return Err(WorkspaceError::FocusInvariant);
        }
        Ok(())
    }

    /// How many times this thread has indexed, laid out and classed the
    /// visibility of a strip, for tests that bound an edit's work.
    #[cfg(any(test, feature = "test-support"))]
    pub fn rebuild_counts() -> (usize, usize, usize) {
        (
            rebuilds::CARD_INDEX_BUILDS.get(),
            rebuilds::GEOMETRY_BUILDS.get(),
            rebuilds::VISIBILITY_REFRESHES.get(),
        )
    }

    fn index_of(&self, id: CardId) -> Option<usize> {
        self.card_indices.get(&id).copied()
    }

    fn rebuild_card_indices(&mut self) {
        #[cfg(any(test, feature = "test-support"))]
        rebuilds::CARD_INDEX_BUILDS.set(rebuilds::CARD_INDEX_BUILDS.get() + 1);
        self.card_indices = Arc::new(
            self.cards
                .iter()
                .enumerate()
                .map(|(index, card)| (card.id, index))
                .collect(),
        );
    }

    fn build_geometry(&self, viewport_width: f32) -> StripGeometry {
        StripGeometry::build_holding(
            &self.cards,
            viewport_width,
            self.config,
            self.held_fill.as_ref(),
            |id| self.hidden.contains_key(&id),
        )
    }

    fn build_geometry_for(&self, cards: &[WorkspaceCard]) -> StripGeometry {
        StripGeometry::build_holding(
            cards,
            self.viewport_width,
            self.config,
            self.held_fill.as_ref(),
            |id| self.hidden.contains_key(&id),
        )
    }

    fn rebuild_geometry(&mut self) {
        #[cfg(any(test, feature = "test-support"))]
        rebuilds::GEOMETRY_BUILDS.set(rebuilds::GEOMETRY_BUILDS.get() + 1);
        let geometry = self.build_geometry(self.viewport_width);
        if geometry == self.geometry {
            return;
        }
        self.layout_transition = None;
        self.geometry_revision = next_geometry_revision();
        self.geometry = geometry;
        self.visibility_bands = None;
        self.camera
            .clamp(self.geometry.max_offset(self.viewport_width));
    }

    fn begin_layout_transition(&mut self, previous: StripGeometry) {
        if self.viewport_width <= 0.0 {
            return;
        }
        let widths: HashMap<_, _> = previous
            .cards()
            .iter()
            .map(|card| (card.id, card.width()))
            .collect();
        let from_widths: Vec<_> = self
            .geometry
            .cards()
            .iter()
            .map(|card| widths.get(&card.id).copied().unwrap_or(1.0))
            .collect();
        if self
            .geometry
            .cards()
            .iter()
            .zip(&from_widths)
            .all(|(card, width)| (card.width() - width).abs() <= POSITION_EPSILON)
        {
            return;
        }
        let mut transition = LayoutTransition {
            from_total_width: previous.total_width(),
            from_bounds: None,
            from_widths,
            geometry: self.geometry.clone(),
            elapsed: Duration::ZERO,
        };
        self.opening.extend(
            self.geometry
                .cards()
                .iter()
                .filter(|card| !widths.contains_key(&card.id))
                .map(|card| card.id),
        );
        Self::interpolate_layout(
            &mut transition,
            &self.geometry,
            self.viewport_width,
            self.config,
        );
        self.layout_transition = Some(transition);
        self.visibility_bands = None;
    }

    fn interpolate_layout(
        transition: &mut LayoutTransition,
        target: &StripGeometry,
        viewport_width: f32,
        config: WorkspaceConfig,
    ) {
        let progress =
            (transition.elapsed.as_secs_f32() / LAYOUT_DURATION.as_secs_f32()).clamp(0.0, 1.0);
        let eased = 1.0 - (1.0 - progress).powi(3);
        let mut cursor = config.leading_padding;
        for (index, (((card, end), target), from)) in transition
            .geometry
            .cards
            .iter_mut()
            .zip(&mut transition.geometry.prefix_ends)
            .zip(target.cards())
            .zip(&transition.from_widths)
            .enumerate()
        {
            if let Some(bounds) = &transition.from_bounds {
                // Adjacent panes share their old and target boundaries. Use
                // identical arithmetic for those edges: deriving the right
                // edge from an independently interpolated width can overlap
                // the next pane by one f32 unit at fractional restored widths.
                let (start, end) = bounds[index];
                card.start = start + (target.start - start) * eased;
                card.end = end + (target.end - end) * eased;
            } else {
                card.start = cursor;
                card.end = cursor + from + (target.width() - from) * eased;
            }
            *end = card.end;
            cursor = card.end + config.gap;
        }
        let trailing = cursor - config.gap + config.trailing_padding;
        // Keep the destination reachable during a reveal. Shrinking content
        // still retains its current extent until the final frame.
        let extent = transition.from_total_width
            + (target.total_width() - transition.from_total_width) * eased;
        transition.geometry.total_width = trailing
            .max(viewport_width)
            .max(target.total_width())
            .max(extent);
    }

    fn reveal_focused(&mut self) {
        let Some(focused) = self.focused else {
            return;
        };
        // While a splitter is dragged the strip stays under the pointer:
        // a width that happens to tile the viewport must not swing the
        // camera to a tidier offset mid-drag. The drag's end reveals again.
        let offset = if self.resize_limits.is_some() {
            StripGeometry::focus_offset
        } else {
            StripGeometry::rest_offset
        };
        if let Some(target) = offset(
            &self.geometry,
            focused,
            self.viewport_width,
            self.camera.target(),
        ) {
            self.camera.animate_to(target);
        }
    }

    fn refresh_visibility(&mut self, offset_changed: bool) -> ViewportUpdate {
        #[cfg(any(test, feature = "test-support"))]
        rebuilds::VISIBILITY_REFRESHES.set(rebuilds::VISIBILITY_REFRESHES.get() + 1);
        if self.layout_transition.is_none() {
            self.opening.clear();
        } else {
            self.opening.retain(|id| self.card_indices.contains_key(id));
        }
        let bands = self.bands(
            self.presentation_geometry(),
            &self.geometry,
            self.camera.offset(),
            self.viewport_width,
        );
        if self.visibility_bands.as_ref() == Some(&bands) {
            return ViewportUpdate {
                offset_changed,
                transitions: Vec::new(),
            };
        }

        let mut transitions = Vec::new();
        let hidden = &self.hidden;
        self.visibility.retain(|id, class| {
            let mounted = !hidden.contains_key(id)
                && self
                    .card_indices
                    .get(id)
                    .is_some_and(|index| bands.is_mounted(*index));
            if !mounted {
                transitions.push(VisibilityTransition {
                    id: *id,
                    from: *class,
                    to: VisibilityClass::Offscreen,
                });
            }
            mounted
        });
        for index in bands.mounted() {
            let id = self.geometry.cards[index].id;
            if self.is_hidden(id) {
                continue;
            }
            let class = bands.class(index);
            let previous = self
                .visibility
                .insert(id, class)
                .unwrap_or(VisibilityClass::Offscreen);
            if previous != class {
                transitions.push(VisibilityTransition {
                    id,
                    from: previous,
                    to: class,
                });
            }
        }
        transitions.sort_unstable_by_key(|transition| {
            self.card_indices
                .get(&transition.id)
                .copied()
                .unwrap_or(usize::MAX)
        });
        self.visibility_bands = Some(bands);
        ViewportUpdate {
            offset_changed,
            transitions,
        }
    }

    /// Which cards are mounted, and as what, with the camera at `offset` over
    /// `geometry`.
    ///
    /// The cards that will be on screen once the camera reaches its target
    /// count as on screen already. Navigation scrolls to its destination at
    /// once, so classing a pane by where the camera is going lets it mount,
    /// hydrate and take the keyboard while the camera travels, instead of
    /// starting when it arrives. The destination is read from `target`, the
    /// geometry a layout transition is moving the presentation towards.
    fn bands(
        &self,
        geometry: &StripGeometry,
        target: &StripGeometry,
        offset: f32,
        viewport_width: f32,
    ) -> VisibilityBands {
        let viewport_width = finite_nonnegative(viewport_width);
        let viewport_start = finite_nonnegative(offset);
        let viewport_end = viewport_start + viewport_width;
        let overscan = finite_nonnegative(self.config.overscan);
        let destination = self
            .camera
            .target()
            .clamp(0.0, target.max_offset(viewport_width));
        VisibilityBands {
            visible: geometry.intersecting_range(viewport_start, viewport_end),
            arriving: target.intersecting_range(destination, destination + viewport_width),
            overscan: geometry.intersecting_range(
                (viewport_start - overscan).max(0.0),
                viewport_end + overscan,
            ),
        }
    }
}

impl Default for Workspace {
    fn default() -> Self {
        Self::new(WorkspaceConfig::default()).expect("default workspace configuration is valid")
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum WorkspaceError {
    DuplicateCard(CardId),
    UnknownCard(CardId),
    CardClosing(CardId),
    EmptyAccessibleName,
    InvalidNumber { field: &'static str, value: f32 },
    InvalidWidthLimits { minimum: f32, maximum: f32 },
    IndexOutOfBounds { index: usize, len: usize },
    NoFocusedCard,
    CloseAlreadyPending,
    NoClosePending,
    WrongPendingClose { expected: CardId, received: CardId },
    FocusInvariant,
}

impl fmt::Display for WorkspaceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicateCard(id) => write!(formatter, "card {id:?} is already in the workspace"),
            Self::UnknownCard(id) => write!(formatter, "card {id:?} is not in the workspace"),
            Self::CardClosing(id) => write!(formatter, "card {id:?} is pending removal"),
            Self::EmptyAccessibleName => write!(formatter, "card accessible name cannot be empty"),
            Self::InvalidNumber { field, value } => {
                write!(formatter, "{field} must be finite and valid, got {value}")
            }
            Self::InvalidWidthLimits { minimum, maximum } => write!(
                formatter,
                "minimum card width {minimum} exceeds maximum card width {maximum}"
            ),
            Self::IndexOutOfBounds { index, len } => {
                write!(formatter, "index {index} is outside workspace length {len}")
            }
            Self::NoFocusedCard => write!(formatter, "workspace has no focused card"),
            Self::CloseAlreadyPending => write!(formatter, "another card removal is pending"),
            Self::NoClosePending => write!(formatter, "no card removal is pending"),
            Self::WrongPendingClose { expected, received } => write!(
                formatter,
                "card {received:?} cannot be removed while {expected:?} is pending"
            ),
            Self::FocusInvariant => write!(formatter, "workspace focus invariant is broken"),
        }
    }
}

impl std::error::Error for WorkspaceError {}

#[derive(Debug, Clone, PartialEq, Eq)]
struct VisibilityBands {
    /// On screen now.
    visible: std::ops::Range<usize>,
    /// On screen once the camera reaches its target.
    arriving: std::ops::Range<usize>,
    /// Around what is on screen now, kept mounted so scrolling reveals
    /// finished panes.
    overscan: std::ops::Range<usize>,
}

impl VisibilityBands {
    fn is_mounted(&self, index: usize) -> bool {
        self.overscan.contains(&index) || self.arriving.contains(&index)
    }

    /// The mounted cards in strip order. A far destination is not adjacent to
    /// the overscan band, so the cards between the two stay unmounted.
    fn mounted(&self) -> impl Iterator<Item = usize> + use<> {
        let before = self.arriving.start..self.arriving.end.min(self.overscan.start);
        let after = self.arriving.start.max(self.overscan.end)..self.arriving.end;
        before.chain(self.overscan.clone()).chain(after)
    }

    fn class(&self, index: usize) -> VisibilityClass {
        if self.visible.contains(&index) || self.arriving.contains(&index) {
            VisibilityClass::Visible
        } else {
            VisibilityClass::Overscan
        }
    }
}

fn finite_nonnegative(value: f32) -> f32 {
    if value.is_finite() {
        value.max(0.0)
    } else {
        0.0
    }
}

fn validate_positive_finite(value: f32, field: &'static str) -> Result<(), WorkspaceError> {
    if value.is_finite() && value > 0.0 {
        Ok(())
    } else {
        Err(WorkspaceError::InvalidNumber { field, value })
    }
}

fn validate_nonnegative_finite(value: f32, field: &'static str) -> Result<(), WorkspaceError> {
    if value.is_finite() && value >= 0.0 {
        Ok(())
    } else {
        Err(WorkspaceError::InvalidNumber { field, value })
    }
}

/// The work counters behind `Workspace::rebuild_counts`, which the
/// application's tests read too.
#[cfg(any(test, feature = "test-support"))]
mod rebuilds {
    thread_local! {
        /// How many times this thread has indexed a strip's cards.
        pub(super) static CARD_INDEX_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        /// How many times this thread has laid out a strip.
        pub(super) static GEOMETRY_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        /// How many times this thread has classed a strip's cards by visibility.
        pub(super) static VISIBILITY_REFRESHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }
}

#[cfg(test)]
mod tests {
    use super::rebuilds::*;
    use super::*;

    fn card(width: CardWidth) -> WorkspaceCard {
        WorkspaceCard::new(CardId::new(), "Test card", width).unwrap()
    }

    #[test]
    fn a_strip_built_whole_matches_one_built_card_by_card_and_lays_out_once() {
        let cards = (0..64)
            .map(|index| card(CardWidth::Fraction(0.25 + (index % 3) as f32 * 0.25)))
            .collect::<Vec<_>>();
        let mut added = Workspace::default();
        for (index, card) in cards.iter().cloned().enumerate() {
            added.add_card(card, index, false).unwrap();
        }

        let (indexed, laid_out) = (CARD_INDEX_BUILDS.get(), GEOMETRY_BUILDS.get());
        let whole = Workspace::with_cards(WorkspaceConfig::default(), cards.clone()).unwrap();
        assert_eq!(CARD_INDEX_BUILDS.get() - indexed, 1, "indexed once");
        assert_eq!(GEOMETRY_BUILDS.get() - laid_out, 1, "laid out once");

        assert_eq!(whole.cards(), added.cards());
        assert_eq!(whole.card_indices(), added.card_indices());
        assert_eq!(whole.focused(), Some(cards[0].id));
        assert_eq!(whole.focused(), added.focused());
        assert_eq!(whole.pending_widget_focus, added.pending_widget_focus);
        assert_eq!(whole.geometry(), added.geometry());
        for card in &cards {
            assert_eq!(whole.visibility(card.id), added.visibility(card.id));
        }
    }

    #[test]
    fn a_strip_built_whole_refuses_a_repeated_card() {
        let repeated = card(CardWidth::Fraction(0.5));
        let error = Workspace::with_cards(
            WorkspaceConfig::default(),
            [
                repeated.clone(),
                card(CardWidth::Fraction(0.5)),
                repeated.clone(),
            ],
        )
        .unwrap_err();
        assert_eq!(error, WorkspaceError::DuplicateCard(repeated.id));
        let empty = Workspace::with_cards(WorkspaceConfig::default(), []).unwrap();
        assert!(empty.cards().is_empty() && empty.focused().is_none());
    }

    fn workspace_with_widths(widths: &[CardWidth], viewport: f32) -> Workspace {
        let mut workspace = Workspace::default();
        workspace.resize_viewport(viewport);
        for (index, width) in widths.iter().copied().enumerate() {
            workspace.add_card(card(width), index, index == 0).unwrap();
        }
        workspace
    }

    fn renamed(card: &WorkspaceCard, name: &str) -> WorkspaceCard {
        WorkspaceCard::new(card.id, name, card.width).unwrap()
    }

    /// What a passive projection did before [`Workspace::arrange`]: one
    /// close, insertion, resize or reorder per card.
    fn arrange_one_card_at_a_time(workspace: &mut Workspace, cards: &[WorkspaceCard]) {
        let focus = workspace.focused();
        let kept = cards.iter().map(|card| card.id).collect::<HashSet<_>>();
        let removed = workspace
            .order()
            .filter(|id| !kept.contains(id))
            .collect::<Vec<_>>();
        for id in removed {
            workspace.request_close(id).unwrap();
            workspace.commit_close(id).unwrap();
        }
        for (index, card) in cards.iter().enumerate() {
            if workspace.card(card.id).is_none() {
                let index = index.min(workspace.cards().len());
                workspace.add_card(card.clone(), index, false).unwrap();
                continue;
            }
            workspace
                .rename_card(card.id, card.accessible_name.clone())
                .unwrap();
            if workspace.card(card.id).unwrap().width != card.width {
                workspace.set_card_width(card.id, card.width).unwrap();
            }
            if workspace.order().nth(index) != Some(card.id) {
                workspace.reorder(card.id, index).unwrap();
            }
        }
        if let Some(focus) = focus.filter(|id| workspace.card(*id).is_some()) {
            workspace.focus_without_scrolling(focus).unwrap();
        }
    }

    /// A passive projection: anchored, edited, restored.
    fn project(workspace: &mut Workspace, edit: impl FnOnce(&mut Workspace)) -> ViewportUpdate {
        let anchor = workspace.capture_viewport_anchor();
        edit(workspace);
        workspace.restore_viewport_anchor(anchor)
    }

    #[test]
    fn arranging_a_strip_matches_editing_it_card_by_card_when_focus_stays() {
        // A small deterministic generator: every case is reproducible.
        let seed = std::cell::Cell::new(0x9e37_79b9_7f4a_7c15_u64);
        let next = |bound: usize| {
            let mut state = seed.get();
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            seed.set(state);
            (state % bound as u64) as usize
        };
        let widths = [
            CardWidth::Fraction(0.5),
            CardWidth::Fraction(1.0),
            CardWidth::Fraction(1.0 / 3.0),
            CardWidth::Fixed(300.0),
            CardWidth::Fixed(900.0),
        ];
        let mut exact = 0;
        for case in 0..400 {
            let len = 1 + next(7);
            let strip = (0..len)
                .map(|_| widths[next(widths.len())])
                .collect::<Vec<_>>();
            let mut workspace = workspace_with_widths(&strip, 800.0);
            let ids = workspace.order().collect::<Vec<_>>();
            let focused = ids[next(len)];
            workspace.focus(focused).unwrap();
            // Settled, moving, or scrolled away from the selection.
            match next(3) {
                0 => {
                    for _ in 0..600 {
                        workspace.tick(Duration::from_millis(16));
                    }
                }
                1 => {
                    workspace.tick(Duration::from_millis(16));
                }
                _ => {
                    for _ in 0..600 {
                        workspace.tick(Duration::from_millis(16));
                    }
                    let maximum = workspace.geometry().max_offset(800.0);
                    workspace.native_scroll(maximum * next(5) as f32 / 4.0, 800.0);
                }
            }
            workspace.take_widget_focus_request();

            // Keep the focused card; drop, resize and move others; insert new.
            let mut cards = workspace
                .cards()
                .iter()
                .filter(|card| card.id == focused || next(4) != 0)
                .map(|card| {
                    let width = if next(3) == 0 {
                        widths[next(widths.len())]
                    } else {
                        card.width
                    };
                    WorkspaceCard::new(card.id, format!("Card {case}"), width).unwrap()
                })
                .collect::<Vec<_>>();
            if next(2) == 0 {
                for index in (1..cards.len()).rev() {
                    cards.swap(index, next(index + 1));
                }
            }
            for _ in 0..next(4) {
                let index = next(cards.len() + 1);
                cards.insert(index, card(widths[next(widths.len())]));
            }

            // Where the reading position or the navigation destination was
            // in a pane that goes, the camera falls back to the edit's own
            // reveal of the selection. One card at a time, that reveal starts
            // from wherever the previous step left the camera, so only the
            // final strip can say where it should be.
            let anchor = workspace.capture_viewport_anchor();
            let kept = cards.iter().map(|card| card.id).collect::<HashSet<_>>();
            let path_independent = [anchor.position, anchor.destination]
                .into_iter()
                .flatten()
                .all(|point| kept.contains(&point.card.id));
            exact += usize::from(path_independent);
            let mut sequential = workspace.clone();
            let sequential_update = project(&mut sequential, |workspace| {
                arrange_one_card_at_a_time(workspace, &cards)
            });
            let batched_update = project(&mut workspace, |workspace| {
                workspace.arrange(cards.clone()).unwrap();
            });

            let context = format!("case {case}: {strip:?} -> {cards:?}");
            assert_eq!(workspace.cards(), sequential.cards(), "{context}");
            assert_eq!(
                workspace.card_indices(),
                sequential.card_indices(),
                "{context}"
            );
            assert_eq!(workspace.focused(), Some(focused), "{context}");
            assert_eq!(workspace.focused(), sequential.focused(), "{context}");
            assert_eq!(
                workspace.pending_widget_focus, sequential.pending_widget_focus,
                "{context}"
            );
            assert_eq!(workspace.geometry(), sequential.geometry(), "{context}");
            assert_eq!(
                workspace.presentation_geometry(),
                sequential.presentation_geometry(),
                "{context}"
            );
            if path_independent {
                assert_eq!(workspace.camera(), sequential.camera(), "{context}");
                assert_eq!(workspace.visibility, sequential.visibility, "{context}");
                assert_eq!(batched_update, sequential_update, "{context}");
            } else if anchor
                .position
                .is_some_and(|point| kept.contains(&point.card.id))
            {
                // The reading position still holds; only where the camera is
                // bound can follow the path the edit took.
                assert_eq!(
                    workspace.camera().offset(),
                    sequential.camera().offset(),
                    "{context}"
                );
            }
            workspace.check_invariants().unwrap();
        }
        assert!(exact > 300, "only {exact} cases compared exactly");
    }

    #[test]
    fn arranging_a_strip_rebuilds_it_once_whatever_it_changes() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fraction(0.5); 64], 1_000.0);
        let mut cards = workspace
            .cards()
            .iter()
            .enumerate()
            .filter(|(index, _)| index % 4 != 1)
            .map(|(index, card)| {
                let width = if index % 3 == 0 {
                    CardWidth::Fraction(1.0)
                } else {
                    card.width
                };
                WorkspaceCard::new(card.id, "Renamed", width).unwrap()
            })
            .collect::<Vec<_>>();
        cards.reverse();
        for index in (0..cards.len()).step_by(3) {
            cards.insert(index, card(CardWidth::Fraction(0.5)));
        }
        let builds = Workspace::rebuild_counts;

        let before = builds();
        workspace.arrange(cards.clone()).unwrap();
        let after = builds();
        assert_eq!(after.0 - before.0, 1, "indexed once");
        assert_eq!(after.1 - before.1, 1, "laid out once");
        assert_eq!(after.2 - before.2, 1, "classed by visibility once");
        assert_eq!(workspace.cards(), cards.as_slice());

        // Names lay nothing out.
        let renamed = cards
            .iter()
            .map(|card| renamed(card, "Renamed again"))
            .collect::<Vec<_>>();
        workspace.arrange(renamed.clone()).unwrap();
        assert_eq!(builds(), after);
        assert_eq!(workspace.cards(), renamed.as_slice());
        workspace.check_invariants().unwrap();
    }

    #[test]
    fn arranging_away_the_focused_pane_hands_focus_to_its_surviving_neighbour() {
        // The pane after it, past any others that go; then the one before.
        for (focused, removed, expected) in [
            (1, &[1, 2][..], 3),
            (0, &[0, 1, 2][..], 3),
            (3, &[2, 3][..], 1),
            (2, &[1, 2, 3][..], 0),
        ] {
            let mut workspace = workspace_with_widths(&[CardWidth::Fixed(400.0); 4], 1_000.0);
            let ids = workspace.order().collect::<Vec<_>>();
            workspace.focus(ids[focused]).unwrap();
            workspace.take_widget_focus_request();
            let cards = workspace
                .cards()
                .iter()
                .enumerate()
                .filter(|(index, _)| !removed.contains(index))
                .map(|(_, card)| card.clone())
                .collect::<Vec<_>>();

            project(&mut workspace, |workspace| {
                workspace.arrange(cards).unwrap();
            });
            assert_eq!(
                workspace.focused(),
                Some(ids[expected]),
                "{focused} {removed:?}"
            );
            assert_eq!(workspace.take_widget_focus_request(), Some(ids[expected]));
            assert_eq!(workspace.take_widget_focus_request(), None, "asked once");
            workspace.check_invariants().unwrap();
        }
    }

    #[test]
    fn a_strip_arranged_to_new_panes_only_focuses_the_first_of_them() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fixed(400.0); 2], 1_000.0);
        workspace.take_widget_focus_request();
        let cards = [card(CardWidth::Fixed(400.0)), card(CardWidth::Fixed(400.0))];
        project(&mut workspace, |workspace| {
            workspace.arrange(cards.clone()).unwrap();
        });
        assert_eq!(workspace.focused(), Some(cards[0].id));
        assert_eq!(workspace.take_widget_focus_request(), Some(cards[0].id));

        project(&mut workspace, |workspace| {
            workspace.arrange([]).unwrap();
        });
        assert_eq!(workspace.focused(), None);
        assert_eq!(workspace.take_widget_focus_request(), None);
        workspace.check_invariants().unwrap();
    }

    #[test]
    fn a_focus_handoff_is_decided_by_the_final_strip_not_an_intermediate_one() {
        // One card at a time, the second close saw the third pane mounted by
        // the first close's layout and handed the keyboard to it without a
        // request (800-wide panes), or saw it offscreen and fell back to the
        // toolbar (1000-wide). Only the final strip matters: the one pane
        // left takes focus, the keyboard is asked for once, and it is shown.
        for width in [800.0, 1_000.0] {
            let mut workspace = workspace_with_widths(&[CardWidth::Fixed(width); 3], 1_000.0);
            let ids = workspace.order().collect::<Vec<_>>();
            assert_eq!(workspace.take_widget_focus_request(), Some(ids[0]));
            assert_eq!(
                workspace.visibility(ids[2]),
                Some(VisibilityClass::Offscreen)
            );
            let last = workspace.cards()[2].clone();

            project(&mut workspace, |workspace| {
                workspace.arrange([last]).unwrap();
            });
            assert_eq!(workspace.order().collect::<Vec<_>>(), [ids[2]]);
            assert_eq!(workspace.focused(), Some(ids[2]));
            assert_eq!(workspace.pending_close(), None);
            assert_eq!(workspace.visibility(ids[2]), Some(VisibilityClass::Visible));
            assert_eq!(workspace.take_widget_focus_request(), Some(ids[2]));
            assert_eq!(workspace.take_widget_focus_request(), None);
        }
    }

    #[test]
    fn a_focus_handoff_out_of_view_brings_its_pane_into_view() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fixed(500.0); 5], 500.0);
        let ids = workspace.order().collect::<Vec<_>>();
        workspace.take_widget_focus_request();
        // Reading the last pane, far from the selected first one.
        workspace.native_scroll(2_000.0, 500.0);
        assert!(
            !workspace
                .visibility(ids[1])
                .is_some_and(VisibilityClass::is_mounted)
        );
        let cards = workspace.cards()[1..].to_vec();

        project(&mut workspace, |workspace| {
            workspace.arrange(cards).unwrap();
        });
        assert_eq!(workspace.focused(), Some(ids[1]));
        // The reading pane keeps its place until the camera moves to the
        // handoff, which mounts as the camera's destination.
        assert_eq!(workspace.camera().offset(), 1_500.0);
        assert_eq!(workspace.camera().target(), 0.0);
        assert!(
            workspace
                .visibility(ids[1])
                .is_some_and(VisibilityClass::is_mounted)
        );
        assert_eq!(workspace.take_widget_focus_request(), Some(ids[1]));

        // A handoff already in view leaves the camera where the reader was.
        let mut workspace = workspace_with_widths(&[CardWidth::Fixed(500.0); 3], 1_000.0);
        let ids = workspace.order().collect::<Vec<_>>();
        workspace.take_widget_focus_request();
        let before = workspace.camera();
        let cards = workspace.cards()[1..].to_vec();
        project(&mut workspace, |workspace| {
            workspace.arrange(cards).unwrap();
        });
        assert_eq!(workspace.focused(), Some(ids[1]));
        assert_eq!(workspace.camera(), before);
        assert_eq!(workspace.take_widget_focus_request(), Some(ids[1]));
    }

    #[test]
    fn arranging_away_a_pane_ends_its_close_and_resize() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fixed(400.0); 3], 1_000.0);
        let ids = workspace.order().collect::<Vec<_>>();
        workspace.request_close(ids[1]).unwrap();
        workspace.begin_card_resize(ids[1]);
        let cards = [workspace.cards()[0].clone(), workspace.cards()[2].clone()];
        workspace.arrange(cards.clone()).unwrap();
        assert_eq!(workspace.pending_close(), None);
        assert!(workspace.resize_limits.is_none() && workspace.held_fill.is_none());
        assert_eq!(workspace.visibility(ids[1]), None);

        // A close of a pane that stays is still the user's to finish.
        workspace.request_close(ids[2]).unwrap();
        workspace
            .arrange([cards[1].clone(), cards[0].clone()])
            .unwrap();
        assert_eq!(workspace.pending_close().unwrap().unmounting, ids[2]);
        workspace.commit_close(ids[2]).unwrap();
        assert_eq!(workspace.order().collect::<Vec<_>>(), [ids[0]]);
    }

    #[test]
    fn a_focus_handoff_passes_over_a_pane_the_user_is_closing() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fixed(400.0); 3], 1_000.0);
        let ids = workspace.order().collect::<Vec<_>>();
        workspace.request_close(ids[1]).unwrap();
        let cards = workspace.cards()[1..].to_vec();
        workspace.arrange(cards).unwrap();
        assert_eq!(workspace.focused(), Some(ids[2]));
        workspace.commit_close(ids[1]).unwrap();
        assert_eq!(workspace.focused(), Some(ids[2]));
        workspace.check_invariants().unwrap();

        // With only the closing pane left, it holds focus until its close
        // hands focus on, to a pane that arrived meanwhile or to none.
        for arrives in [false, true] {
            let mut workspace = workspace_with_widths(&[CardWidth::Fixed(400.0); 2], 1_000.0);
            let ids = workspace.order().collect::<Vec<_>>();
            workspace.request_close(ids[1]).unwrap();
            workspace.arrange([workspace.cards()[1].clone()]).unwrap();
            assert_eq!(workspace.focused(), Some(ids[1]));
            let arrived = card(CardWidth::Fixed(400.0));
            if arrives {
                workspace.add_card(arrived.clone(), 1, false).unwrap();
            }
            workspace.take_widget_focus_request();
            workspace.commit_close(ids[1]).unwrap();
            let expected = arrives.then_some(arrived.id);
            assert_eq!(workspace.focused(), expected);
            assert_eq!(workspace.take_widget_focus_request(), expected);
            workspace.check_invariants().unwrap();
        }
    }

    /// An arranged strip hands focus only to a pane in sight, and forgets a
    /// hidden pane it no longer holds.
    #[test]
    fn a_focus_handoff_passes_over_a_hidden_pane() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fixed(300.0); 3], 1_000.0);
        let ids = workspace.order().collect::<Vec<_>>();
        workspace.hide_card(ids[1]).unwrap();
        let cards = workspace.cards()[1..].to_vec();
        project(&mut workspace, |workspace| {
            workspace.arrange(cards.clone()).unwrap();
        });
        assert_eq!(workspace.focused(), Some(ids[2]), "never the hidden pane");
        workspace.check_invariants().unwrap();

        // With only the hidden pane left, nothing has the keyboard.
        project(&mut workspace, |workspace| {
            workspace.arrange([cards[0].clone()]).unwrap();
        });
        assert_eq!(workspace.focused(), None);
        workspace.check_invariants().unwrap();
        // A pane the strip arrives at takes it, not the hidden one.
        let arrived = card(CardWidth::Fixed(300.0));
        project(&mut workspace, |workspace| {
            workspace
                .arrange([cards[0].clone(), arrived.clone()])
                .unwrap();
        });
        assert_eq!(workspace.focused(), Some(arrived.id));
        workspace.check_invariants().unwrap();

        // Arranged away, the hidden pane is forgotten.
        project(&mut workspace, |workspace| {
            workspace.arrange([arrived.clone()]).unwrap();
        });
        assert!(!workspace.is_hidden(ids[1]));
        assert!(workspace.show_card(ids[1]).is_none());
        workspace.check_invariants().unwrap();
    }

    #[test]
    fn arranging_a_strip_refuses_a_repeated_card() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fixed(400.0); 2], 1_000.0);
        let cards = workspace.cards().to_vec();
        let error = workspace
            .arrange([cards[0].clone(), cards[1].clone(), cards[0].clone()])
            .unwrap_err();
        assert_eq!(error, WorkspaceError::DuplicateCard(cards[0].id));
        assert_eq!(workspace.cards(), cards.as_slice());
    }

    #[test]
    fn passive_insertion_keeps_the_visible_pane_and_ignores_scroll_acknowledgments() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fraction(1.0)], 800.0);
        let original = workspace.focused().unwrap();
        workspace.take_widget_focus_request();
        // This coordinate may already be in the native acknowledgment ring.
        // Reanchoring is a model change, not feedback to recognize and ignore.
        workspace.record_programmatic_scroll(300.0);
        let anchor = workspace.capture_viewport_anchor();
        workspace
            .add_card(card(CardWidth::Fixed(300.0)), 0, false)
            .unwrap();

        let update = workspace.restore_viewport_anchor(anchor);
        // The inserted pane resolves to at least the minimum pane width.
        let start = workspace.geometry().card(original).unwrap().start;
        assert!(start > 0.0);
        assert!(update.offset_changed);
        assert!(
            update
                .transitions
                .iter()
                .all(|change| change.id != original)
        );
        assert_eq!(workspace.camera().offset(), start);
        assert_eq!(workspace.camera().target(), start);
        assert!(!workspace.camera().is_animating());
        assert_eq!(workspace.focused(), Some(original));
        assert_eq!(workspace.focused_index(), Some(1));
        assert_eq!(workspace.pending_widget_focus, None);
        assert_eq!(
            workspace.visibility(original),
            Some(VisibilityClass::Visible)
        );
        let projection = workspace.projection(800.0);
        let body = projection
            .mounted
            .iter()
            .find(|card| card.id == original)
            .unwrap();
        assert_eq!(body.start, projection.offset);
        assert_eq!(body.end(), projection.offset + 800.0);
    }

    #[test]
    fn passive_insertion_beside_a_visible_selection_keeps_the_selection_in_place() {
        // A third pane keeps the strip wider than the viewport, so no pane is
        // stretched to fill it and every width survives the insertion.
        let mut workspace = workspace_with_widths(&[CardWidth::Fixed(500.0); 3], 1100.0);
        let selected = workspace.order().nth(1).unwrap();
        workspace.focus(selected).unwrap();
        while workspace.camera().is_animating() {
            workspace.tick(Duration::from_millis(16));
        }
        workspace.take_widget_focus_request();
        let before = workspace.geometry().card(selected).unwrap();
        let on_screen = before.start - workspace.camera().offset();
        assert!(before.end - workspace.camera().offset() <= 1100.0);
        let anchor = workspace.capture_viewport_anchor();
        // A peer pane lands between the leftmost visible pane and the
        // selection; keeping the leftmost pane would push the selection out.
        workspace
            .add_card(card(CardWidth::Fixed(500.0)), 1, false)
            .unwrap();

        workspace.restore_viewport_anchor(anchor);
        let after = workspace.geometry().card(selected).unwrap();
        assert_eq!(after.width(), before.width());
        assert!(after.start > before.start);
        assert_eq!(after.start - workspace.camera().offset(), on_screen);
        assert_eq!(workspace.focused(), Some(selected));
        assert_eq!(workspace.pending_widget_focus, None);
        assert_eq!(
            workspace.visibility(selected),
            Some(VisibilityClass::Visible)
        );
    }

    #[test]
    fn a_resized_selection_beside_the_reading_edge_stays_fully_in_view() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fixed(500.0); 3], 1100.0);
        let selected = workspace.order().nth(1).unwrap();
        workspace.focus(selected).unwrap();
        while workspace.camera().is_animating() {
            workspace.tick(Duration::from_millis(16));
        }
        workspace.take_widget_focus_request();
        let before = workspace.geometry().card(selected).unwrap();
        let on_screen = before.start - workspace.camera().offset();
        assert!(on_screen > 0.0, "the selection is not the leftmost pane");
        let anchor = workspace.capture_viewport_anchor();
        // A peer widens the selection; scaling its negative fraction would
        // move the camera far left and leave the selection offscreen.
        workspace
            .set_card_width(selected, CardWidth::Fixed(900.0))
            .unwrap();

        workspace.restore_viewport_anchor(anchor);
        let after = workspace.geometry().card(selected).unwrap();
        assert_eq!(after.width(), 900.0);
        let offset = workspace.camera().offset();
        assert!(after.start >= offset && after.end <= offset + 1100.0);
        assert_eq!(workspace.focused(), Some(selected));
        assert_eq!(workspace.pending_widget_focus, None);

        // Narrowing it keeps its on-screen start.
        let mut workspace = workspace_with_widths(&[CardWidth::Fixed(500.0); 3], 1100.0);
        let selected = workspace.order().nth(1).unwrap();
        workspace.focus(selected).unwrap();
        while workspace.camera().is_animating() {
            workspace.tick(Duration::from_millis(16));
        }
        workspace.take_widget_focus_request();
        let before = workspace.geometry().card(selected).unwrap();
        let on_screen = before.start - workspace.camera().offset();
        let anchor = workspace.capture_viewport_anchor();
        workspace
            .set_card_width(selected, CardWidth::Fixed(480.0))
            .unwrap();
        workspace.restore_viewport_anchor(anchor);
        let after = workspace.geometry().card(selected).unwrap();
        assert_eq!(after.start - workspace.camera().offset(), on_screen);
        assert_eq!(workspace.pending_widget_focus, None);
    }

    #[test]
    fn an_unrelated_insertion_leaves_a_partly_visible_selection_where_it_is() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fixed(500.0); 3], 1100.0);
        let selected = workspace.order().nth(2).unwrap();
        workspace.focus(selected).unwrap();
        while workspace.camera().is_animating() {
            workspace.tick(Duration::from_millis(16));
        }
        workspace.native_scroll(0.0, 1100.0);
        workspace.take_widget_focus_request();
        let pane = workspace.geometry().card(selected).unwrap();
        assert!(pane.start < 1100.0 && pane.end > 1100.0);
        let anchor = workspace.capture_viewport_anchor();
        // A peer appends a pane past the selection. Nothing near the reader
        // changed, so the camera does not reveal the rest of the selection.
        workspace
            .add_card(card(CardWidth::Fixed(500.0)), 3, false)
            .unwrap();

        workspace.restore_viewport_anchor(anchor);
        assert_eq!(workspace.camera().offset(), 0.0);
        assert_eq!(workspace.focused(), Some(selected));
        assert_eq!(workspace.pending_widget_focus, None);
    }

    #[test]
    fn passive_projection_keeps_the_visible_fraction_when_selection_is_elsewhere() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fixed(600.0); 4], 400.0);
        let selected = workspace.focused().unwrap();
        let reading = workspace.order().nth(1).unwrap();
        workspace.take_widget_focus_request();
        workspace.native_scroll(750.0, 400.0);
        let anchor = workspace.capture_viewport_anchor();
        workspace
            .set_card_width(reading, CardWidth::Fixed(900.0))
            .unwrap();
        workspace
            .add_card(card(CardWidth::Fixed(300.0)), 0, false)
            .unwrap();

        let update = workspace.restore_viewport_anchor(anchor);
        let pane = workspace.geometry().card(reading).unwrap();
        assert!(update.offset_changed);
        assert_eq!(
            workspace.camera().offset(),
            pane.start + pane.width() * 0.25
        );
        assert_eq!(workspace.camera().target(), workspace.camera().offset());
        assert!(!workspace.camera().is_animating());
        assert_eq!(workspace.focused(), Some(selected));
        assert_eq!(workspace.pending_widget_focus, None);
        assert_eq!(
            workspace.visibility(reading),
            Some(VisibilityClass::Visible)
        );
    }

    #[test]
    fn a_noop_projection_preserves_the_exact_camera_spring_and_next_frame() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fixed(500.0); 4], 400.0);
        let destination = workspace.order().last().unwrap();
        workspace.focus(destination).unwrap();
        workspace.tick(Duration::from_millis(16));
        workspace.take_widget_focus_request();
        assert!(workspace.camera().is_animating());
        assert!(workspace.camera().velocity() > 0.0);
        let before = workspace.camera();
        let mut control = workspace.clone();
        let anchor = workspace.capture_viewport_anchor();
        workspace
            .rename_card(destination, "Renamed by peer")
            .unwrap();

        assert_eq!(
            workspace.restore_viewport_anchor(anchor),
            ViewportUpdate::unchanged()
        );
        assert_eq!(workspace.camera(), before);
        assert_eq!(workspace.pending_widget_focus, None);
        workspace.tick(Duration::from_millis(16));
        control.tick(Duration::from_millis(16));
        assert_eq!(workspace.camera(), control.camera());
    }

    #[test]
    fn a_noop_projection_keeps_an_existing_layout_animation() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fixed(500.0); 4], 400.0);
        let reading = workspace.order().nth(2).unwrap();
        workspace.native_scroll(1_100.0, 400.0);
        workspace
            .animate_card_width(reading, CardWidth::Fixed(700.0))
            .unwrap();
        workspace.tick(Duration::from_millis(32));
        let mut control = workspace.clone();
        let anchor = workspace.capture_viewport_anchor();
        workspace.rename_card(reading, "New title").unwrap();

        assert_eq!(
            workspace.restore_viewport_anchor(anchor),
            ViewportUpdate::unchanged()
        );
        assert!(workspace.layout_transition.is_some());
        assert_eq!(workspace.camera(), control.camera());
        workspace.tick(Duration::from_millis(32));
        control.tick(Duration::from_millis(32));
        assert_eq!(workspace.camera(), control.camera());
        assert_eq!(
            workspace.presentation_geometry(),
            control.presentation_geometry()
        );
    }

    #[test]
    fn an_equivalent_width_preference_keeps_a_running_close_layout() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fraction(0.5); 2], 400.0);
        let removed = workspace.order().next().unwrap();
        let remaining = workspace.order().last().unwrap();
        workspace.request_close(removed).unwrap();
        workspace.commit_close(removed).unwrap();
        workspace.tick(Duration::from_millis(32));
        assert!(workspace.layout_transition.is_some());
        let mut control = workspace.clone();
        let anchor = workspace.capture_viewport_anchor();
        workspace
            .set_card_width(remaining, CardWidth::Fraction(1.0))
            .unwrap();

        assert_eq!(
            workspace.restore_viewport_anchor(anchor),
            ViewportUpdate::unchanged()
        );
        assert!(workspace.layout_transition.is_some());
        assert_eq!(workspace.camera(), control.camera());
        workspace.tick(Duration::from_millis(32));
        control.tick(Duration::from_millis(32));
        assert_eq!(workspace.camera(), control.camera());
        assert_eq!(
            workspace.presentation_geometry(),
            control.presentation_geometry()
        );
    }

    #[test]
    fn passive_reordering_preserves_the_reading_fraction_in_final_geometry() {
        for move_reading in [false, true] {
            let mut workspace = workspace_with_widths(&[CardWidth::Fixed(500.0); 4], 400.0);
            let selected = workspace.focused().unwrap();
            let reading = workspace.order().nth(2).unwrap();
            workspace.take_widget_focus_request();
            workspace.native_scroll(1_100.0, 400.0);
            let anchor = workspace.capture_viewport_anchor();
            workspace
                .reorder(if move_reading { reading } else { selected }, 3)
                .unwrap();

            workspace.restore_viewport_anchor(anchor);
            let expected = workspace.geometry().card(reading).unwrap().start + 100.0;
            assert_eq!(workspace.camera().offset(), expected);
            assert_eq!(workspace.camera().target(), expected);
            assert_eq!(workspace.focused(), Some(selected));
            assert_eq!(workspace.pending_widget_focus, None);
            workspace.tick(Duration::from_millis(300));
            assert_eq!(workspace.camera().offset(), expected);
        }
    }

    #[test]
    fn passive_insertion_maps_a_moving_camera_and_its_destination_by_pane_identity() {
        for inserted_at in [0, 2] {
            let mut workspace = workspace_with_widths(&[CardWidth::Fixed(500.0); 4], 400.0);
            let destination = workspace.order().last().unwrap();
            workspace.focus(destination).unwrap();
            workspace.tick(Duration::from_millis(16));
            workspace.take_widget_focus_request();
            let before = workspace.camera();
            assert!(before.offset() < 500.0);
            let anchor = workspace.capture_viewport_anchor();
            workspace
                .add_card(card(CardWidth::Fixed(300.0)), inserted_at, false)
                .unwrap();

            let update = workspace.restore_viewport_anchor(anchor);
            let inserted = workspace.geometry().card_at(inserted_at).unwrap().width();
            let offset_shift = if inserted_at == 0 { inserted } else { 0.0 };
            assert_eq!(update.offset_changed, inserted_at == 0);
            assert_eq!(workspace.camera().offset(), before.offset() + offset_shift);
            assert_eq!(workspace.camera().target(), before.target() + inserted);
            assert_eq!(workspace.camera().velocity(), before.velocity());
            assert!(workspace.camera().is_animating());
            assert_eq!(workspace.focused(), Some(destination));
            assert_eq!(workspace.pending_widget_focus, None);
            workspace.tick(Duration::from_millis(16));
            assert!(workspace.camera().offset() > before.offset() + offset_shift);
        }
    }

    #[test]
    fn a_resized_navigation_destination_still_reveals_its_selected_pane() {
        for fraction in [1.0, 0.4] {
            let mut workspace = workspace_with_widths(&[CardWidth::Fraction(0.6); 4], 500.0);
            let destination = workspace.order().last().unwrap();
            workspace.focus(destination).unwrap();
            workspace.tick(Duration::from_millis(16));
            workspace.take_widget_focus_request();
            let before = workspace.camera();
            let original = workspace.geometry().card(destination).unwrap();
            assert!(original.start >= before.target() && original.end <= before.target() + 500.0);
            let anchor = workspace.capture_viewport_anchor();
            workspace
                .set_card_width(destination, CardWidth::Fraction(fraction))
                .unwrap();

            workspace.restore_viewport_anchor(anchor);
            let pane = workspace.geometry().card(destination).unwrap();
            assert_eq!(workspace.camera().offset(), before.offset());
            assert_eq!(workspace.camera().velocity(), before.velocity());
            assert_eq!(workspace.pending_widget_focus, None);
            let target = workspace.camera().target();
            assert!(pane.start >= target && pane.end <= target + 500.0);
            if fraction == 1.0 {
                assert_eq!(target, pane.start);
            }
            for _ in 0..600 {
                if !workspace.camera().is_animating() {
                    break;
                }
                workspace.tick(Duration::from_millis(16));
            }
            assert!(!workspace.camera().is_animating());
            assert!(pane.start >= workspace.camera().offset());
            assert!(pane.end <= workspace.camera().offset() + 500.0);
        }
    }

    #[test]
    fn a_moving_destination_survives_removal_of_its_leading_viewport_neighbour() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fixed(300.0); 4], 500.0);
        let neighbour = workspace.order().nth(2).unwrap();
        let destination = workspace.order().last().unwrap();
        workspace.focus(destination).unwrap();
        workspace.tick(Duration::from_millis(16));
        workspace.take_widget_focus_request();
        let before = workspace.camera();
        // The target starts in the neighbour, but navigation belongs to the
        // selected pane at its trailing edge. Closing the neighbour cannot
        // cancel or reset the surviving destination's spring.
        let leading = workspace.geometry().card(neighbour).unwrap();
        assert!(before.target() >= leading.start && before.target() < leading.end);
        let anchor = workspace.capture_viewport_anchor();
        workspace.request_close(neighbour).unwrap();
        workspace.commit_close(neighbour).unwrap();

        workspace.restore_viewport_anchor(anchor);
        let pane = workspace.geometry().card(destination).unwrap();
        assert_eq!(workspace.camera().offset(), before.offset());
        assert!((workspace.camera().target() - (pane.end - 500.0)).abs() < 0.001);
        assert_eq!(workspace.camera().velocity(), before.velocity());
        assert!(workspace.camera().is_animating());
        assert_eq!(workspace.pending_widget_focus, None);
    }

    #[test]
    fn removal_resolves_reading_and_navigation_anchors_independently() {
        for remove_destination in [false, true] {
            let mut workspace = workspace_with_widths(&[CardWidth::Fixed(500.0); 4], 400.0);
            let first = workspace.order().next().unwrap();
            let destination = workspace.order().last().unwrap();
            workspace.focus(destination).unwrap();
            workspace.tick(Duration::from_millis(16));
            workspace.take_widget_focus_request();
            let before = workspace.camera();
            let anchor = workspace.capture_viewport_anchor();
            let removed = if remove_destination {
                destination
            } else {
                first
            };
            workspace.request_close(removed).unwrap();
            workspace.commit_close(removed).unwrap();
            let camera = workspace.camera();
            let focus = workspace.focused();
            let keyboard = workspace.pending_widget_focus;

            workspace.restore_viewport_anchor(anchor);
            if remove_destination {
                // The reading pane survives: don't discard it just because
                // the destination was closed. Keep the close's new target.
                assert_eq!(workspace.camera().offset(), before.offset());
                assert_eq!(workspace.camera().target(), camera.target());
                assert_eq!(workspace.camera().velocity(), camera.velocity());
            } else {
                // The reading pane was removed, but the navigation survives.
                assert_eq!(workspace.camera().offset(), camera.offset());
                assert_eq!(workspace.camera().target(), before.target() - 500.0);
                assert_eq!(workspace.camera().velocity(), before.velocity());
            }
            assert_eq!(workspace.focused(), focus);
            assert_eq!(workspace.pending_widget_focus, keyboard);
            assert!(workspace.layout_transition.is_none());
            workspace.check_invariants().unwrap();
        }
    }

    #[test]
    fn a_removed_destination_keeps_its_close_handoff_after_a_later_insertion() {
        for moving in [false, true] {
            let mut workspace = workspace_with_widths(&[CardWidth::Fixed(500.0); 2], 400.0);
            let reading = workspace.order().next().unwrap();
            let destination = workspace.order().last().unwrap();
            workspace.focus(destination).unwrap();
            if moving {
                workspace.tick(Duration::from_millis(16));
            }
            let before = workspace.camera();
            assert!(before.is_animating());
            let anchor = workspace.capture_viewport_anchor();
            workspace.request_close(destination).unwrap();
            workspace.commit_close(destination).unwrap();
            let fallback = workspace.camera();
            assert_eq!(fallback.is_animating(), moving);
            workspace
                .add_card(card(CardWidth::Fixed(500.0)), 0, false)
                .unwrap();

            workspace.restore_viewport_anchor(anchor);
            assert_eq!(workspace.focused(), Some(reading));
            assert_eq!(workspace.camera().offset(), 500.0 + before.offset());
            assert_eq!(workspace.camera().target(), 500.0);
            assert_eq!(workspace.camera().is_animating(), moving);
            assert_eq!(workspace.camera().velocity(), fallback.velocity());
            for _ in 0..600 {
                if !workspace.camera().is_animating() {
                    break;
                }
                workspace.tick(Duration::from_millis(16));
            }
            assert!(!workspace.camera().is_animating());
            assert_eq!(workspace.camera().offset(), 500.0);
        }
    }

    #[test]
    fn a_removed_reading_pane_keeps_the_settled_close_handoff_after_insertion() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fixed(500.0); 2], 400.0);
        let reading = workspace.order().next().unwrap();
        let next = workspace.order().last().unwrap();
        let anchor = workspace.capture_viewport_anchor();
        workspace.request_close(reading).unwrap();
        workspace.commit_close(reading).unwrap();
        assert!(!workspace.camera().is_animating());
        workspace
            .add_card(card(CardWidth::Fixed(500.0)), 0, false)
            .unwrap();

        workspace.restore_viewport_anchor(anchor);
        assert_eq!(workspace.focused(), Some(next));
        assert_eq!(workspace.camera().offset(), 500.0);
        assert_eq!(workspace.camera().target(), 500.0);
        assert!(!workspace.camera().is_animating());
    }

    #[test]
    fn a_passive_close_keeps_surviving_reading_and_the_intended_focus_handoff() {
        for close_selected in [false, true] {
            let mut workspace = workspace_with_widths(&[CardWidth::Fixed(500.0); 4], 500.0);
            let selected = workspace.focused().unwrap();
            let neighbour = workspace.order().nth(1).unwrap();
            let reading = workspace.order().nth(2).unwrap();
            workspace.take_widget_focus_request();
            workspace.native_scroll(1_000.0, 500.0);
            let anchor = workspace.capture_viewport_anchor();
            let removed = if close_selected { selected } else { neighbour };
            workspace.request_close(removed).unwrap();
            workspace.commit_close(removed).unwrap();
            let focus = workspace.focused();
            let keyboard = workspace.pending_widget_focus;

            workspace.restore_viewport_anchor(anchor);
            assert_eq!(workspace.camera().offset(), 500.0);
            assert_eq!(workspace.camera().target(), 500.0);
            assert!(!workspace.camera().is_animating());
            assert_eq!(workspace.focused(), focus);
            assert_eq!(workspace.pending_widget_focus, keyboard);
            assert_eq!(workspace.geometry().card(reading).unwrap().start, 500.0);
            assert_eq!(workspace.presentation_geometry(), workspace.geometry());
            workspace.tick(Duration::from_millis(300));
            assert_eq!(workspace.camera().offset(), 500.0);
        }
    }

    #[test]
    fn width_animation_preserves_targets_retargets_continuously_and_stops() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fraction(0.5); 2], 800.0);
        let id = workspace.focused().unwrap();
        workspace
            .animate_card_width(id, CardWidth::Fraction(1.0))
            .unwrap();
        assert_eq!(workspace.card(id).unwrap().width, CardWidth::Fraction(1.0));
        assert_eq!(workspace.geometry().card(id).unwrap().width(), 800.0);
        assert_eq!(
            workspace.presentation_geometry().card(id).unwrap().width(),
            400.0
        );
        workspace.tick(Duration::from_millis(80));
        let intermediate = workspace.presentation_geometry().card(id).unwrap().width();
        assert!(intermediate > 400.0 && intermediate < 800.0);
        assert!(workspace.projection(800.0).mounted_are_disjoint());
        workspace
            .animate_card_width(id, CardWidth::Fraction(1.0 / 3.0))
            .unwrap();
        assert_eq!(
            workspace.presentation_geometry().card(id).unwrap().width(),
            intermediate
        );
        workspace.tick(LAYOUT_DURATION);
        assert_eq!(workspace.presentation_geometry(), workspace.geometry());
        assert!(!workspace.is_animating());
        let settled = workspace.projection(800.0);
        assert_eq!(
            workspace.tick(Duration::from_secs(1)),
            ViewportUpdate::unchanged()
        );
        assert_eq!(workspace.projection(800.0), settled);
    }

    #[test]
    fn closing_a_pane_collapses_its_gap_without_teleporting_its_neighbors() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fraction(0.4); 3], 800.0);
        let removed = workspace.cards[1].id;
        let survivor = workspace.cards[2].id;
        let before = workspace
            .presentation_geometry()
            .card(survivor)
            .unwrap()
            .start;
        workspace.request_close(removed).unwrap();
        workspace.commit_close(removed).unwrap();
        let target = workspace.geometry().card(survivor).unwrap().start;
        assert!(target < before);
        assert_eq!(
            workspace
                .presentation_geometry()
                .card(survivor)
                .unwrap()
                .start,
            before
        );
        workspace.tick(Duration::from_millis(50));
        let moving = workspace
            .presentation_geometry()
            .card(survivor)
            .unwrap()
            .start;
        assert!(moving > target && moving < before);
        assert!(workspace.projection(800.0).mounted_are_disjoint());
        workspace.tick(LAYOUT_DURATION);
        assert_eq!(workspace.presentation_geometry(), workspace.geometry());
    }

    #[test]
    fn restored_fractional_panes_remain_disjoint_through_every_close_frame() {
        // Restored from the native ten-pane layout that panicked while closing
        // its second pane. Keep the f32 values serialized by the workspace.
        let fractions: Vec<f32> = serde_json::from_str(
            "[0.66666668653488159,0.5,0.5634920597076416,0.579365074634552,
              0.5,0.3333333432674408,0.3333333432674408,0.3333333432674408,0.5,0.5]",
        )
        .unwrap();
        let widths = fractions
            .into_iter()
            .map(CardWidth::Fraction)
            .collect::<Vec<_>>();
        for viewport in [799.75, 1200.5, 1640.0, 1641.0, 1642.0, 1643.0, 1902.25] {
            for closing in 0..widths.len() {
                let mut workspace = workspace_with_widths(&widths, viewport);
                let removed = workspace.order().nth(closing).unwrap();
                workspace.focus(removed).unwrap();
                workspace.tick(LAYOUT_DURATION);
                workspace.request_close(removed).unwrap();
                workspace.commit_close(removed).unwrap();
                for frame in 0..=220 {
                    let geometry = workspace.presentation_geometry();
                    for pair in geometry.cards().windows(2) {
                        assert!(
                            pair[0].end <= pair[1].start,
                            "viewport {viewport}, closing {closing}, frame {frame}: {} > {}",
                            pair[0].end,
                            pair[1].start
                        );
                    }
                    assert!(workspace.projection(viewport).mounted_are_disjoint());
                    workspace.tick(Duration::from_millis(1));
                }
                assert_eq!(workspace.presentation_geometry(), workspace.geometry());
                assert!(!workspace.order().any(|card| card == removed));
                workspace.check_invariants().unwrap();
            }
        }
    }

    #[test]
    fn closing_a_narrow_pane_preserves_shared_projection_boundaries() {
        let mut workspace = workspace_with_widths(
            &[
                CardWidth::Fraction(0.2),
                CardWidth::Fraction(1.2),
                CardWidth::Fraction(0.6),
            ],
            1000.0,
        );
        let removed = workspace.order().next().unwrap();
        workspace.request_close(removed).unwrap();
        workspace.commit_close(removed).unwrap();
        for _ in 0..=220 {
            assert!(workspace.projection(1000.0).mounted_are_disjoint());
            workspace.tick(Duration::from_millis(1));
        }
    }

    #[test]
    fn inserted_pane_moves_neighbors_without_overlapping_or_losing_focus() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fixed(300.0); 2], 900.0);
        let second = workspace.order().nth(1).unwrap();
        let inserted = card(CardWidth::Fixed(300.0));
        let inserted_id = inserted.id;
        let update = workspace.add_card(inserted, 1, true).unwrap();
        assert!(update.transitions.contains(&VisibilityTransition {
            id: inserted_id,
            from: VisibilityClass::Offscreen,
            to: VisibilityClass::Visible,
        }));
        let initial = workspace
            .presentation_geometry()
            .card(second)
            .unwrap()
            .start;
        let target = workspace.geometry().card(second).unwrap().start;
        assert!(initial < target);
        assert_eq!(workspace.focused(), Some(inserted_id));
        assert_eq!(workspace.take_widget_focus_request(), Some(inserted_id));
        // Only the opening pane is at a width it will keep; its neighbour is
        // still being moved by the same transition.
        assert!(workspace.width_is_settled(inserted_id));
        assert!(!workspace.width_is_settled(second));
        assert_eq!(
            workspace.visibility(inserted_id),
            Some(VisibilityClass::Visible)
        );
        let final_width = workspace
            .geometry()
            .card(inserted_id)
            .unwrap()
            .width_within_boundaries();
        let opening = |workspace: &Workspace| {
            workspace
                .projection(900.0)
                .mounted
                .into_iter()
                .find(|pane| pane.id == inserted_id)
                .unwrap()
        };
        assert!(opening(&workspace).width < final_width);
        assert_eq!(opening(&workspace).content_width, final_width);
        workspace.tick(Duration::from_millis(80));
        let intermediate = workspace
            .presentation_geometry()
            .card(second)
            .unwrap()
            .start;
        assert!(intermediate > initial && intermediate < target);
        assert!(workspace.projection(900.0).mounted_are_disjoint());
        assert!(opening(&workspace).width < final_width);
        assert_eq!(opening(&workspace).content_width, final_width);
        workspace.tick(LAYOUT_DURATION);
        assert_eq!(opening(&workspace).width, final_width);
        assert_eq!(opening(&workspace).content_width, final_width);
        assert_eq!(workspace.take_widget_focus_request(), None);
        assert!(workspace.width_is_settled(second));
        assert_eq!(
            workspace
                .presentation_geometry()
                .card(second)
                .unwrap()
                .start,
            target
        );
        for _ in 0..120 {
            if !workspace.is_animating() {
                break;
            }
            workspace.tick(Duration::from_millis(16));
            assert!(workspace.projection(900.0).mounted_are_disjoint());
        }
        assert!(!workspace.is_animating());
        assert_eq!(workspace.focused(), Some(inserted_id));
    }

    #[test]
    fn opening_panes_mount_at_their_final_width_across_rapid_insertions_and_width_retargets() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fixed(480.0)], 1200.0);
        let first = card(CardWidth::Fixed(480.0));
        let first_id = first.id;
        let update = workspace.add_card(first, 1, true).unwrap();
        assert!(
            update
                .transitions
                .iter()
                .any(|transition| transition.id == first_id && transition.to.is_mounted())
        );
        assert_eq!(workspace.take_widget_focus_request(), Some(first_id));
        workspace.tick(Duration::from_millis(80));
        let second = card(CardWidth::Fixed(480.0));
        let second_id = second.id;
        workspace.add_card(second, 2, true).unwrap();
        assert_eq!(workspace.take_widget_focus_request(), Some(second_id));
        workspace.tick(Duration::from_millis(80));
        workspace
            .animate_card_width(first_id, CardWidth::Fixed(520.0))
            .unwrap();
        let mounted = |workspace: &Workspace, id| {
            workspace
                .projection(1200.0)
                .mounted
                .into_iter()
                .find(|card| card.id == id)
                .expect("an opening pane is mounted")
        };
        let target = |workspace: &Workspace, id| {
            workspace
                .geometry()
                .card(id)
                .unwrap()
                .width_within_boundaries()
        };
        for _ in 0..13 {
            let update = workspace.tick(Duration::from_millis(16));
            assert!(workspace.projection(1200.0).mounted_are_disjoint());
            // Contents never reflow through the widths the slot passes.
            for id in [first_id, second_id] {
                let card = mounted(&workspace, id);
                assert!(card.width < target(&workspace, id));
                assert_eq!(card.content_width, target(&workspace, id));
            }
            assert!(update.transitions.is_empty());
        }
        workspace.tick(Duration::from_millis(12));
        for id in [first_id, second_id] {
            let card = mounted(&workspace, id);
            assert_eq!(card.width, target(&workspace, id));
            assert_eq!(card.content_width, target(&workspace, id));
        }
    }

    #[test]
    fn a_pane_opened_past_the_viewport_edge_is_visible_while_the_camera_travels() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fraction(0.5); 2], 800.0);
        let opened = card(CardWidth::Fraction(0.5));
        let id = opened.id;
        let update = workspace.add_card(opened, 2, true).unwrap();
        assert!(update.transitions.contains(&VisibilityTransition {
            id,
            from: VisibilityClass::Offscreen,
            to: VisibilityClass::Visible,
        }));
        let pane = workspace
            .projection(800.0)
            .mounted
            .into_iter()
            .find(|pane| pane.id == id)
            .unwrap();
        // Its slot has not been scrolled to yet.
        assert!(pane.start >= workspace.camera.offset() + 800.0);
        assert_eq!(pane.visibility, VisibilityClass::Visible);
        assert!(!workspace.is_in_viewport(id));
        for _ in 0..40 {
            let update = workspace.tick(Duration::from_millis(16));
            assert!(
                !update
                    .transitions
                    .iter()
                    .any(|transition| transition.id == id)
            );
        }
        assert!(!workspace.is_animating());
        assert_eq!(workspace.visibility(id), Some(VisibilityClass::Visible));
        assert!(workspace.is_in_viewport(id));
    }

    #[test]
    fn canceled_opening_mounts_at_full_size_and_removed_openings_never_reappear() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fixed(300.0)], 900.0);
        let opening = card(CardWidth::Fixed(300.0));
        let id = opening.id;
        workspace.add_card(opening, 1, true).unwrap();
        workspace.resize_viewport(1000.0);
        assert!(
            workspace
                .projection(1000.0)
                .mounted_ids()
                .any(|mounted| mounted == id)
        );
        assert_eq!(workspace.take_widget_focus_request(), Some(id));
        let removed = card(CardWidth::Fixed(300.0));
        let removed_id = removed.id;
        workspace.add_card(removed, 2, true).unwrap();
        workspace.request_close(removed_id).unwrap();
        workspace.commit_close(removed_id).unwrap();
        workspace.tick(LAYOUT_DURATION);
        assert!(workspace.card(removed_id).is_none());
        assert!(
            !workspace
                .projection(1000.0)
                .mounted_ids()
                .any(|mounted| mounted == removed_id)
        );
        assert!(workspace.opening.is_empty());
    }

    #[test]
    fn a_pane_the_camera_only_passes_is_told_apart_from_its_destination() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fixed(300.0); 8], 600.0);
        let ids: Vec<_> = workspace.order().collect();
        assert!(!workspace.is_passing(ids[0]));
        workspace.focus(ids[7]).unwrap();
        // The pane being left is still on screen without being where the
        // camera is going. One in between is not on screen yet.
        assert!(workspace.is_passing(ids[0]));
        assert!(!workspace.is_passing(ids[4]));
        assert!(!workspace.is_passing(ids[7]));
        let mut crossed = false;
        for _ in 0..240 {
            workspace.tick(Duration::from_millis(16));
            crossed |= workspace.is_passing(ids[4]);
            assert!(!workspace.is_passing(ids[7]));
        }
        assert!(crossed);
        assert!(!workspace.is_animating());
        assert!(ids.iter().all(|id| !workspace.is_passing(*id)));
    }

    #[test]
    fn first_pane_has_its_space_immediately() {
        let mut workspace = Workspace::default();
        workspace.resize_viewport(900.0);
        let first = card(CardWidth::Fixed(300.0));
        let id = first.id;
        workspace.add_card(first, 0, true).unwrap();
        assert!(!workspace.is_animating());
        assert!(
            workspace
                .projection(900.0)
                .mounted_ids()
                .any(|mounted| mounted == id)
        );
        assert_eq!(workspace.take_widget_focus_request(), Some(id));
    }
    #[test]
    fn held_navigation_reaches_the_strip_edge_without_restarting_the_camera() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fixed(300.0); 4], 400.0);
        for _ in 0..3 {
            workspace.focus_adjacent(FocusDirection::Right).unwrap();
            workspace.tick(Duration::from_millis(20));
        }
        let target = workspace.camera().target();
        for _ in 0..20 {
            workspace.focus_adjacent(FocusDirection::Right).unwrap();
            workspace.tick(Duration::from_millis(20));
        }
        assert_eq!(workspace.focused_index(), Some(3));
        assert!((workspace.camera().offset() - target).abs() < 1.0);

        workspace.native_scroll(0.0, 400.0);
        assert!(!workspace.camera().is_animating());
        // A boundary key must still reveal its focused column after manual
        // scrolling away, including a restored worktree's offscreen focus.
        workspace.focus_adjacent(FocusDirection::Right).unwrap();
        assert!(workspace.camera().is_animating());
        assert_eq!(workspace.camera().target(), target);
    }

    #[test]
    fn visibility_tracks_identity_when_reordering_inside_the_same_bands() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fixed(500.0); 4], 600.0);
        let ids: Vec<_> = workspace.order().collect();
        assert_eq!(workspace.visibility(ids[0]), Some(VisibilityClass::Visible));
        assert_eq!(
            workspace.visibility(ids[3]),
            Some(VisibilityClass::Offscreen)
        );

        let update = workspace.reorder(ids[3], 0).unwrap();
        assert!(update.transitions.contains(&VisibilityTransition {
            id: ids[3],
            from: VisibilityClass::Offscreen,
            to: VisibilityClass::Visible,
        }));
        assert_eq!(workspace.card(ids[3]).unwrap().id, ids[3]);
        assert_eq!(workspace.focused_index(), Some(1));
        let projection = workspace.projection(600.0);
        for mounted in projection.mounted {
            assert_eq!(workspace.visibility(mounted.id), Some(mounted.visibility));
        }

        workspace.request_close(ids[3]).unwrap();
        workspace.commit_close(ids[3]).unwrap();
        assert_eq!(workspace.card(ids[3]), None);
        assert_eq!(workspace.visibility(ids[3]), None);
        assert_eq!(workspace.focused_index(), Some(0));
    }

    #[test]
    fn scrolling_within_a_band_emits_no_duplicate_exposure_changes() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fixed(500.0); 6], 600.0);
        let initial: HashMap<_, _> = workspace.mounted_visibility().collect();
        for offset in [1.0, 2.0, 3.0] {
            let update = workspace.native_scroll(offset, 600.0);
            assert!(update.offset_changed);
            assert!(update.transitions.is_empty());
            assert_eq!(
                workspace.mounted_visibility().collect::<HashMap<_, _>>(),
                initial
            );
        }
        let update = workspace.native_scroll(2_000.0, 600.0);
        for (id, class) in initial {
            assert!(update.transitions.contains(&VisibilityTransition {
                id,
                from: class,
                to: VisibilityClass::Offscreen,
            }));
        }
        assert!(
            workspace
                .native_scroll(2_000.0, 600.0)
                .transitions
                .is_empty()
        );
    }

    #[test]
    fn unchanged_width_does_not_restart_reveal_after_manual_scrolling() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fixed(500.0); 4], 600.0);
        workspace.native_scroll(700.0, 600.0);
        let camera = workspace.camera();
        assert_eq!(
            workspace.resize_viewport(600.0),
            ViewportUpdate::unchanged()
        );
        assert_eq!(workspace.camera(), camera);
        assert!(!workspace.camera().is_animating());
    }

    #[test]
    fn a_card_name_is_bounded_and_stripped_of_formatting() {
        // The card's process chooses this string, and it reaches the card
        // header, five accessibility strings, the header bar, the compositor
        // toplevel title and the state database.
        assert_eq!(normalize_card_name("  fish  "), Some("fish".into()));
        assert_eq!(
            normalize_card_name("two\nlines\u{2028}and\tmore"),
            Some("two lines and more".into())
        );
        // A bidi override could reorder the window title around the
        // application name and make one card impersonate another.
        assert_eq!(
            normalize_card_name("safe\u{202e}gnitiops"),
            Some("safegnitiops".into())
        );
        assert_eq!(normalize_card_name("\u{7}\u{1b}"), None);
        assert_eq!(normalize_card_name(""), None);
        assert_eq!(normalize_card_name("   \n\t "), None);

        let flood = "A".repeat(20_000_000);
        let normalized = normalize_card_name(&flood).expect("letters survive");
        assert_eq!(normalized.chars().count(), MAX_CARD_NAME_CHARS);
        // Truncation counts characters, so a multi-byte name cannot smuggle
        // more than the bound past it either.
        let wide = "→".repeat(1_000);
        assert_eq!(
            normalize_card_name(&wide)
                .expect("arrows survive")
                .chars()
                .count(),
            MAX_CARD_NAME_CHARS
        );
    }

    #[test]
    fn every_ingress_normalises_the_name_it_is_given() {
        // Names arrive from a reported title, a directory name and a restored
        // session. Normalising at both constructors is what makes the bound
        // hold for all of them, including the ones a restart replays.
        let hostile = format!("we\u{202e}b\n{}", "A".repeat(20_000_000));
        let card = WorkspaceCard::new(CardId::new(), hostile.clone(), CardWidth::Fixed(320.0))
            .expect("letters survive");
        assert_eq!(card.accessible_name.chars().count(), MAX_CARD_NAME_CHARS);
        assert!(!card.accessible_name.contains('\u{202e}'));

        let mut workspace = Workspace::default();
        workspace.resize_viewport(600.0);
        let id = card.id;
        workspace.add_card(card, 0, true).unwrap();
        workspace.rename_card(id, hostile).unwrap();
        let renamed = &workspace.cards()[0].accessible_name;
        assert_eq!(renamed.chars().count(), MAX_CARD_NAME_CHARS);
        assert!(!renamed.contains('\u{202e}'));

        // A name of nothing legible is refused, so a card keeps the one it had
        // rather than losing its header, its accessible name and the window
        // title at once.
        assert!(workspace.rename_card(id, "\u{202e}\u{7}").is_err());
        assert_eq!(
            workspace.cards()[0].accessible_name.chars().count(),
            MAX_CARD_NAME_CHARS
        );
    }

    #[test]
    fn prefix_geometry_is_monotonic_and_exact_for_many_width_combinations() {
        let choices = [
            CardWidth::Fixed(240.0),
            CardWidth::Fixed(417.0),
            CardWidth::Fraction(0.5),
            CardWidth::Fraction(1.25),
        ];
        for a in choices {
            for b in choices {
                for c in choices {
                    let workspace = workspace_with_widths(&[a, b, c], 800.0);
                    let cards = workspace.geometry().cards();
                    assert_eq!(cards.len(), 3);
                    assert!(cards.windows(2).all(|pair| pair[0].end <= pair[1].start));
                    assert_eq!(cards[1].start, cards[0].end + workspace.config.gap);
                    assert_eq!(cards[2].start, cards[1].end + workspace.config.gap);
                    assert_eq!(
                        workspace.geometry().total_width(),
                        (cards[2].end + workspace.config.trailing_padding).max(800.0)
                    );
                }
            }
        }
    }

    #[test]
    fn the_card_at_the_viewport_edge_follows_the_camera() {
        let mut filled = workspace_with_widths(&[CardWidth::Fraction(0.5); 4], 1_000.0);
        let cards: Vec<_> = filled
            .geometry()
            .cards()
            .iter()
            .map(|card| card.id)
            .collect();
        // Unscrolled, the second of four half-width cards meets the edge.
        assert_eq!(filled.card_at_viewport_edge(), Some(cards[1]));
        filled.camera.jump_to(250.0);
        assert_eq!(filled.card_at_viewport_edge(), None);
        filled.camera.jump_to(500.0);
        assert_eq!(filled.card_at_viewport_edge(), Some(cards[2]));

        let underfilled = workspace_with_widths(&[CardWidth::Fraction(0.3); 2], 800.0);
        assert_eq!(
            underfilled.card_at_viewport_edge(),
            Some(underfilled.cards()[1].id)
        );
        let lone = workspace_with_widths(&[CardWidth::Fraction(0.5)], 800.0);
        assert_eq!(lone.card_at_viewport_edge(), lone.focused());
    }

    #[test]
    fn focus_offset_moves_only_far_enough_to_expose_a_hidden_edge() {
        let workspace = workspace_with_widths(
            &[
                CardWidth::Fixed(480.0),
                CardWidth::Fixed(480.0),
                CardWidth::Fixed(480.0),
            ],
            700.0,
        );
        let geometry = workspace.geometry();
        let ids: Vec<_> = workspace.order().collect();
        assert_eq!(geometry.focus_offset(ids[0], 700.0, 0.0), Some(0.0));
        assert_eq!(geometry.focus_offset(ids[1], 700.0, 0.0), Some(260.0));
        assert_eq!(geometry.focus_offset(ids[1], 700.0, 300.0), Some(300.0));
        assert_eq!(geometry.focus_offset(ids[1], 700.0, 700.0), Some(480.0));
        assert_eq!(geometry.focus_offset(ids[2], 700.0, 260.0), Some(740.0));
        assert_eq!(geometry.focus_offset(ids[0], 700.0, 260.0), Some(0.0));
    }

    #[test]
    fn focus_never_rests_on_part_of_a_wide_pane_beside_a_narrow_pair() {
        for widths in [[1.0, 0.5, 0.5], [0.5, 0.5, 1.0]] {
            let mut workspace = workspace_with_widths(&widths.map(CardWidth::Fraction), 850.0);
            let ids: Vec<_> = workspace.order().collect();
            let geometry = workspace.geometry().clone();
            // The pair keeps its widths: neither half fills.
            assert_eq!(
                ids.iter()
                    .map(|id| geometry.card(*id).unwrap().width())
                    .collect::<Vec<_>>(),
                widths.map(|fraction| fraction * 850.0).to_vec(),
                "{widths:?}"
            );
            // Walk focus across the strip and back; wherever it rests, every
            // pane in view is whole.
            let walk = (0..ids.len()).chain((0..ids.len()).rev());
            for index in walk {
                workspace.focus(ids[index]).unwrap();
                workspace.tick(Duration::from_secs(2));
                let offset = workspace.camera().offset();
                let geometry = workspace.geometry();
                for id in &ids {
                    let card = geometry.card(*id).unwrap();
                    let shown = (card.end.min(offset + 850.0) - card.start.max(offset)).max(0.0);
                    assert!(
                        shown <= 0.5 || (shown - card.width()).abs() <= 0.5,
                        "{widths:?}: focusing {index} rests at {offset} with {card:?} cut"
                    );
                }
                let focused = geometry.card(ids[index]).unwrap();
                assert!(focused.start >= offset - 0.5 && focused.end <= offset + 850.5);
            }
        }
    }

    #[test]
    fn a_drag_through_a_tiling_width_leaves_the_camera_where_it_was() {
        // Three 500px panes overflow 800px, so focusing the middle one rests
        // with its neighbour partly shown. Dragging it to 300px would let
        // [500, 300] tile the viewport; mid-drag the camera stays put.
        let mut workspace = workspace_with_widths(&[CardWidth::Fixed(500.0); 3], 800.0);
        let middle = workspace.order().nth(1).unwrap();
        workspace.focus(middle).unwrap();
        workspace.tick(Duration::from_secs(2));
        let before = workspace.camera().target();
        workspace.begin_card_resize(middle);
        workspace
            .set_card_width(middle, CardWidth::Fixed(300.0))
            .unwrap();
        workspace.tick(Duration::from_secs(2));
        let during = workspace.camera().target();
        let card = workspace.geometry().card(middle).unwrap();
        assert!(card.start >= during - 0.5 && card.end <= during + 800.5);
        assert_eq!(
            during,
            workspace
                .geometry()
                .focus_offset(middle, 800.0, before)
                .unwrap()
        );
        let _ = workspace.finish_card_resize(middle);
        workspace.tick(Duration::from_secs(2));
        let rest = workspace.camera().target();
        assert_eq!(
            Some(rest),
            workspace.geometry().rest_offset(middle, 800.0, during)
        );
    }

    /// The strip's work on the UI path at a long session's scale: 60 open
    /// panes of mixed widths in an 850px strip. Each figure is the mean cost
    /// of one call. Run it optimized:
    ///
    /// ```sh
    /// scripts/cargo-gate test --locked --profile local -p cagents-ui \
    ///     --lib -- --ignored --nocapture workspace::tests::strip_workload
    /// ```
    #[test]
    #[ignore = "timing workload; run optimized with --ignored --nocapture"]
    fn strip_workload() {
        use std::time::Instant;
        const PANES: usize = 60;
        const ROUNDS: usize = 50;
        let widths: Vec<_> = (0..PANES)
            .map(|index| CardWidth::Fraction([1.0, 0.5, 0.5, 1.0 / 3.0, 2.0 / 3.0][index % 5]))
            .collect();
        let mut workspace = workspace_with_widths(&widths, 850.0);
        let ids: Vec<_> = workspace.order().collect();
        let mean =
            |start: Instant, calls: usize| start.elapsed().as_secs_f64() * 1e6 / calls as f64;

        let start = Instant::now();
        for _ in 0..ROUNDS {
            for id in &ids {
                workspace.focus(*id).unwrap();
            }
        }
        let focus = mean(start, ROUNDS * PANES);

        let start = Instant::now();
        let mut presets = 0;
        for _ in 0..ROUNDS {
            for id in &ids {
                presets += usize::from(workspace.next_width_preset(*id, 6).is_some());
            }
        }
        let cycle = mean(start, ROUNDS * PANES);
        assert_eq!(presets, ROUNDS * PANES);

        let dragged = ids[PANES / 2];
        workspace.focus(dragged).unwrap();
        workspace.begin_card_resize(dragged);
        let start = Instant::now();
        for step in 0..ROUNDS * 20 {
            let width = 300.0 + (step % 500) as f32;
            workspace
                .set_card_width(dragged, CardWidth::Fixed(width))
                .unwrap();
        }
        let drag = mean(start, ROUNDS * 20);

        let start = Instant::now();
        for step in 0..ROUNDS * 20 {
            workspace.resize_viewport(850.0 + (step % 850) as f32);
        }
        let reflow = mean(start, ROUNDS * 20);

        eprintln!(
            "strip workload, {PANES} panes: focus {focus:.2} us, width preset {cycle:.2} us, \
             drag step {drag:.2} us, viewport reflow {reflow:.2} us"
        );
    }

    /// Full-width cycling sized a pane to the viewport, where rounding left
    /// `end - viewport` an ulp above `start` and `clamp` panicked.
    #[test]
    fn focus_offset_tolerates_a_pane_rounded_to_the_viewport_width() {
        for viewport in [552.6667_f32, 700.0, 1023.3, 1658.0, 1919.7] {
            for fraction in [1.0_f32, 2.0 / 3.0, 0.5, 1.0 / 3.0] {
                let workspace = workspace_with_widths(
                    &[
                        CardWidth::Fraction(fraction),
                        CardWidth::Fraction(fraction),
                        CardWidth::Fraction(fraction),
                    ],
                    viewport,
                );
                let geometry = workspace.geometry();
                for id in workspace.order() {
                    let card = geometry.card(id).unwrap();
                    for current in [0.0, card.start, card.end, f32::NAN, f32::INFINITY] {
                        let offset = geometry.focus_offset(id, viewport, current).unwrap();
                        assert!(
                            (0.0..=geometry.max_offset(viewport)).contains(&offset),
                            "offset {offset} outside the strip at viewport {viewport}"
                        );
                    }
                    assert!(geometry.focus_offset(id, f32::NAN, 0.0).is_some());
                }
            }
        }

        // In f32, this pane is exactly as wide as the viewport, yet
        // `end - viewport` is 100.30005, above `start`.
        let (start, viewport) = (100.3_f32, 1658.7_f32);
        let end = start + viewport;
        assert!(end - start <= viewport && end - viewport > start);
        let id = CardId::new();
        let geometry = StripGeometry {
            cards: vec![CardGeometry {
                id,
                index: 0,
                start,
                end,
            }],
            prefix_ends: vec![end],
            total_width: end + 8.0,
            filled: Vec::new(),
        };
        assert_eq!(geometry.focus_offset(id, viewport, 0.0), Some(start));
    }

    #[test]
    fn the_camera_takes_its_target_once_the_rest_of_the_way_cannot_be_seen() {
        let frame = Duration::from_micros(16_667);
        let mut camera = Camera::new(WorkspaceConfig::default().animation_omega).unwrap();
        camera.animate_to(1_000.0);
        let mut elapsed = Duration::ZERO;
        let mut previous = camera.offset();
        while camera.is_animating() {
            previous = camera.offset();
            camera.step(frame);
            elapsed += frame;
            assert!(elapsed < Duration::from_secs(1), "the camera never settled");
        }
        assert_eq!(camera.offset(), 1_000.0);
        assert_eq!(camera.velocity(), 0.0);
        // The last frame is the one that closes the remaining half pixel, so
        // nothing jumps; and the strip stops rebuilding well before the old
        // quarter-pixel, half-pixel-per-second rule let it (some 460 ms).
        assert!(camera.offset() - previous < 1.0);
        assert!(elapsed < Duration::from_millis(360), "{elapsed:?}");
        assert!(!camera.step(frame));
    }

    #[test]
    fn a_camera_passing_its_target_at_speed_is_not_stopped_on_it() {
        let mut camera = Camera::new(WorkspaceConfig::default().animation_omega).unwrap();
        camera.animate_to(1_000.0);
        camera.step(Duration::from_millis(40));
        let passing = camera.offset();
        assert!(camera.velocity() > SETTLE_SPEED);

        // Retargeted to where it already is, the camera is on its target but
        // still carrying its speed, and has to be let run on and come back.
        camera.animate_to(passing);
        assert!(camera.is_animating());
        camera.step(Duration::from_millis(4));
        assert!(camera.is_animating());
        assert!(camera.offset() > passing);
        for _ in 0..120 {
            camera.step(Duration::from_micros(16_667));
        }
        assert!(!camera.is_animating());
        assert_eq!(camera.offset(), passing);
    }

    #[test]
    fn navigating_past_an_end_of_the_strip_leaves_the_keyboard_where_it_is() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fixed(500.0); 4], 1_000.0);
        let ids = workspace.order().collect::<Vec<_>>();
        for (end, direction) in [
            (ids[0], FocusDirection::Left),
            (ids[3], FocusDirection::Right),
        ] {
            workspace.focus(end).unwrap();
            while workspace.is_animating() {
                workspace.tick(Duration::from_millis(16));
            }
            assert_eq!(workspace.take_widget_focus_request(), Some(end));

            assert_eq!(
                workspace.focus_adjacent(direction).unwrap(),
                ViewportUpdate::unchanged()
            );
            assert_eq!(workspace.focused(), Some(end));
            assert_eq!(workspace.take_widget_focus_request(), None);
            assert!(!workspace.is_animating());
        }

        // A pane the user scrolled away from is still brought back.
        workspace.native_scroll(0.0, 1_000.0);
        workspace.focus_adjacent(FocusDirection::Right).unwrap();
        assert_eq!(workspace.camera().target(), 1_000.0);
        assert_eq!(workspace.take_widget_focus_request(), None);

        // Anywhere else the neighbour takes the keyboard as before.
        workspace.focus_adjacent(FocusDirection::Left).unwrap();
        assert_eq!(workspace.take_widget_focus_request(), Some(ids[2]));
    }

    #[test]
    fn a_far_destination_mounts_and_takes_the_keyboard_before_the_camera_arrives() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fixed(500.0); 12], 1_000.0);
        let ids = workspace.order().collect::<Vec<_>>();
        workspace.take_widget_focus_request();
        let mounted = |workspace: &Workspace| -> Vec<usize> {
            workspace
                .projection(1_000.0)
                .mounted_ids()
                .map(|id| ids.iter().position(|candidate| *candidate == id).unwrap())
                .collect()
        };
        // Two panes fill the viewport and the overscan reaches one more.
        assert_eq!(mounted(&workspace), [0, 1, 2]);

        let update = workspace.focus(ids[9]).unwrap();
        // The camera has not moved, yet the destination is already what the
        // strip mounts, reveals and hands the keyboard to. The panes it will
        // pass on the way are not mounted for it.
        assert_eq!(workspace.camera().offset(), 0.0);
        assert_eq!(workspace.camera().target(), 4_000.0);
        assert_eq!(workspace.take_widget_focus_request(), Some(ids[9]));
        assert_eq!(mounted(&workspace), [0, 1, 2, 8, 9]);
        for index in [0, 1, 8, 9] {
            assert_eq!(
                workspace.visibility(ids[index]),
                Some(VisibilityClass::Visible)
            );
        }
        assert_eq!(
            workspace.visibility(ids[2]),
            Some(VisibilityClass::Overscan)
        );
        assert_eq!(
            update.transitions,
            [8, 9].map(|index| VisibilityTransition {
                id: ids[index],
                from: VisibilityClass::Offscreen,
                to: VisibilityClass::Visible,
            })
        );
        let projection = workspace.projection(1_000.0);
        assert!(projection.mounted_are_disjoint());
        assert_eq!(
            projection
                .mounted
                .iter()
                .map(|card| card.visibility)
                .collect::<Vec<_>>(),
            [
                VisibilityClass::Visible,
                VisibilityClass::Visible,
                VisibilityClass::Overscan,
                VisibilityClass::Visible,
                VisibilityClass::Visible,
            ]
        );

        // Arriving changes nothing about the destination: it never leaves the
        // mounted set or drops out of the visible class on the way.
        while workspace.is_animating() {
            let update = workspace.tick(Duration::from_millis(16));
            assert!(
                update
                    .transitions
                    .iter()
                    .all(|transition| ![ids[8], ids[9]].contains(&transition.id))
            );
            assert!(workspace.projection(1_000.0).mounted_are_disjoint());
        }
        assert_eq!(mounted(&workspace), [7, 8, 9, 10]);
    }

    #[test]
    fn a_destination_is_released_when_navigation_retargets_or_the_user_scrolls_away() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fixed(500.0); 12], 1_000.0);
        let ids = workspace.order().collect::<Vec<_>>();
        workspace.focus(ids[9]).unwrap();
        assert_eq!(workspace.visibility(ids[9]), Some(VisibilityClass::Visible));

        // Held navigation moves the destination on; the one it skipped holds
        // nothing.
        let update = workspace.focus(ids[5]).unwrap();
        assert_eq!(
            workspace.visibility(ids[9]),
            Some(VisibilityClass::Offscreen)
        );
        assert_eq!(workspace.visibility(ids[5]), Some(VisibilityClass::Visible));
        assert!(update.transitions.contains(&VisibilityTransition {
            id: ids[9],
            from: VisibilityClass::Visible,
            to: VisibilityClass::Offscreen,
        }));
        assert_eq!(workspace.take_widget_focus_request(), Some(ids[5]));

        // A scroll of the user's own cancels the journey, and with it the
        // claim of a destination the camera will no longer reach.
        workspace.tick(Duration::from_millis(16));
        let update = workspace.native_scroll(40.0, 1_000.0);
        assert!(!workspace.is_animating());
        assert_eq!(
            workspace.visibility(ids[5]),
            Some(VisibilityClass::Offscreen)
        );
        assert!(update.transitions.contains(&VisibilityTransition {
            id: ids[5],
            from: VisibilityClass::Visible,
            to: VisibilityClass::Offscreen,
        }));
        assert_eq!(
            workspace
                .projection(1_000.0)
                .mounted_ids()
                .collect::<Vec<_>>(),
            ids[..3]
        );
    }

    #[test]
    fn a_destination_is_not_mounted_before_the_viewport_is_measured() {
        let mut workspace = Workspace::default();
        for index in 0..12 {
            workspace
                .add_card(card(CardWidth::Fixed(500.0)), index, index == 0)
                .unwrap();
        }
        let ids = workspace.order().collect::<Vec<_>>();
        workspace.focus(ids[9]).unwrap();
        // Nothing is on screen in a viewport with no width, so the keyboard
        // waits for the measurement rather than going to an unmounted pane.
        assert_eq!(
            workspace.visibility(ids[9]),
            Some(VisibilityClass::Offscreen)
        );
        assert_eq!(workspace.take_widget_focus_request(), None);
        workspace.resize_viewport(1_000.0);
        assert_eq!(workspace.take_widget_focus_request(), Some(ids[9]));
    }

    #[test]
    fn hover_activation_preserves_the_camera_and_does_not_repeat_widget_focus() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fraction(0.5); 3], 1_000.0);
        let ids = workspace.order().collect::<Vec<_>>();
        workspace.native_scroll(125.0, 1_000.0);
        workspace.take_widget_focus_request();
        let camera = workspace.camera();
        workspace.focus_without_scrolling(ids[1]).unwrap();
        assert_eq!(workspace.camera(), camera);
        assert_eq!(workspace.focused(), Some(ids[1]));
        assert_eq!(workspace.take_widget_focus_request(), Some(ids[1]));
        workspace.focus_without_scrolling(ids[1]).unwrap();
        assert_eq!(workspace.take_widget_focus_request(), None);
        workspace.focus(ids[2]).unwrap();
        let moving = workspace.camera();
        workspace.focus_without_scrolling(ids[0]).unwrap();
        assert_eq!(workspace.camera(), moving);
    }

    #[test]
    fn cycled_fractional_columns_use_the_actual_viewport_and_fill_it_when_unreadable() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fraction(0.61)], 320.0);
        let id = workspace.focused().unwrap();
        workspace
            .add_card(card(CardWidth::Fraction(1.0)), 1, false)
            .unwrap();
        for viewport in [320.0, 800.0, 3_840.0] {
            workspace.resize_viewport(viewport);
            workspace
                .set_card_width(id, CardWidth::Fraction(0.61))
                .unwrap();
            for fraction in [2.0 / 3.0, 1.0, 1.0 / 3.0, 0.5, 2.0 / 3.0] {
                let next = workspace.card(id).unwrap().width.next_preset(&BASE_PRESETS);
                workspace.set_card_width(id, next).unwrap();
                // Beside the full-width pane the strip overflows, so a preset
                // too narrow to read fills it rather than resting half shown.
                let expected = if viewport * fraction < READABLE_PANE_WIDTH.min(viewport) {
                    viewport
                } else {
                    viewport * fraction
                };
                assert!((workspace.geometry().card(id).unwrap().width() - expected).abs() < 0.001);
                assert_eq!(workspace.focused(), Some(id));
            }
        }
    }

    #[test]
    fn a_narrow_strip_pages_whole_panes_instead_of_resting_on_half_of_one() {
        // A 1500px window with the sidebar and the inspector docked leaves an
        // 850px strip. A chat kept at half width and a pane opened at full
        // width used to rest as 425px of chat beside the first 425px of an
        // 850px pane, its text and switches cut off at the strip's edge.
        let mut workspace =
            workspace_with_widths(&[CardWidth::Fraction(0.5), CardWidth::Fraction(1.0)], 850.0);
        let [chat, settings] = [workspace.cards()[0].id, workspace.cards()[1].id];
        for focused in [chat, settings, chat] {
            workspace.focus(focused).unwrap();
            workspace.tick(Duration::from_secs(2));
            let offset = workspace.camera().offset();
            for card in workspace.geometry().cards() {
                let shown = (card.end.min(offset + 850.0) - card.start.max(offset)).max(0.0);
                assert!(
                    shown == 0.0 || (shown - card.width()).abs() < 0.5,
                    "{:?} rests {shown}px of {}px on screen",
                    card.id,
                    card.width()
                );
            }
            assert_eq!(workspace.geometry().card(focused).unwrap().width(), 850.0);
        }
        // Wide enough for both, each returns to its own width.
        workspace.resize_viewport(1_700.0);
        assert_eq!(workspace.geometry().card(chat).unwrap().width(), 850.0);
        assert_eq!(workspace.cards()[0].width, CardWidth::Fraction(0.5));
    }

    #[test]
    fn narrow_panes_that_pair_up_keep_their_widths_when_the_strip_overflows() {
        // Three half-width terminals in an 850px strip page two at a time;
        // none of them is cut by the viewport the way a pane beside a
        // full-width one was.
        let workspace = workspace_with_widths(&[CardWidth::Fraction(0.5); 3], 850.0);
        for card in workspace.geometry().cards() {
            assert_eq!(card.width(), 425.0);
        }
        // Four 0.3 panes in a 1000px strip, likewise.
        let workspace = workspace_with_widths(&[CardWidth::Fraction(0.3); 4], 1_000.0);
        for card in workspace.geometry().cards() {
            assert_eq!(card.width(), 300.0);
        }
        // A narrow pane between two full-width ones pairs with neither.
        let workspace = workspace_with_widths(
            &[
                CardWidth::Fraction(1.0),
                CardWidth::Fraction(0.5),
                CardWidth::Fraction(1.0),
            ],
            850.0,
        );
        assert_eq!(workspace.geometry().card_at(1).unwrap().width(), 850.0);
    }

    #[test]
    fn a_resize_keeps_each_neighbour_filled_or_not_until_it_ends() {
        // A chat at 0.35 beside a 0.6 pane fits a 1200px strip. Dragging the
        // pane wider overflows it, which would have made the chat jump to the
        // full strip under the pointer.
        let mut workspace = workspace_with_widths(
            &[CardWidth::Fraction(0.35), CardWidth::Fraction(0.6)],
            1_200.0,
        );
        let [chat, pane] = [workspace.cards()[0].id, workspace.cards()[1].id];
        let before = workspace.geometry().card(chat).unwrap().width();
        workspace.begin_card_resize(pane);
        workspace
            .set_card_width(pane, CardWidth::Fixed(900.0))
            .unwrap();
        // It returns to its own width as the strip stops expanding, but not
        // to the full strip.
        assert!(before > 420.0);
        assert_eq!(workspace.geometry().card(chat).unwrap().width(), 420.0);
        assert_eq!(workspace.geometry().card(pane).unwrap().width(), 900.0);
        // Released, the strip decides again: the chat cannot share the strip
        // with a 900px pane, so it fills it.
        workspace.finish_card_resize(pane);
        assert_eq!(workspace.geometry().card(chat).unwrap().width(), 1_200.0);
    }

    fn settled(workspace: &mut Workspace) {
        for _ in 0..600 {
            if !workspace.is_animating() {
                return;
            }
            workspace.tick(Duration::from_millis(16));
        }
        panic!("the strip never settled");
    }

    /// `count` half-width panes in a strip `viewport` wide, settled.
    fn strip_to_fit(count: usize, viewport: f32) -> Workspace {
        let mut workspace = workspace_with_widths(&vec![CardWidth::Fraction(0.5); count], viewport);
        settled(&mut workspace);
        workspace
    }

    fn fitted(workspace: &mut Workspace) -> Vec<CardId> {
        workspace.fit_panes(6).expect("panes to fit");
        settled(workspace);
        let offset = workspace.camera().offset();
        let end = offset + workspace.viewport_width();
        workspace
            .geometry()
            .cards()
            .iter()
            .filter(|card| card.end > card.start)
            .filter(|card| {
                card.start >= offset - WIDTH_TOLERANCE && card.end <= end + WIDTH_TOLERANCE
            })
            .map(|card| card.id)
            .collect()
    }

    #[test]
    fn fitting_puts_as_many_panes_side_by_side_as_the_minimum_allows() {
        // 1920 / 480 fits four whole panes; the other two follow at the
        // same width.
        let mut workspace = strip_to_fit(6, 1_920.0);
        let ids = workspace.order().collect::<Vec<_>>();
        assert_eq!(fitted(&mut workspace), ids[..4]);
        for card in workspace.cards() {
            assert_eq!(card.width, CardWidth::Fraction(0.25));
        }
        for card in workspace.geometry().cards() {
            assert!((card.width() - 480.0).abs() < 0.01, "{card:?}");
        }
        assert!(workspace.geometry().max_offset(1_920.0) > 900.0);

        // Fewer panes than fit share the whole viewport.
        let mut few = strip_to_fit(3, 1_920.0);
        let ids = few.order().collect::<Vec<_>>();
        assert_eq!(fitted(&mut few), ids);
        assert_eq!(few.fitted_width(6), Some(CardWidth::Fraction(1.0 / 3.0)));
        assert_eq!(few.geometry().max_offset(1_920.0), 0.0);
    }

    #[test]
    fn fitting_puts_no_more_side_by_side_than_the_person_allows() {
        // 3840 px fits eight readable panes; the person's limit decides.
        for (most, fitting) in [(8, 8), (6, 6), (4, 4), (2, 2)] {
            let mut workspace = strip_to_fit(8, 3_840.0);
            workspace.fit_panes(most).unwrap();
            settled(&mut workspace);
            let fraction = 1.0 / fitting as f32;
            for card in workspace.cards() {
                assert_eq!(card.width, CardWidth::Fraction(fraction), "{most}");
            }
        }
        // Where fewer are readable than the limit, readability wins.
        let narrow = strip_to_fit(8, 1_920.0);
        assert_eq!(narrow.fitted_width(8), Some(CardWidth::Fraction(0.25)));
    }

    #[test]
    fn fitting_keeps_the_focused_pane_in_view() {
        // Focused first: the strip starts at the beginning.
        let mut workspace = strip_to_fit(6, 1_920.0);
        let ids = workspace.order().collect::<Vec<_>>();
        workspace.focus(ids[1]).unwrap();
        settled(&mut workspace);
        assert_eq!(fitted(&mut workspace), ids[..4], "the leftmost pane stays");

        // Focused past the window: it moves just far enough to show it at
        // the window's right edge.
        workspace.focus_without_scrolling(ids[5]).unwrap();
        assert_eq!(fitted(&mut workspace), ids[2..6]);

        // Focused before the leftmost pane: it becomes the leftmost.
        workspace.focus_without_scrolling(ids[0]).unwrap();
        assert_eq!(fitted(&mut workspace), ids[..4]);

        // The last pane focused in a strip scrolled to its end.
        let mut workspace = strip_to_fit(6, 1_920.0);
        workspace.focus(ids_of(&workspace)[5]).unwrap();
        settled(&mut workspace);
        let ids = ids_of(&workspace);
        assert_eq!(fitted(&mut workspace), ids[2..6]);
        assert_eq!(workspace.focused(), Some(ids[5]));
    }

    fn ids_of(workspace: &Workspace) -> Vec<CardId> {
        workspace.order().collect()
    }

    #[test]
    fn fitting_leaves_hidden_panes_alone() {
        let mut workspace = strip_to_fit(5, 1_920.0);
        let ids = ids_of(&workspace);
        workspace.hide_card(ids[2]).unwrap();
        settled(&mut workspace);
        let shown = [ids[0], ids[1], ids[3], ids[4]];
        assert_eq!(fitted(&mut workspace), shown);
        assert_eq!(
            workspace.card(ids[2]).unwrap().width,
            CardWidth::Fraction(0.5)
        );
        for id in shown {
            assert_eq!(workspace.card(id).unwrap().width, CardWidth::Fraction(0.25));
        }
    }

    #[test]
    fn fitting_keeps_the_widths_it_is_told_to() {
        let mut workspace = strip_to_fit(4, 1_920.0);
        let ids = ids_of(&workspace);
        workspace
            .set_card_width(ids[1], CardWidth::Fraction(0.4))
            .unwrap();
        settled(&mut workspace);
        workspace.fit_panes_keeping(6, |id| id == ids[1]).unwrap();
        assert_eq!(
            workspace.card(ids[1]).unwrap().width,
            CardWidth::Fraction(0.4)
        );
        let fitted = workspace.fitted_width(6).unwrap();
        for id in [ids[0], ids[2], ids[3]] {
            assert_eq!(workspace.card(id).unwrap().width, fitted);
        }
    }

    #[test]
    fn fitting_a_lone_pane_or_a_narrow_viewport_shows_one_pane_whole() {
        let mut lone = strip_to_fit(1, 1_920.0);
        assert_eq!(fitted(&mut lone).len(), 1);
        assert_eq!(lone.cards()[0].width, CardWidth::Fraction(1.0));

        let mut narrow = strip_to_fit(3, 300.0);
        let ids = ids_of(&narrow);
        assert_eq!(fitted(&mut narrow), ids[..1]);
        assert_eq!(narrow.fitted_width(6), Some(CardWidth::Fraction(1.0)));

        // Exactly two minimums wide fits two, despite rounding.
        let mut exact = strip_to_fit(3, 960.0);
        assert_eq!(exact.fitted_width(6), Some(CardWidth::Fraction(0.5)));
        assert_eq!(fitted(&mut exact).len(), 2);

        assert_eq!(Workspace::default().fit_panes(6), None);
        let mut unmeasured = workspace_with_widths(&[CardWidth::Fraction(0.5)], 0.0);
        assert_eq!(unmeasured.fit_panes(6), None);
    }

    #[test]
    fn fitting_a_fitted_strip_changes_nothing() {
        let mut workspace = strip_to_fit(6, 1_920.0);
        fitted(&mut workspace);
        let revision = workspace.geometry_revision();
        let update = workspace.fit_panes(6).unwrap();
        assert_eq!(update, ViewportUpdate::unchanged());
        assert_eq!(workspace.geometry_revision(), revision);
        assert!(!workspace.is_animating());
    }

    #[test]
    fn fitting_animates_every_pane_in_one_transition() {
        let mut workspace = strip_to_fit(6, 1_920.0);
        workspace.fit_panes(6).unwrap();
        assert!(workspace.is_animating());
        let first = workspace.presentation_geometry().cards()[0].width();
        assert!(
            first > 570.0 + 1.0,
            "the transition starts from the old widths"
        );
        settled(&mut workspace);
        assert_eq!(workspace.presentation_geometry(), workspace.geometry());
    }

    #[test]
    fn fitting_counts_gaps_and_padding() {
        let config = WorkspaceConfig {
            leading_padding: 12.0,
            trailing_padding: 18.0,
            gap: 6.0,
            ..WorkspaceConfig::default()
        };
        let mut workspace = Workspace::new(config).unwrap();
        // Three minimums and two gaps fit in 1482 of the 1512 inside.
        workspace.resize_viewport(1_512.0 + 30.0);
        for index in 0..5 {
            workspace
                .add_card(card(CardWidth::Fraction(0.5)), index, index == 0)
                .unwrap();
        }
        settled(&mut workspace);
        assert_eq!(fitted(&mut workspace).len(), 3);
        let cards = workspace.geometry().cards();
        assert!((cards[2].end + 18.0 - 1_542.0).abs() < 0.01, "{cards:?}");
        assert!(cards[0].width() >= 480.0);
        // The strip's start shows its leading padding. Its trailing padding
        // is wider than a gap, so the next pane's edge shows in it: only
        // padding no wider than the gap tiles every window exactly; see
        // `fitted_panes_fill_the_view_whole_with_padding_and_gaps`.
        assert_eq!(workspace.camera().offset(), 0.0);
    }

    /// A window of fitted panes, wherever it lies in the strip, shows them
    /// whole and nothing of their neighbours, when padding matches the gap.
    #[test]
    fn fitted_panes_fill_the_view_whole_with_padding_and_gaps() {
        let config = WorkspaceConfig {
            leading_padding: 6.0,
            trailing_padding: 6.0,
            gap: 6.0,
            ..WorkspaceConfig::default()
        };
        let mut workspace = Workspace::new(config).unwrap();
        // 1500 inside the padding: three 496 px panes and two gaps.
        workspace.resize_viewport(1_512.0);
        for index in 0..7 {
            workspace
                .add_card(card(CardWidth::Fraction(0.5)), index, index == 0)
                .unwrap();
        }
        settled(&mut workspace);
        let ids = ids_of(&workspace);
        for (focus, window) in [(0, 0..3), (4, 2..5), (6, 4..7), (3, 3..6)] {
            workspace.focus_without_scrolling(ids[focus]).unwrap();
            assert_eq!(fitted(&mut workspace), ids[window.clone()], "focus {focus}");
            let offset = workspace.camera().offset();
            assert!(
                !workspace.geometry().cuts_a_pane(offset, 1_512.0),
                "focus {focus} at {offset}"
            );
            let first = workspace.geometry().card(ids[window.start]).unwrap();
            assert!((first.width() - 496.0).abs() < 0.01, "{first:?}");
        }
    }

    #[test]
    fn cycling_judges_presets_by_the_width_they_draw() {
        // The chat is stored at half width but filled beside a full-width
        // pane. Its next drawn change is 2/3; when nothing would change what
        // is drawn, as for a lone pane, the stored preference still cycles.
        let workspace =
            workspace_with_widths(&[CardWidth::Fraction(0.5), CardWidth::Fraction(1.0)], 850.0);
        let chat = workspace.cards()[0].id;
        assert_eq!(
            workspace.next_width_preset(chat, 6),
            Some(CardWidth::Fraction(2.0 / 3.0))
        );
        let lone = workspace_with_widths(&[CardWidth::Fraction(0.5)], 850.0);
        let id = lone.cards()[0].id;
        assert_eq!(
            lone.next_width_preset(id, 6),
            Some(CardWidth::Fraction(0.5).next_preset(&lone.width_presets(6)))
        );
    }

    #[test]
    fn panes_side_by_side_stay_readable_and_within_the_persons_limit() {
        let config = WorkspaceConfig::default();
        // A 2560 px window less the default sidebar, and wider ones.
        assert_eq!(panes_side_by_side(2_300.0, config, 6), 4);
        assert_eq!(panes_side_by_side(2_300.0, config, 3), 3);
        assert_eq!(panes_side_by_side(2_640.0, config, 6), 5);
        assert_eq!(panes_side_by_side(2_880.0, config, 6), 6);
        assert_eq!(panes_side_by_side(3_840.0, config, 6), 6);
        assert_eq!(panes_side_by_side(3_840.0, config, 8), 8);
        // Exactly the minimum each, and a hair under it.
        assert_eq!(panes_side_by_side(4.0 * READABLE_PANE_WIDTH, config, 6), 4);
        assert_eq!(
            panes_side_by_side(4.0 * READABLE_PANE_WIDTH - 1.0, config, 6),
            3
        );
        // Narrower than one readable pane, or unmeasured, still holds one.
        assert_eq!(panes_side_by_side(300.0, config, 6), 1);
        assert_eq!(panes_side_by_side(0.0, config, 6), 1);
        assert_eq!(panes_side_by_side(f32::NAN, config, 6), 1);
        // Gaps and padding take their room first.
        let spaced = WorkspaceConfig {
            gap: 24.0,
            leading_padding: 12.0,
            trailing_padding: 12.0,
            ..config
        };
        assert_eq!(panes_side_by_side(4.0 * READABLE_PANE_WIDTH, spaced, 6), 3);
        assert_eq!(
            panes_side_by_side(4.0 * READABLE_PANE_WIDTH + 3.0 * 24.0 + 24.0, spaced, 6),
            4
        );
    }

    #[test]
    fn width_presets_reach_down_to_as_many_panes_as_fit() {
        let presets = |viewport: f32, most: usize| {
            let workspace = workspace_with_widths(&[CardWidth::Fraction(0.5); 2], viewport);
            workspace.width_presets(most)
        };
        let base = BASE_PRESETS.to_vec();
        let with = |counts: &[usize]| {
            counts
                .iter()
                .map(|count| 1.0 / *count as f32)
                .chain(BASE_PRESETS)
                .collect::<Vec<_>>()
        };
        assert_eq!(presets(1_760.0, 6), base, "too narrow for a quarter");
        assert_eq!(presets(1_920.0, 6), with(&[4]));
        assert_eq!(presets(2_400.0, 6), with(&[5, 4]));
        assert_eq!(presets(3_840.0, 6), with(&[6, 5, 4]));
        assert_eq!(presets(3_840.0, 8), with(&[8, 7, 6, 5, 4]));
        assert_eq!(presets(3_840.0, 4), with(&[4]));
        assert_eq!(presets(3_840.0, 3), base);
        assert_eq!(presets(3_840.0, 2), [0.5, 2.0 / 3.0, 1.0]);
    }

    #[test]
    fn cycling_steps_through_the_narrow_presets_that_fit() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fraction(1.0); 6], 2_400.0);
        let id = workspace.cards()[0].id;
        let mut seen = Vec::new();
        for _ in 0..7 {
            let next = workspace.next_width_preset(id, 6).unwrap();
            workspace.animate_card_width(id, next).unwrap();
            seen.push(workspace.card(id).unwrap().width);
        }
        assert_eq!(
            seen,
            [0.2, 0.25, 1.0 / 3.0, 0.5, 2.0 / 3.0, 1.0, 0.2].map(CardWidth::Fraction)
        );
    }

    #[test]
    fn cycling_skips_presets_too_narrow_to_read() {
        let mut workspace =
            workspace_with_widths(&[CardWidth::Fraction(1.0), CardWidth::Fraction(1.0)], 850.0);
        let id = workspace.cards()[0].id;
        let mut seen = Vec::new();
        for _ in 0..3 {
            let next = workspace.next_width_preset(id, 6).unwrap();
            workspace.set_card_width(id, next).unwrap();
            seen.push(workspace.card(id).unwrap().width);
        }
        assert_eq!(
            seen,
            [
                CardWidth::Fraction(2.0 / 3.0),
                CardWidth::Fraction(1.0),
                CardWidth::Fraction(2.0 / 3.0),
            ]
        );
    }

    #[test]
    fn multiple_panes_fill_available_width_in_proportion_without_changing_preferences() {
        let config = WorkspaceConfig {
            leading_padding: 12.0,
            trailing_padding: 18.0,
            gap: 6.0,
            ..WorkspaceConfig::default()
        };
        let mut workspace = Workspace::new(config).unwrap();
        workspace.resize_viewport(1_200.0);
        for (index, fraction) in [0.2, 0.1, 0.1].into_iter().enumerate() {
            workspace
                .add_card(card(CardWidth::Fraction(fraction)), index, false)
                .unwrap();
        }
        let widths = workspace
            .geometry()
            .cards()
            .iter()
            .map(|card| card.width())
            .collect::<Vec<_>>();
        assert_eq!(widths, vec![579.0, 289.5, 289.5]);
        assert_eq!(workspace.geometry().cards()[0].start, 12.0);
        assert_eq!(workspace.geometry().cards()[2].end, 1_182.0);
        assert_eq!(workspace.geometry().max_offset(1_200.0), 0.0);
        assert_eq!(workspace.cards()[0].width, CardWidth::Fraction(0.2));
        workspace
            .add_card(card(CardWidth::Fraction(1.0)), 3, false)
            .unwrap();
        // Beside a full-width pane the strip overflows. The 240px pane can
        // still share the viewport whole with its 120px neighbour, so it
        // keeps its own width rather than filling the strip.
        assert_eq!(workspace.geometry().cards()[0].width(), 240.0);
        assert_eq!(workspace.cards()[0].width, CardWidth::Fraction(0.2));
        assert!(workspace.geometry().max_offset(1_200.0) > 0.0);
        workspace.resize_viewport(0.0);
        assert!(
            workspace
                .geometry()
                .cards()
                .iter()
                .all(|card| card.width().is_finite() && card.width() > 0.0)
        );
    }

    #[test]
    fn dragging_expanded_panes_tracks_the_rendered_width_through_overflow() {
        let mut workspace = workspace_with_widths(
            &[CardWidth::Fraction(0.35), CardWidth::Fraction(0.35)],
            1_440.0,
        );
        let id = workspace.cards()[0].id;
        for visible in [720.0, 800.0, 900.0, 936.0, 1_000.0, 700.0] {
            let preferred = workspace.preferred_width_for_resize(id, visible);
            workspace
                .set_card_width(id, CardWidth::Fraction(preferred / 1_440.0))
                .unwrap();
            assert!((workspace.geometry().card(id).unwrap().width() - visible).abs() < 0.001);
            assert_eq!(workspace.cards()[1].width, CardWidth::Fraction(0.35));
        }
        workspace.resize_viewport(7_680.0);
        let rendered = workspace.geometry().card(id).unwrap().width();
        let limits = workspace.fractional_width_limits();
        assert!(rendered <= limits.maximum);
        let preferred = workspace.preferred_width_for_resize(id, rendered + 16.0);
        workspace
            .set_card_width(id, CardWidth::Fraction(preferred / 7_680.0))
            .unwrap();
        assert!((workspace.geometry().card(id).unwrap().width() - rendered - 16.0).abs() < 0.001);
    }

    #[test]
    fn dragging_beside_a_hidden_pane_tracks_the_rendered_width() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fraction(0.25); 3], 1_440.0);
        let ids = workspace.order().collect::<Vec<_>>();
        workspace.hide_card(ids[2]).unwrap();
        for id in [ids[0], ids[1]] {
            for visible in [600.0, 700.0, 500.0] {
                let preferred = workspace.preferred_width_for_resize(id, visible);
                workspace
                    .set_card_width(id, CardWidth::Fraction(preferred / 1_440.0))
                    .unwrap();
                assert!(
                    (workspace.geometry().card(id).unwrap().width() - visible).abs() < 0.001,
                    "the divider stays under the pointer"
                );
            }
        }
    }

    #[test]
    fn resize_bounds_preserve_compact_and_full_width_gesture_origins() {
        for (fractions, viewport) in [([0.1, 0.2], 800.0), ([1.0, 0.5], 1_440.0)] {
            let mut workspace =
                workspace_with_widths(&fractions.map(CardWidth::Fraction), viewport);
            let id = workspace.cards()[0].id;
            let width = workspace.geometry().card(id).unwrap().width();
            let bounds = workspace.card_resize_limits(id);
            assert_eq!(width.clamp(bounds.minimum, bounds.maximum), width);
            let target = if width < READABLE_PANE_WIDTH {
                width + 1.0
            } else {
                width - 1.0
            };
            let preferred = workspace
                .preferred_width_for_resize(id, target.clamp(bounds.minimum, bounds.maximum));
            workspace
                .set_card_width(id, CardWidth::Fraction(preferred / viewport))
                .unwrap();
            assert!((workspace.geometry().card(id).unwrap().width() - target).abs() < 0.001);
        }
    }

    #[test]
    fn compact_resize_can_backtrack_within_the_same_gesture() {
        let mut workspace =
            workspace_with_widths(&[CardWidth::Fraction(0.1), CardWidth::Fraction(0.2)], 800.0);
        let id = workspace.cards()[0].id;
        let origin = workspace.geometry().card(id).unwrap().width();
        for target in [300.0, 280.0, 500.0, 290.0, origin] {
            let bounds = workspace.begin_card_resize(id);
            assert_eq!(bounds.minimum, origin);
            let preferred = workspace
                .preferred_width_for_resize(id, target.clamp(bounds.minimum, bounds.maximum));
            workspace
                .set_card_width(id, CardWidth::Fraction(preferred / 800.0))
                .unwrap();
            assert!((workspace.geometry().card(id).unwrap().width() - target).abs() < 0.001);
        }
        workspace.finish_card_resize(id);
        assert!(workspace.resize_limits.is_none());
    }

    #[test]
    fn lone_pane_fills_every_viewport_without_losing_its_saved_width() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fraction(0.35)], 1_000.0);
        let first = workspace.focused().unwrap();
        for (width, expected) in [(960.0, 960.0), (1_440.0, 1_440.0), (800.0, 800.0)] {
            workspace.resize_viewport(width);
            let geometry = workspace.geometry();
            let card = geometry.card(first).unwrap();
            assert_eq!(card.start, workspace.config.leading_padding);
            assert!((card.width() - expected).abs() < 0.001);
            assert_eq!(geometry.max_offset(width), 0.0);
            assert_eq!(workspace.projection(width).mounted[0].start, card.start);
        }

        workspace.resize_viewport(1_440.0);
        workspace
            .add_card(card(CardWidth::Fraction(0.35)), 1, false)
            .unwrap();
        let geometry = workspace.geometry();
        assert_eq!(
            geometry.card(first).unwrap().start,
            workspace.config.leading_padding
        );
        assert!((geometry.card(first).unwrap().width() - 720.0).abs() < 0.001);
        assert_eq!(
            workspace.card(first).unwrap().width,
            CardWidth::Fraction(0.35)
        );
        assert_eq!(geometry.max_offset(workspace.viewport_width()), 0.0);
        assert_eq!(
            geometry.card_at(1).unwrap().start,
            geometry.card(first).unwrap().end + workspace.config.gap,
        );

        let second = geometry.card_at(1).unwrap().id;
        workspace.request_close(second).unwrap();
        workspace.commit_close(second).unwrap();
        assert!((workspace.geometry().card(first).unwrap().width() - 1_440.0).abs() < 0.001);

        workspace
            .set_card_width(first, CardWidth::Fraction(0.5))
            .unwrap();
        assert_eq!(workspace.geometry().card(first).unwrap().width(), 1_440.0);
        workspace.resize_viewport(800.0);
        assert_eq!(workspace.geometry().card(first).unwrap().width(), 800.0);
        workspace.resize_viewport(1_440.0);
        assert_eq!(workspace.geometry().card(first).unwrap().width(), 1_440.0);

        workspace.resize_viewport(959.0);
        let before = workspace.geometry().card(first).unwrap().width();
        workspace.resize_viewport(961.0);
        let after = workspace.geometry().card(first).unwrap().width();
        assert!((after - before).abs() < 3.0);

        let fixed = workspace_with_widths(&[CardWidth::Fixed(2_000.0)], 320.0);
        assert_eq!(fixed.geometry().card_at(0).unwrap().width(), 320.0);
        assert_eq!(fixed.geometry().max_offset(320.0), 0.0);

        let narrow = workspace_with_widths(&[CardWidth::Fraction(0.125)], 1_440.0);
        assert_eq!(narrow.geometry().card_at(0).unwrap().width(), 1_440.0);
    }

    #[test]
    fn overflowing_strip_preserves_leading_gutter_and_neighbor_peek() {
        let workspace = workspace_with_widths(
            &[CardWidth::Fraction(0.7), CardWidth::Fraction(0.7)],
            1_000.0,
        );
        let geometry = workspace.geometry();
        let first = geometry.card_at(0).unwrap();
        let second = geometry.card_at(1).unwrap();

        assert_eq!(first.start, workspace.config.leading_padding);
        assert_eq!(second.start, first.end + workspace.config.gap);
        assert!(geometry.total_width() > 1_000.0);
        assert!(geometry.max_offset(1_000.0) > 0.0);
    }

    #[test]
    fn every_projection_has_ordered_disjoint_mounted_columns() {
        let mut workspace = workspace_with_widths(
            &[
                CardWidth::Fraction(1.0),
                CardWidth::Fixed(900.0),
                CardWidth::Fraction(0.45),
                CardWidth::Fixed(480.0),
            ],
            700.0,
        );
        for width in [320.0, 700.0, 1_440.0] {
            workspace.resize_viewport(width);
            let maximum = workspace.geometry().max_offset(width);
            for offset in [0.0, maximum / 2.0, maximum] {
                workspace.native_scroll(offset, width);
                assert!(workspace.projection(width).mounted_are_disjoint());
            }
        }
    }

    #[test]
    fn focus_offset_leading_aligns_an_oversized_column() {
        let workspace =
            workspace_with_widths(&[CardWidth::Fixed(900.0), CardWidth::Fixed(900.0)], 700.0);
        let geometry = workspace.geometry();
        let target = geometry.card_at(1).unwrap();
        assert_eq!(
            geometry.focus_offset(target.id, 700.0, 0.0),
            Some(target.start)
        );
    }

    #[test]
    fn reorder_preserves_ids_focus_and_every_permutation() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fixed(280.0); 5], 640.0);
        let original: Vec<_> = workspace.order().collect();
        workspace.focus(original[2]).unwrap();
        for destination in 0..original.len() {
            workspace.reorder(original[2], destination).unwrap();
            assert_eq!(workspace.focused(), Some(original[2]));
            let mut after: Vec<_> = workspace.order().collect();
            after.sort_by_key(|id| format!("{id:?}"));
            let mut expected = original.clone();
            expected.sort_by_key(|id| format!("{id:?}"));
            assert_eq!(after, expected);
            workspace.check_invariants().unwrap();
        }
    }

    #[test]
    fn focus_navigation_stops_at_edges_and_close_keeps_focus_valid() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fraction(0.6); 3], 900.0);
        let ids: Vec<_> = workspace.order().collect();
        workspace.focus_adjacent(FocusDirection::Left).unwrap();
        assert_eq!(workspace.focused(), Some(ids[0]));
        workspace.focus_adjacent(FocusDirection::Right).unwrap();
        assert_eq!(workspace.focused(), Some(ids[1]));
        let handoff = workspace.request_close(ids[1]).unwrap();
        assert_eq!(handoff.target, FocusTarget::Card(ids[2]));
        assert!(workspace.card(ids[1]).is_some());
        workspace.commit_close(ids[1]).unwrap();
        assert_eq!(workspace.focused(), Some(ids[2]));
        workspace.check_invariants().unwrap();
    }

    /// A pane closed with somewhere to go back to hands the keyboard there,
    /// and to its neighbour as usual once that pane is hidden or gone.
    #[test]
    fn a_close_returns_to_the_pane_it_came_from_while_that_pane_is_shown() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fixed(300.0); 4], 1300.0);
        let ids: Vec<_> = workspace.order().collect();
        workspace.focus(ids[1]).unwrap();
        let handoff = workspace
            .request_close_returning_to(ids[1], Some(ids[3]))
            .unwrap();
        assert_eq!(handoff.target, FocusTarget::Card(ids[3]));
        workspace.commit_close(ids[1]).unwrap();
        assert_eq!(workspace.focused(), Some(ids[3]));
        workspace.check_invariants().unwrap();

        workspace.focus(ids[2]).unwrap();
        workspace.hide_card(ids[0]).unwrap();
        let handoff = workspace
            .request_close_returning_to(ids[2], Some(ids[0]))
            .unwrap();
        assert_eq!(handoff.target, FocusTarget::Card(ids[3]));
        workspace.commit_close(ids[2]).unwrap();
        let handoff = workspace
            .request_close_returning_to(ids[3], Some(ids[2]))
            .unwrap();
        assert_eq!(handoff.target, FocusTarget::WorkspaceToolbar);
        workspace.check_invariants().unwrap();
    }

    /// The pane to go back to may be out of view, too far along the strip
    /// to take the keyboard as the close begins. The toolbar holds it until
    /// the close lands, then the strip brings that pane into view and hands
    /// it the keyboard, rather than to the closing pane's neighbour.
    #[test]
    fn a_close_returns_to_a_pane_out_of_view_once_it_lands() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fixed(600.0); 6], 700.0);
        let ids: Vec<_> = workspace.order().collect();
        workspace.focus(ids[5]).unwrap();
        workspace.focus(ids[0]).unwrap();
        while workspace.is_animating() {
            workspace.tick(Duration::from_millis(16));
        }
        assert!(
            !workspace
                .visibility(ids[5])
                .is_some_and(VisibilityClass::is_mounted)
        );
        let back = workspace.arrived_from(ids[0]);
        assert_eq!(back, Some(ids[5]));
        let handoff = workspace.request_close_returning_to(ids[0], back).unwrap();
        assert_eq!(handoff.target, FocusTarget::WorkspaceToolbar);
        workspace.commit_close(ids[0]).unwrap();
        assert_eq!(workspace.focused(), Some(ids[5]));
        while workspace.is_animating() {
            workspace.tick(Duration::from_millis(16));
        }
        assert_eq!(workspace.take_widget_focus_request(), Some(ids[5]));
        workspace.check_invariants().unwrap();
    }

    /// Where the user was before a pane is the pane they chose before it,
    /// by focus or by a pane added with the keyboard, and not one the
    /// pointer passed over on its way.
    #[test]
    fn a_pane_knows_which_pane_the_user_came_to_it_from() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fixed(300.0); 3], 1300.0);
        let ids: Vec<_> = workspace.order().collect();
        workspace.focus(ids[0]).unwrap();
        assert_eq!(workspace.arrived_from(ids[0]), None);
        workspace.focus(ids[2]).unwrap();
        assert_eq!(workspace.arrived_from(ids[2]), Some(ids[0]));
        // Asking for the pane it is already on changes nothing.
        workspace.focus(ids[2]).unwrap();
        assert_eq!(workspace.arrived_from(ids[2]), Some(ids[0]));
        // Only the pane with the keyboard has come from anywhere.
        workspace.focus_adjacent(FocusDirection::Left).unwrap();
        assert_eq!(workspace.arrived_from(ids[2]), None);
        assert_eq!(workspace.arrived_from(ids[1]), Some(ids[2]));

        // The pointer crosses ids[0] on its way to add a pane: the pane
        // came from ids[1], where the user was working.
        workspace.focus_without_scrolling(ids[0]).unwrap();
        let added = CardId::new();
        workspace
            .add_card(
                WorkspaceCard::new(added, "Added", CardWidth::Fixed(300.0)).unwrap(),
                3,
                true,
            )
            .unwrap();
        assert_eq!(workspace.arrived_from(added), Some(ids[1]));
        // A pane the pointer rests on came from the pane last chosen.
        workspace.focus_without_scrolling(ids[2]).unwrap();
        assert_eq!(workspace.arrived_from(ids[2]), Some(added));
        workspace.check_invariants().unwrap();
    }

    /// Closing a page opened from a page opened from a pane steps back
    /// through them: each close returns to the one before.
    #[test]
    fn closing_a_chain_of_panes_steps_back_through_them() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fixed(300.0); 3], 1600.0);
        let ids: Vec<_> = workspace.order().collect();
        workspace.focus(ids[0]).unwrap();
        let open = |workspace: &mut Workspace, index| {
            let id = CardId::new();
            workspace
                .add_card(
                    WorkspaceCard::new(id, "Page", CardWidth::Fixed(300.0)).unwrap(),
                    index,
                    true,
                )
                .unwrap();
            id
        };
        let settings = open(&mut workspace, 1);
        let accounts = open(&mut workspace, 2);
        for (closing, back) in [(accounts, settings), (settings, ids[0])] {
            let from = workspace.arrived_from(closing);
            assert_eq!(from, Some(back));
            let handoff = workspace.request_close_returning_to(closing, from).unwrap();
            assert_eq!(handoff.target, FocusTarget::Card(back));
            workspace.commit_close(closing).unwrap();
            assert_eq!(workspace.focused(), Some(back));
        }
        workspace.check_invariants().unwrap();
    }

    /// A strip rebuilt with its saved focus has no past: the pane it
    /// restores came from nowhere the user went.
    #[test]
    fn a_rebuilt_strip_restores_focus_without_a_past() {
        let cards: Vec<_> = (0..3).map(|_| card(CardWidth::Fixed(300.0))).collect();
        let ids: Vec<_> = cards.iter().map(|card| card.id).collect();
        let mut workspace = Workspace::with_cards(WorkspaceConfig::default(), cards).unwrap();
        workspace.resize_viewport(1300.0);
        workspace.focus(ids[2]).unwrap();
        assert_eq!(workspace.arrived_from(ids[2]), None);
    }

    #[test]
    fn closing_an_unfocused_card_does_not_steal_focus() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fixed(300.0); 3], 700.0);
        let ids: Vec<_> = workspace.order().collect();
        let handoff = workspace.request_close(ids[2]).unwrap();
        assert_eq!(handoff.target, FocusTarget::Unchanged);
        assert_eq!(workspace.focused(), Some(ids[0]));
        workspace.commit_close(ids[2]).unwrap();
        assert_eq!(workspace.focused(), Some(ids[0]));
        workspace.check_invariants().unwrap();
    }

    /// Hiding takes a pane out of the strip at once: it takes no room, mounts
    /// nothing and gives up the keyboard, while it keeps its place and
    /// reserves nothing. Showing it puts it back as it was.
    #[test]
    fn a_hidden_pane_leaves_at_once_and_comes_back_as_it_was() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fixed(300.0); 3], 1000.0);
        let ids: Vec<_> = workspace.order().collect();
        workspace.focus(ids[1]).unwrap();
        let before = workspace.geometry().clone();
        let neighbour_start = before.card(ids[2]).unwrap().start;

        let update = workspace.hide_card(ids[1]).unwrap();
        assert!(workspace.is_hidden(ids[1]));
        assert!(workspace.pending_close().is_none(), "nothing is reserved");
        assert_eq!(workspace.focused(), Some(ids[2]), "the keyboard moves on");
        assert_eq!(
            workspace.take_widget_focus_request(),
            Some(ids[2]),
            "to the pane the model says has it"
        );
        let hidden = workspace.geometry().card(ids[1]).unwrap();
        assert_eq!(hidden.width(), 0.0, "it takes no room");
        assert_eq!(
            workspace.geometry().card(ids[2]).unwrap().start,
            workspace.geometry().card(ids[0]).unwrap().end + WorkspaceConfig::default().gap,
            "its neighbour closes over its slot, with no gap left behind"
        );
        assert!(
            !workspace
                .visibility(ids[1])
                .is_some_and(VisibilityClass::is_mounted),
            "nothing is mounted"
        );
        assert!(
            update
                .transitions
                .iter()
                .any(|transition| transition.id == ids[1])
        );
        assert!(
            workspace
                .projection(1000.0)
                .mounted
                .iter()
                .all(|mounted| mounted.id != ids[1])
        );
        assert_eq!(
            workspace.order().collect::<Vec<_>>(),
            ids,
            "it keeps its place"
        );
        assert_eq!(workspace.shown().collect::<Vec<_>>(), vec![ids[0], ids[2]]);
        assert!(matches!(
            workspace.focus(ids[1]),
            Err(WorkspaceError::CardClosing(_))
        ));

        workspace.show_card(ids[1]).unwrap();
        assert!(!workspace.is_hidden(ids[1]));
        assert_eq!(workspace.focused(), Some(ids[1]), "the keyboard comes back");
        assert_eq!(workspace.geometry(), &before);
        assert_eq!(
            workspace.geometry().card(ids[2]).unwrap().start,
            neighbour_start
        );
        assert!(
            workspace
                .visibility(ids[1])
                .is_some_and(VisibilityClass::is_mounted)
        );
        assert!(workspace.show_card(ids[1]).is_none(), "shown once");
        workspace.check_invariants().unwrap();
    }

    /// A hidden pane reserves nothing: another pane's removal is requested
    /// and committed around it, and the hidden pane's own removal commits
    /// without bringing it back.
    #[test]
    fn a_hidden_pane_leaves_other_removals_free() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fixed(300.0); 3], 1000.0);
        let ids: Vec<_> = workspace.order().collect();
        workspace.focus(ids[1]).unwrap();
        workspace.hide_card(ids[1]).unwrap();
        assert_eq!(workspace.focused(), Some(ids[2]));

        let handoff = workspace.request_close(ids[2]).unwrap();
        assert_eq!(
            handoff.target,
            FocusTarget::Card(ids[0]),
            "the keyboard passes over the hidden pane"
        );
        workspace.commit_close(ids[2]).unwrap();
        assert_eq!(workspace.focused(), Some(ids[0]), "never the hidden pane");
        assert!(workspace.is_hidden(ids[1]));
        assert_eq!(workspace.geometry().card(ids[1]).unwrap().width(), 0.0);

        workspace.request_close(ids[1]).unwrap();
        workspace.commit_close(ids[1]).unwrap();
        assert!(!workspace.is_hidden(ids[1]));
        assert_eq!(workspace.order().collect::<Vec<_>>(), vec![ids[0]]);
        assert_eq!(workspace.focused(), Some(ids[0]));
        workspace.check_invariants().unwrap();
    }

    /// With every pane out of sight nothing in the strip has the keyboard,
    /// and a hidden pane never takes it.
    #[test]
    fn a_strip_with_nothing_in_sight_has_no_focus() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fixed(300.0); 2], 1000.0);
        let ids: Vec<_> = workspace.order().collect();
        workspace.focus(ids[1]).unwrap();
        workspace.hide_card(ids[0]).unwrap();
        // The only pane in sight closes: the keyboard doesn't go to the hidden one.
        workspace.request_close(ids[1]).unwrap();
        workspace.commit_close(ids[1]).unwrap();
        assert_eq!(workspace.focused(), None);
        workspace.check_invariants().unwrap();
        workspace.show_card(ids[0]).unwrap();
        assert_eq!(
            workspace.focused(),
            Some(ids[0]),
            "a pane back in sight takes it"
        );
        workspace.check_invariants().unwrap();

        // Hiding the only pane in sight gives the keyboard up too.
        workspace.hide_card(ids[0]).unwrap();
        assert_eq!(workspace.focused(), None);
        assert_eq!(workspace.take_widget_focus_request(), None);
        workspace.check_invariants().unwrap();
        // With nothing in sight, moving along the strip goes nowhere.
        for direction in [FocusDirection::Left, FocusDirection::Right] {
            workspace.focus_adjacent(direction).unwrap();
            assert_eq!(workspace.focused(), None);
        }
        workspace.show_card(ids[0]).unwrap();
        assert_eq!(workspace.focused(), Some(ids[0]));
        workspace.check_invariants().unwrap();
    }

    /// Moving along the strip passes over a hidden pane.
    #[test]
    fn keyboard_navigation_passes_over_a_hidden_pane() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fixed(300.0); 3], 1000.0);
        let ids: Vec<_> = workspace.order().collect();
        workspace.hide_card(ids[1]).unwrap();
        assert_eq!(workspace.focused(), Some(ids[0]));
        workspace.focus_adjacent(FocusDirection::Right).unwrap();
        assert_eq!(workspace.focused(), Some(ids[2]));
        workspace.focus_adjacent(FocusDirection::Left).unwrap();
        assert_eq!(workspace.focused(), Some(ids[0]));
        workspace.move_focused(FocusDirection::Right).unwrap();
        assert_eq!(
            workspace.order().collect::<Vec<_>>(),
            vec![ids[1], ids[2], ids[0]]
        );
        workspace.check_invariants().unwrap();
    }

    /// A pane the reader moved to while another was hidden keeps the
    /// keyboard when the other comes back.
    #[test]
    fn a_pane_that_comes_back_leaves_the_keyboard_where_the_reader_put_it() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fixed(300.0); 3], 1000.0);
        let ids: Vec<_> = workspace.order().collect();
        workspace.focus(ids[1]).unwrap();
        workspace.hide_card(ids[1]).unwrap();
        workspace.focus(ids[0]).unwrap();
        workspace.show_card(ids[1]).unwrap();
        assert_eq!(workspace.focused(), Some(ids[0]));
        workspace.check_invariants().unwrap();
    }

    /// The keyboard leaving a hidden pane goes to the neighbour the strip
    /// brings into view, even when that neighbour was not drawn, so the
    /// focus the model records and the focus the window is asked for agree.
    #[test]
    fn a_hidden_pane_hands_the_keyboard_to_a_neighbour_brought_into_view() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fixed(900.0); 3], 1000.0);
        let ids: Vec<_> = workspace.order().collect();
        workspace.focus(ids[1]).unwrap();
        for _ in 0..200 {
            workspace.tick(Duration::from_millis(16));
        }
        assert_ne!(workspace.visibility(ids[2]), Some(VisibilityClass::Visible));
        workspace.hide_card(ids[1]).unwrap();
        assert_eq!(workspace.focused(), Some(ids[2]));
        for _ in 0..200 {
            workspace.tick(Duration::from_millis(16));
        }
        assert!(
            workspace
                .visibility(ids[2])
                .is_some_and(VisibilityClass::is_mounted)
        );
        assert_eq!(workspace.take_widget_focus_request(), Some(ids[2]));
        workspace.check_invariants().unwrap();
    }

    #[test]
    fn virtualization_uses_strict_half_open_boundaries() {
        let config = WorkspaceConfig {
            gap: 0.0,
            leading_padding: 0.0,
            trailing_padding: 0.0,
            overscan: 100.0,
            reveal_margin: 0.0,
            width_limits: WidthLimits::new(1.0, 10_000.0).unwrap(),
            ..WorkspaceConfig::default()
        };
        let mut workspace = Workspace::new(config).unwrap();
        workspace.resize_viewport(100.0);
        for index in 0..4 {
            workspace
                .add_card(card(CardWidth::Fixed(100.0)), index, false)
                .unwrap();
        }
        workspace.native_scroll(100.0, 100.0);
        let projection = workspace.projection(100.0);
        let classes: Vec<_> = workspace
            .order()
            .map(|id| workspace.visibility(id).unwrap())
            .collect();
        assert_eq!(
            classes,
            vec![
                VisibilityClass::Overscan,
                VisibilityClass::Visible,
                VisibilityClass::Overscan,
                VisibilityClass::Offscreen,
            ]
        );
        assert_eq!(projection.mounted.len(), 3);
        assert_eq!(
            VisibilityClass::Offscreen.hibernation_directive(),
            HibernationDirective::MayHibernate
        );
        assert_eq!(
            crate::model::Exposure::from(VisibilityClass::Overscan),
            crate::model::Exposure::Prefetch
        );
    }

    #[test]
    fn critically_damped_animation_converges_without_overshoot() {
        let mut camera = Camera::new(18.0).unwrap();
        camera.animate_to(900.0);
        let mut previous = camera.offset();
        for _ in 0..240 {
            camera.step(Duration::from_secs_f32(1.0 / 120.0));
            assert!(camera.offset() >= previous);
            assert!(camera.offset() <= 900.0);
            previous = camera.offset();
        }
        assert_eq!(camera.offset(), 900.0);
        assert_eq!(camera.velocity(), 0.0);
        assert!(!camera.is_animating());
    }

    #[test]
    fn visibility_transitions_are_explicit_and_do_not_repeat() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fixed(400.0); 4], 400.0);
        let first = workspace.resize_viewport(400.0);
        assert!(first.transitions.is_empty());
        let moved = workspace.native_scroll(1_248.0, 400.0);
        assert!(moved.transitions.iter().any(|transition| {
            transition.from == VisibilityClass::Visible
                && transition.to == VisibilityClass::Offscreen
        }));
        let unchanged = workspace.native_scroll(1_248.0, 400.0);
        assert!(unchanged.transitions.is_empty());
    }

    #[test]
    fn stale_layout_scroll_preserves_focus_across_remounts_and_viewport_changes() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fraction(0.5); 7], 1_640.0);
        let focused = workspace.order().last().unwrap();
        workspace.focus(focused).unwrap();
        workspace.tick(Duration::from_secs(1));

        for width in [1_640.0, 800.0, 450.0, 900.0] {
            workspace.resize_viewport(width);
            let target = workspace.camera().target();
            // A remounted native scrollable starts at zero even though the
            // owner still holds the focused pane's camera position.
            workspace.native_layout_scroll(0.0, width);
            assert_eq!(workspace.camera().target(), target);
            workspace.tick(Duration::from_secs(1));
            let pane = workspace.geometry().card(focused).unwrap();
            let offset = workspace.camera().offset();
            assert!(pane.start >= offset - SCROLL_SYNC_EPSILON);
            assert!(pane.end <= offset + width + SCROLL_SYNC_EPSILON);
        }

        // Feedback can measure the new width before the resize message.
        workspace.native_layout_scroll(0.0, 600.0);
        let target = workspace.camera().target();
        workspace.resize_viewport(600.0);
        assert_eq!(workspace.camera().target(), target);
        assert!(target > 0.0);

        // An actual user scroll must still cancel the reveal immediately.
        workspace.native_scroll(0.0, 600.0);
        assert_eq!(workspace.camera().offset(), 0.0);
        assert_eq!(workspace.camera().target(), 0.0);
        assert!(!workspace.camera().is_animating());
    }

    #[test]
    fn viewport_reflow_keeps_fractional_panes_and_camera_in_step() {
        for layout_first in [false, true] {
            let mut workspace = workspace_with_widths(&[CardWidth::Fraction(1.0); 3], 800.0);
            let focused = workspace.order().nth(1).unwrap();
            workspace.focus(focused).unwrap();
            workspace.tick(Duration::from_secs(1));
            for width in [820.0, 880.0, 1_000.0, 1_180.0, 1_200.0, 1_100.0, 800.0] {
                if layout_first {
                    workspace.native_layout_scroll(workspace.camera().offset(), width);
                }
                workspace.resize_viewport(width);
                let pane = workspace.geometry().card(focused).unwrap();
                assert!((pane.start - workspace.camera().offset()).abs() < SCROLL_SYNC_EPSILON);
                assert!(
                    !workspace.camera().is_animating(),
                    "resize must not start a second animation"
                );
                let settled = workspace.camera().offset();
                workspace.tick(Duration::from_millis(16));
                assert_eq!(workspace.camera().offset(), settled);
            }
        }
    }

    #[test]
    fn viewport_reflow_anchors_settled_last_pane_despite_native_clamping() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fraction(1.0); 3], 800.0);
        let focused = workspace.order().last().unwrap();
        workspace.focus(focused).unwrap();
        workspace.tick(Duration::from_secs(1));
        let offset = workspace.camera().offset();
        workspace.record_programmatic_scroll(offset);
        let clamped = workspace.geometry().max_offset(900.0);
        workspace.native_layout_scroll(clamped, 900.0);
        assert_eq!(
            workspace.camera().offset(),
            workspace.geometry().card(focused).unwrap().start
        );
        assert!(!workspace.camera().is_animating());
    }

    #[test]
    fn viewport_reflow_keeps_fixed_pane_scroll_position() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fixed(500.0); 5], 800.0);
        let focused = workspace.order().nth(2).unwrap();
        workspace.focus(focused).unwrap();
        workspace.tick(Duration::from_secs(1));
        let offset = workspace.camera().offset();
        workspace.resize_viewport(1_000.0);
        assert_eq!(workspace.camera().offset(), offset);
        assert!(!workspace.camera().is_animating());
    }

    #[test]
    fn viewport_resize_preserves_restored_focus_and_camera_animation() {
        let mut workspace = Workspace::default();
        let mut restored_focus = None;
        for index in 0..4 {
            let card = card(CardWidth::Fixed(500.0));
            let id = card.id;
            workspace.add_card(card, index, index == 3).unwrap();
            if index == 3 {
                restored_focus = Some(id);
            }
        }
        let restored_focus = restored_focus.unwrap();

        assert!(workspace.camera().is_animating());
        workspace.resize_viewport(600.0);
        assert_eq!(workspace.focused(), Some(restored_focus));
        assert_eq!(workspace.pending_widget_focus, Some(restored_focus));
        assert!(workspace.camera().is_animating());

        workspace.tick(Duration::from_millis(16));
        let animated_offset = workspace.camera().offset();
        workspace.resize_viewport(700.0);
        assert_eq!(workspace.camera().offset(), animated_offset);
        assert!(workspace.camera().is_animating());
        assert_eq!(workspace.pending_widget_focus, Some(restored_focus));
    }

    #[test]
    fn layout_feedback_before_first_frame_preserves_new_card_reveal() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fixed(500.0); 2], 600.0);
        workspace.native_scroll(100.0, 600.0);
        let added = card(CardWidth::Fixed(500.0));
        let added_id = added.id;
        workspace.add_card(added, 2, true).unwrap();
        let target = workspace.camera().target();
        assert!(target > workspace.camera().offset());

        workspace.native_scroll(workspace.camera().offset(), 600.0);
        workspace.resize_viewport(600.0);
        workspace.tick(Duration::from_millis(16));

        assert_eq!(workspace.focused(), Some(added_id));
        assert_eq!(workspace.camera().target(), target);
        assert!(workspace.camera().offset() > 100.0);
        assert!(workspace.camera().is_animating());
    }

    #[test]
    fn initial_scroll_feedback_retargets_restored_fractional_focus_for_measured_width() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fraction(0.5); 7], 1_340.0);
        let last = workspace.order().last().unwrap();
        workspace.focus(last).unwrap();
        let restored = workspace.camera().target();
        workspace.native_scroll(restored, 1_340.0);
        workspace.record_programmatic_scroll(restored);
        assert!(!workspace.is_animating());

        workspace.native_scroll(restored, 1_642.0);
        workspace.resize_viewport(1_642.0);
        let target = workspace
            .geometry()
            .focus_offset(last, 1_642.0, restored)
            .unwrap();
        assert!(target > restored);
        assert_eq!(workspace.camera().target(), target);
        assert!(workspace.is_animating());
        workspace.tick(Duration::from_millis(16));
        assert!(workspace.camera().offset() > restored);
    }

    #[test]
    fn initial_clamped_scroll_acknowledges_old_geometry_before_revealing_restored_focus() {
        let mut widths = [CardWidth::Fraction(0.5); 7];
        widths[4] = CardWidth::Fraction(2.0 / 3.0);
        let mut workspace = workspace_with_widths(&widths, 1_340.0);
        let last = workspace.order().last().unwrap();
        workspace.focus(last).unwrap();
        let restored = workspace.camera().target();
        assert!((restored - 3_573.333_5).abs() < SCROLL_SYNC_EPSILON);
        workspace.native_scroll(restored, 1_340.0);
        workspace.record_programmatic_scroll(restored);

        // Actual startup ordering: the native layout still has 1340px-based
        // pane widths, but its viewport is 1640px wide. The requested offset
        // is clamped before the model receives the measured width.
        let clamped = workspace.geometry().max_offset(1_640.0);
        assert!((clamped - 3_273.333_5).abs() < SCROLL_SYNC_EPSILON);
        workspace.native_scroll(clamped, 1_640.0);
        workspace.resize_viewport(1_640.0);
        let target = workspace
            .geometry()
            .focus_offset(last, 1_640.0, clamped)
            .unwrap();
        assert_eq!(workspace.camera().offset(), clamped);
        assert_eq!(workspace.camera().target(), target);
        assert!(target > restored);
        // A redraw can report the same native offset before the first frame.
        workspace.native_scroll(clamped, 1_640.0);
        assert_eq!(workspace.camera().target(), target);
        workspace.tick(Duration::from_millis(16));
        assert!(workspace.camera().offset() > clamped);

        // The acknowledgement was consumed, not a persistent permission to
        // disregard real user scrolling through the same coordinate later.
        workspace.native_scroll(clamped, 1_640.0);
        assert_eq!(workspace.camera().offset(), clamped);
        assert!(!workspace.is_animating());
    }

    #[test]
    fn width_change_does_not_disguise_unmatched_user_scroll_as_clamped_feedback() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fraction(0.5); 7], 1_340.0);
        let last = workspace.order().last().unwrap();
        workspace.focus(last).unwrap();
        let restored = workspace.camera().target();
        workspace.native_scroll(restored, 1_340.0);
        workspace.record_programmatic_scroll(restored);

        workspace.native_scroll(1_000.0, 1_640.0);
        assert_eq!(workspace.camera().offset(), 1_000.0);
        assert_eq!(workspace.camera().target(), 1_000.0);
        assert!(!workspace.is_animating());
    }

    #[test]
    fn delayed_scroll_feedback_does_not_interrupt_camera_but_manual_scroll_does() {
        let mut workspace = workspace_with_widths(&[CardWidth::Fixed(500.0); 4], 600.0);
        let last = workspace.order().last().unwrap();
        workspace.focus(last).unwrap();
        workspace.tick(Duration::from_millis(16));
        let delayed_offset = workspace.camera().offset();
        workspace.record_programmatic_scroll(delayed_offset);

        workspace.tick(Duration::from_millis(16));
        let advanced_offset = workspace.camera().offset();
        let target = workspace.camera().target();
        workspace.record_programmatic_scroll(advanced_offset);
        workspace.native_scroll(delayed_offset, 600.0);

        assert!(workspace.camera().is_animating());
        assert_eq!(workspace.camera().offset(), advanced_offset);
        assert_eq!(workspace.camera().target(), target);

        let manual_offset = (delayed_offset + advanced_offset) / 2.0;
        workspace.native_scroll(manual_offset, 600.0);
        assert!(!workspace.camera().is_animating());
        assert_eq!(workspace.camera().offset(), manual_offset);
    }
}
