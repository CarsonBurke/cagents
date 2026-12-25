//! What is open in the window: the dialog, picker or palette over it, and the
//! page of its Automations pane. Each opens again as it does for the person,
//! so none of it has more than names what it shows.
//!
//! A question isn't among it. Its answer is about the moment it was asked, and
//! what asked it ended with the process.

use super::*;
use serde::de::DeserializeOwned;

/// `KeptClone` of `start_ui::clone`.
pub(super) const CLONE: &str = "open.clone";
/// `KeptFiles` of `device_ui`.
pub(super) const FILES: &str = "open.files";
/// `KeptWorktreeDialog` of `worktree_dialog`.
pub(super) const WORKTREE: &str = "open.worktree";
/// `KeptPullRequest` of `unsent_pull_request`.
pub(super) const PULL_REQUEST: &str = "open.pull-request";
/// `KeptResume` of `resume_ui`.
pub(super) const RESUME: &str = "open.resume";
/// `KeptQuickChat` of `chat_ui::composer_box`.
pub(super) const QUICK_CHAT: &str = "open.quick-chat";
/// `KeptRename` of `chrome_ui`.
pub(super) const RENAME: &str = "open.rename";
/// `KeptPalette` of `palette_ui`.
pub(super) const PALETTE: &str = "open.palette";
/// `KeptAutomations` of `automation_ui`.
pub(super) const AUTOMATIONS: &str = "open.automations";

impl State {
    fn was_open<T: DeserializeOwned>(&mut self, facet: &'static str) -> Option<T> {
        let (kept, missed) = self.found.take(CarriedKey::Window, facet)?;
        // Another version had the window open since, without it.
        (!missed).then_some(kept)
    }
}

impl Cagents {
    /// Made anew each time: hardly more than one is open at once, and none is
    /// long.
    pub(super) fn carry_open(&self) {
        self.carry_opened(CLONE, self.kept_clone());
        self.carry_opened(FILES, self.kept_files());
        self.carry_opened(WORKTREE, self.kept_worktree_dialog());
        self.carry_opened(PULL_REQUEST, self.kept_pull_request());
        self.carry_opened(RESUME, self.kept_resume());
        self.carry_opened(QUICK_CHAT, self.kept_quick_chat());
        self.carry_opened(RENAME, self.kept_rename());
        self.carry_opened(PALETTE, self.kept_palette());
        self.carry_opened(AUTOMATIONS, self.kept_automations());
    }

    /// Hands over what is `open`. A window that the person closes opens again
    /// without it.
    fn carry_opened<T: Serialize>(&self, facet: &'static str, open: Option<T>) {
        let closes = self.window_exit.exit.is_some() && !self.window_exit.update_committed;
        let open = open.filter(|_| !closes);
        self.carried.set(CarriedKey::Window, facet, open.as_ref());
    }

    /// Opens again what was open as the process before this one ended, from
    /// the bottom up.
    pub(in crate::app) fn reopen_carried(&mut self) -> Task<Message> {
        let mut opened = Vec::new();
        if let Some(kept) = self.carried.was_open(AUTOMATIONS) {
            self.reopen_automations(kept);
        }
        if let Some(kept) = self.carried.was_open(CLONE) {
            self.reopen_clone(kept);
        }
        if let Some(kept) = self.carried.was_open(FILES) {
            opened.push(self.reopen_files(kept));
        }
        if let Some(kept) = self.carried.was_open(WORKTREE) {
            opened.push(self.reopen_worktree_dialog(kept));
        }
        if let Some(kept) = self.carried.was_open(PULL_REQUEST) {
            opened.push(self.reopen_pull_request(kept));
        }
        if let Some(kept) = self.carried.was_open(RESUME) {
            opened.push(self.reopen_resume(kept));
        }
        if let Some(kept) = self.carried.was_open(QUICK_CHAT) {
            opened.push(self.reopen_quick_chat(kept));
        }
        if let Some(kept) = self.carried.was_open(RENAME) {
            opened.push(self.reopen_rename(kept));
        }
        if let Some(kept) = self.carried.was_open(PALETTE) {
            opened.push(self.reopen_palette(kept));
        }
        Task::batch(opened)
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::tests::alt_tab_test_app;
    use super::super::window::tests::{settle, store};
    use super::*;
    use serde_json::json;

    /// What is open in the window, as its next process gets it.
    fn open(app: &Cagents) -> serde_json::Value {
        json!({
            "clone": app.kept_clone(),
            "files": app.kept_files(),
            "worktree": app.kept_worktree_dialog(),
            "pull request": app.kept_pull_request(),
            "resume": app.kept_resume(),
            "rename": app.kept_rename(),
            "palette": app.kept_palette(),
        })
    }

    fn window(store: &StateStore) -> Cagents {
        let (mut app, _) = alt_tab_test_app();
        settle(&mut app);
        app.carried = State::open(store, app.durable.id);
        app
    }

    /// The window is killed, and another process opens on what it had on disk.
    fn killed(mut app: Cagents, store: &StateStore) -> Cagents {
        settle(&mut app);
        assert!(app.carried.flush());
        std::mem::forget(std::mem::take(&mut app.carried));
        let (mut next, _) = alt_tab_test_app();
        next.durable = app.durable.clone();
        next.sidebar_model = app.sidebar_model.clone();
        settle(&mut next);
        next.carried = State::open(store, next.durable.id);
        drop(next.reopen_carried());
        next
    }

    fn pull_request(app: &Cagents) -> PullRequestDialog {
        PullRequestDialog {
            repository: crate::github::GitHubRepoKey {
                host: "github.com".into(),
                port: None,
                owner: "owner".into(),
                name: "repository".into(),
            },
            project_id: app.sidebar_model.projects[0].id,
            worktree: Some("/repo/feature".into()),
            branch: "feature".into(),
            base: "main".into(),
            head: "feature".into(),
            title: "From the commit".into(),
            body: "Its message.".into(),
            draft: true,
            retry_confirmation: None,
            candidate: None,
            edited: false,
            reading: None,
        }
    }

    fn worktree(app: &mut Cagents) {
        let draft = WorktreeDraft {
            branch: "topic".into(),
            base: "main".into(),
            destination: "/repo/topic".into(),
            ..WorktreeDraft::default()
        };
        let project = app.sidebar_model.projects[0].id;
        drop(app.open_worktree_dialog(project, "/repo".into(), draft, None));
        // They would show by themselves with these.
        app.dialogs.worktree.as_mut().unwrap().toggle_options();
    }

    #[test]
    fn a_killed_window_opens_with_what_was_open_in_it() {
        let opens: [(&str, fn(&mut Cagents)); 8] = [
            ("clone", |app| {
                let form = json!({ "address": "owner/repository", "parent": "/repo" });
                app.reopen_clone(serde_json::from_value(form).unwrap());
            }),
            ("rename", |app| {
                let card = app.durable.cards[0].id;
                drop(app.update_chrome(chrome_ui::Action::Rename(card)));
                drop(app.update_chrome(chrome_ui::Action::RenameChanged("Lo".into())));
            }),
            ("rename", |app| {
                let channel = app.durable.channels[0].id;
                drop(app.update_chrome(chrome_ui::Action::RenameChannel(channel)));
                drop(app.update_chrome(chrome_ui::Action::RenameChanged(String::new())));
            }),
            ("files", |app| {
                drop(app.update_device(device_ui::Action::OpenIn {
                    path: Some("/repo/feature".into()),
                    panel: device_ui::Panel::Files,
                }));
            }),
            ("worktree", worktree),
            ("pull request", |app| {
                let dialog = pull_request(app);
                drop(app.open_pull_request_dialog(dialog));
            }),
            ("resume", |app| {
                app.account_ui.registry_ready = true;
                drop(app.update_resume(resume_ui::Action::Open));
                drop(app.update_resume(resume_ui::Action::Query("migration".into())));
            }),
            ("palette", |app| {
                drop(app.update_palette(palette_ui::Action::Open));
                drop(app.update_palette(palette_ui::Action::Query("settings".into())));
            }),
        ];
        for (name, opened) in opens {
            let (_directory, store) = store();
            let mut app = window(&store);
            opened(&mut app);
            let left = open(&app);
            assert!(!left[name].is_null(), "{name} was open");
            // The process after the next, too, without anyone touching it.
            let next = killed(killed(app, &store), &store);
            assert_eq!(open(&next), left, "{name}");
        }
    }

    #[test]
    fn a_name_typed_for_a_pane_that_is_gone_is_not_asked_for_again() {
        let (_directory, store) = store();
        let mut app = window(&store);
        let card = app.durable.cards[0].id;
        drop(app.update_chrome(chrome_ui::Action::Rename(card)));
        let kept = app.kept_rename().unwrap();
        let mut next = window(&store);
        assert_ne!(next.durable.cards[0].id, card);
        drop(next.reopen_rename(kept));
        assert!(!next.chrome_ui.is_renaming());
    }

    /// The first letter typed after a restart goes after those from before it.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_name_that_was_being_typed_is_not_typed_over() {
        let _surfaces = super::super::super::chrome_popup::tests::WithSurfaces::on();
        let (_directory, store) = store();
        let mut app = window(&store);
        let card = app.durable.cards[0].id;
        drop(app.update_chrome(chrome_ui::Action::Rename(card)));
        drop(app.update_chrome(chrome_ui::Action::RenameChanged("Lo".into())));
        let next = killed(app, &store);
        assert!(next.chrome_ui.is_renaming());
        assert!(next.window_overlay_was_shown());
    }

    #[test]
    fn the_result_highlighted_in_the_palette_is_highlighted_again() {
        let (_directory, store) = store();
        let mut app = window(&store);
        drop(app.update_palette(palette_ui::Action::Open));
        let first = open(&app)["palette"]["selected"].clone();
        for _ in 0..2 {
            drop(app.step_palette_selection(crate::interaction::ListStep::Next));
        }
        let left = open(&app)["palette"]["selected"].clone();
        assert_ne!(left, first);
        let next = killed(app, &store);
        assert_eq!(open(&next)["palette"]["selected"], left);
    }

    /// What was written in it comes from what is kept of that, once.
    #[test]
    fn a_pull_request_being_written_opens_with_its_text() {
        let (_directory, store) = store();
        let mut app = window(&store);
        let dialog = pull_request(&app);
        drop(app.open_pull_request_dialog(dialog));
        drop(app.update(Message::PullRequestTitleChanged("Written by hand".into())));
        let unsent = app.dialogs.unsent_pull_requests.clone();
        assert_eq!(unsent.len(), 1);
        let kept = app.kept_pull_request().unwrap();
        let mut next = window(&store);
        next.dialogs.unsent_pull_requests = unsent;
        drop(next.reopen_pull_request(kept));
        let dialog = next.dialogs.pull_request.as_ref().unwrap();
        assert_eq!(dialog.title, "Written by hand");
        assert!(dialog.edited);
    }

    #[test]
    fn a_window_its_person_closes_opens_with_nothing_over_it() {
        for updates in [false, true] {
            let (_directory, store) = store();
            let mut app = window(&store);
            worktree(&mut app);
            settle(&mut app);
            app.window_exit.exit = Some(ApplicationExit::default());
            app.window_exit.update_committed = updates;
            let next = killed(app, &store);
            assert_eq!(next.dialogs.worktree.is_some(), updates);
        }
    }
}
