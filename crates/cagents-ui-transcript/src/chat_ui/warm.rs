//! Hidden chats that keep their rendered transcript.
//!
//! Switching channel hides every pane of the one left behind. A hidden chat
//! used to give up its presentation and its client's copy of the transcript at
//! once, so coming back fetched the whole window from the daemon again, parsed
//! and highlighted every message, and showed "Loading message…" in the
//! meantime. The chats a person moved away from most recently now stay warm:
//! the runtime keeps its prepared items and the client keeps the transcript,
//! so a return shows the last presentation at once and the daemon sends only
//! what changed since, or nothing.
//!
//! Warmth is bounded. A chat whose transcript is too large to keep goes cold as
//! it hides, and [`over_budget`] keeps at most [`CHATS`] warm chats within
//! [`BYTES`], releasing the least recently hidden first. The estimate is of
//! the heap a warm chat holds: its transcript, what its prepared items count
//! of themselves, and its parsed documents by their text and node count,
//! calibrated against the heap cooling actually frees. Process RSS can stay
//! higher once heap is freed; see `docs/performance.md`.
//!
//! A Resume that retires its source can keep one last projected window even
//! after cooling: that source cannot reload it. The runtime owns that window
//! independently of disposable warmth, with its old client's body interest
//! released. This budget bounds warm presentations, not the sum of those
//! unreloadable source windows, each still bounded by its publication limits.
use std::cell::Cell;

/// Conservative per-node allowance beyond the document's text. The parse
/// and its document share raw runs but keep their own items, text cells,
/// metadata and outline. Keep headroom for complex nodes; the cooling census
/// in `frame_cost::measurements::what_a_warm_hidden_chat_holds` measures the
/// retained graph.
pub const NODE_BYTES: usize = 2 << 10;
/// What a prepared item holds whatever its content: its cached state, flow
/// cache and reader memory. Measured the same way, about 10 KiB an item in a
/// window of ordinary exchanges.
pub const ITEM_BYTES: usize = 12 << 10;

/// How many hidden chats keep their presentation at once.
pub const CHATS: usize = 8;
/// What all warm chats together may retain.
pub const BYTES: usize = 96 << 20;
/// A chat retaining more than this goes cold as soon as it hides.
pub const CHAT_BYTES: usize = 32 << 20;

/// How many more hidden chats, waiting on the person, keep their transcript
/// but no presentation. Their connections bound each one's size.
pub const WAITING: usize = 8;

thread_local! {
    static NEXT: Cell<u64> = const { Cell::new(1) };
    static DIRTY: Cell<bool> = const { Cell::new(false) };
}

/// The order a chat was hidden in; later hides are larger. Chats hidden
/// together, such as every pane of the channel a person left, share one
/// stamp until the budget is next applied, so they stay warm or go cold
/// together and a return never finds part of a channel still loading.
pub fn stamp() -> u64 {
    DIRTY.with(|dirty| dirty.set(true));
    NEXT.with(Cell::get)
}

/// Whether a stamp was given since the budget was last applied. Taking it
/// closes the current hide, so chats hidden after it are newer.
pub fn take_dirty() -> bool {
    let dirty = DIRTY.with(|dirty| dirty.replace(false));
    if dirty {
        NEXT.with(|next| next.set(next.get() + 1));
    }
    dirty
}

/// Which warm chats to release, given each one's hide stamp and retained
/// bytes: the positions of those outside the budget. Hides are kept from the
/// most recent back, each whole while it still fits. Only the most recent
/// hide, when it alone exceeds the budget, is kept in part.
pub fn over_budget(warm: &[(u64, usize)]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..warm.len()).collect();
    order.sort_unstable_by_key(|&index| (std::cmp::Reverse(warm[index].0), index));
    let (mut kept, mut bytes) = (0, 0usize);
    let mut released = Vec::new();
    for hide in order.chunk_by(|&a, &b| warm[a].0 == warm[b].0) {
        let size = hide
            .iter()
            .map(|&index| warm[index].1)
            .fold(0usize, usize::saturating_add);
        if kept + hide.len() <= CHATS && bytes.saturating_add(size) <= BYTES {
            kept += hide.len();
            bytes += size;
        } else if kept == 0 {
            for &index in hide {
                let size = warm[index].1;
                if kept < CHATS && bytes.saturating_add(size) <= BYTES {
                    kept += 1;
                    bytes += size;
                } else {
                    released.push(index);
                }
            }
        } else {
            released.extend_from_slice(hide);
        }
    }
    released
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_most_recently_hidden_chats_stay_warm_within_the_budget() {
        // Ten small chats hidden one at a time: the eight hidden last stay.
        let small: Vec<_> = (1..=10).map(|stamp| (stamp, 1 << 20)).collect();
        assert_eq!(over_budget(&small), [1, 0]);
        // Bytes bind before the count does: the newest chat is large, so
        // only it and the next one fit.
        let large = [(1, 40 << 20), (2, 40 << 20), (3, 40 << 20), (4, 50 << 20)];
        let mut released = over_budget(&large);
        released.sort_unstable();
        assert_eq!(released, [0, 1]);
        // A smaller older chat still fits beside newer ones that leave room.
        let mixed = [(1, 1 << 20), (2, 60 << 20), (3, 40 << 20)];
        assert_eq!(over_budget(&mixed), [1]);
        assert!(over_budget(&[]).is_empty());
    }

    #[test]
    fn chats_hidden_together_stay_warm_or_go_cold_together() {
        // Three channels of three panes, hidden in turn: the oldest channel
        // goes whole, rather than one pane of the middle one.
        let channels: Vec<_> = (1..=3)
            .flat_map(|stamp| std::iter::repeat_n((stamp, 1 << 20), 3))
            .collect();
        let mut released = over_budget(&channels);
        released.sort_unstable();
        assert_eq!(released, [0, 1, 2]);
        // A channel over the budget by itself keeps what fits of it.
        let crowded: Vec<_> = std::iter::repeat_n((1, 1 << 20), CHATS + 1).collect();
        assert_eq!(over_budget(&crowded), [CHATS]);
        // Hides stamped between applications of the budget are distinct.
        let first = stamp();
        assert_eq!(stamp(), first);
        assert!(take_dirty());
        assert!(stamp() > first);
        assert!(take_dirty());
    }
}
