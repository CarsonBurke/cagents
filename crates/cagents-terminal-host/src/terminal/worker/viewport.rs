use std::sync::{
    Arc, Weak,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

use ghostty_vt::{
    Terminal,
    screen::Screen,
    terminal::{Point, PointCoordinate, ScrollViewport, TrackedGridRef},
};

use crate::terminal::ipc::TerminalScroll;

/// A client's requested top row. The worker keeps the corresponding Ghostty
/// pin on its own thread and records its last resolved position here. All
/// targets count from the live grid's origin, even after history is retained.
///
/// When the requested row reaches the bottom, the view resumes following
/// output. The worker does this for pinned rows as the grid changes and
/// for targets the host cannot resolve itself.
#[derive(Debug)]
pub struct ViewportAnchor {
    row: Arc<AnchorRow>,
    target: AnchorTarget,
    following: AtomicBool,
}

#[derive(Debug)]
enum AnchorTarget {
    Absolute(u64),
    /// Where `moves` lead, in order, from `basis`, or from the row `offset`
    /// while that has no place.
    Moved {
        basis: Option<Arc<AnchorRow>>,
        offset: u64,
        moves: Vec<Move>,
    },
}

/// Only the worker's grid knows where the prompts are, so a move after one to
/// a prompt waits for the worker too.
#[derive(Clone, Copy, Debug)]
enum Move {
    Lines(i64),
    Prompts(i64),
}

impl Move {
    fn joined(self, next: Self) -> Option<Self> {
        match (self, next) {
            (Self::Lines(pending), Self::Lines(lines)) => {
                Some(Self::Lines(pending.saturating_add(lines)))
            }
            (Self::Prompts(pending), Self::Prompts(prompts)) => {
                Some(Self::Prompts(pending.saturating_add(prompts)))
            }
            _ => None,
        }
    }
}

/// The unlike moves in a row a view keeps until it is next read.
const MAX_PENDING_MOVES: usize = 64;

#[derive(Debug)]
struct AnchorRow(AtomicU64);

impl AnchorRow {
    const UNRESOLVED: u64 = u64::MAX;

    fn offset(&self) -> Option<u64> {
        let offset = self.0.load(Ordering::Relaxed);
        (offset != Self::UNRESOLVED).then_some(offset)
    }

    fn store(&self, offset: u64) {
        self.0.store(offset, Ordering::Relaxed);
    }
}

impl ViewportAnchor {
    pub(super) fn for_scroll(
        previous: Option<&Self>,
        scroll: TerminalScroll,
        maximum: u64,
        archive_omitted: Option<u64>,
    ) -> Option<Self> {
        let offset = match scroll {
            TerminalScroll::Bottom => return None,
            TerminalScroll::Top => 0,
            TerminalScroll::Row(row) => row,
            TerminalScroll::Lines(lines) => {
                let from = match (previous, archive_omitted) {
                    (Some(anchor), None) => return anchor.scroll_by(lines, maximum),
                    (Some(anchor), Some(omitted)) => anchor
                        .archived_offset(omitted)
                        .unwrap_or(maximum)
                        .min(maximum),
                    (None, _) => maximum,
                };
                from.saturating_add_signed(lines)
            }
            // Saved history keeps no prompts, so its view stays.
            TerminalScroll::Prompts(prompts) => match archive_omitted {
                None => return Some(Self::moved(previous, Move::Prompts(prompts), maximum)),
                Some(omitted) => previous?.archived_offset(omitted)?.min(maximum),
            },
        };
        let omitted = archive_omitted.unwrap_or(0);
        Self::at(
            offset.saturating_add(omitted),
            maximum.saturating_add(omitted),
        )
    }

    /// The view whose top row is `offset`, or none, to follow output, when
    /// that row is at or below `maximum`, the top row of the bottom view.
    pub fn at(offset: u64, maximum: u64) -> Option<Self> {
        (offset < maximum).then(|| Self::for_target(AnchorTarget::Absolute(offset)))
    }

    fn moved(previous: Option<&Self>, next: Move, maximum: u64) -> Self {
        let Some(anchor) = previous else {
            return Self::for_target(AnchorTarget::Moved {
                basis: None,
                offset: maximum,
                moves: vec![next],
            });
        };
        Self::for_target(match &anchor.target {
            // Moves before the next frame share one predecessor pin.
            AnchorTarget::Moved {
                basis,
                offset,
                moves,
            } if anchor.row.offset().is_none() => {
                let mut moves = moves.clone();
                if let Some(joined) = moves.last().and_then(|last| last.joined(next)) {
                    moves.pop();
                    moves.push(joined);
                } else if moves.len() < MAX_PENDING_MOVES {
                    moves.push(next);
                }
                AnchorTarget::Moved {
                    basis: basis.clone(),
                    offset: *offset,
                    moves,
                }
            }
            _ => AnchorTarget::Moved {
                basis: Some(anchor.row.clone()),
                offset: anchor.offset().unwrap_or(maximum),
                moves: vec![next],
            },
        })
    }

    fn for_target(target: AnchorTarget) -> Self {
        Self {
            row: Arc::new(AnchorRow(AtomicU64::new(AnchorRow::UNRESOLVED))),
            target,
            following: AtomicBool::new(false),
        }
    }

    /// Whether the worker found this view's target at the bottom, so that
    /// it follows output like a view that was never scrolled.
    pub fn follows(&self) -> bool {
        self.following.load(Ordering::Relaxed)
    }

    /// Moves the view by `lines`; none means it reached the bottom.
    /// `maximum` is the host's latest bottom row, which only bounds targets
    /// that are not yet relative to a pinned row.
    pub fn scroll_by(&self, lines: i64, maximum: u64) -> Option<Self> {
        match &self.target {
            AnchorTarget::Absolute(offset) if self.row.offset().is_none() => {
                Self::at((*offset).min(maximum).saturating_add_signed(lines), maximum)
            }
            _ => Some(Self::moved(Some(self), Move::Lines(lines), maximum)),
        }
    }

    fn offset(&self) -> Option<u64> {
        if self.follows() {
            return None;
        }
        Some(self.row.offset().unwrap_or_else(|| {
            match &self.target {
                AnchorTarget::Absolute(offset) => *offset,
                AnchorTarget::Moved {
                    basis,
                    offset,
                    moves,
                } => moves.iter().fold(
                    basis
                        .as_ref()
                        .and_then(|basis| basis.offset())
                        .unwrap_or(*offset),
                    |offset, next| match next {
                        Move::Lines(lines) => offset.saturating_add_signed(*lines),
                        Move::Prompts(_) => offset,
                    },
                ),
            }
        }))
    }

    fn archived_offset(&self, omitted: u64) -> Option<u64> {
        self.offset().map(|offset| offset.saturating_sub(omitted))
    }
}

#[derive(Debug)]
pub(super) enum ViewportPosition {
    Absolute(Option<u64>),
    Anchored(Arc<ViewportAnchor>),
}

impl ViewportPosition {
    fn offset(&self) -> Option<u64> {
        match self {
            Self::Absolute(offset) => *offset,
            Self::Anchored(anchor) => anchor.offset(),
        }
    }

    pub(super) fn archived_offset(&self, omitted: u64) -> Option<u64> {
        match self {
            Self::Absolute(offset) => *offset,
            Self::Anchored(anchor) => anchor.archived_offset(omitted),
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
        terminal: &mut Terminal<'static>,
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
        let pin = self.pin(&anchor.row);
        let offset = if let Some(pin) = pin {
            pin_offset(pin)?
        } else {
            match &anchor.target {
                AnchorTarget::Absolute(offset) => *offset,
                AnchorTarget::Moved {
                    basis,
                    offset,
                    moves,
                } => {
                    let mut offset = basis
                        .as_ref()
                        .and_then(|basis| self.pin(basis))
                        .map(pin_offset)
                        .transpose()?
                        .or_else(|| basis.as_ref().and_then(|basis| basis.offset()))
                        .unwrap_or(*offset);
                    for next in moves {
                        let from = offset.min(maximum);
                        offset = match *next {
                            Move::Lines(lines) => from.saturating_add_signed(lines),
                            Move::Prompts(prompts) => prompt_offset(terminal, from, prompts)?,
                        };
                    }
                    offset
                }
            }
        };
        if offset >= maximum {
            // Keep the row and its pin for scrolls already based on it.
            anchor.row.store(maximum);
            anchor.following.store(true, Ordering::Relaxed);
            return Ok(None);
        }
        if pin.is_none() {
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
        }
        anchor.row.store(offset);
        Ok(Some(offset))
    }

    /// Records the final positions of the live pins before destroying the grid.
    pub(super) fn freeze(&mut self) {
        for (owner, pin) in self.0.drain(..) {
            if let Some(anchor) = owner.upgrade()
                && let Ok(offset) = pin_offset(&pin)
            {
                anchor.store(offset);
            }
        }
    }
}

/// The row `prompts` prompts from the row `from`: the farthest one there is
/// when there are fewer, `from` itself without any that way back, and the
/// bottom without any on. The grid's own viewport is lent to find it.
fn prompt_offset(
    terminal: &mut Terminal<'static>,
    from: u64,
    prompts: i64,
) -> Result<u64, ghostty_vt::Error> {
    let shown = terminal.scrollbar()?;
    let place =
        |offset: u64| usize::try_from(offset).map_or(ScrollViewport::Bottom, ScrollViewport::Row);
    terminal.scroll_viewport(place(from));
    let start = terminal.scrollbar();
    terminal.scroll_viewport(ScrollViewport::Prompts(prompts as isize));
    let found = terminal.scrollbar();
    terminal.scroll_viewport(if shown.offset + shown.len >= shown.total {
        ScrollViewport::Bottom
    } else {
        place(shown.offset)
    });
    let (start, found) = (start?.offset, found?.offset);
    Ok(match prompts {
        1.. if found <= start => u64::MAX,
        1.. => found,
        _ if found < start => found,
        _ => from,
    })
}

fn pin_offset(pin: &TrackedGridRef) -> Result<u64, ghostty_vt::Error> {
    // If the top row is evicted, continue at the oldest remaining row.
    Ok(u64::from(pin.screen_row()?.unwrap_or(0)))
}
