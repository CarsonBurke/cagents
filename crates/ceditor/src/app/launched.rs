//! Files a launch names: this editor's own, opened after the saved tabs, or
//! a later launch's, handed to this editor instead of starting another.
use super::*;
use crate::launch::{Handoff, Target};

impl Editor {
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

    /// Raises the window, and opens what the launch named or brings forward
    /// the tabs that already show it.
    pub(super) fn launch_requested(&mut self, handoff: Handoff) -> Task<Message> {
        let next = self.next_launch_request();
        // A window on its way out turns the launch down, and the launch
        // waits: for this editor to close and leave it the saved tabs, or
        // for the close to be cancelled and this editor to take it.
        if self.exiting {
            handoff.decline();
            return next;
        }
        let request = handoff.accept();
        let raise = self.raise_window(request.activation_token);
        if request.targets.is_empty() {
            return Task::batch([next, raise]);
        }
        if self.restoring_session {
            // Opened after the saved tabs, as they would have been.
            self.deferred_launches.extend(request.targets);
            return Task::batch([next, raise]);
        }
        self.selection_epoch = self.selection_epoch.wrapping_add(1);
        Task::batch([
            next,
            raise,
            Self::open_targets(request.targets, self.selection_epoch),
        ])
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

    /// Resolves `targets` off the event loop, in order, sharing one snapshot
    /// per repository as a restored session does.
    pub(super) fn open_targets(targets: Vec<Target>, selection_epoch: u64) -> Task<Message> {
        cosmic::task::future(async move {
            let opened = tokio::task::spawn_blocking(move || {
                let mut batch = OpenBatch::new(RepositoryService::system("git"));
                Self::resolve_targets(&mut batch, targets)
            })
            .await
            .unwrap_or_else(|error| vec![(None, Err(error.to_string()))]);
            Message::LaunchOpened(selection_epoch, opened)
        })
    }

    pub(super) fn launch_opened(&mut self, epoch: u64, opened: Launched) -> Task<Message> {
        let mut failures = Vec::new();
        let task = if self.exiting {
            // The window took this launch just before it began closing.
            self.defer_launched(opened, &mut failures);
            Task::none()
        } else {
            self.place_launched(epoch, opened, &mut failures)
        };
        self.report_unopened(failures);
        task
    }

    /// Keeps what a launch named for a cancelled close to open; see
    /// [`Self::open_deferred_launches`].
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
    /// tabs were reopening, or while it was closing.
    pub(super) fn open_deferred_launches(&mut self) -> Task<Message> {
        if self.restoring_session || self.exiting || self.deferred_launches.is_empty() {
            return Task::none();
        }
        let deferred = std::mem::take(&mut self.deferred_launches);
        self.selection_epoch = self.selection_epoch.wrapping_add(1);
        Self::open_targets(deferred, self.selection_epoch)
    }

    /// Opens each resolved target in a tab at the end of the strip, or
    /// selects the tab that already shows it: the file's tab, or the
    /// folder's. The last one named ends up in front, unless the reader has
    /// moved on since the launch or a prompt is waiting on them.
    pub(super) fn place_launched(
        &mut self,
        epoch: u64,
        opened: Launched,
        failures: &mut Vec<String>,
    ) -> Task<Message> {
        let mut tasks = Vec::new();
        let current = epoch == self.selection_epoch && !opened.is_empty();
        if current {
            // The launch is what the reader asked for now; a palette or the
            // notices list left open would hide it.
            self.quick_open = None;
            tasks.push(self.close_notices());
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
                    Some(tab) if focus => {
                        let id = tab.id;
                        tasks.push(self.select_tab(id));
                    }
                    Some(_) => {}
                    None => tasks.push(self.add(opened, focus)),
                }
                continue;
            };
            let absolute = opened.root.join(file);
            let owner = match self.file_owner(&absolute) {
                Some(owner) => {
                    if focus {
                        tasks.push(self.select_tab(owner));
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
            }
        }
        if focus {
            tasks.push(self.focus_active_editor());
        }
        Task::batch(tasks)
    }

    /// Lists every file or folder that couldn't be opened, with its reason.
    pub(super) fn report_unopened(&mut self, failures: Vec<String>) {
        if failures.is_empty() {
            return;
        }
        let count = failures.len();
        self.push_notice(format!(
            "{count} {} couldn't be opened:\n{}",
            if count == 1 {
                "file or folder"
            } else {
                "files or folders"
            },
            failures.join("\n")
        ));
    }
}
