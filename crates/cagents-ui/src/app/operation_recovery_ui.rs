use super::*;
use crate::operation_recovery::{self, Notice};

impl Cagents {
    pub(super) fn operation_recovery_pending(&self) -> bool {
        operation_recovery::is_pending_shared(&self.operation_recovery)
    }

    /// What the window's file changes still need before it can close.
    pub(super) fn operation_recovery_banner(&self) -> Element<'_, Message> {
        let notice = self
            .operation_recovery
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .notice();
        let Some(notice) = notice else {
            return iced::widget::Space::new().height(Length::Shrink).into();
        };
        let (severity, message, detail, action) = match notice {
            Notice::Recovery {
                message,
                detail,
                authority,
                retrying,
            } => (
                NoticeSeverity::Warning,
                message.to_owned(),
                Some(detail).filter(|detail| !detail.is_empty()),
                Some(notice_surface_busy_action(
                    "Retry file recovery",
                    "Retrying…",
                    retrying,
                    "Retry file recovery",
                    widget::Id::new("operation-recovery.retry"),
                    Message::OperationRecovery(operation_recovery::Action::Retry(authority)),
                )),
            ),
            Notice::Unknown { checkout } => (
                NoticeSeverity::Warning,
                format!(
                    "cagents can't tell whether a file change in {} was saved, so this window stays open. Check the file.",
                    crate::ui_controls::display_path(&checkout)
                ),
                None,
                None,
            ),
            Notice::Finishing => (
                NoticeSeverity::Progress,
                "Finishing a file change. Close the window again once it's done.".to_owned(),
                None,
                None,
            ),
        };
        let mut lines = vec![notice_body(message)];
        lines.extend(detail.map(notice_surface_details));
        notice_surface(
            severity,
            widget::column::with_children(lines)
                .spacing(space::XXS)
                .width(Length::Fill)
                .into(),
            action,
            false,
        )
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
