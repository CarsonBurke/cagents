//! Asking before a pull request is merged, from its page or its Work row:
//! which commit goes where, what stands against that, and what the commit
//! will say. The daemon merges what was confirmed here and nothing else.
use super::*;
use crate::github::{
    PullRequest, PullRequestKey,
    merging::{Confirmed, Held, MergeMessage, Question, Reply, Request, put_back, said, unseen},
};
use iced::widget::text_editor;
use request_failure::{Activity, Failure};

#[derive(Default)]
pub(super) struct State {
    dialog: Option<Dialog>,
    /// Counts what was asked, so a late answer finds its question or none.
    ticket: u64,
}

impl State {
    pub(super) fn is_open(&self) -> bool {
        self.dialog.is_some()
    }
}

struct Dialog {
    key: PullRequestKey,
    ticket: u64,
    doing: Doing,
    /// What GitHub last said of it. The confirmation is of exactly this.
    question: Option<Question>,
    /// The commit's message, which the person may edit.
    title: String,
    body: text_editor::Content<cosmic::Renderer>,
    edited: bool,
    /// The lines crediting an AI that `body` goes without.
    left_out: Vec<String>,
    /// Merge despite what stands against it.
    anyway: bool,
    /// Why the last attempt, or the last question, came to nothing.
    failure: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Doing {
    Asking,
    Waiting,
    Merging,
}

#[derive(Debug, Clone)]
pub enum Action {
    Answered {
        ticket: u64,
        answer: Result<Reply, String>,
    },
    Merged {
        key: PullRequestKey,
        ticket: u64,
        answer: Result<Reply, String>,
    },
    Title(String),
    Body(text_editor::Action),
    PutBack,
    Anyway(bool),
    AskAgain,
    Confirm,
    Dismiss,
}

impl Dialog {
    fn new(key: PullRequestKey, ticket: u64) -> Self {
        Self {
            key,
            ticket,
            doing: Doing::Asking,
            question: None,
            title: String::new(),
            body: text_editor::Content::new(),
            edited: false,
            left_out: Vec::new(),
            anyway: false,
            failure: None,
        }
    }

    /// Takes what GitHub says now. An edited message stays, while the merge
    /// still makes a commit of the same kind, and so does the choice to merge
    /// anyway, unless something else stands against it by now.
    fn take(&mut self, question: Question) {
        let earlier = self.question.as_ref().map(|earlier| &earlier.standing);
        let method = question.standing.methods.first();
        let keeps = self.edited && earlier.is_none_or(|earlier| earlier.methods.first() == method);
        if !keeps && let Some(message) = &question.message {
            self.title.clone_from(&message.title);
            self.body = text_editor::Content::with_text(&message.body);
            self.left_out.clone_from(&question.left_out);
            self.edited = false;
        }
        self.anyway &= earlier
            .is_some_and(|earlier| unseen(&question.standing.against, &earlier.against).is_empty());
        if question.standing.held == Some(Held::Merged) {
            // However an attempt seemed to end.
            self.failure = None;
        }
        self.question = Some(question);
    }

    fn held(&self) -> Option<&Held> {
        self.question.as_ref()?.standing.held.as_ref()
    }

    /// Whether asking again may bring another answer.
    fn may_ask_again(&self) -> bool {
        self.doing == Doing::Waiting
            && match &self.question {
                None => true,
                Some(_) => matches!(self.held(), Some(Held::Settling | Held::ReviewsUnread)),
            }
    }

    /// What pressing the button confirms, once there is nothing left to
    /// answer.
    fn confirmed(&self) -> Option<Confirmed> {
        let question = self
            .question
            .as_ref()
            .filter(|_| self.doing == Doing::Waiting && self.held().is_none())?;
        let standing = &question.standing;
        if !standing.against.is_empty() && !self.anyway {
            return None;
        }
        let message = match &question.message {
            None => None,
            Some(_) if self.title.trim().is_empty() => return None,
            Some(_) => Some(MergeMessage {
                title: self.title.trim().to_owned(),
                body: self.body.text().trim_end().to_owned(),
            }),
        };
        Some(Confirmed {
            pull_request: self.key.clone(),
            head: standing.head.clone(),
            base: standing.base.clone(),
            method: *standing.methods.first()?,
            message,
            despite: standing.against.clone(),
        })
    }
}

fn close_focus_id() -> widget::Id {
    widget::Id::new("dialog.merge-pull-request.close")
}

fn confirm_focus_id() -> widget::Id {
    widget::Id::new("dialog.merge-pull-request.confirm")
}

/// Asks the daemon, off the UI thread.
fn request(
    request: Request,
    answer: impl FnOnce(Result<Reply, String>) -> Action + Send + 'static,
) -> Task<Message> {
    const ACTIVITY: Activity = Activity::MergePullRequest;
    let context = work_ui::transport::Context::capture();
    let device = crate::device::selected().map(|device| device.name.clone());
    cosmic::task::future(async move {
        let reply = tokio::task::spawn_blocking(move || {
            let mut client =
                context.connect_for(true, work_ui::transport::Purpose::Mutation, ACTIVITY)?;
            client
                .merge_pull_request(request)
                .map_err(|error| request_failure::message(error, ACTIVITY, context.is_scoped()))?
                .ok_or_else(|| match device {
                    Some(device) => format!(
                        "The cagents on {device} is too old to merge pull requests. Update it, then try again."
                    ),
                    None => "The cagents running in the background is too old to merge pull requests. Restart it, then try again.".to_owned(),
                })
        })
        .await
        .unwrap_or_else(|error| Err(Failure::of(ACTIVITY, error).into_text()));
        Message::MergePullRequest(answer(reply))
    })
}

impl Cagents {
    /// Asks the person about merging `key`, the one press before the one that
    /// merges it.
    pub(super) fn ask_merge(&mut self, key: PullRequestKey) -> Task<Message> {
        let focus = self.open_merge_question(key);
        Task::batch([self.ask_about_merge(), focus])
    }

    fn open_merge_question(&mut self, key: PullRequestKey) -> Task<Message> {
        self.merge_pull_request.dialog = Some(Dialog::new(key, self.merge_pull_request.ticket));
        dialog_ui::Question::MergePullRequest.focus(close_focus_id(), confirm_focus_id())
    }

    /// Asks GitHub, through the daemon, where the open question's pull request
    /// stands.
    fn ask_about_merge(&mut self) -> Task<Message> {
        let state = &mut self.merge_pull_request;
        let Some(dialog) = state.dialog.as_mut() else {
            return Task::none();
        };
        state.ticket += 1;
        let ticket = state.ticket;
        dialog.ticket = ticket;
        dialog.doing = Doing::Asking;
        request(Request::Ask(dialog.key.clone()), move |answer| {
            Action::Answered { ticket, answer }
        })
    }

    pub(super) fn update_merge_pull_request(&mut self, action: Action) -> Task<Message> {
        match action {
            Action::Answered { ticket, answer } => self.merge_question_answered(ticket, answer),
            Action::Merged {
                key,
                ticket,
                answer,
            } => self.merge_answered(&key, ticket, answer),
            Action::Dismiss => match self.merge_pull_request.dialog.take() {
                Some(_) => self.focus_after_dialog(),
                None => Task::none(),
            },
            Action::AskAgain => {
                if let Some(dialog) = &mut self.merge_pull_request.dialog {
                    dialog.failure = None;
                }
                // Its button goes with the press.
                Task::batch([
                    self.ask_about_merge(),
                    iced::widget::operation::focus(close_focus_id()).map(cosmic::Action::App),
                ])
            }
            Action::Confirm => self.merge_confirmed(),
            Action::Title(_) | Action::Body(_) | Action::PutBack | Action::Anyway(_) => {
                // What a merge under way was confirmed with stays as it is.
                if let Some(dialog) = &mut self.merge_pull_request.dialog
                    && dialog.doing != Doing::Merging
                {
                    dialog.edit(action);
                }
                Task::none()
            }
        }
    }

    fn merge_question_answered(
        &mut self,
        ticket: u64,
        answer: Result<Reply, String>,
    ) -> Task<Message> {
        let Some(dialog) = self
            .merge_pull_request
            .dialog
            .as_mut()
            .filter(|dialog| dialog.ticket == ticket)
        else {
            return Task::none();
        };
        dialog.doing = Doing::Waiting;
        let question = match answer {
            Ok(Reply::Question(question)) => *question,
            Ok(Reply::Merged { pull_request, read }) => {
                return self.show_merged(&pull_request, read);
            }
            Ok(Reply::Failed(reason)) | Err(reason) => {
                // Why a merge failed says more than why asking after it did.
                dialog.failure.get_or_insert(reason);
                dialog.question = None;
                return Task::none();
            }
        };
        let (found, read) = (question.pull_request.clone(), question.read);
        dialog.take(question);
        if dialog.held() == Some(&Held::Merged) {
            return self.show_merged(&found, read);
        }
        self.observe_pull_requests(|seen| seen.take_listed([(&found, read)]));
        Task::none()
    }

    fn merge_confirmed(&mut self) -> Task<Message> {
        let state = &mut self.merge_pull_request;
        let Some(dialog) = state.dialog.as_mut() else {
            return Task::none();
        };
        let Some(confirmed) = dialog.confirmed() else {
            return Task::none();
        };
        state.ticket += 1;
        let ticket = state.ticket;
        dialog.ticket = ticket;
        dialog.doing = Doing::Merging;
        dialog.failure = None;
        let key = dialog.key.clone();
        request(Request::Merge(Box::new(confirmed)), move |answer| {
            Action::Merged {
                key,
                ticket,
                answer,
            }
        })
    }

    fn merge_answered(
        &mut self,
        key: &PullRequestKey,
        ticket: u64,
        answer: Result<Reply, String>,
    ) -> Task<Message> {
        let reason = match answer {
            Ok(Reply::Merged { pull_request, read }) => {
                let shown = self.show_merged(&pull_request, read);
                self.status = Some(TransientNotice::success(
                    Raised::Asked,
                    format!("Merged #{} into {}", key.number, pull_request.base_ref_name),
                ));
                let asked = &mut self.merge_pull_request.dialog;
                // Asked again meanwhile, it has nothing left to ask.
                if asked.take_if(|dialog| dialog.key == *key).is_none() {
                    return shown;
                }
                return Task::batch([shown, self.focus_after_dialog()]);
            }
            Ok(Reply::Failed(reason)) | Err(reason) => reason,
            Ok(Reply::Question(_)) => "The answer didn't say whether it merged.".to_owned(),
        };
        let Some(dialog) = self
            .merge_pull_request
            .dialog
            .as_mut()
            .filter(|dialog| dialog.ticket == ticket)
        else {
            self.status = Some(
                TransientNotice::warning(Raised::Asked, format!("Couldn't merge #{}", key.number))
                    .with_details(reason),
            );
            return Task::none();
        };
        dialog.failure = Some(reason);
        // Something may stand against it that did not when this was ticked.
        dialog.anyway = false;
        self.ask_about_merge()
    }

    /// Has every row, tab and open page say that it merged, before GitHub is
    /// next read for them.
    fn show_merged(
        &mut self,
        merged: &PullRequest,
        read: Option<crate::work::Read>,
    ) -> Task<Message> {
        self.observe_pull_requests(|seen| seen.take_listed([(merged, read)]));
        let Ok(key) = PullRequestKey::from_url(merged.url.as_str()) else {
            return Task::none();
        };
        let read_again: Vec<_> = self
            .cards
            .iter_mut()
            .filter_map(|(card, runtime)| match runtime {
                CardRuntime::PullRequests(pane) => Some((*card, pane)),
                _ => None,
            })
            .map(|(card, pane)| {
                pane.review
                    .merged(&key, merged)
                    .map(move |action| Message::PullRequestReview { card, action })
                    .map(cosmic::Action::App)
            })
            .collect();
        Task::batch(read_again)
    }

    /// Where the open question has the keyboard. It stays there when GitHub
    /// answers: an Enter meant for Cancel may already be on its way.
    pub(super) fn merge_pull_request_focus(&self) -> Option<widget::Id> {
        self.merge_pull_request.is_open().then(|| {
            dialog_ui::Question::MergePullRequest
                .initial_focus(close_focus_id(), confirm_focus_id())
        })
    }

    pub(super) fn merge_pull_request_dialog(&self) -> Option<Element<'_, Message>> {
        let dialog = self.merge_pull_request.dialog.as_ref()?;
        Some(dialog.view())
    }
}

impl Dialog {
    fn edit(&mut self, action: Action) {
        match action {
            Action::Title(title) => {
                self.title = title;
                self.edited = true;
            }
            Action::Body(action) => {
                self.edited |= action.is_edit();
                self.body.perform(action);
            }
            Action::PutBack => {
                let lines = std::mem::take(&mut self.left_out);
                self.body = text_editor::Content::with_text(&put_back(&self.body.text(), &lines));
                self.edited = true;
            }
            Action::Anyway(anyway) => self.anyway = anyway,
            _ => {}
        }
    }

    fn heading(&self) -> String {
        let number = self.key.number;
        match &self.question {
            Some(question) => match (&question.standing.held, question.standing.methods.first()) {
                (Some(Held::Merged), _) => format!("#{number} is merged"),
                (Some(_), _) => format!("#{number} can't be merged now"),
                (None, method) => format!(
                    "{} into {}?",
                    method.map_or("Merge", |method| method.verb()),
                    question.standing.base
                ),
            },
            None if self.failure.is_some() => format!("#{number} can't be merged now"),
            None => format!("Merge #{number}?"),
        }
    }

    /// The pull request, and the one commit of it that this is about.
    fn subject<'a>(&'a self, question: &'a Question) -> Element<'a, Message> {
        let found = &question.pull_request;
        let head = &question.standing.head;
        let commit = head.get(..12).unwrap_or(head);
        widget::column::with_children(vec![
            notice_body(format!("{} #{}", found.title, self.key.number)),
            notice_detail(format!(
                "{}/{} · {} at {commit}",
                self.key.repository.owner, self.key.repository.name, found.head_ref_name
            )),
        ])
        .spacing(space::XXS)
        .into()
    }

    /// What stands against it, and the choice to merge all the same.
    fn against<'a>(&self, question: &Question) -> Option<Element<'a, Message>> {
        let against = said(&question.standing.against);
        if against.is_empty() {
            return None;
        }
        let mut rows: Vec<Element<'a, Message>> = against.into_iter().map(notice_warning).collect();
        rows.push(
            crate::ui_controls::field::checkbox(self.anyway)
                .label("Merge anyway")
                .on_toggle(|on| Message::MergePullRequest(Action::Anyway(on)))
                .into(),
        );
        Some(
            widget::column::with_children(rows)
                .spacing(space::XS)
                .into(),
        )
    }

    /// What the commit it makes will say, to edit.
    fn message(&self) -> Element<'_, Message> {
        use crate::ui_controls::{button, field};
        let mut rows: Vec<Element<'_, Message>> = vec![
            design::caption("Commit message").into(),
            field::text("Commit title", &self.title)
                .on_input(|title| Message::MergePullRequest(Action::Title(title)))
                .into(),
            field::editor("Commit description", &self.body)
                .placeholder("Description (optional)")
                .size(design::TEXT_BODY)
                .height(Length::Shrink)
                .max_height(200.0)
                .on_action(|action| Message::MergePullRequest(Action::Body(action)))
                .into(),
        ];
        if !self.left_out.is_empty() {
            let lines = match self.left_out.len() {
                1 => "Left out a line crediting an AI.".to_owned(),
                count => format!("Left out {count} lines crediting an AI."),
            };
            rows.push(
                widget::row::with_children(vec![
                    widget::container(notice_detail(lines))
                        .width(Length::Fill)
                        .class(cosmic::theme::Container::custom(|_| Default::default()))
                        .into(),
                    button::quiet("Put back")
                        .compact()
                        .description(self.left_out.join("\n"))
                        .on_press(Message::MergePullRequest(Action::PutBack))
                        .into(),
                ])
                .spacing(space::S)
                .align_y(Alignment::Center)
                .into(),
            );
        }
        widget::column::with_children(rows)
            .spacing(space::XS)
            .into()
    }

    fn view(&self) -> Element<'_, Message> {
        use crate::ui_controls::button;
        let mut rows: Vec<Element<'_, Message>> = vec![design::title(self.heading()).into()];
        rows.extend(
            self.question
                .as_ref()
                .map(|question| self.subject(question)),
        );
        rows.extend(self.failure.as_deref().map(notice_warning));
        match &self.question {
            None if self.failure.is_none() => rows.push(notice_detail("Asking GitHub…")),
            None => {}
            Some(question) => match &question.standing.held {
                Some(held) => rows.push(notice_body(held.reason(&question.standing.base))),
                None => {
                    if question.message.is_some() {
                        rows.push(self.message());
                    } else {
                        rows.push(notice_detail(
                            "Its commits go in as they are and keep their messages.",
                        ));
                    }
                    rows.extend(self.against(question));
                }
            },
        }
        let mergeable = self.question.is_some() && self.held().is_none();
        let dismiss = button::secondary(if mergeable && self.doing != Doing::Merging {
            "Cancel"
        } else {
            "Close"
        })
        .id(close_focus_id())
        .on_press(Message::MergePullRequest(Action::Dismiss));
        let confirm: Element<'_, Message> = if mergeable {
            let verb = self
                .question
                .as_ref()
                .and_then(|question| question.standing.methods.first())
                .map_or("Merge", |method| method.verb());
            let label = match self.doing {
                Doing::Merging => "Merging…",
                Doing::Asking => "Checking…",
                Doing::Waiting => verb,
            };
            button::primary(label)
                .id(confirm_focus_id())
                .on_press_maybe(
                    self.confirmed()
                        .map(|_| Message::MergePullRequest(Action::Confirm)),
                )
                .focus_stop(self.doing != Doing::Waiting)
                .into()
        } else if self.may_ask_again() {
            button::secondary("Try again")
                .id(confirm_focus_id())
                .on_press(Message::MergePullRequest(Action::AskAgain))
                .into()
        } else {
            iced::widget::Space::new().into()
        };
        dialog_ui::confirmation_surface(
            dialog_ui::Question::MergePullRequest,
            widget::column::with_children(rows).spacing(space::M),
            dialog_ui::confirmation_actions(dismiss, confirm),
            500.0,
        )
    }
}

#[cfg(test)]
pub(super) mod tests;
