use super::notice_row::NoticeAction;
use super::*;
use crate::{
    model::OperationId,
    repository::{
        WorktreeCreationOutcome, WorktreeOperationReport, WorktreeOperationState,
        WorktreeProgressEvent, WorktreeProgressStage,
    },
    sidebar::{WorktreeOperationPhase, WorktreeOperationRow},
};

mod device;

pub(super) use device::DeviceCreations;

pub(super) struct ActiveWorktreeOperation {
    project: ProjectId,
    generation: u64,
    request: Option<CreateWorktreeRequest>,
    token: Option<CancellationToken>,
    receiver: Option<async_channel::Receiver<WorktreeProgressEvent>>,
    stage: Option<WorktreeProgressStage>,
    started: Instant,
    completed_elapsed: Option<Duration>,
    restored: bool,
    termination_requested: bool,
    finished: bool,
    detail: String,
    created_worktree: Option<(PathBuf, i64)>,
    /// The checkout has listed the worktree. Missing from a later listing, it
    /// was removed, which isn't the same as not being listed yet.
    listed: bool,
    /// The name the worktree's sidebar row will have, known from the request.
    label: String,
    /// The journal's verdict once the operation has finished.
    state: Option<WorktreeOperationState>,
    /// What the user typed to start it, when this session started it: a
    /// failure can then be reopened in the dialog instead of retyped.
    draft: Option<WorktreeDraft>,
    /// The device running it stopped answering. It is followed again once
    /// the device answers.
    lost: bool,
    /// How often in a row it was, without a word in between.
    losses: u32,
    /// The device is known to have taken it on.
    taken_on: bool,
    /// Another window, or this one before it was reopened, started it on the
    /// device. That window opens what it makes; this one only shows it.
    elsewhere: bool,
    /// What it made is set up once this window opens it: the setup's terminal
    /// would take the keyboard from someone who went on to something else.
    setup_waits: bool,
    /// Its setup's files are there and the commands wait for someone who went
    /// on in the meantime.
    ready_setup: bool,
    /// Its setup was asked for by its notice, whose person hears if another
    /// window has it.
    setup_chosen: bool,
    /// The pull request it was for, which changed while the device was lost.
    /// Whoever asked for it is told so when it is ready.
    outdated_origin: Option<super::pr_checkout_ui::PrCheckoutOrigin>,
}

impl ActiveWorktreeOperation {
    #[cfg(test)]
    pub(super) fn pr_cancellation_for_test(&self) -> Option<&CancellationToken> {
        self.token.as_ref()
    }

    #[cfg(test)]
    pub(super) fn outdated_origin_for_test(
        &self,
    ) -> Option<&super::pr_checkout_ui::PrCheckoutOrigin> {
        self.outdated_origin.as_ref()
    }

    /// One a device was lost during goes on there, and is found again without
    /// the pane.
    pub(super) fn pr_creation_running(&self, card: CardId) -> bool {
        !self.finished && !self.lost && self.pr_origin().is_some_and(|origin| origin.card == card)
    }

    pub(super) fn pr_origin(&self) -> Option<&super::pr_checkout_ui::PrCheckoutOrigin> {
        self.draft
            .as_ref()
            .and_then(|draft| draft.pr_checkout.as_ref())
    }

    /// Lets a creation the device was lost during go on without the pull
    /// request it was for, now closed or, if `changed`, no longer as it was:
    /// it becomes an ordinary new worktree. Returns whether it does.
    pub(super) fn outlive_pull_request(&mut self, changed: bool) -> bool {
        if self.lost {
            // Trying it again would create it without the pull request's
            // checks, so the whole draft goes.
            let origin = self.draft.take().and_then(|draft| draft.pr_checkout);
            self.outdated_origin = origin.filter(|_| changed);
        }
        self.lost
    }

    pub(super) fn project(&self) -> ProjectId {
        self.project
    }

    /// The repository root its request was resolved against. A creation
    /// started from a pull request checkout resolves against that checkout,
    /// not the project's root, so its relative destination means something
    /// only there.
    pub(super) fn repository(&self) -> Option<&Path> {
        self.request
            .as_ref()
            .map(|request| request.repository.as_path())
    }

    /// Whether its branch existed before it, which the dialog had said.
    pub(super) fn checks_out_existing(&self) -> bool {
        self.request
            .as_ref()
            .is_some_and(CreateWorktreeRequest::checks_out_existing)
    }

    /// Why it stopped, unless the user stopped it: a cancellation needs no
    /// explaining back to the person who asked for it.
    pub(super) fn failure(&self) -> Option<&str> {
        (!self.termination_requested).then_some(self.detail.as_str())
    }

    /// The input of a creation the journal settled as not created, which the
    /// dialog can take back to edit or run again. Any other ending may have
    /// left something behind, and its row stays until reconciled or
    /// dismissed.
    pub(super) fn reopenable_draft(&self) -> Option<&WorktreeDraft> {
        if self.finished && self.state == Some(WorktreeOperationState::NotCreated) {
            self.draft.as_ref()
        } else {
            None
        }
    }

    /// The chat it was made again for, unless the person called that off.
    fn returning_chat(&self) -> Option<&super::resume_ui::ReturningChat> {
        self.draft
            .as_ref()
            .filter(|_| !self.termination_requested)
            .and_then(|draft| draft.resumes.as_ref())
    }

    /// What to tell the person of a creation that ended without a worktree,
    /// wherever they are: its row may be out of sight. Nothing when they
    /// stopped it themselves.
    fn failure_notice(&self, id: OperationId) -> Option<TransientNotice> {
        if !self.finished || self.state == Some(WorktreeOperationState::Created) {
            return None;
        }
        let detail = self.failure()?;
        let (reason, rest) = if self.state == Some(WorktreeOperationState::NotCreated) {
            why(detail)
        } else {
            // It starts with what was left behind and what to do about it, and
            // gives Git's words after that.
            detail.split_once('\n').map_or_else(
                || (detail, String::new()),
                |(said, rest)| (said, rest.trim().to_owned()),
            )
        };
        let branch = self
            .request
            .as_ref()
            .map_or(self.label.as_str(), |request| request.branch.as_str());
        // Another window's creation is that window's to answer for.
        let raised = Raised::asked_if(!self.elsewhere);
        let told = |what: String| match reason {
            "" => format!("{what}."),
            reason => format!("{what}: {}", super::worktree_dialog::punctuated(reason)),
        };
        let notice = if self.state == Some(WorktreeOperationState::NotCreated) {
            TransientNotice::error(
                raised,
                told(format!("Couldn't create a worktree for {branch}")),
            )
        } else {
            TransientNotice::warning(
                raised,
                told(format!(
                    "Couldn't confirm that a worktree for {branch} was created"
                )),
            )
        };
        let notice = notice.with_key(NoticeKey::WorktreeCreate(id));
        Some(if rest.is_empty() {
            notice
        } else {
            notice.with_details(rest)
        })
    }

    /// How the sidebar shows this operation, if at all.
    ///
    /// A creation that succeeded is shown by the worktree row itself as soon
    /// as the checkout lists it, and one restored from the journal after a
    /// restart has either been listed long ago or been deleted since: neither
    /// needs a row. The same goes for a restored creation that was cleanly
    /// rolled back. Everything else - a creation still running, one that
    /// failed in this session, or a journal entry that could not be settled
    /// - is shown until it resolves or is dismissed.
    fn row(&self) -> Option<(WorktreeOperationPhase, String)> {
        if !self.finished {
            let detail = if self.lost {
                self.detail.clone()
            } else if self.termination_requested {
                "Cancelling".to_owned()
            } else {
                format!("{} ({}s)", self.detail, self.started.elapsed().as_secs())
            };
            return Some((WorktreeOperationPhase::Working, detail));
        }
        match self.state {
            Some(WorktreeOperationState::Created) => (!self.restored && !self.listed).then(|| {
                (
                    WorktreeOperationPhase::Working,
                    "Created; waiting for the checkout to list it".to_owned(),
                )
            }),
            Some(WorktreeOperationState::NotCreated) if self.restored => None,
            _ => Some((WorktreeOperationPhase::Failed, self.detail.clone())),
        }
    }
}

/// The sidebar name of the worktree a request creates: what its row will read
/// once the checkout lists it, so the pending row turns into it in place.
fn worktree_operation_label(request: Option<&CreateWorktreeRequest>) -> String {
    request.map_or_else(
        || "Unknown worktree".to_owned(),
        |request| {
            crate::sidebar::worktree_display_name(
                &request.destination,
                Some(request.branch.as_str()),
                false,
            )
        },
    )
}

/// The line of `detail` that says why a creation failed, and the others: Git
/// and its hooks can say much before they give the reason.
fn why(detail: &str) -> (&str, String) {
    let mut lines: Vec<_> = detail
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if lines.is_empty() {
        return ("", String::new());
    }
    let reason = lines
        .iter()
        .position(|line| line.contains("fatal: ") || line.contains("error: "))
        .unwrap_or(0);
    let reason = lines.remove(reason);
    (reason, lines.join("\n"))
}

#[derive(Clone)]
struct ProgressSource(OperationId, async_channel::Receiver<WorktreeProgressEvent>);
impl std::hash::Hash for ProgressSource {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.0.hash(state);
    }
}
fn stream(
    source: &ProgressSource,
) -> Pin<Box<dyn cosmic::iced::futures::Stream<Item = WorktreeProgressEvent> + Send>> {
    Box::pin(cosmic::iced::futures::stream::unfold(
        source.1.clone(),
        |receiver| async move { receiver.recv().await.ok().map(|event| (event, receiver)) },
    ))
}
fn elapsed_stream(_: &u8) -> Pin<Box<dyn cosmic::iced::futures::Stream<Item = ()> + Send>> {
    Box::pin(cosmic::iced::futures::stream::unfold((), |_| async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        Some(((), ()))
    }))
}
fn stage_label(stage: WorktreeProgressStage) -> &'static str {
    match stage {
        WorktreeProgressStage::Validating => "Checking the name",
        WorktreeProgressStage::ResolvingBase => "Getting the starting commit",
        WorktreeProgressStage::RunningGit => "Making the copy",
        WorktreeProgressStage::Reconciling => "Checking the result",
        WorktreeProgressStage::Finished => "Recording the outcome",
    }
}
fn stage_order(stage: WorktreeProgressStage) -> u8 {
    match stage {
        WorktreeProgressStage::Validating => 0,
        WorktreeProgressStage::ResolvingBase => 1,
        WorktreeProgressStage::RunningGit => 2,
        WorktreeProgressStage::Reconciling => 3,
        WorktreeProgressStage::Finished => 4,
    }
}
impl Cagents {
    /// The name of a worktree this process is creating. One on a device goes
    /// on without it.
    pub(super) fn running_worktree_creation(&self) -> Option<&str> {
        if crate::device::is_remote() {
            return None;
        }
        self.worktree_operations
            .values()
            .find(|operation| !operation.finished)
            .map(|operation| operation.label.as_str())
    }

    pub(super) fn start_worktree_operation(
        &mut self,
        project: ProjectId,
        request: CreateWorktreeRequest,
        draft: Option<WorktreeDraft>,
    ) -> Task<Message> {
        let origin = draft.as_ref().and_then(|draft| draft.pr_checkout.clone());
        if origin
            .as_ref()
            .is_some_and(|origin| !self.pr_creation_origin_is_current(origin))
        {
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                "The pull request changed, so nothing was checked out. Start the checkout again.",
            ));
            return Task::none();
        }
        // A device keeps the journal of what is created there.
        let store = if crate::device::is_remote() {
            None
        } else if let Some(session) = self.session.as_ref() {
            Some(session.operation_store())
        } else {
            self.status = Some(TransientNotice::error(
                Raised::Asked,
                "This window can't save what it does right now, so no worktree was made. Restart Cagents, then try again.",
            ));
            return Task::none();
        };
        let issue = draft
            .as_ref()
            .and_then(|draft| draft.found_issue())
            .map(crate::worktree_creation::Issue::from);
        let token = CancellationToken::new();
        let (sender, receiver) = async_channel::bounded(8);
        let id = request.operation_id;
        let generation = 1;
        self.worktree_operations.insert(
            id,
            ActiveWorktreeOperation {
                project,
                generation,
                label: worktree_operation_label(Some(&request)),
                request: Some(request.clone()),
                token: Some(token.clone()),
                receiver: Some(receiver),
                stage: None,
                started: Instant::now(),
                termination_requested: false,
                finished: false,
                detail: "Starting".into(),
                completed_elapsed: None,
                restored: false,
                listed: false,
                created_worktree: None,
                state: None,
                draft,
                lost: false,
                losses: 0,
                taken_on: false,
                elsewhere: false,
                setup_waits: false,
                ready_setup: false,
                setup_chosen: false,
                outdated_origin: None,
            },
        );
        self.sync_worktree_operation_rows();
        let consent = origin.map(|origin| origin.consent);
        let Some(store) = store else {
            return device::run(id, generation, Duration::ZERO, move || {
                crate::worktree_creation::create_on_device(
                    &request,
                    consent,
                    issue,
                    generation,
                    &token,
                    device::reporter(id, generation, sender),
                )
            });
        };
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                // The checkout may run a hook or a filter such as Git LFS.
                crate::account::probe::ask_shell();
                let mut report = pull_request_review::checkout::create_with_progress(
                    store.as_ref(),
                    &request,
                    consent.as_ref(),
                    generation,
                    &token,
                    &sender,
                );
                if let Some(issue) = &issue {
                    crate::worktree_creation::link(&mut report, issue);
                }
                report
            })
            .await
            .map_err(|error| {
                format!("cagents stopped working on it before it was finished: {error}")
            });
            Message::WorktreeOperationFinished {
                operation: id,
                generation,
                result: result.map(Box::new),
            }
        })
    }
    pub(super) fn worktree_progress(&mut self, event: WorktreeProgressEvent) -> Task<Message> {
        let Some(operation) = self.worktree_operations.get_mut(&event.operation_id) else {
            return Task::none();
        };
        if operation.generation != event.generation
            || operation.finished
            || operation
                .stage
                .is_some_and(|old| stage_order(old) >= stage_order(event.stage))
        {
            return Task::none();
        }
        operation.stage = Some(event.stage);
        operation.losses = 0;
        operation.taken_on = true;
        operation.detail = stage_label(event.stage).into();
        self.sync_worktree_operation_rows();
        Task::none()
    }
    /// Drops the row of a creation that has finished without a worktree. A
    /// running creation keeps its row: cancel is the way to stop it, and its
    /// outcome is what says whether anything was left behind.
    pub(super) fn dismiss_worktree_operation(&mut self, id: OperationId) -> Task<Message> {
        if self
            .worktree_operations
            .get(&id)
            .is_some_and(|operation| operation.finished && operation.created_worktree.is_none())
        {
            self.worktree_operations.remove(&id);
            self.device_ui.creations.forget(id);
            self.resolve_notice(NoticeKey::WorktreeCreate(id));
            self.sync_worktree_operation_rows();
        }
        Task::none()
    }
    /// Whether the person went on to something else after asking for this
    /// worktree. Its dialog closed as it began, so any press since then was
    /// meant for whatever had the keyboard.
    pub(super) fn left_worktree_creation(&self, id: OperationId) -> bool {
        self.worktree_operations.get(&id).is_some_and(|operation| {
            self.input_focus
                .input_trace
                .pressed_since(operation.started)
        })
    }
    /// Says that the worktree at `path` is ready, with the way to it, and
    /// leaves the person where they are.
    pub(super) fn offer_created_worktree(
        &mut self,
        id: OperationId,
        path: &Path,
        warnings: &[crate::process::ProcessFailure],
    ) {
        let mut notice = created_worktree_notice(path, warnings)
            .with_key(NoticeKey::WorktreeCreate(id))
            .until_dismissed();
        self.say_what_waits(id, &mut notice);
        // The chat's folder is there again, however the person gets to it.
        self.resume_ui
            .missing
            .retain(|directory| !directory.starts_with(path));
        self.status = Some(notice);
    }
    /// Says that the checkout at `path` is ready but its pull request changed
    /// meanwhile, with the way to it, and leaves the person where they are.
    pub(super) fn offer_outdated_checkout(
        &mut self,
        id: OperationId,
        project: ProjectId,
        path: &Path,
    ) -> Task<Message> {
        let mut notice = TransientNotice::warning(
            Raised::Asked,
            format!(
                "The checkout is ready, but the pull request changed while it was being made. Look it over before you use it: {}",
                path.display()
            ),
        )
        .with_key(NoticeKey::WorktreeCreate(id))
        .until_dismissed();
        self.say_what_waits(id, &mut notice);
        self.status = Some(notice);
        // The notice leads there once the project lists it.
        let Some(project) = self.sidebar_model.project(project) else {
            return Task::none();
        };
        let (id, repository) = (project.id, project.repository.clone());
        self.repository_load_task(repository, Some(id), false)
    }
    /// Adds to the `notice` that a worktree is ready what opening it starts.
    fn say_what_waits(&self, id: OperationId, notice: &mut TransientNotice) {
        let Some(operation) = self.worktree_operations.get(&id) else {
            return;
        };
        let waiting = match (operation.setup_waits, operation.returning_chat().is_some()) {
            (true, true) => "Its setup runs and the chat resumes when you open it.",
            (true, false) => "Its setup runs when you open it.",
            (false, true) => "The chat resumes when you open it.",
            (false, false) => return,
        };
        notice.message = format!(
            "{} {waiting}",
            super::worktree_dialog::punctuated(&notice.message)
        );
    }
    /// Opens what a creation made, from the notice that it is ready.
    pub(super) fn open_created_worktree(&mut self, id: OperationId) -> Task<Message> {
        // Pressed twice, it opens once.
        if !self.notice_stands(NoticeKey::WorktreeCreate(id)) || self.refuse_workspace_write() {
            return Task::none();
        }
        let Some(operation) = self.worktree_operations.get(&id) else {
            return Task::none();
        };
        let Some((path, _)) = operation.created_worktree.clone() else {
            return Task::none();
        };
        let project = operation.project;
        let resumes = operation.returning_chat().cloned().map(Box::new);
        if crate::device::is_remote() {
            return self.open_created_device_worktree(project, path, resumes);
        }
        self.enter_created_worktree(path, resumes)
    }
    /// The window opens the worktree at `path`, however it got there: nothing
    /// needs to say any more that it is ready, and a setup that waited runs.
    pub(super) fn arrive_in_created_worktree(&mut self, path: &Path) -> Task<Message> {
        let made: Vec<_> = self
            .worktree_operations
            .iter_mut()
            .filter(|(_, operation)| {
                operation
                    .created_worktree
                    .as_ref()
                    .is_some_and(|(created, _)| created == path)
            })
            .map(|(&id, operation)| {
                let intent = std::mem::take(&mut operation.setup_waits)
                    .then(|| operation.request.as_ref()?.setup_intent.clone())
                    .flatten();
                (id, intent)
            })
            .collect();
        let mut setups = Vec::new();
        for (id, intent) in made {
            self.resolve_notice(NoticeKey::WorktreeCreate(id));
            if let Some(intent) = intent {
                self.resolve_notice(NoticeKey::WorktreeSetup(id));
                self.device_ui.creations.see_setup(id);
                setups.push(self.prepare_worktree_setup_task(id, path.to_path_buf(), &intent));
            }
        }
        Task::batch(setups)
    }
    /// The way on from a creation's notice: to the worktree it made, or back
    /// to the dialog, with what was typed, if it made none.
    pub(super) fn worktree_creation_action(
        &self,
        id: OperationId,
        control: String,
    ) -> Option<NoticeAction> {
        let operation = self.worktree_operations.get(&id)?;
        let project = self.sidebar_model.project(operation.project)?;
        if let Some((path, _)) = &operation.created_worktree {
            // Listed once and no more, it was removed elsewhere. A device's
            // is entered once the device lists it.
            let stands = project.worktrees.iter().any(|row| row.path == *path)
                || (crate::device::is_remote() && !operation.listed);
            return stands.then(|| {
                NoticeAction::new(
                    "Open worktree",
                    format!("Open worktree {}", operation.label),
                    control,
                    Message::OpenCreatedWorktree(id),
                )
            });
        }
        operation.reopenable_draft()?;
        Some(NoticeAction::new(
            "Edit…",
            format!("Edit and retry creating {}", operation.label),
            control,
            Message::Sidebar(SidebarAction::EditWorktreeOperation(id)),
        ))
    }
    /// The way to set up a worktree that nothing is known to have set up. A
    /// device hands the commands out once, and can't be asked later whether
    /// they still are right, so there it is only the way to the worktree.
    pub(super) fn worktree_setup_action(
        &self,
        id: OperationId,
        control: String,
    ) -> Option<NoticeAction> {
        let operation = self.worktree_operations.get(&id)?;
        let (label, description) = if operation.ready_setup && crate::device::is_remote() {
            (
                "Open worktree",
                format!("Open worktree {}", operation.label),
            )
        } else {
            ("Run setup", format!("Run the setup of {}", operation.label))
        };
        Some(NoticeAction::new(
            label,
            description,
            control,
            Message::RunWorktreeSetup(id),
        ))
    }
    pub(super) fn run_worktree_setup(&mut self, id: OperationId) -> Task<Message> {
        // Pressed twice, it runs once.
        if !self.notice_stands(NoticeKey::WorktreeSetup(id)) || self.refuse_workspace_write() {
            return Task::none();
        }
        let Some((worktree, intent, ready)) =
            self.worktree_operations.get(&id).and_then(|operation| {
                let (worktree, _) = operation.created_worktree.clone()?;
                let intent = operation.request.as_ref()?.setup_intent.clone()?;
                Some((worktree, intent, operation.ready_setup))
            })
        else {
            return Task::none();
        };
        let mut opened = Task::none();
        if ready {
            let (shown, open) = self.open_checkout(worktree.clone(), false, DurableChange::Content);
            // A device's notice stays: it says how to run the commands there.
            if !shown || crate::device::is_remote() {
                return open;
            }
            opened = open;
        }
        if let Some(operation) = self.worktree_operations.get_mut(&id) {
            operation.setup_waits = false;
            operation.ready_setup = false;
            operation.setup_chosen = true;
        }
        self.resolve_notice(NoticeKey::WorktreeSetup(id));
        self.device_ui.creations.see_setup(id);
        // The checkout, the setup file or its trust may have changed since the
        // files were copied, so all of it is checked again.
        let prepared = self.prepare_worktree_setup_task(id, worktree, &intent);
        Task::batch([opened, prepared])
    }
    /// Whether the setup of what `id` made, which has just been prepared, was
    /// asked for by its notice.
    pub(super) fn take_chosen_setup(&mut self, id: OperationId) -> bool {
        self.worktree_operations
            .get_mut(&id)
            .is_some_and(|operation| std::mem::take(&mut operation.setup_chosen))
    }
    /// Says that the setup of what `id` made is ready, for whenever the person
    /// wants it. Returns whether there is anything to offer it on.
    pub(super) fn offer_ready_setup(&mut self, id: OperationId) -> bool {
        let Some(operation) = self.worktree_operations.get_mut(&id) else {
            return false;
        };
        operation.ready_setup = true;
        let label = &operation.label;
        let notice = if crate::device::is_remote() {
            TransientNotice::warning(
                Raised::Asked,
                format!(
                    "The setup commands of {label} haven't run. To run them, open a terminal in the worktree and enter `cagents work setup run .`"
                ),
            )
        } else {
            TransientNotice::success(
                Raised::Asked,
                format!("The setup of {label} is ready to run."),
            )
        };
        self.report_notice(
            notice
                .with_key(NoticeKey::WorktreeSetup(id))
                .until_dismissed(),
        );
        true
    }
    /// Runs the setup `command` in a terminal, and records that it was handed
    /// over.
    pub(super) fn start_worktree_setup(
        &mut self,
        id: OperationId,
        worktree: PathBuf,
        command: String,
    ) -> Task<Message> {
        let marked = self.mark_worktree_setups_handled(vec![id]);
        let recipe = super::worktree_dialog::worktree_setup_launch_recipe(worktree, command);
        Task::batch([marked, self.add_terminal_recipe(recipe)])
    }
    /// Withdraws the offers to set up or open what creations other than `by`
    /// made at `path`.
    fn withdraw_setups_at(&mut self, path: &Path, by: OperationId) {
        let replaced: Vec<_> = self
            .worktree_operations
            .iter()
            .filter(|&(&id, operation)| {
                id != by
                    && operation
                        .created_worktree
                        .as_ref()
                        .is_some_and(|(created, _)| created == path)
            })
            .map(|(&id, _)| id)
            .collect();
        for id in replaced {
            if let Some(operation) = self.worktree_operations.get_mut(&id) {
                operation.setup_waits = false;
            }
            self.device_ui.creations.see_setup(id);
            self.resolve_notice(NoticeKey::WorktreeCreate(id));
            self.resolve_notice(NoticeKey::WorktreeSetup(id));
        }
    }
    /// Remembers that the person dismissed the offer to set up a worktree in
    /// the notice `entry_id`, or in any.
    pub(super) fn decline_worktree_setups(&mut self, entry_id: Option<u64>) -> Task<Message> {
        let declined: Vec<_> = self
            .notices
            .recent()
            .filter(|entry| entry_id.is_none_or(|id| entry.id == id))
            .filter_map(|entry| match entry.notice.key {
                Some(NoticeKey::WorktreeSetup(creation)) => Some(creation),
                _ => None,
            })
            .collect();
        for id in &declined {
            if let Some(operation) = self.worktree_operations.get_mut(id) {
                operation.setup_waits = false;
            }
        }
        self.mark_worktree_setups_handled(declined)
    }
    /// Records that these creations' setups were handed over or declined, so
    /// that a restart doesn't offer them again.
    fn mark_worktree_setups_handled(&self, creations: Vec<OperationId>) -> Task<Message> {
        let Some(session) = self.session.as_ref().filter(|_| !creations.is_empty()) else {
            return Task::none();
        };
        let store = session.operation_store();
        iced::Task::future(async move {
            let marked = tokio::task::spawn_blocking(move || {
                creations.into_iter().try_for_each(|creation| {
                    crate::repository::mark_worktree_setup_handled(store.as_ref(), creation)
                })
            })
            .await;
            if let Ok(Err(error)) = marked {
                tracing::warn!(%error, "couldn't record that a worktree's setup was handed over or declined");
            }
        })
        .discard()
    }
    /// Forgets the finished creation of a worktree the user has since deleted.
    /// Its row waits for the checkout to list the worktree, which it never
    /// will again.
    pub(super) fn forget_worktree_creation(&mut self, path: &Path) {
        let creations = &mut self.device_ui.creations;
        let mut gone = Vec::new();
        self.worktree_operations.retain(|&id, operation| {
            let forgotten = operation.finished
                && operation
                    .created_worktree
                    .as_ref()
                    .is_some_and(|(created, _)| created == path);
            if forgotten {
                creations.forget(id);
                gone.push(id);
            }
            !forgotten
        });
        for id in gone {
            self.resolve_notice(NoticeKey::WorktreeCreate(id));
            self.resolve_notice(NoticeKey::WorktreeSetup(id));
        }
        self.sync_worktree_operation_rows();
    }

    pub(super) fn cancel_worktree_operation(&mut self, id: OperationId) -> Task<Message> {
        let Some(operation) = self.worktree_operations.get_mut(&id) else {
            return Task::none();
        };
        if operation.finished || operation.termination_requested {
            return Task::none();
        }
        if let Some(token) = operation.token.as_ref() {
            token.cancel();
            operation.termination_requested = true;
        } else if operation.lost {
            // Passed on once the device answers and it is followed again.
            operation.termination_requested = true;
            operation.detail = device::lost_detail(operation.taken_on, true);
        }
        self.sync_worktree_operation_rows();
        Task::none()
    }
    pub(super) fn finish_worktree_operation(
        &mut self,
        id: OperationId,
        generation: u64,
        result: Result<WorktreeOperationReport, String>,
    ) -> Task<Message> {
        // Nobody is taken to a checkout whose pull request changed, so its
        // setup waits for whoever goes there.
        let left = self.left_worktree_creation(id)
            || self.worktree_operations.get(&id).is_some_and(|operation| {
                operation
                    .outdated_origin
                    .as_ref()
                    .or_else(|| operation.pr_origin())
                    .is_some_and(|origin| !self.pr_creation_origin_is_current(origin))
            });
        let Some(operation) = self.worktree_operations.get_mut(&id) else {
            return Task::none();
        };
        if operation.generation != generation || operation.finished {
            return Task::none();
        }
        if result
            .as_ref()
            .is_ok_and(|report| report.operation_id != id || report.generation != generation)
        {
            return Task::none();
        }
        operation.finished = true;
        operation.lost = false;
        operation.completed_elapsed = Some(operation.started.elapsed());
        operation.token = None;
        operation.receiver = None;
        let project_id = operation.project;
        let elsewhere = operation.elsewhere;
        let origin = operation
            .outdated_origin
            .take()
            .or_else(|| operation.pr_origin().cloned());
        let resumes = operation
            .draft
            .as_ref()
            .and_then(|draft| draft.resumes.clone());
        let withdrawn = operation.termination_requested;
        let repository = operation
            .request
            .as_ref()
            .map(|request| request.repository.clone());
        let setup_intent = operation
            .request
            .as_ref()
            .and_then(|request| request.setup_intent.clone());
        let invalid_setup = operation
            .draft
            .as_ref()
            .and_then(|draft| draft.invalid_setup.clone());
        let outcome = match result {
            Ok(report) => {
                operation.created_worktree = match &report.outcome {
                    Some(WorktreeCreationOutcome::Created { worktree, .. }) => {
                        Some((worktree.path.clone(), report.created_at_unix_ms))
                    }
                    _ => None,
                };
                operation.state = Some(report.state);
                operation.detail = report.detail;
                report.outcome
            }
            Err(error) => {
                operation.state = Some(WorktreeOperationState::OutcomeUnknown);
                operation.detail = error;
                None
            }
        };
        // A device's worktree is entered only once the device lists it, and
        // the person can go on until then.
        let setup_waits = (left || elsewhere || crate::device::is_remote())
            && operation.created_worktree.is_some()
            && setup_intent.as_ref().is_some_and(sets_up);
        operation.setup_waits = setup_waits;
        if resumes.is_some() {
            if operation.created_worktree.is_none() {
                operation.detail = format!(
                    "{} The chat wasn't resumed.",
                    worktree_dialog::punctuated(&operation.detail)
                );
            } else if withdrawn {
                self.notices.record(TransientNotice::warning(
                    Raised::Asked,
                    "You cancelled, so the chat wasn't resumed.",
                ));
            }
        }
        let failure = operation.failure_notice(id);
        // An older creation's worktree was removed for this one to be there.
        if let Some((made, _)) = operation.created_worktree.clone() {
            self.withdraw_setups_at(&made, id);
        }
        self.sync_worktree_operation_rows();
        if let Some(failure) = failure {
            self.report_notice(failure);
        }
        let close = self.complete_closed_projects();
        if elsewhere {
            // Lists it, or shows that nothing was made. The request may have
            // named another checkout of the project than the listed one.
            let listed = self
                .sidebar_model
                .project(project_id)
                .map(|project| project.repository.clone())
                .or(repository);
            let mut tasks = vec![close];
            if let Some(repository) = listed {
                tasks.push(self.repository_load_task(repository, Some(project_id), false));
            }
            return Task::batch(tasks);
        }
        if let (Some(repository), Some(WorktreeCreationOutcome::Created { worktree, warnings })) =
            (repository, outcome)
        {
            let setup = if setup_waits {
                Task::none()
            } else if let Some(intent) = &setup_intent {
                self.prepare_worktree_setup_task(id, worktree.path.clone(), intent)
            } else if let Some(error) = invalid_setup {
                cosmic::task::message(Message::WorktreeSetupPrepared {
                    creation: id,
                    asked: Instant::now(),
                    worktree: worktree.path.clone(),
                    result: Err(format!(".cagents/worktree.toml can't be used: {error}")),
                })
            } else {
                Task::none()
            };
            if let Some(origin) = origin {
                return Task::batch([
                    close,
                    cosmic::task::message(Message::PrWorktreeCreated {
                        creation: id,
                        origin: Box::new(origin),
                        repository,
                        worktree,
                        warnings,
                    }),
                    setup,
                ]);
            }
            return Task::batch([
                close,
                cosmic::task::message(Message::WorktreeCreated {
                    creation: id,
                    project_id,
                    repository,
                    worktree,
                    warnings,
                    // Git can finish before a cancellation reaches it, which
                    // called the chat off all the same.
                    resumes: resumes.filter(|_| !withdrawn).map(Box::new),
                }),
                setup,
            ]);
        }
        close
    }
    pub(super) fn rehydrate_worktree_operations(&self) -> Task<Message> {
        // A device's are asked for once it answers.
        if crate::device::is_remote() {
            return Task::none();
        }
        let Some(session) = self.session.as_ref() else {
            return Task::none();
        };
        let store = session.operation_store();
        cosmic::task::future(async move {
            Message::WorktreeOperationsRehydrated(
                tokio::task::spawn_blocking(move || {
                    let mut reports = RepositoryService::system("git")
                        .rehydrate_worktree_operations(store.as_ref())?;
                    // A worktree removed since has nothing left to set up, and
                    // one made there again has a creation of its own.
                    for report in &mut reports {
                        if waits_for_setup(report)
                            && report.folder_stands() != Some(true)
                            && let Some(request) = &mut report.request
                        {
                            request.setup_intent = None;
                        }
                    }
                    Ok::<_, crate::persistence::StoreError>(reports)
                })
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result.map_err(|error| error.to_string())),
            )
        })
    }
    /// The listed project a creation asked for at `repository` belongs to: a
    /// checkout of its own for a pull request reviewed there.
    fn project_creating_in(&self, repository: &Path) -> Option<ProjectId> {
        self.sidebar_model
            .projects
            .iter()
            .find(|project| {
                project.repository == repository
                    || project.worktrees.iter().any(|row| row.path == repository)
            })
            .map(|project| project.id)
    }
    pub(super) fn restore_worktree_operations(
        &mut self,
        result: Result<Vec<WorktreeOperationReport>, String>,
    ) -> Task<Message> {
        match result {
            Ok(reports) => {
                if !crate::device::is_remote() {
                    // This is all the journal has: what has settled, or is gone
                    // from it, needs no remembering.
                    self.project_ui.dismissed_creations.retain(|&id| {
                        reports
                            .iter()
                            .any(|report| report.operation_id == id && !settled(report.state))
                    });
                }
                for report in reports {
                    if self.worktree_operations.contains_key(&report.operation_id) {
                        continue;
                    }
                    let project = report
                        .request
                        .as_ref()
                        .and_then(|request| self.project_creating_in(&request.repository));
                    let Some(project) = project else {
                        // A device remembers what every window there made.
                        if crate::device::is_remote() {
                            continue;
                        }
                        // How it ended is settled, so there is nothing to do
                        // about it, or the person has dealt with it.
                        if settled(report.state)
                            || self
                                .project_ui
                                .dismissed_creations
                                .contains(&report.operation_id)
                        {
                            continue;
                        }
                        // Each by itself: one may matter more than the next.
                        self.report_notice(
                            TransientNotice::warning(
                                Raised::Background,
                                unowned_operation_notice(&report),
                            )
                            .with_key(NoticeKey::WorktreeCreate(report.operation_id)),
                        );
                        continue;
                    };
                    // What a device made is set up through the device.
                    if !crate::device::is_remote() && waits_for_setup(&report) {
                        self.report_notice(unset_up_notice(
                            report.operation_id,
                            &worktree_operation_label(report.request.as_ref()),
                        ));
                    }
                    self.worktree_operations.insert(
                        report.operation_id,
                        ActiveWorktreeOperation {
                            project,
                            created_worktree: match &report.outcome {
                                Some(WorktreeCreationOutcome::Created { worktree, .. }) => {
                                    Some((worktree.path.clone(), report.created_at_unix_ms))
                                }
                                _ => None,
                            },
                            generation: report.generation,
                            label: worktree_operation_label(report.request.as_ref()),
                            request: report.request,
                            token: None,
                            receiver: None,
                            stage: None,
                            started: Instant::now(),
                            termination_requested: false,
                            finished: true,
                            completed_elapsed: None,
                            restored: true,
                            listed: false,
                            detail: report.detail,
                            state: Some(report.state),
                            draft: None,
                            lost: false,
                            losses: 0,
                            taken_on: true,
                            elsewhere: false,
                            setup_waits: false,
                            ready_setup: false,
                            setup_chosen: false,
                            outdated_origin: None,
                        },
                    );
                }
            }
            Err(error) => {
                self.status = Some(TransientNotice::failure(
                    Raised::Background,
                    "Couldn't check on worktree changes that were under way when cagents last closed, so they aren't listed.",
                    error,
                ))
            }
        }
        self.sync_worktree_operation_rows();
        Task::none()
    }
    pub(super) fn worktree_progress_subscriptions(&self) -> Vec<Subscription<Message>> {
        let mut subscriptions: Vec<_> = self
            .worktree_operations
            .iter()
            .filter_map(|(&id, operation)| {
                operation.receiver.as_ref().map(|receiver| {
                    Subscription::run_with(ProgressSource(id, receiver.clone()), stream)
                        .map(Message::WorktreeProgress)
                })
            })
            .collect();
        if self
            .worktree_operations
            .values()
            .any(|operation| !operation.finished)
        {
            subscriptions.push(
                Subscription::run_with(0_u8, elapsed_stream).map(|()| Message::WorktreeElapsed),
            );
        }
        subscriptions
    }
    pub(super) fn sync_worktree_operation_rows(&mut self) {
        for project in &mut self.sidebar_model.projects {
            for operation in self
                .worktree_operations
                .values_mut()
                .filter(|operation| operation.project == project.id)
            {
                operation.listed |= operation
                    .created_worktree
                    .as_ref()
                    .is_some_and(|(path, _)| {
                        project
                            .worktrees
                            .iter()
                            .any(|worktree| worktree.path == *path)
                    });
            }
            let mut rows: Vec<_> = self
                .worktree_operations
                .iter()
                .filter(|(_, operation)| operation.project == project.id)
                .filter_map(|(&id, operation)| {
                    let (phase, detail) = operation.row()?;
                    Some(WorktreeOperationRow {
                        id,
                        label: operation.label.clone(),
                        detail,
                        phase,
                        cancellable: !operation.finished
                            && !operation.termination_requested
                            && (operation.token.is_some() || operation.lost),
                        reopenable: operation.reopenable_draft().is_some(),
                    })
                })
                .collect();
            rows.sort_by_key(|row| row.id);
            project.operations = rows;
        }
        self.sidebar_model.apply_worktree_creation_times(
            self.worktree_operations.values().filter_map(|operation| {
                operation
                    .created_worktree
                    .as_ref()
                    .map(|(path, time)| (path, *time))
            }),
        );
        self.sync_worktree_deletion_rows();
    }
}

/// Whether it is known how a creation ended.
fn settled(state: WorktreeOperationState) -> bool {
    matches!(
        state,
        WorktreeOperationState::Created | WorktreeOperationState::NotCreated
    )
}

/// Whether the journal says that this worktree was to be set up and that no
/// window began to. What an earlier version recorded can't say.
fn waits_for_setup(report: &WorktreeOperationReport) -> bool {
    report.state == WorktreeOperationState::Created
        && report
            .request
            .as_ref()
            .and_then(|request| request.setup_intent.as_ref())
            .is_some_and(|intent| intent.handled == Some(false) && sets_up(intent))
}

/// Whether `intent` asks for a setup, and says which.
fn sets_up(intent: &crate::repository::WorktreeSetupIntent) -> bool {
    !intent.skip && intent.primary.is_some() && intent.plan.is_some()
}

/// The offer to set up the worktree `label`, which `creation` made and no
/// window is known to have set up.
fn unset_up_notice(creation: OperationId, label: &str) -> TransientNotice {
    TransientNotice::warning(
        Raised::Background,
        format!("The worktree {label} may not have been set up."),
    )
    .with_key(NoticeKey::WorktreeSetup(creation))
}

/// The notice for a created worktree. A worktree created despite a warning,
/// such as a remote that could not be refreshed so its last fetched commit was
/// used, exists and opens, but the user is told what it was created from.
pub(super) fn created_worktree_notice(
    path: &Path,
    warnings: &[crate::process::ProcessFailure],
) -> TransientNotice {
    let created = format!("Created worktree {}", super::display_path(path));
    let mut lines = warnings
        .iter()
        .map(|warning| match warning.stderr_reason() {
            Some(line) => format!("{}: {line}", warning.message),
            None => warning.message.clone(),
        });
    let Some(first) = lines.next() else {
        return TransientNotice::success(Raised::Asked, created);
    };
    let rest: Vec<_> = lines.collect();
    let notice = TransientNotice::warning(Raised::Asked, format!("{created}. {first}"));
    if rest.is_empty() {
        notice
    } else {
        notice.with_details(rest.join("\n"))
    }
}

/// What became of a worktree creation whose project is no longer in the
/// sidebar, said by its branch and repository rather than its journal ID.
fn unowned_operation_notice(report: &WorktreeOperationReport) -> String {
    let subject = report.request.as_ref().map_or_else(
        || "A worktree for a project no longer in the sidebar".to_owned(),
        |request| {
            let repository = request.repository.as_path();
            let checkout = crate::workspace_model::primary_checkout(repository);
            // A Git directory kept apart from its checkout, as a submodule's
            // is, is no folder the person knows, so only its name is said.
            let place = if checkout == repository {
                crate::workspace_model::repository_display_name(repository, None)
            } else {
                super::display_path(checkout).into_owned()
            };
            format!("Worktree {} in {place}", request.branch.as_str())
        },
    );
    let what = match report.state {
        WorktreeOperationState::Created => "was created",
        WorktreeOperationState::NotCreated => "was not created",
        WorktreeOperationState::Prepared | WorktreeOperationState::Running => {
            "is still being created"
        }
        WorktreeOperationState::ReconcileRequired
        | WorktreeOperationState::OutcomeUnknown
        | WorktreeOperationState::MalformedPayload
        | WorktreeOperationState::JournalWriteFailed
        | WorktreeOperationState::LeaseConflict => "could not be confirmed",
    };
    if report.detail.trim().is_empty() {
        format!("{subject} {what}")
    } else {
        format!("{subject} {what}: {}", report.detail.trim())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app_with_repo() -> (Cagents, ProjectId) {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let project = ProjectId::new();
        app.sidebar_model
            .projects
            .push(crate::sidebar::SidebarProject::new(
                project,
                RepositoryId::new(),
                "repo".into(),
                "/repo".into(),
                Vec::new(),
                Vec::new(),
            ));
        (app, project)
    }

    /// A creation this session finished, which made the worktree at `path`.
    fn created(project: ProjectId, path: &str) -> ActiveWorktreeOperation {
        ActiveWorktreeOperation {
            project,
            created_worktree: Some((PathBuf::from(path), 1)),
            generation: 1,
            request: None,
            token: None,
            receiver: None,
            stage: Some(WorktreeProgressStage::Finished),
            started: Instant::now(),
            termination_requested: false,
            finished: true,
            detail: "created".into(),
            completed_elapsed: None,
            restored: false,
            listed: false,
            label: path.into(),
            state: Some(WorktreeOperationState::Created),
            draft: None,
            lost: false,
            losses: 0,
            taken_on: false,
            elsewhere: false,
            setup_waits: false,
            ready_setup: false,
            setup_chosen: false,
            outdated_origin: None,
        }
    }

    /// A leftover creation whose project has gone is reported in words, not
    /// by its journal ID and Debug-printed state.
    #[test]
    fn an_unowned_operation_is_reported_without_its_journal_id() {
        let report = WorktreeOperationReport {
            operation_id: OperationId::new(),
            generation: 1,
            request: None,
            state: WorktreeOperationState::OutcomeUnknown,
            outcome: None,
            detail: "git exited before confirming".into(),
            created_at_unix_ms: 1,
        };
        let notice = unowned_operation_notice(&report);
        assert_eq!(
            notice,
            "A worktree for a project no longer in the sidebar could not be confirmed: \
             git exited before confirming"
        );
        assert!(!notice.contains(&report.operation_id.to_string()));
        assert!(!notice.contains("OutcomeUnknown"));
    }

    /// Closing a project leaves its creations in the journal, which each launch
    /// reads again.
    #[test]
    fn each_unsettled_creation_of_a_closed_project_is_reported_and_no_settled_one() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let report = |state, detail: &str| WorktreeOperationReport {
            operation_id: OperationId::new(),
            generation: 1,
            request: None,
            state,
            outcome: None,
            detail: detail.into(),
            created_at_unix_ms: 1,
        };
        drop(app.restore_worktree_operations(Ok(vec![
            report(WorktreeOperationState::OutcomeUnknown, "first"),
            report(WorktreeOperationState::MalformedPayload, "second"),
            report(WorktreeOperationState::Created, "made"),
            report(WorktreeOperationState::NotCreated, "stopped"),
        ])));
        assert!(app.status.is_none());
        let told: Vec<_> = app
            .notices
            .recent()
            .map(|entry| entry.notice.message.as_str())
            .collect();
        assert_eq!(told.len(), 2, "{told:?}");
        for detail in ["first", "second"] {
            assert!(
                told.iter().any(|message| message.ends_with(detail)),
                "{told:?}"
            );
        }
    }

    /// A report of a worktree made in `/repo` whose setup was to run.
    fn set_up_report(setup: crate::repository::WorktreeSetupIntent) -> WorktreeOperationReport {
        use crate::repository::{BaseRevision, ValidatedBranchName, WorktreeLock, WorktreeRecord};
        let operation_id = OperationId::new();
        WorktreeOperationReport {
            operation_id,
            generation: 7,
            request: Some(CreateWorktreeRequest {
                repository: "/repo".into(),
                managed_root: "/repo/.worktrees".into(),
                managed_ignore_root: None,
                destination: "/repo/.worktrees/topic".into(),
                branch: ValidatedBranchName::parse("topic").unwrap(),
                base: BaseRevision::object_id("a".repeat(40)).unwrap(),
                track: false,
                operation_id,
                setup_intent: Some(setup),
                resolution_warnings: Vec::new(),
                replaces_missing: false,
            }),
            state: WorktreeOperationState::Created,
            outcome: Some(WorktreeCreationOutcome::Created {
                worktree: WorktreeRecord {
                    id: crate::model::WorktreeId::new(),
                    path: "/repo/.worktrees/topic".into(),
                    created_at_unix_ms: None,
                    head_oid: None,
                    branch: Some("refs/heads/topic".into()),
                    detached: false,
                    bare: false,
                    lock: WorktreeLock::default(),
                    prunable_reason: None,
                },
                warnings: Vec::new(),
            }),
            detail: String::new(),
            created_at_unix_ms: 42,
        }
    }

    fn setup(handled: Option<bool>) -> crate::repository::WorktreeSetupIntent {
        crate::repository::WorktreeSetupIntent {
            primary: Some("/repo".into()),
            plan: Some(crate::repository::WorktreeSetupPlan {
                copy: vec![".env".into()],
                commands: vec!["true".into()],
                fingerprint: "b".repeat(64),
            }),
            skip: false,
            handled,
        }
    }

    #[test]
    fn a_setup_no_window_began_is_offered_and_no_other() {
        let skipped = crate::repository::WorktreeSetupIntent {
            skip: true,
            ..setup(Some(false))
        };
        for (what, intent, offered) in [
            ("never began", setup(Some(false)), true),
            ("handed over or declined", setup(Some(true)), false),
            ("recorded by an earlier version", setup(None), false),
            ("skipped", skipped, false),
        ] {
            let (mut app, _) = app_with_repo();
            drop(app.restore_worktree_operations(Ok(vec![set_up_report(intent)])));
            let actions: Vec<_> = app
                .notices
                .recent()
                .flat_map(|entry| app.logged_actions(entry))
                .map(|action| action.label)
                .collect();
            assert_eq!(actions.len(), usize::from(offered), "{what}");
            assert!(actions.iter().all(|label| label == "Run setup"));
        }
    }

    /// The person may recreate a worktree where an older one was.
    #[test]
    fn a_setup_is_offered_only_for_the_folder_its_creation_made() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let worktree = root.join(".worktrees/topic");
        std::fs::create_dir_all(&worktree).unwrap();
        let Some(born) =
            crate::repository::worktree_birth_time(&std::fs::metadata(&worktree).unwrap())
        else {
            return; // The filesystem doesn't say when a folder was made.
        };
        for (made, offered) in [(born, true), (born - 1, false)] {
            let mut report = set_up_report(setup(Some(false)));
            let request = report.request.as_mut().unwrap();
            request.repository.clone_from(&root);
            request.managed_root = root.join(".worktrees");
            request.destination.clone_from(&worktree);
            let (app, _directory) = reopened_with(&report, |row| {
                row.payload["outcome"]["worktree"]["created_at_unix_ms"] = made.into();
            });
            let reports = answer(
                app.rehydrate_worktree_operations(),
                |message| match message {
                    Message::WorktreeOperationsRehydrated(reports) => Some(reports),
                    _ => None,
                },
            )
            .unwrap();
            assert_eq!(reports.len(), 1);
            assert_eq!(waits_for_setup(&reports[0]), offered);
        }
    }

    #[test]
    fn making_a_worktree_again_withdraws_the_older_ones_setup_offer() {
        let (mut app, project) = app_with_repo();
        let old = set_up_report(setup(Some(false)));
        let offer = NoticeKey::WorktreeSetup(old.operation_id);
        drop(app.restore_worktree_operations(Ok(vec![old])));
        assert!(app.notice_stands(offer.clone()));
        let again = set_up_report(setup(Some(false)));
        let id = again.operation_id;
        app.worktree_operations.insert(
            id,
            ActiveWorktreeOperation {
                generation: again.generation,
                request: again.request.clone(),
                created_worktree: None,
                finished: false,
                state: None,
                ..created(project, "topic")
            },
        );
        drop(app.finish_worktree_operation(id, again.generation, Ok(again)));
        assert!(!app.notice_stands(offer));
    }

    /// An app whose journal has `report`, in a row that `edit` changes, as a
    /// restart finds it.
    fn reopened_with(
        report: &WorktreeOperationReport,
        edit: impl FnOnce(&mut crate::repository::PendingOperation),
    ) -> (Cagents, tempfile::TempDir) {
        use crate::{
            persistence::PendingOperationStatus,
            repository::test_fixture::settled_setup_creation_fixture,
        };
        let (mut app, _) = app_with_repo();
        let request = report.request.as_ref().unwrap();
        app.sidebar_model.projects[0]
            .repository
            .clone_from(&request.repository);
        let directory = tempfile::tempdir().unwrap();
        let (session, _) = SessionRuntime::open(
            directory.path().join("state.sqlite3"),
            crate::model::BootId::new("restored-setup"),
        )
        .unwrap();
        let mut row = settled_setup_creation_fixture(request);
        edit(&mut row);
        let store = session.operation_store();
        store.begin_operation(&row).unwrap();
        store
            .resolve_operation(row.id, PendingOperationStatus::Applied)
            .unwrap();
        app.session = Some(session);
        drop(app.restore_worktree_operations(Ok(vec![report.clone()])));
        (app, directory)
    }

    /// What `task` answers, as `pick` finds it among its messages.
    fn answer<T>(task: Task<Message>, pick: impl Fn(Message) -> Option<T>) -> T {
        use cosmic::iced::futures::StreamExt;
        crate::app::tests::current_thread_runtime().block_on(async {
            let mut stream = iced::runtime::task::into_stream(task).expect("a task");
            loop {
                if let iced::runtime::Action::Output(cosmic::Action::App(message)) =
                    stream.next().await.expect("the task answers")
                    && let Some(answer) = pick(message)
                {
                    break answer;
                }
            }
        })
    }

    fn handled(app: &Cagents, id: OperationId) -> serde_json::Value {
        let store = app.session.as_ref().unwrap().operation_store();
        let row = store.journaled_worktree_operation(id).unwrap().unwrap();
        row.payload["request"]["setup_intent"]["handled"].clone()
    }

    fn prepared(message: Message) -> Option<Message> {
        matches!(message, Message::WorktreeSetupPrepared { .. }).then_some(message)
    }

    /// Commands for `id`, whose files began to be copied at `asked`.
    fn commands_ready(id: OperationId, asked: Instant) -> Message {
        Message::WorktreeSetupPrepared {
            creation: id,
            asked,
            worktree: TOPIC.into(),
            result: Ok(Box::new(crate::worktree_setup::SetupPreparation {
                command: Some("true".into()),
                ..Default::default()
            })),
        }
    }

    fn setup_terminals(app: &Cagents) -> usize {
        app.durable
            .cards
            .iter()
            .filter(|card| {
                matches!(&card.kind, CardKind::Terminal(session)
                    if session.launch.environment.contains_key("CAGENTS_WORKTREE_SETUP"))
            })
            .count()
    }

    /// Whether a notice gives `reason` beneath what it says.
    fn told_why(app: &Cagents, reason: &str) -> bool {
        app.notices
            .recent()
            .filter_map(|entry| entry.notice.details.as_deref())
            .any(|details| details.contains(reason))
    }

    #[test]
    fn a_dismissed_setup_offer_is_not_made_again() {
        let report = set_up_report(setup(Some(false)));
        let id = report.operation_id;
        let (mut app, _directory) = reopened_with(&report, |_| {});
        assert_eq!(handled(&app, id), serde_json::json!(false));
        let entry = app.notices.recent().next().expect("the offer").id;
        let dismissed = app.acknowledge_notices(Some(entry));
        crate::app::tests::settle_settings_task(&mut app, dismissed);
        assert_eq!(handled(&app, id), serde_json::json!(true));
    }

    /// Setup runs the project's commands on what is checked out, which was
    /// reviewed at another commit.
    #[test]
    fn a_changed_pull_request_checkout_is_not_set_up() {
        use crate::{
            github::GitHubRepoKey,
            repository::{Oid, PrWorktreeCreationConsent, ValidatedBranchName},
        };
        let report = set_up_report(setup(Some(false)));
        let id = report.operation_id;
        let consent = PrWorktreeCreationConsent::new(
            GitHubRepoKey::new("github.com", None, "o", "r").unwrap(),
            ValidatedBranchName::parse("topic").unwrap(),
            Oid::parse("a".repeat(40)).unwrap(),
            "origin".into(),
            false,
        )
        .unwrap();
        // It may also have changed only once its files were copied, hours
        // before Run setup is pressed.
        for ready in [false, true] {
            let (mut app, _directory) = reopened_with(&report, |row| {
                row.payload["pr_checkout"] = serde_json::to_value(&consent).unwrap();
            });
            if ready {
                let asked = Instant::now();
                press(&app);
                drop(app.update(commands_ready(id, asked)));
                assert!(app.notice_stands(NoticeKey::WorktreeSetup(id)));
                assert_eq!(handled(&app, id), serde_json::json!(false));
            }
            let task = app.run_worktree_setup(id);
            assert!(!app.notice_stands(NoticeKey::WorktreeSetup(id)));
            let again = app.run_worktree_setup(id);
            assert!(
                iced::runtime::task::into_stream(again).is_none(),
                "a second press runs nothing"
            );
            let refused = answer(task, prepared);
            drop(app.update(refused));
            assert_eq!(setup_terminals(&app), 0);
            assert!(told_why(&app, "no longer matches"));
            assert_eq!(handled(&app, id), serde_json::json!(true));
        }
    }

    /// Commands that never ran are offered again after a restart, and run only
    /// while the setup file is the one that was trusted.
    #[test]
    fn a_ready_setup_outlives_a_restart_and_is_checked_again_when_chosen() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let worktree = root.join(".worktrees/topic");
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .current_dir(&root)
                .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init", "-q"]);
        git(&["commit", "--allow-empty", "-qm", "first"]);
        git(&["worktree", "add", "-q", "-b", "topic", ".worktrees/topic"]);
        let file = root.join(".cagents/worktree.toml");
        std::fs::create_dir(root.join(".cagents")).unwrap();
        std::fs::write(&file, "setup = \"true\"\n").unwrap();
        let plan = crate::worktree_setup::load(&root).unwrap().unwrap();
        crate::worktree_setup::trust(&root, &plan, &CancellationToken::new()).unwrap();

        let mut report = set_up_report(crate::repository::WorktreeSetupIntent {
            primary: Some(root.clone()),
            plan: Some(plan),
            ..setup(Some(false))
        });
        let id = report.operation_id;
        let request = report.request.as_mut().unwrap();
        request.repository.clone_from(&root);
        request.managed_root = root.join(".worktrees");
        request.destination.clone_from(&worktree);
        let Some(WorktreeCreationOutcome::Created { worktree: made, .. }) = &mut report.outcome
        else {
            panic!("it was created")
        };
        made.path.clone_from(&worktree);
        let born = crate::repository::worktree_birth_time(&std::fs::metadata(&worktree).unwrap());
        let (mut app, _state) = reopened_with(&report, |row| {
            row.payload["outcome"]["worktree"]["created_at_unix_ms"] = serde_json::json!(born);
        });

        let task = app.run_worktree_setup(id);
        press(&app);
        let ready = answer(task, prepared);
        drop(app.update(ready));
        assert_eq!(setup_terminals(&app), 0);
        assert!(app.notice_stands(NoticeKey::WorktreeSetup(id)));
        assert_eq!(handled(&app, id), serde_json::json!(false));
        if born.is_some() {
            let reports = answer(
                app.rehydrate_worktree_operations(),
                |message| match message {
                    Message::WorktreeOperationsRehydrated(reports) => Some(reports),
                    _ => None,
                },
            )
            .unwrap();
            assert!(waits_for_setup(&reports[0]), "a restart offers it again");
        }

        std::fs::write(&file, "setup = \"false\"\n").unwrap();
        let task = app.run_worktree_setup(id);
        let refused = answer(task, prepared);
        drop(app.update(refused));
        assert_eq!(setup_terminals(&app), 0);
        assert!(told_why(&app, "configuration changed"));
        assert_eq!(handled(&app, id), serde_json::json!(true));
    }

    #[test]
    fn retained_cancel_is_once_and_stale_stages_do_not_advance() {
        for stage in [
            None,
            Some(WorktreeProgressStage::RunningGit),
            Some(WorktreeProgressStage::Reconciling),
        ] {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let id = OperationId::new();
            let token = CancellationToken::new();
            app.worktree_operations.insert(
                id,
                ActiveWorktreeOperation {
                    project: ProjectId::new(),
                    created_worktree: None,
                    generation: 2,
                    request: None,
                    token: Some(token.clone()),
                    receiver: None,
                    stage,
                    started: Instant::now(),
                    termination_requested: false,
                    finished: false,
                    detail: "accepted".into(),
                    completed_elapsed: None,
                    restored: false,
                    listed: false,
                    label: "review".into(),
                    state: None,
                    draft: None,
                    lost: false,
                    losses: 0,
                    taken_on: false,
                    elsewhere: false,
                    setup_waits: false,
                    ready_setup: false,
                    setup_chosen: false,
                    outdated_origin: None,
                },
            );
            assert_eq!(
                app.window_update_blocker().as_deref(),
                Some(
                    "The worktree review is still being made. Wait for it, or cancel it in the sidebar, before updating."
                )
            );
            let _ = app.cancel_worktree_operation(id);
            let _ = app.cancel_worktree_operation(id);
            assert!(token.is_cancelled());
            assert!(app.worktree_operations[&id].termination_requested);
            assert!(!app.worktree_operations[&id].finished);
            let _ = app.worktree_progress(WorktreeProgressEvent {
                operation_id: id,
                generation: 1,
                stage: WorktreeProgressStage::Finished,
            });
            assert_eq!(app.worktree_operations[&id].stage, stage);
            let _ = app.finish_worktree_operation(id, 1, Err("stale worker".into()));
            assert!(!app.worktree_operations[&id].finished);
            let _ = app.worktree_progress(WorktreeProgressEvent {
                operation_id: id,
                generation: 2,
                stage: WorktreeProgressStage::Reconciling,
            });
            assert_eq!(
                app.worktree_operations[&id].stage,
                Some(WorktreeProgressStage::Reconciling)
            );
            let _ =
                app.finish_worktree_operation(id, 2, Err("worker lost; reconcile journal".into()));
            assert!(app.worktree_operations[&id].finished);
            assert_eq!(
                app.worktree_operations[&id].state,
                Some(WorktreeOperationState::OutcomeUnknown),
                "a lost worker leaves the outcome unknown until the journal settles it"
            );
            assert!(app.worktree_operations[&id].token.is_none());
        }
    }

    /// A deleted worktree is never listed again, so the creation that made it
    /// must not be left waiting for it (#245).
    #[test]
    fn deleting_a_created_worktree_forgets_its_creation() {
        let (mut app, project) = app_with_repo();
        let deleted = OperationId::new();
        let other = OperationId::new();
        app.worktree_operations
            .insert(deleted, created(project, "/repo/worktrees/deleted"));
        app.worktree_operations
            .insert(other, created(project, "/repo/worktrees/other"));
        app.sync_worktree_operation_rows();
        assert_eq!(app.sidebar_model.projects[0].operations.len(), 2);

        app.forget_worktree_creation(Path::new("/repo/worktrees/deleted"));
        assert!(!app.worktree_operations.contains_key(&deleted));
        assert!(app.worktree_operations.contains_key(&other));
        assert_eq!(
            app.sidebar_model.projects[0]
                .operations
                .iter()
                .map(|row| row.id)
                .collect::<Vec<_>>(),
            vec![other]
        );
    }

    /// The checkout listed it once, so its absence later says it was removed
    /// elsewhere: nothing would ever list it again.
    #[test]
    fn a_created_worktree_removed_elsewhere_leaves_no_waiting_row() {
        let (mut app, project) = app_with_repo();
        let worktree = crate::repository::WorktreeRecord {
            id: crate::model::WorktreeId::new(),
            path: "/repo/worktrees/topic".into(),
            created_at_unix_ms: None,
            head_oid: None,
            branch: Some("refs/heads/topic".into()),
            detached: false,
            bare: false,
            lock: crate::repository::WorktreeLock::default(),
            prunable_reason: None,
        };
        let id = OperationId::new();
        app.worktree_operations
            .insert(id, created(project, "/repo/worktrees/topic"));
        app.sync_worktree_operation_rows();
        assert_eq!(app.sidebar_model.projects[0].operations.len(), 1);

        // The window shows what it created without waiting for a listing.
        drop(app.update(Message::WorktreeCreated {
            creation: id,
            project_id: project,
            repository: "/repo".into(),
            worktree,
            warnings: Vec::new(),
            resumes: None,
        }));
        assert!(app.sidebar_model.projects[0].operations.is_empty());

        app.sidebar_model.projects[0].worktrees.clear();
        app.sync_worktree_operation_rows();
        assert!(app.sidebar_model.projects[0].operations.is_empty());
    }

    const TOPIC: &str = "/repo/.worktrees/topic";

    /// A creation under way in `project`, and the report it ends with.
    fn creating(app: &mut Cagents, project: ProjectId) -> WorktreeOperationReport {
        let report = set_up_report(setup(Some(false)));
        app.worktree_operations.insert(
            report.operation_id,
            ActiveWorktreeOperation {
                generation: report.generation,
                request: report.request.clone(),
                created_worktree: None,
                finished: false,
                state: None,
                ..created(project, "topic")
            },
        );
        report
    }

    fn press(app: &Cagents) {
        app.input_focus
            .input_trace
            .record(&iced::Event::Mouse(iced::mouse::Event::ButtonPressed(
                iced::mouse::Button::Left,
            )));
    }

    /// What the finished creation tells the window it made.
    fn announced(app: &mut Cagents, report: WorktreeOperationReport) -> Message {
        let (id, generation) = (report.operation_id, report.generation);
        let done = app.finish_worktree_operation(id, generation, Ok(report));
        answer(done, |message| {
            matches!(message, Message::WorktreeCreated { .. }).then_some(message)
        })
    }

    /// The standing offer to open what `id` made: its text and its action.
    fn offered(app: &Cagents, id: OperationId) -> Option<(String, Vec<String>)> {
        app.notices
            .recent()
            .find(|entry| entry.notice.key == Some(NoticeKey::WorktreeCreate(id)))
            .map(|entry| {
                (
                    entry.notice.message.clone(),
                    app.logged_actions(entry)
                        .into_iter()
                        .map(|action| action.label.into_owned())
                        .collect(),
                )
            })
    }

    #[test]
    fn a_new_worktree_moves_only_someone_who_still_waits_for_it() {
        for went_on in [false, true] {
            let (mut app, project) = app_with_repo();
            let before = app.active_workspace.clone();
            let report = creating(&mut app, project);
            let id = report.operation_id;
            if went_on {
                press(&app);
            }
            let made = announced(&mut app, report);
            drop(app.update(made));
            assert_eq!(app.sidebar_model.projects[0].worktrees.len(), 1);
            if !went_on {
                assert_eq!(app.active_workspace.as_deref(), Some(Path::new(TOPIC)));
                assert_eq!(offered(&app, id), None);
                continue;
            }
            assert_eq!(app.active_workspace, before, "they keep their place");
            assert_eq!(
                offered(&app, id),
                Some((
                    format!("Created worktree {TOPIC}. Its setup runs when you open it."),
                    vec!["Open worktree".to_owned()]
                ))
            );
            drop(app.update(Message::OpenCreatedWorktree(id)));
            assert_eq!(app.active_workspace.as_deref(), Some(Path::new(TOPIC)));
            assert_eq!(offered(&app, id), None);
            assert!(!app.worktree_operations[&id].setup_waits);
        }
    }

    /// What held the arrival back was itself something else to do.
    #[test]
    fn a_new_worktree_held_by_a_dialog_is_offered_when_it_closes() {
        let (mut app, project) = app_with_repo();
        let before = app.active_workspace.clone();
        let report = creating(&mut app, project);
        let id = report.operation_id;
        let made = announced(&mut app, report);
        app.resume_ui.open = true;
        drop(app.update(made));
        assert_eq!(app.deferred_navigation.len(), 1);
        press(&app);
        let released = crate::app::tests::ready_app_messages(app.update(Message::CancelDialog));
        for message in released {
            if matches!(message, Message::WorktreeCreated { .. }) {
                drop(app.update(message));
            }
        }
        assert_eq!(app.active_workspace, before);
        assert!(offered(&app, id).is_some());
    }

    /// A setup's terminal takes the keyboard, so it waits for whoever opens
    /// the worktree, in whichever window and from wherever they do.
    #[test]
    fn a_setup_nobody_waits_for_runs_once_its_worktree_is_opened() {
        for elsewhere in [false, true] {
            let (mut app, project) = app_with_repo();
            let report = creating(&mut app, project);
            let id = report.operation_id;
            if elsewhere {
                app.worktree_operations.get_mut(&id).unwrap().elsewhere = true;
            } else {
                press(&app);
            }
            drop(app.finish_worktree_operation(id, report.generation, Ok(report)));
            assert!(app.worktree_operations[&id].setup_waits);
            let opened = app.arrive_in_created_worktree(Path::new(TOPIC));
            assert!(!app.worktree_operations[&id].setup_waits);
            let set_up = answer(opened, |message| match message {
                Message::WorktreeSetupPrepared { worktree, .. } => Some(worktree),
                _ => None,
            });
            assert_eq!(set_up, Path::new(TOPIC));
        }
    }

    #[test]
    fn an_offered_worktree_says_its_chat_waits_and_goes_with_the_worktree() {
        let (mut app, project) = app_with_repo();
        let id = OperationId::new();
        app.worktree_operations.insert(
            id,
            ActiveWorktreeOperation {
                draft: Some(WorktreeDraft {
                    resumes: Some(crate::app::resume_ui::ReturningChat::for_test(Some(
                        "topic",
                    ))),
                    ..WorktreeDraft::branch("topic")
                }),
                ..created(project, TOPIC)
            },
        );
        app.resume_ui.missing.insert(TOPIC.into());
        app.offer_created_worktree(id, Path::new(TOPIC), &[]);
        assert!(app.resume_ui.missing.is_empty(), "its folder is there");
        let notice = app.status.clone().expect("the offer");
        assert_eq!(
            notice.message,
            format!("Created worktree {TOPIC}. The chat resumes when you open it.")
        );

        app.forget_worktree_creation(Path::new(TOPIC));
        assert!(!app.notice_stands(NoticeKey::WorktreeCreate(id)));
    }

    /// A device lists what it made only once its project is read again, and
    /// the person can go on until then.
    #[test]
    fn a_worktree_made_on_a_device_moves_only_someone_who_still_waits_for_it() {
        for pressed in ["never", "before it was made", "before it was listed"] {
            let (mut app, project) = app_with_repo();
            let before = app.active_workspace.clone();
            let id = OperationId::new();
            app.worktree_operations.insert(id, created(project, TOPIC));
            if pressed == "before it was made" {
                press(&app);
            }
            drop(app.enter_created_device_worktree(id, project, TOPIC.into(), &[], None));
            if pressed == "before it was listed" {
                press(&app);
            }
            topic_listed(&mut app);
            drop(app.update(Message::EnterDeviceProject));
            if pressed == "never" {
                assert_eq!(app.active_workspace.as_deref(), Some(Path::new(TOPIC)));
                assert_eq!(offered(&app, id), None);
            } else {
                assert_eq!(app.active_workspace, before, "{pressed}");
                assert!(offered(&app, id).is_some(), "{pressed}");
            }
        }
    }

    fn topic_listed(app: &mut Cagents) {
        let row = &mut app.sidebar_model.projects[0];
        row.reloading = false;
        row.worktrees.push(SidebarWorktree::new(
            crate::model::WorktreeId::new(),
            TOPIC.into(),
            Some("topic".into()),
            false,
            false,
            None,
            None,
            None,
        ));
    }

    #[test]
    fn a_checkout_whose_pull_request_changed_says_its_setup_waits_and_leads_there() {
        let (mut app, project) = app_with_repo();
        let id = OperationId::new();
        app.worktree_operations.insert(
            id,
            ActiveWorktreeOperation {
                setup_waits: true,
                ..created(project, TOPIC)
            },
        );
        drop(app.offer_outdated_checkout(id, project, Path::new(TOPIC)));
        app.report_status_notice();
        let (message, ways) = offered(&app, id).expect("the warning");
        assert!(
            message.ends_with(&format!("{TOPIC}. Its setup runs when you open it.")),
            "{message}"
        );
        assert!(ways.is_empty(), "the project doesn't list it yet");
        topic_listed(&mut app);
        let (_, ways) = offered(&app, id).expect("the warning");
        assert_eq!(ways, ["Open worktree"]);
    }

    /// A device hands a setup out once, to whichever window asks, and lists it
    /// as waiting until then. No window opens its terminal unasked.
    #[test]
    fn a_devices_setup_waits_for_whoever_opens_its_worktree() {
        const CHILD: &str = "CAGENTS_TEST_DEVICE_SETUP";
        const TEST: &str =
            "app::worktree_operations::tests::a_devices_setup_waits_for_whoever_opens_its_worktree";
        if std::env::var_os(CHILD).is_none() {
            let root = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture"])
                .env(CHILD, "1")
                .env("XDG_CONFIG_HOME", root.path().join("config"))
                .env("XDG_DATA_HOME", root.path().join("data"))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return;
        }
        crate::device::save(crate::device::Device {
            name: "studio".into(),
            host: "build-host".into(),
            executable: "cagents".into(),
        })
        .unwrap();
        crate::device::select(Some("studio")).unwrap();

        // Someone waits until it is made, and goes on before it is listed.
        let (mut app, project) = app_with_repo();
        let report = creating(&mut app, project);
        let id = report.operation_id;
        let made = announced(&mut app, report);
        assert!(app.worktree_operations[&id].setup_waits);
        drop(app.update(made));
        press(&app);
        topic_listed(&mut app);
        drop(app.update(Message::EnterDeviceProject));
        assert!(app.worktree_operations[&id].setup_waits);
        let (message, _) = offered(&app, id).expect("the offer");
        assert!(
            message.ends_with("Its setup runs when you open it."),
            "{message}"
        );

        // The device lists it again, to a window opened since.
        let list = |app: &mut Cagents, report: &WorktreeOperationReport, setup_waits| {
            drop(app.restore_device_worktrees(
                false,
                Ok(vec![crate::worktree_creation::Operation::Finished {
                    report: Box::new(report.clone()),
                    setup_waits,
                }]),
            ));
        };
        let reopened = || {
            let (mut app, _) = app_with_repo();
            topic_listed(&mut app);
            let report = set_up_report(setup(Some(false)));
            list(&mut app, &report, true);
            let offer = NoticeKey::WorktreeSetup(report.operation_id);
            assert!(app.notice_stands(offer.clone()));
            assert!(app.worktree_operations[&report.operation_id].setup_waits);
            (app, report, offer)
        };

        // Another window ran it meanwhile.
        let (mut app, report, offer) = reopened();
        list(&mut app, &report, false);
        assert!(!app.notice_stands(offer.clone()));
        assert!(!app.worktree_operations[&report.operation_id].setup_waits);

        // Dismissed, it isn't offered again.
        let (mut app, report, offer) = reopened();
        drop(app.update(Message::DismissAllNotices));
        list(&mut app, &report, true);
        assert!(!app.notice_stands(offer.clone()));
        assert!(!app.worktree_operations[&report.operation_id].setup_waits);

        // It runs once, from the notice or by opening the worktree, and is
        // offered again only if the device couldn't answer.
        for from_notice in [true, false] {
            let (mut app, report, offer) = reopened();
            let id = report.operation_id;
            drop(if from_notice {
                app.run_worktree_setup(id)
            } else {
                app.arrive_in_created_worktree(Path::new(TOPIC))
            });
            assert!(!app.worktree_operations[&id].setup_waits);
            list(&mut app, &report, true);
            assert!(!app.notice_stands(offer.clone()), "it is under way");
            drop(app.update(Message::WorktreeSetupPrepared {
                creation: id,
                asked: Instant::now(),
                worktree: TOPIC.into(),
                result: Err("offline".into()),
            }));
            list(&mut app, &report, true);
            assert!(app.notice_stands(offer.clone()));
        }

        // Another window was faster. Only someone who asked for it is told.
        for from_notice in [true, false] {
            let (mut app, report, _) = reopened();
            let id = report.operation_id;
            drop(if from_notice {
                app.run_worktree_setup(id)
            } else {
                app.arrive_in_created_worktree(Path::new(TOPIC))
            });
            drop(app.update(Message::WorktreeSetupPrepared {
                creation: id,
                asked: Instant::now(),
                worktree: TOPIC.into(),
                result: Ok(Box::new(crate::worktree_setup::SetupPreparation {
                    skipped: true,
                    ..Default::default()
                })),
            }));
            let told = app
                .notices
                .recent()
                .any(|entry| entry.notice.message == "Another window is already setting it up.");
            assert_eq!(told, from_notice);
        }

        // The device can't check the commands again once someone went on, so
        // the notice leads to the worktree and says how to run them there.
        let (mut app, report, offer) = reopened();
        let id = report.operation_id;
        let asked = Instant::now();
        drop(app.arrive_in_created_worktree(Path::new(TOPIC)));
        press(&app);
        drop(app.update(commands_ready(id, asked)));
        let entry = app
            .notices
            .recent()
            .find(|entry| entry.notice.key == Some(offer.clone()))
            .expect("how to run it");
        let message = &entry.notice.message;
        assert!(message.contains("`cagents work setup run .`"), "{message}");
        let ways = app.logged_actions(entry);
        assert_eq!(ways.len(), 1);
        assert_eq!(ways[0].label, "Open worktree");
        let open = ways[0].message.clone();
        drop(app.update(open));
        assert_eq!(setup_terminals(&app), 0);
        assert!(app.notice_stands(offer), "it says how");

        // A window that saw another's creation finish leaves that one time to
        // set it up, and offers to once it seems gone.
        let (mut app, project) = app_with_repo();
        topic_listed(&mut app);
        let report = creating(&mut app, project);
        let id = report.operation_id;
        app.worktree_operations.get_mut(&id).unwrap().elsewhere = true;
        drop(app.finish_worktree_operation(id, report.generation, Ok(report.clone())));
        list(&mut app, &report, true);
        assert!(!app.notice_stands(NoticeKey::WorktreeSetup(id)));
        let operation = app.worktree_operations.get_mut(&id).unwrap();
        operation.started = Instant::now().checked_sub(Duration::from_secs(60)).unwrap();
        operation.completed_elapsed = Some(Duration::ZERO);
        list(&mut app, &report, true);
        assert!(app.notice_stands(NoticeKey::WorktreeSetup(id)));
    }

    /// The files take a while to copy, and the person can go on until then. A
    /// workspace that is reopening takes no new terminal either.
    #[test]
    fn a_setup_ready_after_someone_went_on_is_offered_and_opens_no_terminal() {
        for held_by in ["nothing", "a press", "a reopening workspace"] {
            let held = held_by != "nothing";
            let (mut app, project) = app_with_repo();
            let report = set_up_report(setup(Some(false)));
            let id = report.operation_id;
            app.worktree_operations.insert(
                id,
                ActiveWorktreeOperation {
                    request: report.request,
                    ..created(project, TOPIC)
                },
            );
            topic_listed(&mut app);
            let before = app.active_workspace.clone();
            let asked = Instant::now();
            match held_by {
                "a press" => press(&app),
                "a reopening workspace" => app.set_workspace_reopening(Some(
                    crate::app::shared_views::WorkspaceReopening::Unverified,
                )),
                _ => {}
            }
            drop(app.update(commands_ready(id, asked)));
            let offer = NoticeKey::WorktreeSetup(id);
            assert_eq!(setup_terminals(&app), usize::from(!held), "{held_by}");
            assert_eq!(app.notice_stands(offer.clone()), held, "{held_by}");
            if !held {
                continue;
            }
            assert_eq!(app.active_workspace, before);
            app.set_workspace_reopening(None);
            // It opens the worktree, and starts nothing before it was checked.
            drop(app.update(Message::RunWorktreeSetup(id)));
            assert_eq!(app.active_workspace.as_deref(), Some(Path::new(TOPIC)));
            assert_eq!(setup_terminals(&app), 0);
            assert!(!app.notice_stands(offer));
            drop(app.update(commands_ready(id, Instant::now())));
            assert_eq!(setup_terminals(&app), 1);
        }
    }

    #[test]
    fn created_worktree_notice_writes_the_home_folder_as_the_app_does() {
        let home = crate::ui_controls::home_folder().expect("tests run with a home directory");
        let notice = created_worktree_notice(&home.join("app/.worktrees/topic"), &[]);
        assert_eq!(notice.message, "Created worktree ~/app/.worktrees/topic");
    }

    #[test]
    fn created_worktree_notice_names_a_cached_base() {
        let path = Path::new("/repo/.worktrees/topic");
        let clean = created_worktree_notice(path, &[]);
        assert_eq!(clean.severity, NoticeSeverity::Success);
        assert_eq!(clean.message, "Created worktree /repo/.worktrees/topic");
        let warning = crate::process::ProcessFailure {
            kind: crate::process::ProcessFailureKind::Exit,
            program: "git".into(),
            exit_code: Some(128),
            signal: None,
            stdout: Vec::new(),
            stderr: b"fatal: unable to access 'https://git.example.invalid/app.git/'\n".to_vec(),
            message: "Couldn't fetch origin/topic, so this starts from the copy fetched earlier"
                .into(),
            started: true,
        };
        let cached = created_worktree_notice(path, std::slice::from_ref(&warning));
        assert_eq!(cached.severity, NoticeSeverity::Warning);
        assert_eq!(
            cached.message,
            "Created worktree /repo/.worktrees/topic. Couldn't fetch origin/topic, so this \
             starts from the copy fetched earlier: fatal: unable to access \
             'https://git.example.invalid/app.git/'"
        );
        assert_eq!(cached.details, None);
        let mut unlock = warning.clone();
        unlock.stderr.clear();
        unlock.message = "worktree unlock failed".into();
        let both = created_worktree_notice(path, &[warning, unlock]);
        assert_eq!(both.details.as_deref(), Some("worktree unlock failed"));
    }
}
