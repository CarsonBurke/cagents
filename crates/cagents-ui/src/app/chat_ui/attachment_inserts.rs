use std::collections::{HashMap, HashSet};

use uuid::Uuid;

use super::attachment_draft::{Bookmark, Lease};
use crate::editor_history::TextChange;

/// The asynchronous inserts addressed to the current composer.
#[derive(Default)]
pub(super) struct Pending {
    jobs: HashMap<Uuid, Lease>,
    bookmarks: HashMap<Uuid, Bookmark>,
    order: Vec<Uuid>,
    transfers: AttachmentTransfers,
    image_saves: usize,
}

impl Pending {
    pub(super) fn register(&mut self, id: Uuid, lease: Lease, bookmark: Bookmark) {
        self.jobs.insert(id, lease);
        self.bookmarks.insert(id, bookmark);
        self.order.push(id);
    }

    pub(super) fn count(&self) -> usize {
        self.bookmarks.len()
    }

    pub(super) fn has_jobs(&self) -> bool {
        !self.jobs.is_empty()
    }

    pub(super) fn bookmark(&self, id: Uuid) -> Option<&Bookmark> {
        self.bookmarks.get(&id)
    }

    pub(super) fn bookmarks_mut(&mut self) -> &mut HashMap<Uuid, Bookmark> {
        &mut self.bookmarks
    }

    pub(super) fn track_edit(&mut self, change: &TextChange) {
        self.bookmarks
            .values_mut()
            .for_each(|bookmark| bookmark.changed(change));
    }

    pub(super) fn track_insert(&mut self, change: &TextChange, earlier: &HashSet<Uuid>) {
        for (id, bookmark) in &mut self.bookmarks {
            // Equal collapsed anchors follow initiation order even when
            // workers finish out of order.
            let later_at_start = !earlier.contains(id)
                && bookmark.cursor.selection.is_none()
                && bookmark.cursor.position == change.start;
            bookmark.changed(change);
            if later_at_start && bookmark.valid {
                bookmark.cursor.position = change.inserted_end();
            }
        }
    }

    pub(super) fn invalidate(&mut self) {
        for bookmark in self.bookmarks.values_mut() {
            bookmark.valid = false;
        }
        self.jobs.clear();
    }

    pub(super) fn cancel_invalid(&mut self) {
        self.jobs.retain(|id, _| {
            self.bookmarks
                .get(id)
                .is_some_and(|bookmark| bookmark.valid)
        });
    }

    fn remove(&mut self, id: Uuid) -> Option<Bookmark> {
        self.order.retain(|other| *other != id);
        self.jobs.remove(&id);
        self.bookmarks.remove(&id)
    }

    pub(super) fn finish(&mut self, id: Uuid) -> Option<(Bookmark, HashSet<Uuid>)> {
        let earlier = self
            .order
            .iter()
            .copied()
            .take_while(|other| *other != id)
            .collect();
        let bookmark = self.remove(id);
        let pending = self.count();
        if let Some(bookmark) = bookmark {
            self.transfers.settle(id, pending);
            Some((bookmark, earlier))
        } else {
            self.transfers.forget(id, pending);
            None
        }
    }

    pub(super) fn cancel(&mut self, id: Uuid) -> bool {
        if self.remove(id).is_none() {
            return false;
        }
        self.transfers.forget(id, self.count());
        true
    }

    pub(super) fn report(&mut self, id: Uuid, received: u64, total: u64) {
        if self.bookmarks.contains_key(&id) {
            self.transfers.report(id, received, total);
        }
    }

    pub(super) fn percent(&self) -> Option<u64> {
        self.transfers.percent()
    }

    pub(super) fn image_saves(&self) -> usize {
        self.image_saves
    }

    pub(super) fn start_image_save(&mut self) {
        self.image_saves += 1;
    }

    pub(super) fn finish_image_save(&mut self, id: Uuid) -> bool {
        if !self.bookmarks.contains_key(&id) {
            return false;
        }
        self.image_saves = self.image_saves.saturating_sub(1);
        true
    }

    #[cfg(test)]
    pub(super) fn ticket(&self, id: Uuid) -> Option<super::attachment_draft::Ticket> {
        self.jobs.get(&id).map(|lease| lease.ticket(id))
    }

    #[cfg(test)]
    pub(super) fn bookmarks(&self) -> &HashMap<Uuid, Bookmark> {
        &self.bookmarks
    }

    #[cfg(test)]
    pub(super) fn order(&self) -> &[Uuid] {
        &self.order
    }

    #[cfg(test)]
    pub(super) fn transfers(&mut self) -> &mut AttachmentTransfers {
        &mut self.transfers
    }
}

/// How far a device window's loading attachments have reached the device,
/// shown as one share of their bytes.
#[derive(Default)]
pub(super) struct AttachmentTransfers {
    /// Bytes the device holds of each, of how many.
    sent: HashMap<Uuid, (u64, u64)>,
    /// The share last shown. A transfer that starts while others still run
    /// adds bytes to send; the caption holds its share rather than fall
    /// back, until the bytes sent catch up. A cancelled one leaves it.
    shown: u64,
}

impl AttachmentTransfers {
    pub(super) fn report(&mut self, id: Uuid, received: u64, total: u64) {
        // An image that starts after the others arrived begins a new share,
        // rather than add to one already shown whole.
        if !self.sent.contains_key(&id) && self.sent.values().all(|(r, t)| r >= t) {
            self.clear();
        }
        self.sent.insert(id, (received, total));
        self.show();
    }

    /// A sent image counts as whole until every image loading beside it
    /// settles.
    fn settle(&mut self, id: Uuid, pending: usize) {
        if let Some((received, total)) = self.sent.get_mut(&id) {
            *received = *total;
        }
        self.show();
        self.end_unless(pending);
    }

    /// A cancelled image no longer belongs to what is being sent.
    pub(super) fn forget(&mut self, id: Uuid, pending: usize) {
        self.sent.remove(&id);
        self.shown = 0;
        self.show();
        self.end_unless(pending);
    }

    fn clear(&mut self) {
        *self = Self::default();
    }

    #[cfg(test)]
    pub(super) fn is_empty(&self) -> bool {
        self.sent.is_empty()
    }

    fn end_unless(&mut self, pending: usize) {
        if pending == 0 || self.sent.is_empty() {
            self.clear();
        }
    }

    fn show(&mut self) {
        let (received, total) =
            self.sent
                .values()
                .fold((0u64, 0u64), |(r, t), (received, total)| {
                    (
                        r.saturating_add(*received.min(total)),
                        t.saturating_add(*total),
                    )
                });
        let percent = (received.saturating_mul(100))
            .checked_div(total)
            .unwrap_or(0);
        self.shown = self.shown.max(percent);
    }

    pub(super) fn percent(&self) -> Option<u64> {
        (!self.sent.is_empty()).then_some(self.shown)
    }
}
