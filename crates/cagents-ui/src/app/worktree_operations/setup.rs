//! Setting up the worktree a creation made. Its files can take minutes to
//! copy, which the person sees and can cancel; its commands run in a terminal
//! of their own.

use super::*;
use crate::{
    app::notice_row::NoticeAction,
    device_service::Unanswered,
    worktree_setup::{SetupError, SetupPlan, SetupPreparation},
};

/// Most copies are done sooner, and aren't worth interrupting anyone for.
const SHOWN_AFTER: Duration = Duration::from_secs(1);

/// The setups this window prepares, by the creation each belongs to.
pub(in crate::app) type SetupRuns = HashMap<OperationId, SetupRun>;

#[derive(Debug)]
pub(in crate::app) struct SetupRun {
    worktree: PathBuf,
    /// It has commands to run once the files are there.
    commands: bool,
    cancel: CancellationToken,
}

impl SetupRun {
    fn name(&self) -> std::borrow::Cow<'_, str> {
        self.worktree
            .file_name()
            .unwrap_or(self.worktree.as_os_str())
            .to_string_lossy()
    }

    /// What finishes it after a cancellation. Copying again leaves what is
    /// there alone.
    fn way_on(&self) -> String {
        let rest = if self.commands {
            "copy the rest and run its setup commands"
        } else {
            "copy the rest"
        };
        format!("To {rest}, open a terminal in the worktree and enter `cagents work setup run .`")
    }
}

impl Cagents {
    /// Remembers that `worktree` is being set up from `delay` on. Returns what
    /// cancels it and what shows it if it takes long, or nothing if this
    /// window is setting it up already.
    pub(in crate::app) fn begin_worktree_setup(
        &mut self,
        operation: OperationId,
        worktree: &Path,
        plan: &SetupPlan,
        delay: Duration,
    ) -> Option<(CancellationToken, Task<Message>)> {
        let std::collections::hash_map::Entry::Vacant(entry) =
            self.project_ui.setups.entry(operation)
        else {
            return None;
        };
        let cancel = CancellationToken::new();
        entry.insert(SetupRun {
            worktree: worktree.to_path_buf(),
            commands: !plan.commands.is_empty(),
            cancel: cancel.clone(),
        });
        let show = if plan.copy.is_empty() {
            Task::none()
        } else {
            cosmic::task::future(async move {
                tokio::time::sleep(delay + SHOWN_AFTER).await;
                Message::ShowWorktreeSetup(operation)
            })
        };
        Some((cancel, show))
    }

    pub(in crate::app) fn show_worktree_setup(&mut self, operation: OperationId) {
        // Someone may have cancelled it by the time this is due.
        let Some(run) = self
            .project_ui
            .setups
            .get(&operation)
            .filter(|run| !run.cancel.is_cancelled())
        else {
            return;
        };
        self.status = Some(TransientNotice::progress(
            Raised::Asked,
            NoticeKey::WorktreeSetup(operation),
            format!("Copying setup files into {}…", run.name()),
        ));
    }

    /// Cancel, for the notice under [`NoticeKey::WorktreeSetup`].
    pub(in crate::app) fn worktree_setup_action(
        &self,
        operation: OperationId,
        id: String,
    ) -> Option<NoticeAction> {
        let run = self
            .project_ui
            .setups
            .get(&operation)
            .filter(|run| !run.cancel.is_cancelled())?;
        Some(NoticeAction::new(
            "Cancel",
            format!("Stop copying setup files into {}", run.name()),
            id,
            Message::CancelWorktreeSetup(operation),
        ))
    }

    /// The notice stays until it is known how the copying ended.
    pub(in crate::app) fn cancel_worktree_setup(&mut self, operation: OperationId) {
        let Some(run) = self.project_ui.setups.get(&operation) else {
            return;
        };
        run.cancel.cancel();
        self.status = Some(TransientNotice::progress(
            Raised::Asked,
            NoticeKey::WorktreeSetup(operation),
            format!("Stopping the copy of setup files into {}…", run.name()),
        ));
    }

    /// The setup has ended. Returns it if the person had cancelled it.
    pub(in crate::app) fn end_worktree_setup(
        &mut self,
        operation: OperationId,
    ) -> Option<SetupRun> {
        let run = self.project_ui.setups.remove(&operation)?;
        self.resolve_notice(NoticeKey::WorktreeSetup(operation));
        run.cancel.is_cancelled().then_some(run)
    }

    /// How a cancelled setup ended, which may have been before the
    /// cancellation. Its commands aren't run either way.
    pub(in crate::app) fn finish_cancelled_worktree_setup(
        &mut self,
        operation: OperationId,
        run: SetupRun,
        result: Result<SetupPreparation, Unanswered>,
    ) -> Task<Message> {
        let name = run.name().into_owned();
        let notice = match result {
            // The device doesn't tell this window whether the cancellation came
            // in time for the other one.
            Ok(prepared) if prepared.skipped => TransientNotice::warning(
                Raised::Asked,
                format!(
                    "Another window was copying setup files into {name}, and was told to stop. It shows how that ended."
                ),
            ),
            // There is nothing left to withhold.
            Ok(prepared) if prepared.command.is_none() => {
                return self.finish_worktree_setup_prepare(run.worktree, Ok(prepared));
            }
            Ok(_) => TransientNotice::warning(
                Raised::Asked,
                format!(
                    "The setup files were already copied into {name}. Its setup commands weren't run. To run them, open a terminal in the worktree and enter `cagents work setup run .`"
                ),
            ),
            Err(Unanswered::Unreached(reason)) => {
                // The device may offer this setup to the next window that
                // asks. This one was told not to go on.
                self.device_ui.creations.forget(operation);
                let device =
                    crate::device::selected().map_or("the device", |device| device.name.as_str());
                TransientNotice::warning(
                    Raised::Asked,
                    format!(
                        "Lost the connection before {device} said whether it stopped copying setup files into {name}. {}",
                        run.way_on()
                    ),
                )
                .with_details(reason)
            }
            Err(Unanswered::Refused(reason) | Unanswered::Outdated(reason)) => {
                let notice = TransientNotice::warning(
                    Raised::Asked,
                    format!(
                        "Stopped copying setup files into {name}. Some may be there already. {}",
                        run.way_on()
                    ),
                );
                if reason == SetupError::Cancelled.to_string() {
                    notice
                } else {
                    notice.with_details(reason)
                }
            }
        };
        self.status = Some(notice);
        Task::none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(commands: &[&str]) -> SetupPlan {
        SetupPlan {
            copy: vec!["*.env".into()],
            commands: commands.iter().map(ToString::to_string).collect(),
            fingerprint: "abc123".into(),
        }
    }

    fn begin(app: &mut Cagents, plan: &SetupPlan) -> (OperationId, CancellationToken) {
        let operation = OperationId::new();
        let (cancel, show) = app
            .begin_worktree_setup(
                operation,
                Path::new("/repo/.worktrees/feature"),
                plan,
                Duration::ZERO,
            )
            .expect("nothing sets it up yet");
        drop(show);
        (operation, cancel)
    }

    fn end(
        app: &mut Cagents,
        operation: OperationId,
        result: Result<SetupPreparation, Unanswered>,
    ) {
        let worktree = PathBuf::from("/repo/.worktrees/feature");
        drop(app.update(match result {
            Err(Unanswered::Unreached(reason)) => Message::DeviceSetupLost {
                operation,
                worktree,
                intent: Box::default(),
                reason,
            },
            result => Message::WorktreeSetupPrepared {
                operation,
                retried: false,
                worktree,
                result: result.map(Box::new).map_err(String::from),
            },
        }));
    }

    /// What the newest notice says, and offers to press.
    fn notice(app: &Cagents) -> (String, Vec<String>) {
        let entry = app.notices.recent().next().expect("a notice");
        let actions = app.entry_actions(entry).into_iter();
        (
            entry.notice.message.clone(),
            actions.map(|action| action.label.into_owned()).collect(),
        )
    }

    fn shown(app: &Cagents, operation: OperationId) -> bool {
        app.notices.has(NoticeKey::WorktreeSetup(operation))
    }

    fn cancelled() -> Result<SetupPreparation, Unanswered> {
        Err(Unanswered::Refused(SetupError::Cancelled.to_string()))
    }

    fn copied(command: Option<&str>) -> SetupPreparation {
        SetupPreparation {
            copied: vec!["local.env".into()],
            command: command.map(Into::into),
            ..Default::default()
        }
    }

    #[test]
    fn a_long_copy_is_shown_and_cancelled_from_its_notice() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let (operation, cancel) = begin(&mut app, &plan(&["true"]));
        assert!(!shown(&app, operation), "it may be done in a moment");
        drop(app.update(Message::ShowWorktreeSetup(operation)));
        assert_eq!(
            notice(&app),
            (
                "Copying setup files into feature…".into(),
                vec!["Cancel".into()]
            )
        );
        assert!(!cancel.is_cancelled());

        drop(app.update(Message::CancelWorktreeSetup(operation)));
        assert!(cancel.is_cancelled());
        assert_eq!(
            notice(&app),
            (
                "Stopping the copy of setup files into feature…".into(),
                Vec::new()
            )
        );

        end(&mut app, operation, cancelled());
        assert!(!shown(&app, operation));
        assert_eq!(
            notice(&app).0,
            "Stopped copying setup files into feature. Some may be there already. To copy the rest and run its setup commands, open a terminal in the worktree and enter `cagents work setup run .`"
        );
        let entry = app.notices.recent().next().unwrap();
        assert_eq!(entry.notice.details, None, "it says nothing more");
    }

    /// Its timer can end just after the person cancelled it.
    #[test]
    fn a_cancelled_copy_is_not_shown_as_copying_again() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let (operation, _) = begin(&mut app, &plan(&[]));
        drop(app.update(Message::CancelWorktreeSetup(operation)));
        drop(app.update(Message::ShowWorktreeSetup(operation)));
        assert_eq!(
            notice(&app),
            (
                "Stopping the copy of setup files into feature…".into(),
                Vec::new()
            )
        );
    }

    #[test]
    fn cancelling_what_another_window_copies_says_where_it_ends() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let skipped = || SetupPreparation {
            skipped: true,
            ..Default::default()
        };
        // Nobody asked about one that is left to the other window.
        let (operation, _) = begin(&mut app, &plan(&[]));
        end(&mut app, operation, Ok(skipped()));
        assert!(app.notices.recent().next().is_none());

        let (operation, _) = begin(&mut app, &plan(&["true"]));
        drop(app.update(Message::ShowWorktreeSetup(operation)));
        drop(app.update(Message::CancelWorktreeSetup(operation)));
        end(&mut app, operation, Ok(skipped()));
        assert!(!shown(&app, operation));
        assert_eq!(
            notice(&app).0,
            "Another window was copying setup files into feature, and was told to stop. It shows how that ended."
        );
    }

    /// The device may be copying for this very window, which asked before its
    /// connection dropped.
    #[test]
    fn a_setup_asked_for_again_and_cancelled_blames_no_other_window() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let worktree = PathBuf::from("/repo/.worktrees/feature");
        let (operation, _) = begin(&mut app, &plan(&[]));
        drop(app.update(Message::DeviceSetupLost {
            operation,
            worktree: worktree.clone(),
            intent: Box::new(crate::repository::WorktreeSetupIntent {
                plan: Some(plan(&[])),
                ..Default::default()
            }),
            reason: "connection closed".into(),
        }));
        let again = app.begin_worktree_setup(operation, &worktree, &plan(&[]), Duration::ZERO);
        assert!(again.is_some());
        drop(app.update(Message::CancelWorktreeSetup(operation)));
        drop(app.update(Message::WorktreeSetupPrepared {
            operation,
            retried: true,
            worktree,
            result: Ok(Box::new(SetupPreparation {
                skipped: true,
                ..Default::default()
            })),
        }));
        let (message, _) = notice(&app);
        assert!(message.starts_with("The connection dropped"), "{message}");
    }

    #[test]
    fn a_copy_that_ends_by_itself_withdraws_its_notice() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let (operation, _) = begin(&mut app, &plan(&[]));
        drop(app.update(Message::ShowWorktreeSetup(operation)));
        end(&mut app, operation, Ok(copied(None)));
        assert!(!shown(&app, operation));
        assert_eq!(notice(&app).0, "Worktree setup copied 1 file.");

        // Its notice was due only after it ended.
        app.notices.clear();
        drop(app.update(Message::ShowWorktreeSetup(operation)));
        assert!(app.notices.recent().next().is_none());
    }

    #[test]
    fn a_cancelled_setup_never_runs_its_commands() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let cards = app.cards.len();
        let (operation, _) = begin(&mut app, &plan(&["true"]));
        drop(app.update(Message::CancelWorktreeSetup(operation)));
        end(&mut app, operation, Ok(copied(Some("/bin/sh -c 'true'"))));
        assert_eq!(app.cards.len(), cards);
        assert_eq!(
            notice(&app).0,
            "The setup files were already copied into feature. Its setup commands weren't run. To run them, open a terminal in the worktree and enter `cagents work setup run .`"
        );
    }

    /// The device then has the next window that asks go on, which may be this
    /// one once it is connected again.
    #[test]
    fn a_cancellation_whose_answer_was_lost_claims_nothing_and_is_not_undone() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let (operation, _) = begin(&mut app, &plan(&[]));
        drop(app.update(Message::CancelWorktreeSetup(operation)));
        let lost = Unanswered::Unreached("connection closed".into());
        end(&mut app, operation, Err(lost));
        let (message, _) = notice(&app);
        assert!(
            message.starts_with("Lost the connection before"),
            "{message}"
        );
        assert!(message.contains("To copy the rest, open"), "{message}");
        assert!(app.device_ui.creations.is_forgotten(operation));
        assert!(!app.device_ui.creations.asks_again_for_setup(operation));
    }

    #[test]
    fn a_worktree_is_set_up_by_this_window_once_at_a_time() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let plan = plan(&["true"]);
        let (operation, _) = begin(&mut app, &plan);
        let worktree = Path::new("/repo/.worktrees/feature");
        assert!(
            app.begin_worktree_setup(operation, worktree, &plan, Duration::ZERO)
                .is_none()
        );
        end(&mut app, operation, cancelled());
        assert!(
            app.begin_worktree_setup(operation, worktree, &plan, Duration::ZERO)
                .is_some()
        );
    }
}
