//! What the Automations pane shows, as the window's next process shows it
//! again.

use super::*;

#[derive(Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(in crate::app) struct KeptAutomations {
    automations: crate::automation_ui::Shown,
    commands: crate::command_ui::Shown,
}

impl Cagents {
    /// What the open pane shows, for the window's next process.
    pub(in crate::app) fn kept_automations(&self) -> Option<KeptAutomations> {
        self.utility_card(&CardKind::Automations)?;
        let kept = KeptAutomations {
            automations: self.automation_ui.shown(),
            commands: self.commands.pane.shown(),
        };
        (!kept.automations.is_default() || !kept.commands.is_default()).then_some(kept)
    }

    pub(in crate::app) fn hash_kept_automations(&self, state: &mut impl std::hash::Hasher) {
        use std::hash::Hash;
        if self.utility_card(&CardKind::Automations).is_none() {
            false.hash(state);
            return;
        }
        true.hash(state);
        self.automation_ui.hash_shown(state);
        self.commands.pane.hash_shown(state);
    }

    pub(in crate::app) fn reopen_automations(&mut self, kept: KeptAutomations) {
        if self.utility_card(&CardKind::Automations).is_some() {
            self.automation_ui.show_again(kept.automations);
            self.commands.pane.show_again(kept.commands);
        }
    }

    /// Goes on showing what the pane showed in the window's last process, once
    /// it is in view. That is read from the daemon, and a form copies the
    /// accounts and projects it offers as it opens.
    pub(in crate::app) fn return_to_automations(&mut self) -> Option<Task<Message>> {
        if !(self.automation_ui.is_returning() || self.commands.pane.is_returning())
            || !self.automations_pane_visible()
            || !self.notification_ui.has_bound_host()
            || !self.account_ui.registry_ready
            || self.sidebar_model.data_state == sidebar::SidebarDataState::Loading
        {
            return None;
        }
        let automations = (self.automation_ui.take_step()).map(|(step, left)| {
            // A form opens where the keyboard already is or isn't.
            let task = if self.automation_ui.starts_draft(&step) {
                self.refresh_automation_labels();
                self.refresh_automation_choices();
                let _ = self.automation_ui.update(step);
                Task::none()
            } else {
                self.update_automation_ui(step)
            };
            self.automation_ui.return_to(left);
            task
        });
        let command = (self.commands.pane.take_step()).map(|(step, left)| {
            self.refresh_command_choices();
            let effect = self.commands.pane.update(step);
            self.commands.pane.return_to(left);
            let users = self.read_command_users();
            let effect = match effect {
                Some(
                    crate::command_ui::Effect::Focus(_) | crate::command_ui::Effect::Return { .. },
                ) => Task::none(),
                effect => self.command_pane_effect(effect),
            };
            Task::batch([users, effect])
        });
        match (automations, command) {
            (None, None) => None,
            (automations, command) => Some(Task::batch(automations.into_iter().chain(command))),
        }
    }
}
