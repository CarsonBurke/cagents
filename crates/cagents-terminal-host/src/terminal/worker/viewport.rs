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
    fn offset(&self) -> Option<u64> {
        let offset = self.0.load(Ordering::Relaxed);
        (offset != u64::MAX).then_some(offset)
    }
}

impl ViewportAnchor {
    pub fn new(offset: u64) -> Self {
        Self::for_target(AnchorTarget::Absolute(offset))
    }

    fn for_target(target: AnchorTarget) -> Self {
        Self {
            row: Arc::new(AnchorRow(AtomicU64::new(u64::MAX))),
            target,
        }
    }

    pub fn scroll_by(&self, lines: i64, maximum: u64) -> Self {
        if self.row.offset().is_some() {
            return Self::for_target(AnchorTarget::Relative {
                basis: self.row.clone(),
                lines,
            });
        }
        let target = match &self.target {
            AnchorTarget::Absolute(offset) => AnchorTarget::Absolute(
                (*offset)
                    .min(maximum)
                    .saturating_add_signed(lines)
                    .min(maximum),
            ),
            // Wheel events before the next frame share one predecessor pin.
            AnchorTarget::Relative {
                basis,
                lines: pending,
            } => AnchorTarget::Relative {
                basis: basis.clone(),
                lines: pending.saturating_add(lines),
            },
        };
        Self::for_target(target)
    }

    fn offset(&self) -> u64 {
        self.row.offset().unwrap_or_else(|| match &self.target {
            AnchorTarget::Absolute(offset) => *offset,
            AnchorTarget::Relative { basis, lines } => basis
                .offset()
                .unwrap_or_default()
                .saturating_add_signed(*lines),
        })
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
            Self::Anchored(anchor) => Some(anchor.offset()),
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
            let offset = offset.min(maximum);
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
        anchor.row.0.store(offset, Ordering::Relaxed);
        Ok(Some(offset.min(maximum)))
    }

    /// Translates the remaining live pins into offsets for the completed
    /// terminal, which may retain a smaller suffix of the grid.
    pub(super) fn freeze(&mut self, omitted: u64) {
        for (owner, pin) in self.0.drain(..) {
            if let Some(anchor) = owner.upgrade()
                && let Ok(offset) = pin_offset(&pin)
            {
                anchor
                    .0
                    .store(offset.saturating_sub(omitted), Ordering::Relaxed);
            }
        }
    }
}

fn pin_offset(pin: &TrackedGridRef) -> Result<u64, ghostty_vt::Error> {
    // If the top row is evicted, continue at the oldest remaining row.
    Ok(u64::from(pin.screen_row()?.unwrap_or(0)))
}
