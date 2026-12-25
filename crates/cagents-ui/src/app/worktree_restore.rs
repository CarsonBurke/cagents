//! Bringing back worktrees whose deletion saved what they held, from the notice
//! that said so. `cagents work restore` does the same from a terminal.
use super::notice_row::NoticeAction;
use super::worktree_deletion::{self, Saved};
use super::*;
use crate::device_service::WorktreeDeletionError as Unrestored;
use crate::work::{Restore, Restored};

mod finished;
pub(super) use finished::{Deletions, Finished, ask_finished_deletions};

/// A deleted worktree that can be made again with what it held.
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
        results: Vec<(Deleted, Result<Restored, Unrestored>)>,
        /// The worktrees that came back without the files setup copies.
        uncopied: Vec<PathBuf>,
    },
    /// The finished worktrees the daemon deleted lately; `None` from one that
    /// can't say.
    Listed(Option<crate::work::FinishedListing>),
}

/// Makes each worktree again, in turn. Blocks.
fn restore_each(
    deleted: Vec<Deleted>,
    mut ask: impl FnMut(Restore) -> Result<Option<Restored>, Unrestored>,
) -> Vec<(Deleted, Result<Restored, Unrestored>)> {
    deleted
        .into_iter()
        .map(|deleted| {
            let result = match &deleted.saved.refname {
                Some(snapshot) => ask(Restore {
                    project: deleted.repository.clone(),
                    snapshot: snapshot.clone(),
                })
                .and_then(|restored| restored.ok_or_else(|| Unrestored::Refused(OUTDATED.into()))),
                None => Err(Unrestored::Refused(
                    "The name of its snapshot was lost with the connection".into(),
                )),
            };
            (deleted, result)
        })
        .collect()
}

/// Which of the worktrees that came back setup copies files into. Blocks.
fn uncopied(results: &[(Deleted, Result<Restored, Unrestored>)]) -> Vec<PathBuf> {
    let cancellation = cagents::process::CancellationToken::new();
    results
        .iter()
        .filter_map(|(_, result)| Some(&result.as_ref().ok()?.path))
        .filter(|path| crate::worktree_setup::copies_files(path, &cancellation))
        .cloned()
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

/// Says that unsaved work comes back too, where any was saved.
fn with_work(deleted: &[Deleted]) -> &'static str {
    if deleted.iter().any(|deleted| deleted.saved.unsaved()) {
        " with the unsaved work"
    } else {
        ""
    }
}

/// What came back, what didn't, and what may still.
fn report(results: &[(Deleted, Result<Restored, Unrestored>)]) -> TransientNotice {
    let (mut back, mut failed, mut unanswered) = (Vec::new(), Vec::new(), Vec::new());
    let (mut reasons, mut notes) = (Vec::new(), Vec::new());
    for (deleted, result) in results {
        match result {
            Ok(restored) => {
                back.push(deleted.clone());
                let note = restored.note.as_ref();
                notes.extend(note.map(|note| format!("{}: {note}.", deleted.label)));
                // Said of one that is alone in the message itself.
                if results.len() > 1
                    && let Some(ignored) = &deleted.saved.ignored
                {
                    notes.push(format!(
                        "{}: its ignored files didn't come back: {ignored}.",
                        deleted.label
                    ));
                }
                continue;
            }
            Err(Unrestored::Unanswered(error)) => {
                unanswered.push(deleted.clone());
                reasons.push((deleted, error));
            }
            Err(Unrestored::Refused(error) | Unrestored::Unreachable(error)) => {
                failed.push(deleted.clone());
                reasons.push((deleted, error));
            }
        }
    }
    if reasons.is_empty() {
        // No snapshot has them, so they are to be made or copied again.
        let left_out = match &back[..] {
            [one] => one
                .saved
                .ignored
                .as_ref()
                .map(|ignored| format!(", but not its ignored files: {ignored}")),
            several => several
                .iter()
                .any(|deleted| deleted.saved.ignored.is_some())
                .then(|| ", but not their ignored files".to_owned()),
        };
        let mut notice = TransientNotice::success(
            Raised::Asked,
            format!(
                "Restored {}{}{}.",
                named(&back),
                with_work(&back),
                left_out.as_deref().unwrap_or_default()
            ),
        );
        if left_out.is_some() || !notes.is_empty() {
            notice = notice.until_dismissed();
        }
        return if notes.is_empty() {
            notice
        } else {
            notice.with_details(notes.join("\n"))
        };
    }
    let mut message = match (&back[..], &failed[..]) {
        ([], []) => String::new(),
        ([], failed) => format!("Couldn't restore {}.", named(failed)),
        (back, []) => format!("Restored {}.", named(back)),
        (back, failed) => format!("Restored {}, but not {}.", named(back), named(failed)),
    };
    if !unanswered.is_empty() {
        if !message.is_empty() {
            message.push(' ');
        }
        message.push_str(&format!(
            "No answer came for {}, which may still come back. Look there before you try again.",
            named(&unanswered)
        ));
    }
    let mut details: Vec<_> = reasons
        .into_iter()
        .map(|(deleted, reason)| {
            let reason = project_ui::sentence(reason);
            if results.len() > 1 {
                format!("{}: {reason}", deleted.label)
            } else {
                reason
            }
        })
        .chain(notes)
        .collect();
    failed.extend(unanswered);
    let mut notice = worktree_deletion::with_retrieval(
        TransientNotice::error(Raised::Asked, message),
        &saved(&failed),
    );
    details.extend(notice.details.take());
    notice.with_details(details.join("\n"))
}

/// Adds how to copy the files that setup copies into `worktrees` again.
fn with_copying(mut notice: TransientNotice, worktrees: &[PathBuf]) -> TransientNotice {
    if worktrees.is_empty() {
        return notice;
    }
    let lines = worktrees.iter().map(|worktree| {
        format!(
            "Files that setup copies aren't in it. To copy them, run cagents work setup prepare {}",
            cagents::process::shell_quote(&worktree.display().to_string())
        )
    });
    let details: Vec<_> = notice.details.take().into_iter().chain(lines).collect();
    notice.with_details(details.join("\n")).until_dismissed()
}

impl Cagents {
    /// Lets `notice`, which reports these deletions, undo them. It takes the
    /// place of an earlier notice that reported some of them, so no two offer
    /// the same worktree.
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
        let offers = &self.project_ui.restorable;
        let offer = offers
            .iter()
            .find(|(_, listed)| listed.iter().any(|listed| deleted.contains(listed)))
            .map_or_else(uuid::Uuid::new_v4, |(offer, _)| *offer);
        self.project_ui.restorable.insert(offer, deleted);
        notice.with_key(NoticeKey::WorktreeRestore(offer))
    }

    pub(super) fn worktree_restore_action(
        &self,
        offer: uuid::Uuid,
        id: String,
    ) -> Option<NoticeAction> {
        let deleted = self.project_ui.restorable.get(&offer)?;
        Some(NoticeAction::new(
            if deleted.len() > 1 {
                "Restore all"
            } else {
                "Restore"
            },
            format!("Restore {}{}", named(deleted), with_work(deleted)),
            id,
            Message::WorktreeRestore(Action::Restore(offer)),
        ))
    }

    pub(super) fn update_worktree_restore(&mut self, action: Action) -> Task<Message> {
        match action {
            Action::Restore(offer) => {
                // Out of reach until it is answered, so it runs once. Nor does
                // a deletion that ends meanwhile offer these again.
                let Some(deleted) = self.project_ui.restorable.remove(&offer) else {
                    return Task::none();
                };
                // It has been read, so it isn't said again after a restart.
                let key = Some(NoticeKey::WorktreeRestore(offer));
                let entry = self
                    .notices
                    .recent()
                    .find(|entry| entry.notice.key == key)
                    .map(|entry| entry.id);
                let read =
                    entry.map_or_else(Task::none, |entry| self.acknowledge_notices(Some(entry)));
                self.project_ui.finished.hand_over(offer);
                self.project_ui
                    .saved_work
                    .retain(|saved| !deleted.contains(saved));
                self.project_ui.deleted.retain(|gone| {
                    !deleted.iter().any(|deleted| {
                        deleted.project == gone.project
                            && deleted.label == gone.label
                            && deleted.saved.refname == gone.snapshot
                    })
                });
                self.status = Some(TransientNotice::progress(
                    Raised::Asked,
                    NoticeKey::WorktreeRestore(offer),
                    format!("Restoring {}…", named(&deleted)),
                ));
                let restore = cosmic::task::future(async move {
                    let asked = deleted.clone();
                    let (results, uncopied) = tokio::task::spawn_blocking(move || {
                        let results =
                            restore_each(asked, crate::device_service::request_worktree_restore);
                        let uncopied = uncopied(&results);
                        (results, uncopied)
                    })
                    .await
                    .unwrap_or_else(|error| {
                        let results = deleted
                            .into_iter()
                            .map(|deleted| {
                                (deleted, Err(Unrestored::Unanswered(error.to_string())))
                            })
                            .collect();
                        (results, Vec::new())
                    });
                    Message::WorktreeRestore(Action::Finished {
                        offer,
                        results,
                        uncopied,
                    })
                });
                Task::batch([read, restore])
            }
            Action::Listed(listed) => {
                if let Some(listed) = listed {
                    self.tell_finished_deletions(listed);
                }
                Task::none()
            }
            Action::Finished {
                offer,
                results,
                uncopied,
            } => {
                self.status = Some(
                    with_copying(report(&results), &uncopied)
                        .with_key(NoticeKey::WorktreeRestore(offer)),
                );
                let mut projects = HashMap::new();
                let mut failed = Vec::new();
                for (deleted, result) in results {
                    // One that failed or gave no answer may be there in part.
                    projects.insert(deleted.project, deleted.repository.clone());
                    if let Err(Unrestored::Refused(_) | Unrestored::Unreachable(_)) = result {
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
                            // Only GitHub knows of a merged pull request from
                            // a branch that is back.
                            self.refresh_ui.mark_stale(project);
                            self.relist_worktrees(project, repository, None)
                        }),
                )
            }
        }
    }
}

#[cfg(test)]
mod tests;
