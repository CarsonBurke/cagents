//! Merging the open pull request at the commit the review shows, when GitHub
//! says it is ready. The person is first shown what the merge's commit will
//! say, word for word, and can change it. Otherwise the review says why it
//! can't be merged, and nothing is kept to merge later.

mod ai_credit;

use super::*;
use crate::github::{ChecksOutcome, MergeMessage, MergeMethod, MergeStatus, Mergeability};
use cosmic::iced::widget::text_editor;

/// How soon a review is read again while GitHub is still working out whether
/// its pull request can be merged, which it starts on when asked and which
/// takes it a few seconds after the base branch moves.
const SETTLING_INTERVAL: Duration = Duration::from_secs(4);
/// How many such reads in a row before the review goes back to its own pace.
const SETTLING_READS: u8 = 4;

const POPUP_WIDTH: f32 = 440.0;
/// Where it opens, below its button.
const POPUP_OFFSET: f32 = 30.0;
/// The room the message takes before it scrolls.
const MESSAGE_HEIGHT: f32 = 240.0;

#[derive(Debug, Clone)]
pub enum Action {
    /// Asks whether to merge the open pull request, or puts the question away.
    Ask,
    /// What GitHub would have the commit say; `None` for a merge that makes
    /// none of its own.
    Proposed {
        repository: GitHubRepoKey,
        number: u64,
        head: String,
        message: Result<Option<MergeMessage>, String>,
    },
    /// Asks GitHub for the message again.
    Reread,
    Title(String),
    Body(text_editor::Action),
    /// Puts the lines that were left out back into the message.
    PutBack,
    /// Merges at `head`, which the question named.
    Confirm {
        head: String,
    },
    /// A press outside closed the question.
    Close,
    /// Escape or Cancel closed it: the keyboard goes back to the button.
    Cancel(widget::Id),
    Answered {
        repository: GitHubRepoKey,
        number: u64,
        outcome: Outcome,
    },
    /// Puts away what was said of a pull request that wasn't merged.
    Dismiss {
        repository: GitHubRepoKey,
        number: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Merged,
    /// It wasn't, and why.
    Refused(String),
    /// GitHub's answer was lost, so it may have been.
    Unknown,
}

/// The merges a pane asked for. They outlive the review they were pressed
/// on: the person goes on to the next pull request while one is under way.
#[derive(Debug, Default)]
pub(super) struct Merging {
    under_way: Vec<(GitHubRepoKey, u64)>,
    failed: Vec<Failed>,
    /// Whether the open pull request's question is asked.
    asking: bool,
    /// What the commits of merges will say, by pull request. One the person
    /// changed stays until it is merged.
    messages: Vec<Message>,
    /// How many reads in a row found GitHub still working it out.
    settling: u8,
}

#[derive(Debug)]
struct Message {
    repository: GitHubRepoKey,
    number: u64,
    /// The commit the question names.
    head: String,
    method: MergeMethod,
    text: MessageText,
}

#[derive(Debug)]
enum MessageText {
    Reading,
    Unread(String),
    /// The merge makes no commit of its own.
    None,
    Written {
        title: String,
        body: text_editor::Content<cosmic::Renderer>,
        /// The lines of GitHub's message that credit an AI.
        left_out: Vec<String>,
        /// The person changed it.
        edited: bool,
    },
}

impl MessageText {
    fn proposed(message: Result<Option<MergeMessage>, String>) -> Self {
        match message {
            Err(error) => Self::Unread(error),
            Ok(None) => Self::None,
            Ok(Some(message)) => {
                let (body, left_out) = ai_credit::left_out(&message.body);
                Self::Written {
                    title: message.title,
                    body: text_editor::Content::with_text(&body),
                    left_out,
                    edited: false,
                }
            }
        }
    }

    fn is_edited(&self) -> bool {
        matches!(self, Self::Written { edited: true, .. })
    }

    /// What to merge with, `None` while it isn't known or has no title.
    fn to_send(&self) -> Option<Option<MergeMessage>> {
        match self {
            Self::Reading | Self::Unread(_) => None,
            Self::None => Some(None),
            Self::Written { title, body, .. } => {
                let title = title.trim();
                (!title.is_empty()).then(|| {
                    Some(MergeMessage {
                        title: title.to_owned(),
                        body: body.text().trim_end().to_owned(),
                    })
                })
            }
        }
    }
}

#[derive(Debug)]
struct Failed {
    repository: GitHubRepoKey,
    number: u64,
    text: String,
}

impl Merging {
    pub(super) fn observe(&mut self, loaded: &Loaded) {
        let settling = loaded.pull_request.state.0 == "OPEN"
            && loaded
                .merge
                .is_some_and(|merge| merge.status == MergeStatus::Unknown);
        self.settling = if settling {
            self.settling.saturating_add(1)
        } else {
            0
        };
    }

    pub(super) fn forget_review(&mut self) {
        self.settling = 0;
        self.put_away();
    }

    /// Closes the question. What the person wrote is there when it is asked
    /// again, and otherwise GitHub is asked anew.
    fn put_away(&mut self) {
        self.asking = false;
        self.messages.retain(|message| message.text.is_edited());
    }

    fn message(&self, repository: &GitHubRepoKey, number: u64) -> Option<&Message> {
        self.messages
            .iter()
            .find(|message| message.is_for(repository, number))
    }

    fn message_mut(&mut self, repository: &GitHubRepoKey, number: u64) -> Option<&mut Message> {
        self.messages
            .iter_mut()
            .find(|message| message.is_for(repository, number))
    }

    /// How long after a read the open review is due its next.
    pub(super) fn reread_after(&self) -> Duration {
        if (1..=SETTLING_READS).contains(&self.settling) {
            SETTLING_INTERVAL
        } else {
            REVIEW_REFRESH_INTERVAL
        }
    }

    fn is_under_way(&self, repository: &GitHubRepoKey, number: u64) -> bool {
        self.under_way
            .iter()
            .any(|(asked, other)| *other == number && asked.same_repository(repository))
    }

    fn forget_failure(&mut self, repository: &GitHubRepoKey, number: u64) {
        self.failed.retain(|failed| {
            failed.number != number || !failed.repository.same_repository(repository)
        });
    }
}

impl Message {
    fn is_for(&self, repository: &GitHubRepoKey, number: u64) -> bool {
        self.number == number && self.repository.same_repository(repository)
    }
}

/// What a merge by `method` does, as its button says it.
fn verb(method: MergeMethod) -> &'static str {
    match method {
        MergeMethod::Merge => "Merge",
        MergeMethod::Squash => "Squash and merge",
        MergeMethod::Rebase => "Rebase and merge",
    }
}

/// Why GitHub wouldn't merge `pull_request`, as what follows "Can't merge:".
fn held_back(pull_request: &PullRequest, merge: Mergeability) -> Option<String> {
    let base = &pull_request.base_ref_name;
    let checks = match merge.checks {
        Some(ChecksOutcome::Failed) => Some("a check failed"),
        Some(ChecksOutcome::Running) => Some("checks are still running"),
        Some(ChecksOutcome::Passed) | None => None,
    };
    let decision = pull_request
        .review_decision
        .as_ref()
        .map(|decision| decision.0.as_str());
    match merge.status {
        _ if !merge.permitted => Some("your GitHub account isn't allowed to".into()),
        _ if pull_request.is_draft => Some("it's still a draft".into()),
        MergeStatus::Ready => None,
        MergeStatus::Draft => Some("it's still a draft".into()),
        MergeStatus::Conflicts => Some(format!("it conflicts with {base}")),
        MergeStatus::Behind => Some(format!("it has to be updated with {base} first")),
        MergeStatus::ChecksUnmet => Some(checks.unwrap_or("a check didn't pass").into()),
        MergeStatus::Blocked => Some(match (decision, checks) {
            (Some("CHANGES_REQUESTED"), _) => "a reviewer asked for changes".into(),
            (_, Some(checks)) => checks.into(),
            (Some("REVIEW_REQUIRED"), None) => "it needs an approving review".into(),
            _ => format!("the rules for {base} don't allow it yet"),
        }),
        MergeStatus::Unknown => Some("GitHub is still working out whether it can be".into()),
    }
}

/// Merges the pull request if GitHub still finds it ready at `head`, which
/// is asked first: what the review shows may be half a minute old, and
/// GitHub itself refuses nothing over a check its rules don't require.
fn merge(
    api: &dyn GitHubReviewApi,
    repository: &GitHubRepoKey,
    number: u64,
    head: &str,
    method: MergeMethod,
    message: Option<&MergeMessage>,
    cancellation: &CancellationToken,
) -> Outcome {
    let refused = |reason: &str| Outcome::Refused(reason.into());
    let key = match PullRequestKey::new(repository.clone(), number) {
        Ok(key) => key,
        Err(error) => return Outcome::Refused(error.to_string()),
    };
    let now = match api.review_refresh(&key, cancellation) {
        Ok(now) => now,
        Err(error) => return Outcome::Refused(error.reported_detail()),
    };
    if let Some(metadata) = &now.metadata {
        match metadata.state.0.as_str() {
            "OPEN" => {}
            "MERGED" => return refused("it had already been merged"),
            _ => return refused("it had been closed"),
        }
    }
    if now.context.head_oid != head {
        return refused("its branch has new commits, which you haven't seen yet");
    }
    let (Some(ready), Some(pull_request)) = (now.merge, &now.metadata) else {
        return refused("GitHub didn't say whether it can be");
    };
    // It is often still working it out right after another merge moved the
    // base. It finishes before it merges, and refuses what its rules don't
    // allow; checks they don't require are left to this.
    let judged = Mergeability {
        status: match (ready.status, ready.checks) {
            (MergeStatus::Unknown, None | Some(ChecksOutcome::Passed)) => MergeStatus::Ready,
            (MergeStatus::Unknown, Some(_)) => MergeStatus::ChecksUnmet,
            (status, _) => status,
        },
        ..ready
    };
    if let Some(reason) = held_back(pull_request, judged) {
        return Outcome::Refused(reason);
    }
    match api.merge_pull_request(
        repository,
        &now.context.pull_request_id,
        head,
        method,
        message,
        cancellation,
    ) {
        Ok(ReviewMutationOutcome::Applied(())) => Outcome::Merged,
        Ok(ReviewMutationOutcome::NotApplied { failure }) => Outcome::Refused(
            failure
                .message
                .strip_prefix("GitHub refused: ")
                .map_or_else(|| failure.to_string(), str::to_owned),
        ),
        Ok(ReviewMutationOutcome::OutcomeUnknown { .. }) => Outcome::Unknown,
        Err(error) => Outcome::Refused(error.reported_detail()),
    }
}

impl State {
    fn mergeability(&self) -> Option<Mergeability> {
        self.context.as_ref()?;
        self.loaded_snapshot.as_ref()?.merge
    }

    /// Why the open pull request can't be merged from here now; `None` when
    /// it can be.
    fn merge_blocker(&self) -> Option<Cow<'static, str>> {
        let target = self.target.as_ref()?;
        if self.context.is_none() {
            return Some("it hasn't been read from GitHub yet".into());
        }
        if let Some(device) = &self.checkout_device {
            return Some(
                format!("this window can't yet. Merge it on {device} or on GitHub").into(),
            );
        }
        match self.mergeability() {
            Some(merge) => held_back(&target.pull_request, merge).map(Cow::Owned),
            None => Some("GitHub didn't say whether it can be".into()),
        }
    }

    pub(super) fn update_merging(&mut self, action: Action) -> ActionTask {
        match action {
            Action::Ask if self.merging.asking => {
                self.merging.put_away();
                ActionTask::none()
            }
            Action::Ask => self.ask_to_merge(),
            Action::Proposed {
                repository,
                number,
                head,
                message,
            } => {
                if let Some(asked) = self.merging.message_mut(&repository, number)
                    && asked.head == head
                    && matches!(asked.text, MessageText::Reading)
                {
                    asked.text = MessageText::proposed(message);
                }
                ActionTask::none()
            }
            Action::Reread => {
                if let Some(message) = self.asked_message_mut()
                    && matches!(message.text, MessageText::Unread(_))
                {
                    message.text = MessageText::Reading;
                    return self.read_message();
                }
                ActionTask::none()
            }
            Action::Title(said) => {
                if let Some(MessageText::Written { title, edited, .. }) =
                    self.asked_message_mut().map(|message| &mut message.text)
                {
                    *title = said;
                    *edited = true;
                }
                ActionTask::none()
            }
            Action::Body(action) => {
                if let Some(MessageText::Written { body, edited, .. }) =
                    self.asked_message_mut().map(|message| &mut message.text)
                {
                    *edited |= action.is_edit();
                    body.perform(action);
                }
                ActionTask::none()
            }
            Action::PutBack => {
                if let Some(MessageText::Written {
                    body,
                    left_out,
                    edited,
                    ..
                }) = self.asked_message_mut().map(|message| &mut message.text)
                {
                    let whole = ai_credit::put_back(&body.text(), &std::mem::take(left_out));
                    *body = text_editor::Content::with_text(&whole);
                    *edited = true;
                }
                ActionTask::none()
            }
            Action::Confirm { head } => self.send_merge(&head),
            Action::Close => {
                self.merging.put_away();
                ActionTask::none()
            }
            Action::Cancel(opener) => {
                if !self.merging.asking {
                    return ActionTask::none();
                }
                self.merging.put_away();
                crate::ui_controls::return_focus(opener)
            }
            Action::Answered {
                repository,
                number,
                outcome,
            } => self.merge_answered(repository, number, outcome),
            Action::Dismiss { repository, number } => {
                self.merging.forget_failure(&repository, number);
                ActionTask::none()
            }
        }
    }

    /// The message of the question that is asked, if one is.
    fn asked_message(&self) -> Option<&Message> {
        let target = self
            .target
            .as_ref()
            .filter(|target| self.merging.asking && target.pull_request.state.0 == "OPEN")?;
        self.merging
            .message(&target.repository, target.pull_request.number)
    }

    fn asked_message_mut(&mut self) -> Option<&mut Message> {
        let target = self
            .target
            .as_ref()
            .filter(|target| self.merging.asking && target.pull_request.state.0 == "OPEN")?;
        self.merging
            .message_mut(&target.repository, target.pull_request.number)
    }

    /// Whether a merge of the open pull request can be asked for now.
    fn can_merge(&self) -> bool {
        self.target.as_ref().is_some_and(|target| {
            target.pull_request.state.0 == "OPEN"
                && !self
                    .merging
                    .is_under_way(&target.repository, target.pull_request.number)
        }) && self.merge_blocker().is_none()
    }

    fn ask_to_merge(&mut self) -> ActionTask {
        let (Some(target), Some(context), Some(merge)) =
            (&self.target, &self.context, self.mergeability())
        else {
            return ActionTask::none();
        };
        if !self.can_merge() {
            return ActionTask::none();
        }
        let repository = target.repository.clone();
        let number = target.pull_request.number;
        let head = context.head_oid.clone();
        self.merging.asking = true;
        if let Some(message) = self.merging.message_mut(&repository, number) {
            // What the person wrote is for the commit they see now.
            message.head = head;
            return ActionTask::none();
        }
        self.merging.messages.push(Message {
            repository,
            number,
            head,
            method: merge.method,
            text: MessageText::Reading,
        });
        self.read_message()
    }

    /// Asks GitHub what the commit of the merge that is asked about would say.
    fn read_message(&self) -> ActionTask {
        let (Some(message), Some(context)) = (self.asked_message(), &self.context) else {
            return ActionTask::none();
        };
        let repository = message.repository.clone();
        let number = message.number;
        let head = message.head.clone();
        let method = message.method;
        let pull_request_id = context.pull_request_id.clone();
        let api = Arc::clone(&self.api);
        ActionTask::perform(
            async move {
                let asked = repository.clone();
                let message = tokio::task::spawn_blocking(move || {
                    api.proposed_merge_message(
                        &asked,
                        &pull_request_id,
                        method,
                        &CancellationToken::new(),
                    )
                    .map_err(|error| error.reported_detail())
                })
                .await
                .unwrap_or_else(|error| Err(error.to_string()));
                super::Action::Merging(Action::Proposed {
                    repository,
                    number,
                    head,
                    message,
                })
            },
            |action| action,
        )
    }

    /// Whether the branch has moved on from the commit `message` names.
    fn has_moved_from(&self, message: &Message) -> bool {
        self.context
            .as_ref()
            .is_none_or(|context| context.head_oid != message.head)
    }

    fn send_merge(&mut self, head: &str) -> ActionTask {
        let Some(message) = self
            .asked_message()
            .filter(|message| message.head == head && !self.has_moved_from(message))
        else {
            return ActionTask::none();
        };
        let Some(text) = message.text.to_send().filter(|_| self.can_merge()) else {
            return ActionTask::none();
        };
        let repository = message.repository.clone();
        let number = message.number;
        let head = message.head.clone();
        let method = message.method;
        self.merging.put_away();
        self.merging.forget_failure(&repository, number);
        self.merging.under_way.push((repository.clone(), number));
        let api = Arc::clone(&self.api);
        ActionTask::perform(
            async move {
                let asked = repository.clone();
                // Leaving the review doesn't stop it: a merge cut short may
                // or may not have happened.
                let outcome = tokio::task::spawn_blocking(move || {
                    merge(
                        api.as_ref(),
                        &asked,
                        number,
                        &head,
                        method,
                        text.as_ref(),
                        &CancellationToken::new(),
                    )
                })
                .await
                .unwrap_or(Outcome::Unknown);
                super::Action::Merging(Action::Answered {
                    repository,
                    number,
                    outcome,
                })
            },
            |action| action,
        )
    }

    fn merge_answered(
        &mut self,
        repository: GitHubRepoKey,
        number: u64,
        outcome: Outcome,
    ) -> ActionTask {
        self.merging
            .under_way
            .retain(|(asked, other)| *other != number || !asked.same_repository(&repository));
        let shown = self.shows(&repository, number);
        let text = match outcome {
            Outcome::Merged => None,
            Outcome::Refused(reason) => Some(format!("#{number} wasn't merged: {reason}")),
            Outcome::Unknown => Some(if shown {
                format!(
                    "GitHub didn't confirm merging #{number}. It's read again to see whether it did."
                )
            } else {
                format!("GitHub didn't confirm merging #{number}. Open it to see whether it did.")
            }),
        };
        let merged = text.is_none();
        if merged {
            self.merging
                .messages
                .retain(|message| !message.is_for(&repository, number));
        }
        if let Some(text) = text {
            self.merging.forget_failure(&repository, number);
            self.merging.failed.push(Failed {
                repository,
                number,
                text: finished(text),
            });
        }
        let Some(target) = self.target.as_mut().filter(|_| shown) else {
            return ActionTask::none();
        };
        if merged {
            let pull_request = Arc::make_mut(&mut target.pull_request);
            pull_request.state = crate::github::RemoteValue("MERGED".into());
            self.notice = Some(format!("Merged into {}.", pull_request.base_ref_name));
        }
        // A read under way may have started before the merge.
        let load = if self
            .api
            .polling_ready(&target.repository.authority(), false)
        {
            match self.load {
                LoadState::Ready => self.refreshing = true,
                LoadState::Failed(_) => self.load = LoadState::Loading,
                LoadState::Loading | LoadState::Idle => {}
            }
            self.start_load()
        } else {
            self.load_generation = self.load_generation.wrapping_add(1);
            self.refreshing = false;
            self.load_started = None;
            self.arm_review_catch_up(Instant::now());
            ActionTask::none()
        };
        self.notice_survives_load = Some(self.load_generation);
        load
    }

    /// The button that merges the open pull request, which stays in place,
    /// saying why, while it can't be. `None` once it is merged or closed.
    pub(super) fn merge_control(&self, modal_open: bool) -> Option<Element<'_, super::Action>> {
        let target = self
            .target
            .as_ref()
            .filter(|target| target.pull_request.state.0 == "OPEN")?;
        let under_way = self
            .merging
            .is_under_way(&target.repository, target.pull_request.number);
        let button = crate::ui_controls::button::secondary("Merge")
            .instead("Merging…", under_way)
            .id(self.question_ids.merge.clone())
            .compact();
        let anchor: Element<'_, super::Action> = match (self.merge_blocker(), self.mergeability()) {
            _ if under_way => button.into(),
            (Some(reason), _) => button
                .disabled_reason(format!("Can't merge: {reason}"))
                .into(),
            (None, merge) => {
                let does = format!(
                    "{} into {}…",
                    verb(merge?.method),
                    target.pull_request.base_ref_name
                );
                crate::interaction::tooltip(
                    button.description(does.clone()).on_press_maybe(
                        (!modal_open).then(|| self.fenced(super::Action::Merging(Action::Ask))),
                    ),
                    does,
                )
            }
        };
        Some(crate::ui_controls::popover(
            anchor,
            self.merge_question().filter(|_| !modal_open),
            widget::popover::Position::Point(iced::Point::new(0.0, POPUP_OFFSET)),
            self.merge_close(),
        ))
    }

    fn merge_close(&self) -> crate::ui_controls::Close<super::Action> {
        crate::ui_controls::Close::new(
            super::Action::Merging(Action::Close),
            self.question_ids.merge.clone(),
            |opener| super::Action::Merging(Action::Cancel(opener)),
        )
    }

    /// What Escape does while the question is asked.
    pub(super) fn merge_escape(&self) -> Option<super::Action> {
        self.asked_message().map(|_| self.merge_close().dismiss())
    }

    /// Asks whether to merge, with what the commit will say to look over.
    fn merge_question(&self) -> Option<Element<'_, super::Action>> {
        let message = self.asked_message()?;
        let base = &self.target.as_ref()?.pull_request.base_ref_name;
        let does = verb(message.method);
        let act = super::Action::Merging;
        let mut rows = widget::column::with_capacity(7)
            .spacing(space::M)
            .push(design::heading(format!("{does} into {base}?")));
        rows = match &message.text {
            MessageText::Reading => rows.push(
                design::caption("Reading the commit message from GitHub…")
                    .class(cosmic::theme::Text::Custom(design::muted_text)),
            ),
            MessageText::Unread(error) => rows.push(
                widget::row::with_capacity(2)
                    .push(warning(finished(format!(
                        "Couldn't read the commit message from GitHub. {error}"
                    ))))
                    .push(
                        crate::ui_controls::button::quiet("Try again")
                            .compact()
                            .on_press(act(Action::Reread)),
                    )
                    .spacing(space::S)
                    .align_y(Alignment::Center),
            ),
            MessageText::None => rows.push(
                design::body("Its commits keep their own messages.")
                    .wrapping(iced::widget::text::Wrapping::Word),
            ),
            MessageText::Written {
                title,
                body,
                left_out,
                ..
            } => rows
                .push(
                    widget::column::with_capacity(2)
                        .push(
                            crate::ui_controls::field::text("Commit title", title.as_str())
                                .on_input(move |title| act(Action::Title(title))),
                        )
                        .push(
                            crate::ui_controls::field::editor("Commit message", body)
                                .placeholder("Commit message (optional)")
                                .height(Length::Shrink)
                                .max_height(MESSAGE_HEIGHT)
                                .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                                .on_action(move |action| act(Action::Body(action))),
                        )
                        .spacing(space::S),
                )
                .push_maybe((!left_out.is_empty()).then(|| {
                    let lines = left_out.join("\n");
                    let count = match left_out.len() {
                        1 => "Left out 1 line crediting an AI.".to_owned(),
                        count => format!("Left out {count} lines crediting an AI."),
                    };
                    widget::row::with_capacity(2)
                        .push(crate::interaction::tooltip(
                            design::caption(count)
                                .class(cosmic::theme::Text::Custom(design::muted_text)),
                            lines,
                        ))
                        .push(
                            crate::ui_controls::button::quiet("Put back")
                                .compact()
                                .on_press(act(Action::PutBack)),
                        )
                        .spacing(space::S)
                        .align_y(Alignment::Center)
                })),
        };
        let warned = if self.has_moved_from(message) {
            Some("The branch has new commits. Close this and look at them first.".to_owned())
        } else {
            self.merge_blocker()
                .map(|reason| finished(format!("Can't merge: {reason}")))
        };
        let ready = warned.is_none() && message.text.to_send().is_some();
        let untitled =
            matches!(&message.text, MessageText::Written { title, .. } if title.trim().is_empty());
        let confirm = crate::ui_controls::button::primary(does);
        let confirm: Element<'_, super::Action> = if untitled {
            confirm.disabled_reason("The commit needs a title").into()
        } else {
            confirm
                .on_press_maybe(ready.then(|| {
                    act(Action::Confirm {
                        head: message.head.clone(),
                    })
                }))
                .into()
        };
        Some(
            widget::container(
                rows.push_maybe(warned.map(warning)).push(
                    widget::row::with_capacity(4)
                        .push(
                            design::caption(format!(
                                "At commit {}",
                                message.head.get(..7).unwrap_or(&message.head)
                            ))
                            .class(cosmic::theme::Text::Custom(design::muted_text)),
                        )
                        .push(widget::Space::new().width(Length::Fill))
                        .push(
                            crate::ui_controls::button::secondary("Cancel")
                                .on_press(self.merge_close().dismiss()),
                        )
                        .push(confirm)
                        .spacing(space::S)
                        .align_y(Alignment::Center),
                ),
            )
            .padding(space::S)
            .width(Length::Fixed(POPUP_WIDTH))
            .into(),
        )
    }

    /// Why the open pull request can't be merged, in the open: nothing until
    /// GitHub has said.
    pub(super) fn merge_reason(&self) -> Option<Element<'_, super::Action>> {
        let open = self.target.as_ref()?.pull_request.state.0 == "OPEN";
        let reason = self
            .merge_blocker()
            .filter(|_| open && self.context.is_some())?;
        Some(
            design::caption(finished(format!("Can't merge: {reason}")))
                .class(cosmic::theme::Text::Custom(design::muted_text))
                .wrapping(iced::widget::text::Wrapping::Word)
                .width(Length::Fill)
                .into(),
        )
    }

    /// What became of merges that didn't go through, whichever pull request
    /// is open by now.
    pub(super) fn merge_notices(&self, modal_open: bool) -> Vec<Element<'_, super::Action>> {
        self.merging
            .failed
            .iter()
            .map(|failed| {
                Self::notice_row(
                    Cow::Borrowed(failed.text.as_str()),
                    icon_button(Icon::Close, "Dismiss").on_press_maybe((!modal_open).then(|| {
                        super::Action::Merging(Action::Dismiss {
                            repository: failed.repository.clone(),
                            number: failed.number,
                        })
                    })),
                )
            })
            .collect()
    }
}

fn warning<'a>(text: String) -> Element<'a, super::Action> {
    design::caption(text)
        .class(cosmic::theme::Text::Custom(design::warning_text))
        .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
        .width(Length::Fill)
        .into()
}

/// `text` as a sentence of its own, however what it quotes ends.
fn finished(mut text: String) -> String {
    if !text.ends_with(['.', '!', '?']) {
        text.push('.');
    }
    text
}

#[cfg(test)]
mod tests;
