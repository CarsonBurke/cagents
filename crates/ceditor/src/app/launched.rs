//! Files a launch names: this editor's own, opened after the saved tabs, or
//! a later launch's, handed to this editor instead of starting another.
use super::*;
use crate::launch::{Request, Target};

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
    pub(super) fn launch_requested(&mut self, request: Request) -> Task<Message> {
        let next = self.next_launch_request();
        // A window on its way out has nothing to open things in. The launch
        // was already told it was taken; that race is as narrow as closing.
        if self.exiting {
            return next;
        }
        let raise = iced::Task::done(cosmic::Action::Cosmic(cosmic::app::Action::Activate(
            request.activation_token.unwrap_or_default(),
        )));
        if request.targets.is_empty() {
            return Task::batch([next, raise]);
        }
        self.selection_epoch = self.selection_epoch.wrapping_add(1);
        Task::batch([
            next,
            raise,
            Self::open_targets(request.targets, self.selection_epoch),
        ])
    }

    /// Resolves `targets` off the event loop, in order, sharing one snapshot
    /// per repository as a restored session does.
    pub(super) fn open_targets(targets: Vec<Target>, selection_epoch: u64) -> Task<Message> {
        cosmic::task::future(async move {
            let opened = tokio::task::spawn_blocking(move || {
                let mut batch = OpenBatch::new(RepositoryService::system("git"));
                targets
                    .into_iter()
                    .map(|target| (target.line, batch.resolve(target.path)))
                    .collect()
            })
            .await
            .unwrap_or_else(|error| vec![(None, Err(error.to_string()))]);
            Message::LaunchOpened(selection_epoch, opened)
        })
    }

    /// Opens each resolved target in a tab at the end of the strip, or
    /// selects the tab that already shows it: the file's tab, or a tab of
    /// the folder. The last one named ends up in front.
    pub(super) fn launch_opened(
        &mut self,
        epoch: u64,
        opened: Vec<(Option<LineTarget>, Result<Opened, String>)>,
    ) -> Task<Message> {
        if self.exiting {
            return Task::none();
        }
        let focus = epoch == self.selection_epoch && !self.modal_open();
        let mut tasks = Vec::new();
        let mut failures = Vec::new();
        for (line, result) in opened {
            let opened = match result {
                Ok(opened) => opened,
                Err(error) => {
                    failures.push(error);
                    continue;
                }
            };
            let Some(file) = &opened.file else {
                match self
                    .tabs
                    .iter()
                    .find(|tab| tab.runtime.descriptor.worktree == opened.root)
                {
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
        self.report_unopened(failures);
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
