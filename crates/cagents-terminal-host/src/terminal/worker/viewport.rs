use std::sync::{
    Arc, Weak,
    atomic::{AtomicU64, Ordering},
};

use ghostty_vt::{
    Terminal,
    screen::Screen,
    terminal::{Point, PointCoordinate, TrackedGridRef},
};

/// A client's requested top row. The worker keeps the corresponding Ghostty
/// pin on its own thread and records its last resolved position here.
///
/// A target that reaches the bottom of the scrollback is not a position
/// above it: like Ghostty's viewport entering the active area, it resumes
/// following output. The host makes that decision for targets it can
/// resolve itself, and the worker for those relative to a pinned row.
#[derive(Debug)]
pub struct ViewportAnchor {
    row: Arc<AnchorRow>,
    target: AnchorTarget,
}

#[derive(Debug)]
enum AnchorTarget {
    Absolute(u64),
    Relative { basis: Arc<AnchorRow>, lines: i64 },
}

#[derive(Debug)]
struct AnchorRow(AtomicU64);

impl AnchorRow {
    const UNRESOLVED: u64 = u64::MAX;
    const FOLLOWING: u64 = u64::MAX - 1;

    fn offset(&self) -> Option<u64> {
        let offset = self.0.load(Ordering::Relaxed);
        (offset < Self::FOLLOWING).then_some(offset)
    }

    fn follows(&self) -> bool {
        self.0.load(Ordering::Relaxed) == Self::FOLLOWING
    }

    fn store(&self, offset: u64) {
        self.0.store(offset, Ordering::Relaxed);
    }
}

impl ViewportAnchor {
    /// The view whose top row is `offset`, or none, to follow output, when
    /// that row is at or below `maximum`, the top row of the bottom view.
    pub fn at(offset: u64, maximum: u64) -> Option<Self> {
        (offset < maximum).then(|| Self::for_target(AnchorTarget::Absolute(offset)))
    }

    fn for_target(target: AnchorTarget) -> Self {
        Self {
            row: Arc::new(AnchorRow(AtomicU64::new(AnchorRow::UNRESOLVED))),
            target,
        }
    }

    /// Whether the worker found this view's target at the bottom, so that
    /// it follows output like a view that was never scrolled.
    pub fn follows(&self) -> bool {
        self.row.follows()
    }

    /// Moves the view by `lines`; none means it reached the bottom.
    /// `maximum` is the host's latest bottom row, which only bounds targets
    /// that are not yet relative to a pinned row.
    pub fn scroll_by(&self, lines: i64, maximum: u64) -> Option<Self> {
        if self.row.offset().is_some() {
            return Some(Self::for_target(AnchorTarget::Relative {
                basis: self.row.clone(),
                lines,
            }));
        }
        match &self.target {
            AnchorTarget::Absolute(offset) => {
                Self::at((*offset).min(maximum).saturating_add_signed(lines), maximum)
            }
            // Wheel events before the next frame share one predecessor pin.
            AnchorTarget::Relative {
                basis,
                lines: pending,
            } => Some(Self::for_target(AnchorTarget::Relative {
                basis: basis.clone(),
                lines: pending.saturating_add(lines),
            })),
        }
    }

    fn offset(&self) -> Option<u64> {
        if self.follows() {
            return None;
        }
        Some(self.row.offset().unwrap_or_else(|| {
            match &self.target {
                AnchorTarget::Absolute(offset) => *offset,
                AnchorTarget::Relative { basis, lines } => basis
                    .offset()
                    .unwrap_or_default()
                    .saturating_add_signed(*lines),
            }
        }))
    }
}

#[derive(Debug)]
pub(super) enum ViewportPosition {
    Absolute(Option<u64>),
    Anchored(Arc<ViewportAnchor>),
}

impl ViewportPosition {
    pub(super) fn offset(&self) -> Option<u64> {
        match self {
            Self::Absolute(offset) => *offset,
            Self::Anchored(anchor) => anchor.offset(),
        }
    }
}

#[derive(Default)]
pub(super) struct ViewportAnchors(Vec<(Weak<AnchorRow>, TrackedGridRef)>);

impl ViewportAnchors {
    pub(super) fn forget_dead(&mut self) {
        self.0.retain(|(owner, _)| owner.strong_count() != 0);
    }

    fn pin(&self, row: &Arc<AnchorRow>) -> Option<&TrackedGridRef> {
        self.0
            .iter()
            .find_map(|(owner, pin)| std::ptr::eq(owner.as_ptr(), Arc::as_ptr(row)).then_some(pin))
    }

    pub(super) fn resolve(
        &mut self,
        terminal: &Terminal<'static>,
        position: &ViewportPosition,
        rows: u16,
    ) -> Result<Option<u64>, ghostty_vt::Error> {
        let ViewportPosition::Anchored(anchor) = position else {
            return Ok(position.offset());
        };
        if anchor.follows() {
            return Ok(None);
        }
        // The alternate screen has no history. Keep the primary pin ready
        // for when the terminal switches back.
        if terminal.active_screen()? == Screen::Alternate {
            return Ok(position.offset());
        }
        let maximum = (terminal.total_rows()? as u64).saturating_sub(u64::from(rows.clamp(1, 500)));
        self.forget_dead();
        let offset = if let Some(pin) = self.pin(&anchor.row) {
            pin_offset(pin)?
        } else {
            let offset = match &anchor.target {
                AnchorTarget::Absolute(offset) => *offset,
                AnchorTarget::Relative { basis, lines } => self
                    .pin(basis)
                    .map(pin_offset)
                    .transpose()?
                    .or_else(|| basis.offset())
                    .unwrap_or_default()
                    .min(maximum)
                    .saturating_add_signed(*lines),
            };
            if offset >= maximum {
                // Scrolling reached the bottom, which follows from now on
                // instead of holding these rows as output arrives below.
                anchor.row.store(AnchorRow::FOLLOWING);
                return Ok(None);
            }
            let pin = terminal.track_grid_ref(Point::Screen(PointCoordinate {
                x: 0,
                y: offset
                    .try_into()
                    .map_err(|_| ghostty_vt::Error::InvalidValue)?,
            }));
            let Ok(pin) = pin else {
                return Ok(Some(offset));
            };
            self.0.push((Arc::downgrade(&anchor.row), pin));
            offset
        };
        anchor.row.store(offset);
        Ok(Some(offset.min(maximum)))
    }

    /// Translates the remaining live pins into offsets for the completed
    /// terminal, which may retain a smaller suffix of the grid.
    pub(super) fn freeze(&mut self, omitted: u64) {
        for (owner, pin) in self.0.drain(..) {
            if let Some(anchor) = owner.upgrade()
                && let Ok(offset) = pin_offset(&pin)
            {
                anchor.store(offset.saturating_sub(omitted));
            }
        }
    }
}

fn pin_offset(pin: &TrackedGridRef) -> Result<u64, ghostty_vt::Error> {
    // If the top row is evicted, continue at the oldest remaining row.
    Ok(u64::from(pin.screen_row()?.unwrap_or(0)))
}
