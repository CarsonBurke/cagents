//! Creations a device runs: they outlive this window and its link, so a lost
//! connection leaves the row in place until the device says how it went.

use super::*;
use crate::{device_service::Unanswered, worktree_creation::Operation};

/// Before following a creation again. The link has just come back, and what
/// broke it may do so again.
const SETTLE: Duration = Duration::from_secs(2);

/// The longest it is put off while the link keeps breaking: 64 seconds.
const MAX_DOUBLINGS: u32 = 5;

/// How soon the device is asked again what else is being created there.
/// Every project it lists is an occasion to, and they come in bursts.
const RELIST: Duration = Duration::from_secs(60);

/// How long the window that started a creation has to set the worktree up
/// before another that saw it finish offers to.
const SETUP_GRACE: Duration = Duration::from_secs(15);

/// What this window knows of the creations its device runs for any window.
#[derive(Debug, Default)]
pub(in crate::app) struct DeviceCreations {
    /// The device has listed all it remembers, not only what still runs.
    listed: bool,
    asking: bool,
    asked_at: Option<Instant>,
    /// Repositories it named that no project here has. Opening one is a
    /// reason to ask for everything again.
    unplaced: HashSet<PathBuf>,
    /// Creations the user is done with here, which the device still lists.
    forgotten: HashSet<OperationId>,
    /// Setups this window has dealt with: it offered them, asked the device
    /// for them, or made another worktree in their place.
    seen_setups: HashSet<OperationId>,
}

impl DeviceCreations {
    /// Whether this window deals with the setup of `operation` only now.
    pub(super) fn see_setup(&mut self, operation: OperationId) -> bool {
        self.seen_setups.insert(operation)
    }

    /// If the device still has that setup, it is offered once more.
    pub(in crate::app) fn setup_failed(&mut self, operation: OperationId) {
        self.seen_setups.remove(&operation);
    }

    pub(super) fn forget(&mut self, operation: OperationId) {
        self.forgotten.insert(operation);
    }

    /// Whether to ask the device, and if so, whether for everything.
    fn ask(&mut self, now: Instant, reconnected: bool, placed: bool) -> Option<bool> {
        let settled = !self.listed || placed;
        let due = self
            .asked_at
            .is_none_or(|asked| now.saturating_duration_since(asked) >= RELIST);
        if self.asking || !(due || reconnected || placed) {
            return None;
        }
        self.asking = true;
        self.asked_at = Some(now);
        Some(settled)
    }
}

/// What a row says while its device is out of reach.
pub(super) fn lost_detail(taken_on: bool, cancelling: bool) -> String {
    let device = crate::device::selected().map_or("The device", |device| device.name.as_str());
    if cancelling {
        format!("Lost the connection. This is cancelled once {device} answers.")
    } else if taken_on {
        format!("Lost the connection. {device} carries on, and this updates once it answers.")
    } else {
        format!("Lost the connection. This updates once {device} answers.")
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
        operation.losses += 1;
        operation.token = None;
        operation.receiver = None;
        operation.detail = lost_detail(operation.taken_on, operation.termination_requested);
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

    /// The device answered: follows again what was lost, and asks what else
    /// is being created there, at first with all that its journal has.
    pub(in crate::app) fn catch_up_device_creations(&mut self, reconnected: bool) -> Task<Message> {
        let mut tasks = Vec::new();
        let placed = self
            .device_ui
            .creations
            .unplaced
            .iter()
            .any(|repository| self.project_creating_in(repository).is_some());
        if let Some(settled) = self
            .device_ui
            .creations
            .ask(Instant::now(), reconnected, placed)
        {
            tasks.push(cosmic::task::future(async move {
                Message::DeviceWorktreesListed {
                    settled,
                    result: tokio::task::spawn_blocking(move || {
                        crate::worktree_creation::device_operations(settled)
                    })
                    .await
                    .unwrap_or_else(|error| Err(Unanswered::Unreached(error.to_string()))),
                }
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
        let delay = SETTLE * (1 << operation.losses.saturating_sub(1).min(MAX_DOUBLINGS));
        run(id, generation, delay, move || {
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
        settled: bool,
        result: Result<Vec<Operation>, Unanswered>,
    ) -> Task<Message> {
        self.device_ui.creations.asking = false;
        let operations = match result {
            Ok(operations) => operations,
            // It creates none of these.
            Err(Unanswered::Outdated(_)) => return Task::none(),
            Err(error) => {
                tracing::warn!(%error, "the device didn't list its worktree creations");
                return Task::none();
            }
        };
        if settled {
            self.device_ui.creations.listed = true;
            self.device_ui.creations.unplaced.clear();
        }
        let mut finished = Vec::new();
        let mut waiting = Vec::new();
        let mut followed = Vec::new();
        for operation in operations {
            let (id, repository) = match &operation {
                Operation::Finished { report, .. } => (
                    report.operation_id,
                    report.request.as_ref().map(|request| &request.repository),
                ),
                Operation::Running { request, .. } => {
                    (request.operation_id, Some(&request.repository))
                }
            };
            if self.device_ui.creations.forgotten.contains(&id) {
                continue;
            }
            if let Some(repository) = repository
                && self.project_creating_in(repository).is_none()
            {
                self.device_ui.creations.unplaced.insert(repository.clone());
                continue;
            }
            let (request, generation, stage) = match operation {
                Operation::Finished {
                    report,
                    setup_waits,
                } => {
                    if setup_waits {
                        waiting.push(id);
                    }
                    finished.push(*report);
                    continue;
                }
                Operation::Running {
                    request,
                    generation,
                    stage,
                } => (*request, generation, stage),
            };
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
                listed: false,
                termination_requested: false,
                finished: false,
                detail: String::new(),
                created_worktree: None,
                state: None,
                draft: None,
                lost: false,
                losses: 0,
                taken_on: true,
                elsewhere: true,
                setup_waits: false,
                ready_setup: false,
                setup_chosen: false,
                outdated_origin: None,
            });
            followed.push(self.follow_device_worktree(id));
        }
        followed.push(self.restore_worktree_operations(Ok(finished)));
        self.offer_waiting_setups(&waiting);
        Task::batch(followed)
    }

    /// Offers the setups the device lists as `waiting` whose window seems
    /// gone, and withdraws the offers of those another window has run since.
    /// The device hands each out once, so of two windows only one runs it.
    fn offer_waiting_setups(&mut self, waiting: &[OperationId]) {
        let ran: Vec<_> = self
            .worktree_operations
            .iter()
            .filter(|&(&id, operation)| {
                operation.setup_waits
                    && !waiting.contains(&id)
                    && self.notice_stands(NoticeKey::WorktreeSetup(id))
            })
            .map(|(&id, _)| id)
            .collect();
        for id in ran {
            if let Some(operation) = self.worktree_operations.get_mut(&id) {
                operation.setup_waits = false;
            }
            self.device_ui.creations.seen_setups.remove(&id);
            self.resolve_notice(NoticeKey::WorktreeSetup(id));
        }
        for &id in waiting {
            let Some(operation) = self.worktree_operations.get_mut(&id) else {
                continue;
            };
            let asks = operation
                .request
                .as_ref()
                .and_then(|request| request.setup_intent.as_ref())
                .is_some_and(sets_up);
            // One this window started is offered with its worktree.
            let left_alone = !operation.setup_waits
                || (operation.elsewhere
                    && operation.completed_elapsed.is_some_and(|took| {
                        operation.started.elapsed() >= took.saturating_add(SETUP_GRACE)
                    }));
            if !operation.finished
                || !operation.listed
                || !asks
                || !left_alone
                || !self.device_ui.creations.see_setup(id)
            {
                continue;
            }
            operation.setup_waits = true;
            let notice = unset_up_notice(id, &operation.label);
            self.report_notice(notice);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_device_is_asked_again_only_for_a_reason() {
        let start = Instant::now();
        let mut creations = DeviceCreations::default();
        // Everything it remembers, once.
        assert_eq!(creations.ask(start, false, false), Some(true));
        assert_eq!(creations.ask(start + RELIST, true, true), None, "asked");
        creations.asking = false;
        creations.listed = true;
        // The burst of projects read at the start asks nothing more.
        let soon = start + Duration::from_secs(1);
        assert_eq!(creations.ask(soon, false, false), None);
        // A project opened since then may have creations of its own.
        assert_eq!(creations.ask(soon, false, true), Some(true));
        creations.asking = false;
        // After a lost connection, or a while, what still runs is enough.
        assert_eq!(creations.ask(soon, true, false), Some(false));
        creations.asking = false;
        assert_eq!(creations.ask(soon + RELIST, false, false), Some(false));
    }
}
