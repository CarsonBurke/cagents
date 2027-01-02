//! Running the setup commands that a new worktree held back because nobody
//! had trusted them, from the notice that said so.
//!
//! The question shows every command the project's setup file holds as it is
//! read, and its answer trusts exactly those: whoever keeps the file compares
//! it with what was shown before it records the trust, and the daemon reads
//! both again before it runs anything. A file that changed meanwhile is shown
//! anew, never run.
use super::dialog_ui::Question;
use super::notice_row::NoticeAction;
use super::worktree_dialog::open_setup_terminal;
use super::*;
use crate::{
    hidden_text,
    process::CancellationToken,
    worktree_creation::{self, Setup},
    worktree_setup::SetupPlan,
};

const CHANGED: &str =
    "These commands changed after you opened them. Read them again before you run them.";

#[derive(Debug, Clone)]
pub enum Action {
    /// Shows the commands the setup of this worktree held back.
    Review(PathBuf),
    /// The project's setup as its file has it now.
    Read {
        review: uuid::Uuid,
        result: Result<Option<Box<Setup>>, String>,
    },
    /// Trusts and runs the commands shown, which are those of the setup file
    /// with this fingerprint.
    Agree(String),
    Trusted {
        review: uuid::Uuid,
        worktree: PathBuf,
        result: Result<(), String>,
    },
    Dismiss,
    /// Opens the terminal of setup commands that were to run already.
    TryAgain(Box<LaunchRecipe>),
}

impl Action {
    /// Whether it is an answer to work begun earlier, not something the
    /// person does.
    pub(super) fn is_answer(&self) -> bool {
        matches!(self, Self::Read { .. } | Self::Trusted { .. })
    }

    /// Whether it does nothing while a dialog is open. The others are that
    /// dialog's own.
    pub(super) fn blocked_while_modal(&self) -> bool {
        matches!(self, Self::Review(_) | Self::TryAgain(_))
    }
}

/// The question open about a worktree's setup commands.
pub(super) struct Review {
    id: uuid::Uuid,
    worktree: PathBuf,
    /// Not read yet, or why it couldn't be.
    setup: Option<Result<Option<Box<Setup>>, String>>,
    stage: Stage,
    /// What came of agreeing to these commands, or to what they were before.
    note: Option<String>,
    /// Ends a read once the question closes.
    cancel: CancellationToken,
}

#[derive(Debug, PartialEq, Eq)]
enum Stage {
    Reading,
    Waiting,
    Trusting,
    /// Trusting the file with this fingerprint failed for this reason, and
    /// what it holds now is being read.
    Refused {
        fingerprint: String,
        reason: String,
    },
}

impl Drop for Review {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl Review {
    /// The plan that can be agreed to, if the file has commands.
    fn plan(&self) -> Option<&SetupPlan> {
        match &self.setup {
            Some(Ok(Some(setup))) if setup.plan.requires_trust() => Some(&setup.plan),
            _ => None,
        }
    }

    fn read(&self) -> Task<Message> {
        let (review, worktree, cancel) = (self.id, self.worktree.clone(), self.cancel.clone());
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                // Where new worktrees go is not asked about here.
                worktree_creation::load_project(&worktree, String::new(), &cancel)
                    .map_err(|error| error.to_string())
                    .and_then(|project| project.setup)
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result);
            Message::WorktreeSetupReview(Action::Read {
                review,
                result: result.map(|setup| setup.map(Box::new)),
            })
        })
    }

    fn view(&self) -> Element<'_, Message> {
        let name = chrome_ui::directory_label(&self.worktree);
        let plan = self.plan();
        // Counted, for a list that may reach below what is in view.
        let title = match plan.map(|plan| plan.commands.len()) {
            Some(1) => format!("Run the setup command of {name}?"),
            Some(count) => format!("Run the {count} setup commands of {name}?"),
            None => format!("Run the setup commands of {name}?"),
        };
        let trusted = matches!(&self.setup, Some(Ok(Some(setup))) if setup.trusted);
        let mut rows: Vec<Element<'_, Message>> = vec![
            design::title(title)
                .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                .into(),
        ];
        match &self.setup {
            None => rows.push(notice_detail("Reading the commands…")),
            Some(Err(error)) => {
                rows.push(notice_body("The commands couldn't be read."));
                rows.push(notice_detail(crate::ui_controls::sentence(error)));
            }
            Some(Ok(_)) => match plan {
                None => rows.push(notice_body(
                    "The worktree is gone, or its project has no setup commands any more.",
                )),
                Some(plan) => {
                    rows.push(notice_body(if trusted {
                        "They run in a new terminal. You trust them already."
                    } else {
                        "They run in a new terminal. Once you trust them, they also run in this project's later worktrees, until its .cagents/worktree.toml changes."
                    }));
                    rows.extend(self.note.as_deref().map(notice_warning));
                    rows.extend(commands(plan));
                }
            },
        }
        let may_run = plan.is_some() || self.setup.is_none();
        let dismiss =
            crate::ui_controls::button::secondary(if may_run { "Cancel" } else { "Close" })
                .id(dismiss_id())
                .on_press(Message::WorktreeSetupReview(Action::Dismiss));
        // There from the start, so that it never takes the place of a Cancel
        // about to be pressed.
        let confirm: Element<'_, Message> = if may_run {
            let agree = plan
                .filter(|_| self.stage == Stage::Waiting)
                .map(|plan| Message::WorktreeSetupReview(Action::Agree(plan.fingerprint.clone())));
            let running = plan.is_some() && agree.is_none();
            crate::ui_controls::button::primary(if trusted { "Run" } else { "Trust and run" })
                .instead("Starting…", running)
                .id(confirm_id())
                .focus_stop(running)
                .on_press_maybe(agree)
                .into()
        } else {
            iced::widget::Space::new().into()
        };
        dialog_ui::confirmation_surface(
            Question::RunWorktreeSetup,
            widget::column::with_children(rows).spacing(space::M),
            dialog_ui::confirmation_actions(dismiss, confirm),
            560.0,
        )
    }
}

fn dismiss_id() -> widget::Id {
    widget::Id::new("dialog.worktree-setup.cancel")
}

fn confirm_id() -> widget::Id {
    widget::Id::new("dialog.worktree-setup.confirm")
}

/// Every command `plan` runs, whole, for a person who decides on them.
pub(super) fn commands(plan: &SetupPlan) -> Vec<Element<'_, Message>> {
    let mut hides = false;
    let commands = plan
        .commands
        .iter()
        .map(|command| {
            let revealed = hidden_text::reveal_command(command);
            hides |= revealed.is_some();
            widget::text::caption(revealed.map_or(Cow::Borrowed(command.as_str()), Cow::Owned))
                .font(iced::Font::MONOSPACE)
                .size(design::text_caption())
                .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                .width(Length::Fill)
                .into()
        })
        .collect();
    let listed = crate::settings_widgets::card(commands);
    if hides {
        vec![notice_warning(hidden_text::NOTE), listed]
    } else {
        vec![listed]
    }
}

/// What the notice of `worktree`, whose commands were held back, offers.
pub(super) fn review_action(worktree: &Path, id: String) -> NoticeAction {
    NoticeAction::new(
        "Review and run",
        format!(
            "Review and run the setup commands of {}",
            chrome_ui::directory_label(worktree)
        ),
        id,
        Message::WorktreeSetupReview(Action::Review(worktree.to_owned())),
    )
}

/// What the notice of a setup whose terminal didn't open offers.
pub(super) fn retry_action(recipe: &LaunchRecipe, id: String) -> NoticeAction {
    NoticeAction::new(
        "Try again",
        format!(
            "Run the setup commands of {} again",
            chrome_ui::directory_label(&recipe.working_directory)
        ),
        id,
        Message::WorktreeSetupReview(Action::TryAgain(Box::new(recipe.clone()))),
    )
}

impl Cagents {
    pub(super) fn update_worktree_setup_review(&mut self, action: Action) -> Task<Message> {
        let open = &mut self.dialogs.worktree_setup;
        match action {
            Action::Review(worktree) => {
                if self.refuse_workspace_write() {
                    return Task::none();
                }
                let review = self.dialogs.worktree_setup.insert(Review {
                    id: uuid::Uuid::new_v4(),
                    worktree,
                    setup: None,
                    stage: Stage::Reading,
                    note: None,
                    cancel: CancellationToken::new(),
                });
                Task::batch([
                    review.read(),
                    Question::RunWorktreeSetup.focus(dismiss_id(), confirm_id()),
                ])
            }
            Action::Read { review, result } => {
                let Some(review) = open.as_mut().filter(|open| open.id == review) else {
                    return Task::none();
                };
                review.setup = Some(result);
                // Nothing is left for its notice to offer.
                let over = (matches!(review.setup, Some(Ok(_))) && review.plan().is_none())
                    .then(|| review.worktree.clone());
                if let Some(worktree) = over {
                    self.withdraw_worktree_setup(&worktree);
                    return Task::none();
                }
                let Stage::Refused {
                    fingerprint,
                    reason,
                } = std::mem::replace(&mut review.stage, Stage::Waiting)
                else {
                    return Task::none();
                };
                let same = review
                    .plan()
                    .is_some_and(|plan| plan.fingerprint == fingerprint);
                review.note = Some(if same {
                    format!("Nothing ran. {}", crate::ui_controls::sentence(&reason))
                } else {
                    CHANGED.to_owned()
                });
                // The keyboard leaves the answer given to other commands.
                Question::RunWorktreeSetup.focus(dismiss_id(), confirm_id())
            }
            Action::Agree(fingerprint) => {
                let Some(review) = open
                    .as_mut()
                    .filter(|review| review.stage == Stage::Waiting)
                else {
                    return Task::none();
                };
                let Some(Ok(Some(setup))) = &review.setup else {
                    return Task::none();
                };
                // Only what was on screen as it was agreed to.
                if !setup.plan.requires_trust() || setup.plan.fingerprint != fingerprint {
                    return Task::none();
                }
                let (id, worktree, primary, plan) = (
                    review.id,
                    review.worktree.clone(),
                    setup.primary.clone(),
                    setup.plan.clone(),
                );
                review.stage = Stage::Trusting;
                review.note = None;
                cosmic::task::future(async move {
                    let result = tokio::task::spawn_blocking(move || {
                        // Closing the question doesn't cancel it: a device's
                        // daemon saves the trust all the same, and the answer
                        // says whether it did.
                        worktree_creation::trust_setup(primary, plan, &CancellationToken::new())
                    })
                    .await
                    .map_err(|error| error.to_string())
                    .and_then(|result| result);
                    Message::WorktreeSetupReview(Action::Trusted {
                        review: id,
                        worktree,
                        result,
                    })
                })
            }
            Action::Trusted {
                review,
                worktree,
                result,
            } => {
                let Some(mut review) =
                    open.take_if(|open| open.id == review && open.stage == Stage::Trusting)
                else {
                    // Closed after agreeing, which still saves the trust.
                    if result.is_ok() {
                        self.status = Some(
                            TransientNotice::warning(
                                Raised::Asked,
                                format!(
                                    "The setup commands of {} are trusted now, but didn't run.",
                                    chrome_ui::directory_label(&worktree)
                                ),
                            )
                            .with_key(NoticeKey::WorktreeSetup(worktree)),
                        );
                    }
                    return Task::none();
                };
                let Some(plan) = review.plan() else {
                    return Task::none();
                };
                if let Err(reason) = result {
                    review.stage = Stage::Refused {
                        fingerprint: plan.fingerprint.clone(),
                        reason,
                    };
                    let read = review.read();
                    self.dialogs.worktree_setup = Some(review);
                    return read;
                }
                let run = plan.command().map_or_else(Task::none, |command| {
                    open_setup_terminal(review.worktree.clone(), command)
                });
                self.withdraw_worktree_setup(&review.worktree);
                self.close_notices_for_setup();
                Task::batch([self.focus_after_closing(ModalLayer::WorktreeSetup), run])
            }
            Action::Dismiss => {
                *open = None;
                self.focus_after_dialog()
            }
            Action::TryAgain(recipe) => {
                if self.refuse_workspace_write() {
                    return Task::none();
                }
                self.resolve_notice(NoticeKey::WorktreeSetupTerminal(recipe.clone()));
                self.close_notices_for_setup();
                Task::batch([
                    self.keyboard_after_answer(),
                    worktree_dialog::reserve_setup(recipe),
                ])
            }
        }
    }

    /// Withdraws what was said of the setup commands of `worktree`, which run
    /// now or never will.
    pub(super) fn withdraw_worktree_setup(&mut self, worktree: &Path) {
        let about = |notice: &TransientNotice| match &notice.key {
            Some(NoticeKey::WorktreeSetup(about)) => about == worktree,
            Some(NoticeKey::WorktreeSetupTerminal(recipe)) => recipe.working_directory == worktree,
            _ => false,
        };
        self.status.take_if(|notice| about(notice));
        self.notices.entries.retain(|entry| !about(&entry.notice));
    }

    /// The terminal the commands run in takes the place of the list.
    fn close_notices_for_setup(&mut self) {
        if self.chrome_ui.open_popup() == Some(chrome_ui::Popup::Notices) {
            self.chrome_ui.close();
        }
    }

    pub(super) fn worktree_setup_review_dialog(&self) -> Option<Element<'_, Message>> {
        self.dialogs.worktree_setup.as_ref().map(Review::view)
    }

    pub(super) fn worktree_setup_review_focus(&self) -> Option<widget::Id> {
        self.dialogs
            .worktree_setup
            .as_ref()
            .map(|_| Question::RunWorktreeSetup.initial_focus(dismiss_id(), confirm_id()))
    }

    /// Which commands the open question is about.
    pub(super) fn worktree_setup_review_asks(&self) -> Option<&str> {
        let plan = self.dialogs.worktree_setup.as_ref()?.plan()?;
        Some(&plan.fingerprint)
    }
}

#[cfg(test)]
pub(super) mod tests;
