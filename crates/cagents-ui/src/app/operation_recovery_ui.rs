use super::*;
use crate::operation_recovery;

impl Cagents {
    pub(super) fn operation_recovery_pending(&self) -> bool {
        operation_recovery::is_pending_shared(&self.operation_recovery)
    }

    fn recovery_checkout_census(&self) -> Result<Vec<PathBuf>, String> {
        let mut census = operation_recovery::CheckoutCensus::default();
        census.add_projects(&self.sidebar_model.projects);
        for runtime in self.cards.values() {
            let runtime = match runtime {
                CardRuntime::Repository(runtime) => runtime,
                CardRuntime::PullRequests(pane) => &pane.runtime,
                _ => continue,
            };
            census.add_repository(runtime);
        }
        census.finish()
    }

    /// Readies a pane's save. A device pane's save is held to the file by
    /// the device and leaves no recovery copy on this computer, so its
    /// device paths are neither counted nor taken into custody here.
    pub(super) fn prepare_editor_save(&mut self, card: CardId) -> bool {
        if matches!(
            self.cards.get(&card),
            Some(CardRuntime::Repository(runtime)) if runtime.files_on_device()
        ) {
            return true;
        }
        let paths = match self.recovery_checkout_census() {
            Ok(paths) => paths,
            Err(error) => {
                self.status = Some(TransientNotice::error(Raised::Asked, error));
                return false;
            }
        };
        match self.cards.get_mut(&card) {
            Some(CardRuntime::Repository(runtime)) => operation_recovery::prepare_repository_save(
                &self.operation_recovery,
                runtime,
                || Ok(paths),
            )
            .unwrap_or(false),
            _ => false,
        }
    }

    pub(super) fn retain_repository_operation(&mut self, action: &RepositoryAction) {
        operation_recovery::retain_repository_action(&self.operation_recovery, action);
    }
}
