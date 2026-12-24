//! Bringing back worktrees whose deletion saved unsaved work, from the notice
//! that said so. `cagents work restore` does the same from a terminal.
use super::notice_row::NoticeAction;
use super::worktree_deletion::{self, Saved};
use super::*;
use crate::work::{Restore, Restored};

/// A deleted worktree that can be made again with its unsaved work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Deleted {
    pub(super) project: ProjectId,
    pub(super) repository: PathBuf,
    pub(super) label: String,
    pub(super) saved: Saved,
}

/// What each of `deleted` had saved, by its name.
pub(super) fn saved(deleted: &[Deleted]) -> Vec<(String, Saved)> {
    deleted
        .iter()
        .map(|deleted| (deleted.label.clone(), deleted.saved.clone()))
        .collect()
}

/// The deletions reported by each notice that offers to undo them.
pub(super) type Offers = HashMap<uuid::Uuid, Vec<Deleted>>;

#[derive(Debug, Clone)]
pub enum Action {
    /// Brings back every worktree the notice names.
    Restore(uuid::Uuid),
    Finished {
        offer: uuid::Uuid,
        results: Vec<(Deleted, Result<Restored, String>)>,
    },
}

/// Makes each worktree again, in turn. Blocks.
fn restore_each(
    deleted: Vec<Deleted>,
    mut ask: impl FnMut(Restore) -> Result<Option<Restored>, String>,
) -> Vec<(Deleted, Result<Restored, String>)> {
    deleted
        .into_iter()
        .map(|deleted| {
            let result = match &deleted.saved.refname {
                Some(snapshot) => ask(Restore {
                    project: deleted.repository.clone(),
                    snapshot: snapshot.clone(),
                })
                .and_then(|restored| restored.ok_or_else(|| OUTDATED.to_owned())),
                None => Err("The name of its snapshot was lost with the connection".into()),
            };
            (deleted, result)
        })
        .collect()
}

const OUTDATED: &str = "cagents' background service is older than this window. Restart it, then \
     try again";

fn named(deleted: &[Deleted]) -> String {
    match deleted {
        [one] => one.label.clone(),
        several => format!("{} worktrees", several.len()),
    }
}

/// What came back, and what didn't.
fn report(results: &[(Deleted, Result<Restored, String>)]) -> TransientNotice {
    let mut back = Vec::new();
    let mut details = Vec::new();
    let mut failed = Vec::new();
    let mut reasons = Vec::new();
    for (deleted, result) in results {
        match result {
            Ok(restored) => {
                back.push(deleted.clone());
                details.extend(
                    restored
                        .note
                        .as_ref()
                        .map(|note| format!("{}: {note}.", deleted.label)),
                );
            }
            Err(error) => {
                failed.push(deleted.clone());
                reasons.push(format!("{}: {error}", deleted.label));
            }
        }
    }
    if failed.is_empty() {
        let notice = TransientNotice::success(
            Raised::Asked,
            format!("Restored {} with the unsaved work.", named(&back)),
        );
        return if details.is_empty() {
            notice
        } else {
            notice.with_details(details.join("\n")).until_dismissed()
        };
    }
    let message = match &reasons[..] {
        [_] if back.is_empty() => format!("Couldn't restore {}.", reasons[0]),
        _ if back.is_empty() => format!("Couldn't restore {}.", named(&failed)),
        _ => format!("Restored {}, but not {}.", named(&back), named(&failed)),
    };
    if results.len() > 1 {
        details.splice(0..0, reasons.into_iter().map(|reason| format!("{reason}.")));
    }
    let mut notice = worktree_deletion::with_retrieval(
        TransientNotice::error(Raised::Asked, message),
        &saved(&failed),
    );
    details.extend(notice.details.take());
    if !details.is_empty() {
        notice = notice.with_details(details.join("\n"));
    }
    notice
}

impl Cagents {
    /// Lets `notice`, which reports these deletions, undo them.
    pub(super) fn offer_worktree_restore(
        &mut self,
        notice: TransientNotice,
        deleted: Vec<Deleted>,
    ) -> TransientNotice {
        let deleted: Vec<_> = deleted
            .into_iter()
            .filter(|deleted| deleted.saved.refname.is_some())
            .collect();
        if deleted.is_empty() {
            return notice;
        }
        let offer = uuid::Uuid::new_v4();
        self.project_ui.restorable.insert(offer, deleted);
        notice.with_key(NoticeKey::WorktreeRestore(offer))
    }

    pub(super) fn worktree_restore_action(
        &self,
        offer: uuid::Uuid,
        id: String,
    ) -> Option<NoticeAction> {
        let deleted = self.project_ui.restorable.get(&offer)?;
        if deleted.is_empty() {
            return None;
        }
        Some(NoticeAction::new(
            if deleted.len() > 1 {
                "Restore all"
            } else {
                "Restore"
            },
            format!("Restore {} with the unsaved work", named(deleted)),
            id,
            Message::WorktreeRestore(Action::Restore(offer)),
        ))
    }

    pub(super) fn update_worktree_restore(&mut self, action: Action) -> Task<Message> {
        match action {
            Action::Restore(offer) => {
                // Out of reach until it is answered, so it runs once.
                let deleted = self.project_ui.restorable.remove(&offer);
                let Some(deleted) = deleted.filter(|deleted| !deleted.is_empty()) else {
                    return Task::none();
                };
                self.status = Some(TransientNotice::progress(
                    Raised::Asked,
                    NoticeKey::WorktreeRestore(offer),
                    format!("Restoring {}…", named(&deleted)),
                ));
                cosmic::task::future(async move {
                    let asked = deleted.clone();
                    let results = tokio::task::spawn_blocking(move || {
                        restore_each(asked, crate::device_service::request_worktree_restore)
                    })
                    .await
                    .unwrap_or_else(|error| {
                        deleted
                            .into_iter()
                            .map(|deleted| (deleted, Err(error.to_string())))
                            .collect()
                    });
                    Message::WorktreeRestore(Action::Finished { offer, results })
                })
            }
            Action::Finished { offer, results } => {
                self.status = Some(report(&results).with_key(NoticeKey::WorktreeRestore(offer)));
                let mut projects = HashMap::new();
                let mut failed = Vec::new();
                for (deleted, result) in results {
                    if result.is_ok() {
                        // Another notice may name this one too, and a later
                        // deletion no longer has it to report.
                        let others = self.project_ui.restorable.values_mut();
                        for listed in others.chain([&mut self.project_ui.saved_work]) {
                            listed.retain(|listed| *listed != deleted);
                        }
                        projects.insert(deleted.project, deleted.repository);
                    } else {
                        failed.push(deleted);
                    }
                }
                if !failed.is_empty() {
                    self.project_ui.restorable.insert(offer, failed);
                }
                Task::batch(
                    projects
                        .into_iter()
                        .filter(|(project, _)| self.sidebar_model.project(*project).is_some())
                        .collect::<Vec<_>>()
                        .into_iter()
                        .map(|(project, repository)| {
                            self.repository_load_task(repository, Some(project), false)
                        }),
                )
            }
        }
    }
}

#[cfg(test)]
mod tests;
