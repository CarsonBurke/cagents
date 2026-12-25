//! Tells the person, once in each window, of the finished worktrees the daemon
//! deleted by itself, with the way to bring them back.
use super::*;
use crate::{device_service::request_finished_deletions, work::FinishedDeletion};

/// Names listed before "and N more".
const NAMED: usize = 10;

/// What this window has told of them.
#[derive(Debug, Default)]
pub(in crate::app) struct Finished {
    /// When the newest one the person has seen was deleted. `None` until a new
    /// window has its first list: what went before it isn't news there.
    pub(in crate::app) seen_ms: Option<u64>,
    /// The offer of the latest notice, and when the newest it names was deleted.
    told: Option<(uuid::Uuid, u64)>,
}

impl Finished {
    /// Whether the person has seen the notice under `key`. `None` for one that
    /// doesn't tell of these.
    pub(in crate::app) fn seen(&self, key: Option<&NoticeKey>) -> Option<bool> {
        let (offer, until) = self.told?;
        (key == Some(&NoticeKey::WorktreeRestore(offer))).then_some(self.seen_ms >= Some(until))
    }

    /// Records that the person saw the notice under `key`. Whether that is new.
    pub(in crate::app) fn see(&mut self, key: Option<&NoticeKey>) -> bool {
        let new = self.seen(key) == Some(false);
        if new {
            self.seen_ms = self.told.map(|(_, until)| until);
        }
        new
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
    details.push("Restore brings back everything but ignored files, such as build output.".into());
    if deleted.len() > 1 {
        details.push(format!(
            "To bring back only some, find them with {} work snapshots.",
            worktree_deletion::program()
        ));
    }
    TransientNotice::success(Raised::Background, message)
        .with_details(details.join("\n"))
        .until_dismissed()
}

impl Cagents {
    /// Tells of those in `listed` the person hasn't seen, in one notice, which
    /// a later deletion joins until it is seen.
    pub(super) fn tell_finished_deletions(&mut self, listed: Vec<FinishedDeletion>) {
        let latest = listed.iter().map(|one| one.at_unix_ms).max().unwrap_or(0);
        let finished = &mut self.project_ui.finished;
        let seen = *finished.seen_ms.get_or_insert(latest);
        let told = finished.told.filter(|(_, until)| *until > seen);
        let deleted: Vec<_> = listed
            .into_iter()
            .filter(|one| one.at_unix_ms > seen)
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
        if deleted.is_empty() {
            return;
        }
        let offer = told.map_or_else(uuid::Uuid::new_v4, |(offer, _)| offer);
        if self.project_ui.restorable.get(&offer) == Some(&deleted) {
            return;
        }
        let notice = report(&deleted).with_key(NoticeKey::WorktreeRestore(offer));
        self.project_ui.restorable.insert(offer, deleted);
        self.project_ui.finished.told = Some((offer, latest));
        self.report_notice(notice);
    }
}

#[cfg(test)]
mod tests;
