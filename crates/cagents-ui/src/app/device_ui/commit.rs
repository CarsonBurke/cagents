//! Device files' commit, which runs as Source control's does: the person can
//! cancel it, and hooks may take minutes.

use super::*;
use crate::repository::CommitOutcome;
use crate::sidebar::{MutationReportOutcome, commit_report};

/// How long a commit runs before its Cancel is offered, and between looks at
/// whether the device can stop it. Most commits finish sooner.
const BRIEF: Duration = Duration::from_secs(1);

const CHECK_STATUS: &str = "Check Git status before you commit again.";

pub(super) const MESSAGE_ID: &str = "device.commit.message";

/// The commit on its way.
#[derive(Default)]
pub(super) struct Committing {
    cancellation: CancellationToken,
    /// Whether to offer Cancel.
    cancellable: bool,
}

impl Committing {
    /// What the dialog says while it runs, with its Cancel.
    pub(super) fn progress(&self) -> Element<'static, Message> {
        let cancelling = self.cancellation.is_cancelled();
        widget::row::with_capacity(2)
            .spacing(space::S)
            .align_y(Alignment::Center)
            .push(design::caption(if cancelling {
                "Cancelling…"
            } else {
                "Committing…"
            }))
            .push_maybe(self.cancellable.then(|| {
                crate::ui_controls::button::secondary("Cancel")
                    .compact()
                    .name("Cancel the commit")
                    .on_press_maybe((!cancelling).then_some(Message::Device(Action::CancelCommit)))
            }))
            .into()
    }
}

impl State {
    /// The running commit's token, for a window that closes under it.
    pub(in crate::app) fn commit_cancellation(&self) -> Option<CancellationToken> {
        self.committing
            .as_ref()
            .map(|committing| committing.cancellation.clone())
    }
}

impl Cagents {
    /// Commits what is staged in the checkout at `root`, as the operation
    /// `generation` that is already pending.
    pub(super) fn start_device_commit(
        &mut self,
        generation: u64,
        root: PathBuf,
        message: String,
    ) -> Task<Message> {
        let committing = Committing::default();
        let cancellation = committing.cancellation.clone();
        self.device_ui.committing = Some(committing);
        let request = RepositoryRequest::Commit {
            request: CommitRequest {
                worktree: root,
                message,
            },
            amend: false,
            amends: None,
            shown: None,
        };
        let commit = cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                cagents_source_control::answer_repository(request, &cancellation)
                    .and_then(RepositoryReply::into_commit)
            })
            .await
            // It may have ended after Git had made the commit.
            .unwrap_or_else(|error| {
                Ok(CommitOutcome::OutcomeUnknown {
                    failure: crate::repository::MutationFailure::Rejected {
                        reason: format!("Git worker failed: {error}"),
                    },
                })
            });
            Message::Device(Action::Committed { generation, result })
        });
        Task::batch([commit, slow_after_a_moment(generation)])
    }

    /// Offers to stop a commit that keeps the person waiting. A device may
    /// have yet to say that it can, over a slow link, so it is looked at
    /// again.
    pub(super) fn device_commit_slow(
        &mut self,
        generation: u64,
        cancellable: bool,
    ) -> Task<Message> {
        if generation != self.device_ui.generation {
            return Task::none();
        }
        let Some(committing) = &mut self.device_ui.committing else {
            return Task::none();
        };
        committing.cancellable = cancellable;
        if cancellable {
            Task::none()
        } else {
            slow_after_a_moment(generation)
        }
    }

    /// Asks the running commit to stop. It still ends as
    /// [`Action::Committed`], once Git and its hooks have.
    pub(super) fn cancel_device_commit(&mut self) {
        if let Some(committing) = &self.device_ui.committing
            && committing.cancellable
        {
            committing.cancellation.cancel();
        }
    }

    pub(super) fn device_committed(
        &mut self,
        generation: u64,
        result: Result<CommitOutcome, String>,
    ) -> Task<Message> {
        if generation != self.device_ui.generation {
            return Task::none();
        }
        let Some(committing) = self.device_ui.committing.take() else {
            return Task::none();
        };
        self.device_ui.busy = false;
        self.device_ui.pending = None;
        let cancelled = committing.cancellation.is_cancelled();
        let made = match &result {
            Ok(CommitOutcome::Created { oid, .. }) => Some(format!("Committed {}.", oid.short())),
            _ => None,
        };
        let (report, _) = commit_report(result);
        let report = report.map(|report| {
            if cancelled {
                report.cancelled()
            } else {
                report
            }
        });
        if made.is_some() && !self.device_ui.commit_message_edited {
            self.device_ui.commit_message.clear();
        }
        let printed = report.as_ref().and_then(|report| report.output.clone());
        if made.is_some() || printed.is_some() {
            self.device_ui.output = made
                .iter()
                .cloned()
                .chain(printed)
                .collect::<Vec<_>>()
                .join("\n\n");
        }
        let said = report.map(|report| {
            // This dialog reads the status only when it is asked to.
            let uncertain = match report.outcome {
                MutationReportOutcome::Uncertain => "The commit may or may not have been created.",
                MutationReportOutcome::CancelledUncertain => {
                    "The commit was cancelled, but it may have been created first."
                }
                _ => return report.into_single_text(None),
            };
            [uncertain, CHECK_STATUS, report.cause.trim()]
                .join(" ")
                .trim_end()
                .to_owned()
        });
        let late = (cancelled && made.is_some())
            .then(|| "The commit finished before it could be cancelled.".to_owned());
        self.device_ui.notice = match (late, said) {
            (Some(late), Some(said)) => Some(format!("{late}\n{said}")),
            (late, said) => late.or(said),
        };
        // The Cancel that had the keyboard is gone.
        if cancelled && self.device_ui.open {
            iced::widget::operation::focus(widget::Id::new(MESSAGE_ID))
        } else {
            Task::none()
        }
    }
}

fn slow_after_a_moment(generation: u64) -> Task<Message> {
    cosmic::task::future(async move {
        tokio::time::sleep(BRIEF).await;
        Message::Device(Action::CommitSlow { generation })
    })
}
