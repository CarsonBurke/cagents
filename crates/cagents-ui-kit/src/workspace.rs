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
/// How far in the slide of a pane that comes back starts.
const FIRST_FRAME: Duration = Duration::from_millis(16);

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

    /// The card for a pane as it was saved or reported, which must open
    /// whatever it says: a title with nothing to read becomes "Pane", and a
    /// width that isn't one becomes half the window's.
    pub fn from_saved(id: CardId, title: &str, width_fraction: f32) -> Self {
        let width = if width_fraction.is_finite() && width_fraction > 0.0 {
            width_fraction.min(1.0)
        } else {
            0.5
        };
        Self {
            id,
            accessible_name: normalize_card_name(title).unwrap_or_else(|| "Pane".into()),
            width: CardWidth::Fraction(width),
        }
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
    /// part of a pane. A pane already whole in view leaves the camera where it
    /// is, whatever is cut beside it.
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
        let whole_in_view = card.start >= target - WIDTH_TOLERANCE
            && card.end <= target + viewport_width + WIDTH_TOLERANCE
            && (target - current_offset).abs() <= WIDTH_TOLERANCE;
        if whole_in_view || !self.cuts_a_pane(target, viewport_width) {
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

/// Where a strip rests. Kept by its panes, the place still holds once the
/// viewport or a pane has another width, or panes before it opened or closed.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct StripPlace {
    /// The offset at the widths of that moment.
    pub offset: f32,
    /// `None` in an empty strip, or where a version that kept only the offset
    /// saved it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane: Option<LeadingPane>,
}

/// The pane at the leading edge of a strip at rest.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LeadingPane {
    pub card: CardId,
    /// How much of its width is scrolled past.
    pub fraction: f32,
    /// The focused pane, if all of it is in view.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub whole: Option<CardId>,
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

    /// Where the strip is once nothing moves any more. [`Camera::offset`] is
    /// where this frame draws it, which during a slide is a place it only
    /// passes.
    pub fn resting_offset(&self) -> f32 {
        // While panes close, the strip is longer than it is going to be.
        self.camera
            .target()
            .min(self.geometry.max_offset(self.viewport_width))
    }

    /// Puts the strip to rest at `offset`, or as near as its panes reach, with
    /// every pane where it belongs: whatever was sliding is there at once.
    pub fn rest_at(&mut self, offset: f32) -> ViewportUpdate {
        let before = self.camera.offset();
        self.scroll_sync = None;
        self.layout_transition = None;
        self.visibility_bands = None;
        self.camera
            .jump_to(offset.min(self.geometry.max_offset(self.viewport_width)));
        self.refresh_visibility((self.camera.offset() - before).abs() > f32::EPSILON)
    }

    /// What to keep of [`Self::resting_offset`] for [`Self::rest_at_place`],
    /// which a strip of other widths can rest at as well.
    pub fn resting_place(&self) -> StripPlace {
        let offset = self.resting_offset();
        // A pane that only rounding leaves at the edge isn't the leading one.
        let edge = offset + WIDTH_TOLERANCE;
        let leading = self.geometry.intersecting_range(edge, edge + 1.0).start;
        StripPlace {
            offset,
            pane: self.geometry.card_at(leading).map(|card| LeadingPane {
                card: card.id,
                fraction: (offset - card.start) / card.width(),
                whole: self.focused.filter(|id| self.is_whole_at(*id, offset)),
            }),
        }
    }

    /// Puts the strip to rest at `place`, as [`Self::rest_at`] does: with the
    /// same pane at its leading edge, and the pane that had the focus whole if
    /// it was. Returns `false`, having moved nothing, when the leading pane
    /// has closed.
    pub fn rest_at_place(&mut self, place: StripPlace) -> bool {
        let Some(pane) = place.pane else {
            self.rest_at(place.offset);
            return true;
        };
        let Some(leading) = self.geometry.card(pane.card) else {
            return false;
        };
        let scaled = leading.start + pane.fraction * leading.width();
        // Where nothing changed, the strip is exactly where it was.
        let offset = if (scaled - place.offset).abs() < WIDTH_TOLERANCE {
            place.offset
        } else {
            scaled
        };
        let offset = offset.min(self.geometry.max_offset(self.viewport_width));
        let revealed = pane
            .whole
            .filter(|id| !self.is_hidden(*id) && !self.is_whole_at(*id, offset))
            .and_then(|id| self.geometry.rest_offset(id, self.viewport_width, offset));
        self.rest_at(revealed.unwrap_or(offset));
        true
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

    /// The card whose edge is currently being resized, if any.
    pub fn resizing_card(&self) -> Option<CardId> {
        self.resize_limits.map(|(id, _)| id)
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
        self.reveal(id);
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

    /// Whether all of the card is in view once the camera is where it is
    /// heading.
    pub fn rests_in_view(&self, id: CardId) -> bool {
        self.is_whole_at(id, self.camera.target())
    }

    /// Whether all of the card is in view with the camera at `start`.
    fn is_whole_at(&self, id: CardId, start: f32) -> bool {
        !self.is_hidden(id)
            && self.card_geometry(id).is_some_and(|card| {
                card.start >= start - WIDTH_TOLERANCE
                    && card.end <= start + self.viewport_width + WIDTH_TOLERANCE
            })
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

    /// Whether a card is on screen, or about to be, and not only passed.
    pub fn stays_visible(&self, id: CardId) -> bool {
        self.visibility(id) == Some(VisibilityClass::Visible) && !self.is_passing(id)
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
    /// [`Self::focus_without_scrolling`] for a pane the pointer only rests on,
    /// and [`Self::focus_pressed`] for one it is pressed in.
    pub fn focus(&mut self, id: CardId) -> Result<ViewportUpdate, WorkspaceError> {
        let update = self.focus_card(id, true)?;
        self.choose(id);
        Ok(update)
    }

    /// [Focuses](Self::focus) the pane a button was pressed in. What was
    /// pressed is under the pointer, so the strip moves only as far as shows
    /// the rest of the pane, even where that leaves a neighbour cut.
    pub fn focus_pressed(&mut self, id: CardId) -> Result<ViewportUpdate, WorkspaceError> {
        self.focus_card(id, false)?;
        self.choose(id);
        let (view, current) = (self.viewport_width, self.camera.target());
        let target = match self.geometry.card(id) {
            // It can't be shown whole, so it only has to fill the view.
            Some(card) if card.width() > view => Some(current.clamp(card.start, card.end - view)),
            _ => self.geometry.focus_offset(id, view, current),
        };
        if let Some(target) = target {
            self.camera.animate_to(target);
        }
        Ok(self.refresh_visibility(false))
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

    /// Follows the keyboard, which Tab moved to a control of `id` that spans
    /// `control` from the pane's leading edge: the pane takes the focus, and
    /// the strip scrolls until all of it is in view. A pane already whole in
    /// view leaves the strip where it is.
    ///
    /// A pane wider than the viewport shows its leading edge as the keyboard
    /// arrives, or what is past it where the control would not show, and
    /// afterwards moves no further than each control needs.
    ///
    /// The keyboard is already on the control, so none is asked for.
    pub fn follow_keyboard(
        &mut self,
        id: CardId,
        control: std::ops::Range<f32>,
    ) -> Result<ViewportUpdate, WorkspaceError> {
        let arrives = self.focused != Some(id);
        let update = if arrives {
            let update = self.focus_card(id, false)?;
            self.pending_widget_focus = None;
            self.choose(id);
            update
        } else {
            ViewportUpdate::unchanged()
        };
        let view = self.viewport_width;
        let current = self.camera.target();
        let Some(card) = self.card_geometry(id) else {
            return Ok(update);
        };
        if card.start >= current - WIDTH_TOLERANCE && card.end <= current + view + WIDTH_TOLERANCE {
            return Ok(update);
        }
        let target = if card.width() <= view {
            self.geometry.rest_offset(id, view, current)
        } else {
            let from = if arrives {
                card.start
            } else {
                current.clamp(card.start, card.end - view)
            };
            Some(
                from.max(card.start + control.end - view)
                    .min(card.start + control.start)
                    .min(self.geometry.max_offset(view)),
            )
        };
        if let Some(target) = target {
            self.camera.animate_to(target);
        }
        Ok(update)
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
        self.step_to(self.cards[self.next_shown(current, direction)].id)
    }

    /// Goes to `id`, which stepping from the focused pane led to. That is the
    /// same pane past an end of the strip, or with no other to step to. It is
    /// still brought back into view, as any navigation would, but the keyboard
    /// stays where it is: asking for it again would pull it out of a find bar
    /// and back to the pane's default control.
    pub fn step_to(&mut self, id: CardId) -> Result<ViewportUpdate, WorkspaceError> {
        if self.focused == Some(id) {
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
        self.slide_from(previous, previous_camera, Duration::ZERO);
        self.reveal_focused();
        Ok(self.refresh_visibility(false))
    }

    /// Animates the strip from `previous` to its current geometry, each pane
    /// moving from where it was drawn. `camera` is where the camera stood.
    fn slide_from(&mut self, previous: StripGeometry, camera: Camera, elapsed: Duration) {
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
            elapsed,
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
        self.slide_from(previous, camera, Duration::ZERO);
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
        // It had no width while hidden, and a pane is mounted only with some:
        // its slide starts a frame in. Like a new pane's, its contents are
        // laid out at their full width meanwhile.
        self.slide_from(previous, camera, FIRST_FRAME);
        self.opening.insert(id);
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
        // Opening a second pane gives the strip its gaps, and so another
        // width, while the panes still move to where they were sent.
        let moving = self.layout_transition.clone();
        let camera = self.camera;
        self.viewport_width = width;
        self.rebuild_geometry();
        if width > 0.0
            && let Some(mut transition) = moving
        {
            // The strip is still as long as it is drawn, whatever it ends as.
            self.camera = camera;
            transition.geometry = self.geometry.clone();
            Self::interpolate_layout(
                &mut transition,
                &self.geometry,
                self.viewport_width,
                self.config,
            );
            self.layout_transition = Some(transition);
            self.visibility_bands = None;
        }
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
        self.clamp_camera();
    }

    /// Keeps the camera on the strip, which while it moves is as long as the
    /// longer of what it is drawn as and what it ends as.
    fn clamp_camera(&mut self) {
        self.camera.clamp(
            self.presentation_geometry()
                .max_offset(self.viewport_width)
                .max(self.geometry.max_offset(self.viewport_width)),
        );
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
        self.clamp_camera();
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
        // A pane being resized is the one looked at, whichever has the
        // keyboard: the strip follows its edge.
        let resizing = self.resize_limits.map(|(id, _)| id);
        if let Some(id) = resizing.or(self.focused) {
            self.reveal(id);
        }
    }

    fn reveal(&mut self, id: CardId) {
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
            id,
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
mod tests;
