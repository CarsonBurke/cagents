//! Why landed worktrees are still there, beneath the setting that deletes
//! finished ones. It asks the daemon that would delete them: in a window that
//! works with a device, the device's.
use super::*;
use crate::work::Staying;

#[derive(Debug, Default)]
pub(super) struct State {
    /// What the daemon last said. `None` before it did, and from one that
    /// can't.
    staying: Option<Staying>,
    open: bool,
    /// Whether the settings pane has focus, while the setting is in view.
    shown: Option<bool>,
}

impl State {
    pub(super) fn view(&self) -> Option<cagents_ui_settings::StayingWorktrees<'_>> {
        Some(cagents_ui_settings::StayingWorktrees {
            staying: self.staying.as_ref()?,
            open: self.open,
        })
    }
}

#[derive(Debug, Clone)]
pub enum Action {
    Toggle,
    Read(Option<Staying>),
}

fn read() -> Task<Message> {
    cosmic::task::future(async move {
        let staying = tokio::task::spawn_blocking(crate::device_service::request_staying_worktrees)
            .await
            .map_err(|error| error.to_string())
            .and_then(|staying| staying)
            .inspect_err(|error| tracing::debug!(%error, "staying worktrees not read"))
            .unwrap_or_default();
        Message::StayingWorktrees(Action::Read(staying))
    })
}

impl Cagents {
    pub(super) fn update_staying_worktrees(&mut self, action: Action) -> Task<Message> {
        let state = &mut self.settings_ui.staying_worktrees;
        match action {
            Action::Toggle => {
                state.open = !state.open;
                if state.open {
                    return read();
                }
            }
            Action::Read(staying) => state.staying = staying,
        }
        Task::none()
    }

    /// Asks again whenever the setting comes into view, and when the person
    /// comes back to the settings or leaves them.
    pub(super) fn read_staying_worktrees_when_shown(&mut self) -> Task<Message> {
        // A search finds the setting from any page.
        let shown = ((self.settings_ui.category == SettingsCategory::Projects
            || !self.settings_ui.search.trim().is_empty())
            && self.settings_pane_visible())
        .then(|| self.settings_card_focused());
        let before = std::mem::replace(&mut self.settings_ui.staying_worktrees.shown, shown);
        if shown.is_some() && shown != before {
            read()
        } else {
            Task::none()
        }
    }
}

#[cfg(test)]
#[test]
fn the_daemon_is_asked_when_the_setting_comes_into_view() {
    let mut app = super::tests::context_inspector_test_app(true);
    let terminal = app.durable.cards[0].id;
    let shown = |app: &Cagents| app.settings_ui.staying_worktrees.shown;
    drop(app.update(Message::Sidebar(SidebarAction::OpenSettings)));
    app.workspace.resize_viewport(2400.0);
    app.workspace.native_scroll(0.0, 2400.0);
    drop(app.update(Message::SelectSettingsCategory(SettingsCategory::Terminal)));
    assert_eq!(shown(&app), None, "on another page");
    drop(app.update(Message::SelectSettingsCategory(SettingsCategory::Projects)));
    assert_eq!(shown(&app), Some(true));
    assert_eq!(app.read_staying_worktrees_when_shown().units(), 0);
    app.settings_ui.staying_worktrees.shown = None;
    assert_eq!(app.read_staying_worktrees_when_shown().units(), 1);

    drop(app.update(Message::SelectSettingsCategory(SettingsCategory::About)));
    assert_eq!(shown(&app), None);
    drop(app.update(Message::SettingsSearchChanged("finished".into())));
    assert_eq!(shown(&app), Some(true));
    drop(app.update(Message::FocusCard(terminal)));
    assert_ne!(shown(&app), Some(true));

    // Unfolding the reasons reads them again; folding them doesn't.
    assert!(app.settings_ui.staying_worktrees.view().is_none());
    drop(app.update(Message::StayingWorktrees(Action::Read(Some(
        Staying::NotLooked,
    )))));
    let view = app.settings_ui.staying_worktrees.view().unwrap();
    assert_eq!((view.staying, view.open), (&Staying::NotLooked, false));
    assert_eq!(app.update_staying_worktrees(Action::Toggle).units(), 1);
    assert!(app.settings_ui.staying_worktrees.open);
    assert_eq!(app.update_staying_worktrees(Action::Toggle).units(), 0);
}
