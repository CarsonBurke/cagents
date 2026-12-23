//! Creations a device runs: they outlive this window and its link, so a lost
//! connection leaves the row in place until the device says how it went.

use super::*;
use crate::{device_service::Unanswered, worktree_creation::Operation};

/// Before following a creation again. The link has just come back, and what
/// broke it may do so again.
const SETTLE: Duration = Duration::from_secs(2);

/// What a row says while its device is out of reach.
pub(super) fn lost_detail(cancelling: bool) -> String {
    let device = crate::device::selected().map_or("The device", |device| device.name.as_str());
    if cancelling {
        format!("Lost the connection. This is cancelled once {device} answers.")
    } else {
        format!("Lost the connection. {device} carries on, and this updates once it answers.")
    }
}

/// Passes each stage on to the operation's row.
pub(super) fn reporter(
    operation: OperationId,
    generation: u64,
    sender: async_channel::Sender<WorktreeProgressEvent>,
) -> impl FnMut(WorktreeProgressStage) {
    move |stage| {
        let _ = sender.try_send(WorktreeProgressEvent {
            operation_id: operation,
            generation,
            stage,
        });
    }
}

/// Runs `follow` on a worker, after `delay`, until the creation ends or the
/// device is lost.
pub(super) fn run(
    operation: OperationId,
    generation: u64,
    delay: Duration,
    follow: impl FnOnce() -> Result<WorktreeOperationReport, Unanswered> + Send + 'static,
) -> Task<Message> {
    cosmic::task::future(async move {
        tokio::time::sleep(delay).await;
        let result = tokio::task::spawn_blocking(follow)
            .await
            .unwrap_or_else(|error| Err(Unanswered::Unreached(error.to_string())));
        match result {
            Err(Unanswered::Unreached(reason)) => Message::DeviceWorktreeLost {
                operation,
                generation,
                reason,
            },
            result => Message::WorktreeOperationFinished {
                operation,
                generation,
                result: result.map(Box::new).map_err(String::from),
            },
        }
    })
}

impl Cagents {
    /// The device running `id` stopped answering. Its project is read again,
    /// which either answers or marks the project as out of reach, and both
    /// end in [`Self::catch_up_device_creations`].
    pub(in crate::app) fn lose_device_worktree(
        &mut self,
        id: OperationId,
        generation: u64,
        reason: &str,
    ) -> Task<Message> {
        let Some(operation) = self
            .worktree_operations
            .get_mut(&id)
            .filter(|operation| operation.generation == generation && !operation.finished)
        else {
            return Task::none();
        };
        tracing::warn!(%reason, "stopped following a worktree creation on the device");
        operation.lost = true;
        operation.token = None;
        operation.receiver = None;
        operation.detail = lost_detail(operation.termination_requested);
        let project = operation.project;
        let repository = operation.repository().map(Path::to_path_buf);
        self.sync_worktree_operation_rows();
        let Some(repository) = self
            .sidebar_model
            .project(project)
            .map(|project| project.repository.clone())
            .or(repository)
        else {
            return Task::none();
        };
        self.repository_load_task(repository, Some(project), false)
    }

    /// The device answered: follows again what was lost, and the first time,
    /// asks what its journal has.
    pub(in crate::app) fn catch_up_device_creations(&mut self) -> Task<Message> {
        let mut tasks = Vec::new();
        if !std::mem::replace(&mut self.device_ui.creations_listed, true) {
            tasks.push(cosmic::task::future(async {
                Message::DeviceWorktreesListed(
                    tokio::task::spawn_blocking(crate::worktree_creation::device_operations)
                        .await
                        .unwrap_or_else(|error| Err(Unanswered::Unreached(error.to_string()))),
                )
            }));
        }
        let lost: Vec<_> = self
            .worktree_operations
            .iter()
            .filter(|(_, operation)| operation.lost && !operation.finished)
            .map(|(&id, _)| id)
            .collect();
        tasks.extend(lost.into_iter().map(|id| self.follow_device_worktree(id)));
        self.sync_worktree_operation_rows();
        Task::batch(tasks)
    }

    fn follow_device_worktree(&mut self, id: OperationId) -> Task<Message> {
        let Some(operation) = self.worktree_operations.get_mut(&id) else {
            return Task::none();
        };
        let Some(request) = operation.request.clone() else {
            return Task::none();
        };
        let generation = operation.generation;
        let token = CancellationToken::new();
        let (sender, receiver) = async_channel::bounded(8);
        operation.lost = false;
        operation.stage = None;
        operation.detail = "Checking how far it got".into();
        operation.token = Some(token.clone());
        operation.receiver = Some(receiver);
        // Asked for before the connection was lost: the device may not have
        // heard it.
        if operation.termination_requested {
            token.cancel();
        }
        run(id, generation, SETTLE, move || {
            crate::worktree_creation::follow_on_device(
                &request,
                generation,
                &token,
                reporter(id, generation, sender),
            )
        })
    }

    pub(in crate::app) fn restore_device_worktrees(
        &mut self,
        result: Result<Vec<Operation>, Unanswered>,
    ) -> Task<Message> {
        let operations = match result {
            Ok(operations) => operations,
            // It creates none of these.
            Err(Unanswered::Outdated(_)) => return Task::none(),
            Err(error) => {
                tracing::warn!(%error, "the device didn't list its worktree creations");
                self.device_ui.creations_listed = false;
                return Task::none();
            }
        };
        let mut finished = Vec::new();
        let mut followed = Vec::new();
        for operation in operations {
            let (request, generation, stage) = match operation {
                Operation::Finished(report) => {
                    finished.push(*report);
                    continue;
                }
                Operation::Running {
                    request,
                    generation,
                    stage,
                } => (*request, generation, stage),
            };
            let id = request.operation_id;
            let project = self.project_creating_in(&request.repository);
            let (Some(project), std::collections::hash_map::Entry::Vacant(entry)) =
                (project, self.worktree_operations.entry(id))
            else {
                continue;
            };
            entry.insert(ActiveWorktreeOperation {
                project,
                generation,
                label: worktree_operation_label(Some(&request)),
                request: Some(request),
                token: None,
                receiver: None,
                stage,
                started: Instant::now(),
                completed_elapsed: None,
                restored: false,
                termination_requested: false,
                finished: false,
                detail: String::new(),
                created_worktree: None,
                state: None,
                draft: None,
                lost: false,
                elsewhere: true,
            });
            followed.push(self.follow_device_worktree(id));
        }
        followed.push(self.restore_worktree_operations(Ok(finished)));
        Task::batch(followed)
    }
}
