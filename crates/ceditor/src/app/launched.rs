//! Files a launch names: this editor's own, opened after the saved tabs, or
//! a later launch's, handed to this editor instead of starting another.
use super::*;
use crate::launch::{Handoff, Target};

/// What closing the last tab does to the window.
#[derive(Debug, Default)]
pub(super) enum LastTab {
    /// Leaves it open and empty, as any editor's.
    #[default]
    Stays,
    /// Something waits for this window, and nothing it named has opened yet.
    Awaited,
    /// Closes the window, which is all the waiting command waits for.
    Closes {
        /// What the notices said as the first tab opened, or as their list
        /// last closed. Anything added since, such as where an edit was kept,
        /// is read first.
        told: Option<String>,
    },
}

impl Editor {
    /// Whether the last tab of a window something waits for has closed, with
    /// nothing left to ask, save or say.
    pub(super) fn waited_tabs_done(&self) -> bool {
        let LastTab::Closes { told } = &self.last_tab else {
            return false;
        };
        self.tabs.is_empty()
            && !self.modal_open()
            && self.pending_save_as.is_empty()
            && self.opening_saved_notes.is_empty()
            && (self.notice.is_none() || self.notice == *told)
    }

    /// Closes the window as its own close control does, once an update leaves
    /// it done; `was_done` says it already was before that update.
    pub(super) fn close_with_last_tab(&mut self, was_done: bool) -> Task<Message> {
        if matches!(self.last_tab, LastTab::Awaited) && !self.tabs.is_empty() {
            self.last_tab = LastTab::Closes {
                told: self.notice.clone(),
            };
        }
        if was_done || self.exiting || !self.waited_tabs_done() {
            return Task::none();
        }
        self.update(Message::CloseWindow)
    }

    /// Waits for the next request a later launch hands over.
    pub(super) fn next_launch_request(&self) -> Task<Message> {
        let Some(requests) = self.launch_requests.clone() else {
            return Task::none();
        };
        iced::Task::perform(async move { requests.recv().await.ok() }, |request| {
            request.map(Message::LaunchRequested)
        })
        .and_then(|message| iced::Task::done(cosmic::Action::App(message)))
    }

    fn allocate_launch_id(&mut self) -> u64 {
        let id = self.next_launch_id;
        self.next_launch_id = self.next_launch_id.wrapping_add(1).max(1);
        id
    }

    /// Raises the window, and opens what the launch named or brings forward
    /// the tabs that already show it. The waiting launcher receives `"ok"`
    /// only once its targets are synchronously placed in the tab strip, or
    /// `"closing"` if this window starts closing before placement.
    pub(super) fn launch_requested(&mut self, handoff: Handoff) -> Task<Message> {
        let next = self.next_launch_request();
        // A window on its way out turns the launch down, and the launch
        // waits: for this editor to close and leave it the saved tabs, or
        // for the close to be cancelled and this editor to take it.
        if self.exiting {
            handoff.decline();
            return next;
        }
        if handoff.request.targets.is_empty() && !self.restoring_session {
            if !handoff.commit() {
                return next;
            }
            let raise = self.raise_window(handoff.request.activation_token);
            return Task::batch([next, raise]);
        }
        if !handoff.begin() {
            // The launcher already timed out or disconnected before we
            // dequeued the request; drop it so no duplicate tabs open.
            return next;
        }
        let raise = self.raise_window(handoff.request.activation_token.clone());
        if self.restoring_session {
            // Opened after the saved tabs, as they would have been.
            self.deferred_handoffs.push(handoff);
            return Task::batch([next, raise]);
        }
        let launch_id = self.allocate_launch_id();
        let targets = handoff.request.targets.clone();
        self.in_flight_launches.insert(launch_id, handoff);
        self.selection_epoch = self.selection_epoch.wrapping_add(1);
        Task::batch([
            next,
            raise,
            Self::open_launch_groups(vec![(Some(launch_id), targets)], self.selection_epoch),
        ])
    }

    /// Turns down every external launch that has not yet been placed into
    /// tabs so waiting launchers receive `"closing"` instead of hanging or
    /// being lost when the window exits.
    pub(super) fn decline_pending_launches(&mut self) {
        for handoff in std::mem::take(&mut self.deferred_handoffs) {
            handoff.decline();
        }
        for (_, handoff) in self.in_flight_launches.drain() {
            handoff.decline();
        }
    }

    /// Closes the launch request channel at the point of no return on exit,
    /// declining both pending handoffs and any requests still buffered in the
    /// channel (even while `main` still holds its `Instance` receiver clone).
    pub(super) fn close_launch_requests(&mut self) {
        self.decline_pending_launches();
        if let Some(requests) = self.launch_requests.take() {
            requests.close();
            while let Ok(handoff) = requests.try_recv() {
                handoff.decline();
            }
        }
    }

    /// Leaves the closing state and resumes any deferred targets belonging to
    /// this window, and autosave of the edits it would have discarded.
    pub(super) fn cancel_exit(&mut self) -> Task<Message> {
        let mut tasks = Vec::new();
        for tab in &mut self.tabs {
            if std::mem::take(&mut tab.discard_on_exit) {
                tasks.push(repository_task(tab.runtime.auto_save_task(tab.id)));
            }
        }
        if std::mem::replace(&mut self.exiting, false) {
            tasks.push(self.open_deferred_launches());
        }
        Task::batch(tasks)
    }

    /// Brings the window forward: with the desktop's token on Wayland,
    /// which decides whether to honor it, or by unminimizing and focusing
    /// it elsewhere.
    pub(super) fn raise_window(&self, token: Option<String>) -> Task<Message> {
        let Some(window) = self.core.main_window_id() else {
            return Task::none();
        };
        if cosmic::app::cosmic::windowing_system()
            == Some(cosmic::app::cosmic::WindowingSystem::Wayland)
        {
            iced::Task::done(cosmic::Action::Cosmic(cosmic::app::Action::Activate(
                token.unwrap_or_default(),
            )))
        } else {
            iced::window::minimize(window, false)
                .chain(iced::window::gain_focus(window))
                .map(cosmic::Action::App)
        }
    }

    /// Resolves each target, in order, in `batch`.
    pub(super) fn resolve_targets<E: ProcessExecutor>(
        batch: &mut OpenBatch<E>,
        targets: Vec<Target>,
    ) -> Launched {
        targets
            .into_iter()
            .map(|target| (target.line, batch.resolve(target.path)))
            .collect()
    }

    /// Resolves `groups` off the event loop, in order, sharing one snapshot
    /// per repository as a restored session does.
    pub(super) fn open_launch_groups(
        groups: Vec<(Option<u64>, Vec<Target>)>,
        selection_epoch: u64,
    ) -> Task<Message> {
        cosmic::task::future(async move {
            let ids: Vec<Option<u64>> = groups.iter().map(|(id, _)| *id).collect();
            let opened = tokio::task::spawn_blocking(move || {
                let mut batch = OpenBatch::new(RepositoryService::system("git"));
                groups
                    .into_iter()
                    .map(|(id, targets)| (id, Self::resolve_targets(&mut batch, targets)))
                    .collect()
            })
            .await
            .unwrap_or_else(|error| {
                let message = error.to_string();
                ids.into_iter()
                    .map(|id| (id, vec![(None, Err(message.clone()))]))
                    .collect()
            });
            Message::LaunchOpened(selection_epoch, opened)
        })
    }

    pub(super) fn launch_opened(
        &mut self,
        epoch: u64,
        groups: Vec<(Option<u64>, Launched)>,
    ) -> Task<Message> {
        // Capture whether this batch is still the latest selection once before
        // iterating: selecting an already-open tab in an earlier group bumps
        // `self.selection_epoch` and must not demote later groups in the same
        // batch to background opens.
        let current = epoch == self.selection_epoch;
        let mut tasks = Vec::new();
        let mut failures = Vec::new();
        for (launch_id, opened) in groups {
            match launch_id {
                Some(id) => {
                    let Some(handoff) = self.in_flight_launches.remove(&id) else {
                        // Already declined when closing started; discard any
                        // stale results and errors.
                        continue;
                    };
                    if self.exiting {
                        handoff.decline();
                        continue;
                    }
                    if !handoff.commit() {
                        // Timed out or launcher disconnected; do not place
                        // duplicate tabs.
                        continue;
                    }
                    tasks.push(self.place_launched(current, opened, &mut failures));
                }
                None => {
                    if self.exiting {
                        // This window's own startup targets wait for a
                        // cancelled close.
                        self.defer_launched(opened, &mut failures);
                    } else {
                        tasks.push(self.place_launched(current, opened, &mut failures));
                    }
                }
            }
        }
        // A launch from elsewhere is an answer to look at here only for
        // someone who isn't in the middle of typing here.
        if !self.window_focused {
            self.typed_since_asking = false;
        }
        tasks.push(self.report_unopened(failures));
        Task::batch(tasks)
    }

    /// Keeps what this window's own launch named for a cancelled close to open;
    /// see [`Self::open_deferred_launches`].
    pub(super) fn defer_launched(&mut self, opened: Launched, failures: &mut Vec<String>) {
        for (line, result) in opened {
            match result {
                Ok(opened) => self.deferred_launches.push(Target {
                    path: opened
                        .file
                        .as_ref()
                        .map_or_else(|| opened.root.clone(), |file| opened.root.join(file)),
                    line,
                }),
                Err(error) => failures.push(error),
            }
        }
    }

    /// Opens what launches named while the window couldn't: while the saved
    /// tabs were reopening, or while a close was in progress.
    pub(super) fn open_deferred_launches(&mut self) -> Task<Message> {
        if self.restoring_session || self.exiting {
            return Task::none();
        }
        let mut groups = Vec::new();
        if !self.deferred_launches.is_empty() {
            let deferred = std::mem::take(&mut self.deferred_launches);
            groups.push((None, deferred));
        }
        for handoff in std::mem::take(&mut self.deferred_handoffs) {
            if handoff.request.targets.is_empty() {
                let _ = handoff.commit();
                continue;
            }
            if !handoff.is_live() {
                continue;
            }
            let launch_id = self.allocate_launch_id();
            let targets = handoff.request.targets.clone();
            self.in_flight_launches.insert(launch_id, handoff);
            groups.push((Some(launch_id), targets));
        }
        if groups.is_empty() {
            return Task::none();
        }
        self.selection_epoch = self.selection_epoch.wrapping_add(1);
        Self::open_launch_groups(groups, self.selection_epoch)
    }

    /// Opens each resolved target in a tab at the end of the strip, or
    /// selects the tab that already shows it: the file's tab, or the
    /// folder's. The last one named ends up in front, unless the reader has
    /// moved on since the launch or a prompt is waiting on them.
    pub(super) fn place_launched(
        &mut self,
        current: bool,
        opened: Launched,
        failures: &mut Vec<String>,
    ) -> Task<Message> {
        let mut tasks = Vec::new();
        let current = current && !opened.is_empty();
        if current {
            // The launch is what the reader asked for now; a palette or the
            // notices list left open would hide it.
            let palette_closed = self.quick_open.take().is_some();
            tasks.push(self.close_notices());
            if palette_closed {
                tasks.push(self.resume_pending_files());
            }
        }
        let focus = current && !self.modal_open();
        for (line, result) in opened {
            let opened = match result {
                Ok(opened) => opened,
                Err(error) => {
                    failures.push(error);
                    continue;
                }
            };
            let Some(file) = &opened.file else {
                // A folder's own tab, not a file tab that happens to be in
                // the same repository.
                match self.tabs.iter().find(|tab| {
                    tab.runtime.descriptor.worktree == opened.root
                        && !tab.note
                        && tab.owned_file.is_none()
                        && tab.pending_file.is_none()
                }) {
                    Some(tab) => {
                        let id = tab.id;
                        if focus {
                            tasks.push(self.select_tab(id));
                        } else {
                            self.tell_open_behind(id);
                        }
                    }
                    None => tasks.push(self.add(opened, focus)),
                }
                continue;
            };
            let absolute = opened.root.join(file);
            let from = self.here();
            let owner = match self.file_owner(&absolute) {
                Some(owner) => {
                    if focus {
                        tasks.push(self.select_tab(owner));
                    } else {
                        self.tell_open_behind(owner);
                    }
                    owner
                }
                None => {
                    tasks.push(self.add(opened, focus));
                    let Some(added) = self.file_owner(&absolute) else {
                        continue;
                    };
                    added
                }
            };
            if let Some(line) = line {
                tasks.push(self.go_to_line_when_open(owner, &absolute, line));
                self.left(from);
            }
        }
        if focus {
            tasks.push(self.focus_active_editor());
        }
        Task::batch(tasks)
    }

    /// Lists every file or folder that couldn't be opened, with its reason.
    pub(super) fn report_unopened(&mut self, failures: Vec<String>) -> Task<Message> {
        if failures.is_empty() {
            return Task::none();
        }
        let count = failures.len();
        self.push_answer(format!(
            "{count} {} couldn't be opened:\n{}",
            if count == 1 {
                "file or folder"
            } else {
                "files or folders"
            },
            failures.join("\n")
        ))
    }
}
