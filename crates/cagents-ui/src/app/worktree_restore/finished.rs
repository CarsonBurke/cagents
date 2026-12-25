//! Tells the person, once in each window, of the finished worktrees the daemon
//! deleted by itself, with the way to bring them back.
use super::*;
use crate::{
    device_service::request_finished_deletions,
    work::{DAY_MS, FinishedDeletion, FinishedDeletions, FinishedListing},
};

/// The most that one notice names, and brings back in one go.
const NAMED: usize = 10;

/// How long a deletion the person has seen is remembered. The daemon lists
/// none for longer, by a clock that may be another computer's.
const REMEMBERED_MS: u64 = FinishedDeletions::NEWS_MS + 2 * DAY_MS;

/// When each was deleted, by the snapshot that records it.
pub(in crate::app) type Deletions = BTreeMap<String, u64>;

fn named(listed: &[FinishedDeletion]) -> Deletions {
    listed
        .iter()
        .map(|one| (one.snapshot.clone(), one.at_unix_ms))
        .collect()
}

/// What this window has told of them.
#[derive(Debug, Default)]
pub(in crate::app) struct Finished {
    /// Those the person has seen. One by one, as a project that can't be read
    /// for a while leaves out its own. `None` until a new window has its first
    /// list: what went before it isn't news there.
    pub(in crate::app) known: Option<Deletions>,
    /// The notices about some that are still gone. The person has seen all but
    /// the last one, if that.
    told: Vec<Told>,
}

#[derive(Debug)]
struct Told {
    offer: uuid::Uuid,
    deletions: Vec<FinishedDeletion>,
    seen: bool,
}

impl Finished {
    /// Whether the person has seen the notice under `key`. `None` for one that
    /// doesn't tell of these.
    pub(in crate::app) fn seen(&self, key: Option<&NoticeKey>) -> Option<bool> {
        let Some(NoticeKey::WorktreeRestore(offer)) = key else {
            return None;
        };
        self.told
            .iter()
            .find(|told| told.offer == *offer)
            .map(|told| told.seen)
    }

    /// Records that the person saw the notice under `key`. Whether that is new.
    pub(in crate::app) fn see(&mut self, key: Option<&NoticeKey>) -> bool {
        let Some(NoticeKey::WorktreeRestore(offer)) = key else {
            return false;
        };
        let Some(told) = self
            .told
            .iter_mut()
            .find(|told| told.offer == *offer && !told.seen)
        else {
            return false;
        };
        told.seen = true;
        self.known
            .get_or_insert_default()
            .extend(named(&told.deletions));
        true
    }

    /// Whether a notice tells of any, which may come back by other means.
    pub(in crate::app) fn is_told(&self) -> bool {
        !self.told.is_empty()
    }

    /// Leaves the notice of `offer` to say how restoring them goes.
    pub(super) fn hand_over(&mut self, offer: uuid::Uuid) {
        self.told.retain(|told| told.offer != offer);
    }

    /// The offers of the notices that `listing` has nothing of any more, which
    /// are to go. What it couldn't read may still be gone.
    fn withdrawn(&mut self, listing: &FinishedListing) -> Vec<uuid::Uuid> {
        let listed = named(&listing.deletions);
        let (left, over): (Vec<_>, Vec<_>) =
            std::mem::take(&mut self.told)
                .into_iter()
                .partition(|told| {
                    told.deletions.iter().any(|one| {
                        listed.contains_key(&one.snapshot) || listing.unread.contains(&one.project)
                    })
                });
        self.told = left;
        over.into_iter().map(|told| told.offer).collect()
    }

    /// Those in `listing` that the person hasn't seen, with what the notice
    /// they join tells of projects that couldn't be read. Forgets what is too
    /// old to be listed again.
    fn news(&mut self, listing: FinishedListing, now_ms: u64) -> Vec<FinishedDeletion> {
        let FinishedListing {
            deletions: mut news,
            unread,
        } = listing;
        let listed = named(&news);
        let known = self.known.get_or_insert_with(|| listed.clone());
        known.retain(|name, at| {
            listed.contains_key(name) || at.saturating_add(REMEMBERED_MS) >= now_ms
        });
        news.retain(|one| !known.contains_key(&one.snapshot));
        if let Some(unseen) = self.told.last().filter(|told| !told.seen) {
            let hidden = unseen
                .deletions
                .iter()
                .filter(|one| unread.contains(&one.project));
            news.extend(hidden.cloned());
        }
        news
    }
}

/// Asks the daemon which finished worktrees it deleted lately.
pub(in crate::app) fn ask_finished_deletions() -> Task<Message> {
    cosmic::task::future(async {
        let listed = tokio::task::spawn_blocking(request_finished_deletions)
            .await
            .unwrap_or_else(|error| Err(error.to_string()))
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "could not ask which finished worktrees were deleted");
                None
            });
        Message::WorktreeRestore(Action::Listed(listed))
    })
}

fn report(deleted: &[Deleted]) -> TransientNotice {
    let message = match deleted {
        [one] => format!(
            "Deleted finished worktree {}. Its branch is kept.",
            one.label
        ),
        several => format!(
            "Deleted {} finished worktrees. Their branches are kept.",
            several.len()
        ),
    };
    let mut details = Vec::new();
    if deleted.len() > 1 {
        details.extend(deleted.iter().take(NAMED).map(|one| one.label.clone()));
        if deleted.len() > NAMED {
            details.push(format!("and {} more", deleted.len() - NAMED));
        }
    }
    if deleted.len() > NAMED {
        let program = worktree_deletion::program();
        details.push(format!(
            "To bring one back, find its snapshot with {program} work snapshots, then run {program} work restore SNAPSHOT. Ignored files, such as build output, don't come back."
        ));
    } else {
        details
            .push("Restore brings back everything but ignored files, such as build output.".into());
        if deleted.len() > 1 {
            details.push(format!(
                "To bring back only some, find them with {} work snapshots.",
                worktree_deletion::program()
            ));
        }
    }
    TransientNotice::success(Raised::Background, message)
        .with_details(details.join("\n"))
        .until_dismissed()
}

impl Cagents {
    /// Tells of those in `listing` the person hasn't seen, in one notice, which
    /// a later deletion joins until it is seen. A notice goes once all it
    /// tells of are back, such as from another window.
    pub(super) fn tell_finished_deletions(&mut self, listing: FinishedListing) {
        let finished = &mut self.project_ui.finished;
        for offer in finished.withdrawn(&listing) {
            self.project_ui.restorable.remove(&offer);
            self.notices.resolve(NoticeKey::WorktreeRestore(offer));
        }
        let news = finished.news(listing, unix_ms());
        if news.is_empty() {
            return;
        }
        let deleted: Vec<_> = news
            .iter()
            .cloned()
            .map(|one| Deleted {
                // One this window doesn't show has no row to read again.
                project: self
                    .sidebar_model
                    .projects
                    .iter()
                    .find(|project| project.repository == one.project)
                    .map_or(ProjectId::from_uuid(uuid::Uuid::nil()), |project| {
                        project.id
                    }),
                label: checkout_name(&one.path).into_owned(),
                repository: one.project,
                saved: Saved::finished(one.snapshot),
            })
            .collect();
        let unseen = finished.told.pop_if(|told| !told.seen);
        let offer = unseen
            .as_ref()
            .map_or_else(uuid::Uuid::new_v4, |told| told.offer);
        let is_told = unseen.is_some_and(|told| named(&told.deletions) == named(&news))
            && self.notices.has(NoticeKey::WorktreeRestore(offer));
        finished.told.push(Told {
            offer,
            deletions: news,
            seen: false,
        });
        let notice = report(&deleted).with_key(NoticeKey::WorktreeRestore(offer));
        // So many are nobody's one click.
        if deleted.len() > NAMED {
            self.project_ui.restorable.remove(&offer);
        } else {
            self.project_ui.restorable.insert(offer, deleted);
        }
        if !is_told {
            self.report_notice(notice);
        }
    }
}

#[cfg(test)]
mod tests;
