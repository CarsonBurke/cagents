use super::*;
use cagents_ui_kit::operation_recovery::{self, Notice};

impl Editor {
    /// What the window's file changes still need before it can close, above
    /// the editor.
    pub(super) fn operation_recovery_strip(&self) -> Option<Element<'static, Message>> {
        let notice = self
            .operation_recovery
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .notice()?;
        let (message, detail, retry) = match notice {
            Notice::Recovery {
                message,
                detail,
                authority,
                retrying,
            } => (
                message.to_owned(),
                detail,
                Some(
                    ui_controls::button::secondary(if retrying {
                        "Retrying…"
                    } else {
                        "Retry file recovery"
                    })
                    .on_press_maybe((!retrying).then_some(
                        Message::OperationRecovery(operation_recovery::Action::Retry(authority)),
                    )),
                ),
            ),
            Notice::Unknown { checkout } => (
                format!(
                    "ceditor can't tell whether a file change in {} was saved, so this window stays open. Check the file.",
                    ui_controls::display_path(&checkout)
                ),
                String::new(),
                None,
            ),
            Notice::Finishing => (
                "Finishing a file change. Close the window again once it's done.".to_owned(),
                String::new(),
                None,
            ),
        };
        let mut lines: Vec<Element<'static, Message>> = vec![design::body(message).into()];
        if !detail.is_empty() {
            lines.push(
                design::body(detail)
                    .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                    .into(),
            );
        }
        let mut row: Vec<Element<'static, Message>> = vec![
            widget::column::with_children(lines)
                .spacing(design::space::XXS)
                .width(Length::Fill)
                .into(),
        ];
        row.extend(retry.map(Into::into));
        Some(
            widget::container(widget::row::with_children(row).spacing(design::space::S))
                .padding(design::space::M)
                .width(Length::Fill)
                .into(),
        )
    }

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
