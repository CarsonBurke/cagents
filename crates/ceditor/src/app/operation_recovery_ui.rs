use super::*;
use cagents_ui_kit::operation_recovery;

impl Editor {
    pub(super) fn note_operation_recovery_close_blocked(&self) -> bool {
        operation_recovery::note_close_blocked_shared(&self.operation_recovery)
    }

    fn recovery_checkout_census(&self) -> Result<Vec<PathBuf>, String> {
        let mut census = operation_recovery::CheckoutCensus::default();
        for tab in &self.tabs {
            census.add_repository(&tab.runtime);
            census.add_projects(&tab.sidebar.projects);
        }
        census.finish()
    }

    pub(super) fn prepare_editor_save(&mut self, card: CardId) -> bool {
        let paths = match self.recovery_checkout_census() {
            Ok(paths) => paths,
            Err(error) => {
                self.notice = Some(error);
                return false;
            }
        };
        let window = self.operation_recovery.clone();
        self.tab_mut(card).is_some_and(|tab| {
            operation_recovery::prepare_repository_save(&window, &mut tab.runtime, || Ok(paths))
                .unwrap_or(false)
        })
    }

    pub(super) fn retain_repository_operation(&mut self, action: &RepositoryAction) {
        operation_recovery::retain_repository_action(&self.operation_recovery, action);
    }
}
