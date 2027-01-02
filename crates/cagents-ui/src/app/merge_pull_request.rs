//! Asking before a pull request is merged, from its page or its Work row:
//! which commit goes where, what stands against that, and what the commit
//! will say. The daemon merges what was confirmed here and nothing else.
use super::*;
use crate::github::{
    PullRequest, PullRequestKey,
    merging::{
        Against, Asked, Confirmed, Held, MergeMessage, Question, Reply, Request, put_back, said,
        unseen,
    },
};
use iced::widget::text_editor;
use request_failure::{Activity, Failure};

mod unsent;

/// Local work on this pull request's branch or worktree that merging on GitHub
/// could leave behind or collide with.
#[derive(Debug, Clone, PartialEq, Eq)]
enum LocalWarning {
    AgentWorking,
    StewardActive,
    UnpushedCommits(Option<u64>),
    UncommittedChanges,
}

impl LocalWarning {
    fn sentence(&self) -> String {
        match self {
            Self::AgentWorking => "An agent is still working on this branch".to_owned(),
            Self::StewardActive => "A steward run is active on this branch".to_owned(),
            Self::UnpushedCommits(Some(1)) => "1 local commit isn't pushed".to_owned(),
            Self::UnpushedCommits(Some(count)) => {
                format!("{count} local commits aren't pushed")
            }
            Self::UnpushedCommits(None) => "Local commits aren't pushed".to_owned(),
            Self::UncommittedChanges => "Uncommitted changes in this worktree".to_owned(),
        }
    }
}

/// Visual tone for a line shown before merging.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NoticeTone {
    Error,
    Warning,
    Muted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AgainstLine {
    text: String,
    tone: NoticeTone,
}

/// What stands against a merge — both from GitHub and from local work — each
/// with its semantic tone.
fn against_lines(against: &[Against], local: &[LocalWarning]) -> Vec<AgainstLine> {
    let mut lines = Vec::new();
    let push_said = |lines: &mut Vec<AgainstLine>, slice: &[Against], tone: NoticeTone| {
        for text in said(slice) {
            lines.push(AgainstLine { text, tone });
        }
    };
    let mut failed = Vec::new();
    let mut running = Vec::new();
    let mut has_checks = false;
    let mut has_checks_may_start = false;
    let mut unlisted = Vec::new();
    for item in against {
        match item {
            Against::NewCommits(_) => {
                push_said(&mut lines, std::slice::from_ref(item), NoticeTone::Warning);
            }
            Against::Objection(_) => {
                push_said(&mut lines, std::slice::from_ref(item), NoticeTone::Error);
            }
            Against::FailedCheck(_) => failed.push(item.clone()),
            Against::RunningCheck(_) => running.push(item.clone()),
            Against::Checks => has_checks = true,
            Against::ChecksMayStart => has_checks_may_start = true,
            Against::UnlistedChecks(_) => unlisted.push(item.clone()),
        }
    }
    if !failed.is_empty() {
        push_said(&mut lines, &failed, NoticeTone::Error);
    }
    if !running.is_empty() {
        push_said(&mut lines, &running, NoticeTone::Muted);
    }
    if has_checks {
        push_said(&mut lines, &[Against::Checks], NoticeTone::Warning);
    }
    if has_checks_may_start {
        push_said(&mut lines, &[Against::ChecksMayStart], NoticeTone::Warning);
    }
    for item in &unlisted {
        push_said(&mut lines, std::slice::from_ref(item), NoticeTone::Warning);
    }
    for warning in local {
        lines.push(AgainstLine {
            text: warning.sentence(),
            tone: NoticeTone::Warning,
        });
    }
    lines
}

fn session_is_working(session: &crate::work::Session) -> bool {
    use crate::agent::standing::Standing as AgentStanding;
    use crate::work::WorkSession as _;

    if !session.is_agent() {
        return false;
    }
    match session.standing {
        Some(standing) => {
            matches!(
                standing,
                AgentStanding::Working
                    | AgentStanding::Stopping
                    | AgentStanding::Approval
                    | AgentStanding::Plan
                    | AgentStanding::Question
                    | AgentStanding::Waiting
                    | AgentStanding::Starting
            ) || (standing == AgentStanding::Background && session.state.is_unfinished())
        }
        None => session.state.is_unfinished(),
    }
}

fn steward_entry_matches(
    entry: &crate::candidates::steward::Entry,
    key: &PullRequestKey,
    board_items: &[&crate::work::Item],
    matched_projects: &[&Path],
    head_branch: Option<&str>,
    worktree_paths: &[&Path],
) -> bool {
    if let Some(url) = entry.item.pull_request.as_deref() {
        return PullRequestKey::from_url(url)
            .is_ok_and(|entry_key| unsent::is_same(&entry_key, key));
    }
    if board_items
        .iter()
        .any(|item| entry.item.project == item.project && entry.item.key == item.key)
    {
        return true;
    }
    match &entry.item.key {
        crate::work::ItemKey::Branch(identity) => {
            matched_projects.contains(&entry.item.project.as_path())
                && head_branch.is_some_and(|branch| {
                    *identity == crate::work::branch_identity(std::ffi::OsStr::new(branch))
                })
        }
        crate::work::ItemKey::Worktree(path) => worktree_paths.contains(&path.as_path()),
    }
}

/// Resolves `dir` to its owning checkout via longest-prefix match against all
/// known worktree roots, so a nested worktree (e.g. `/repo/.worktrees/other`)
/// never falsely matches the primary checkout `/repo`.
fn directory_belongs_to_worktrees<'a>(
    dir: &'a Path,
    all_roots: &[&'a Path],
    matched: &[&Path],
) -> bool {
    worktree_ui::worktree_root(dir, all_roots.iter().copied())
        .is_some_and(|root| matched.contains(&root))
}

#[derive(Default)]
pub(super) struct State {
    dialog: Option<Dialog>,
    /// Questions closed while they merge, or while they look at what became
    /// of a merge whose answer was lost. Asked about again, one comes back as
    /// it was, so that no second merge is sent before the first is answered.
    under_way: Vec<Dialog>,
    /// The messages edited here and not merged with yet.
    unsent: Vec<crate::model::UnsentMerge>,
    /// Older merge edits that gave way to a later save, offered as earlier
    /// edits when the merge dialog opens.
    aside: Vec<crate::model::UnsentMerge>,
    /// Counts what was asked, so a late answer finds its question or none.
    ticket: u64,
}

impl State {
    pub(super) fn is_open(&self) -> bool {
        self.dialog.is_some()
    }

    /// Notes that the person presses keys while the question waits for its
    /// answer, before anything acts on them. A key that is held says nothing
    /// new, and the one that opened the question arrives here after it did.
    pub(super) fn note_key(&mut self, event: &keyboard::Event) {
        if let keyboard::Event::KeyPressed { repeat: false, .. } = event
            && let Some(dialog) = &mut self.dialog
            && dialog.doing == Doing::Asking
            && dialog.opened.elapsed() > OPENING_KEY
        {
            dialog.typing = true;
        }
    }
}

/// How long after a question opened the key that opened it may arrive.
const OPENING_KEY: Duration = Duration::from_millis(150);
/// How long the merge shows as what Enter does before it does it: less than
/// it takes to see that and press a key. The second press of a double click
/// on a message's button comes within it too.
const SEEN: Duration = Duration::from_millis(400);

struct Dialog {
    key: PullRequestKey,
    opened: Instant,
    /// The person pressed a key while it waited for its answer. The next one
    /// may be meant for the way out, so the keyboard stays there.
    typing: bool,
    /// When the keyboard was moved to the merge, unasked.
    offered: Option<Instant>,
    /// The commit the person was looking at when they pressed Merge, or else
    /// the first one the question named.
    shown: Option<String>,
    ticket: u64,
    doing: Doing,
    /// What GitHub last said of it. The confirmation is of exactly this.
    question: Option<Question>,
    /// The commit's message, which the person may edit.
    title: String,
    body: text_editor::Content<cosmic::Renderer>,
    edited: bool,
    /// What GitHub would have the commit say, which the message started as.
    suggested: MergeMessage,
    /// Edits of the person's that don't show, for them to use or leave. The
    /// last is offered.
    earlier: Vec<crate::model::MergeEdit>,
    /// What shows is, or began as, an edit the person made earlier.
    back: bool,
    /// When a button last put something into the message.
    put: Option<Instant>,
    /// The lines crediting an AI that `body` goes without.
    left_out: Vec<String>,
    /// Merge despite what stands against it.
    anyway: bool,
    /// Local warnings that were visible when the person ticked "Merge anyway".
    /// A new local warning that arrives afterwards requires confirming again.
    acknowledged_local: Vec<LocalWarning>,
    /// Why the last attempt, or the last question, came to nothing.
    failure: Option<String>,
    /// An answer already given came to nothing, or it was asked again. The
    /// keyboard then stays on the way out, so that the same key pressed or
    /// held once more agrees to nothing it now says.
    second_look: bool,
    /// The last merge got no clear answer, and GitHub hasn't said since
    /// whether it merged.
    unclear: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Doing {
    Asking,
    Waiting,
    /// It couldn't be asked about again, so what `question` says is no longer
    /// known to hold.
    Unanswered,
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
    /// Where one stands whose merge got no clear answer after its question
    /// was closed.
    Looked {
        key: PullRequestKey,
        answer: Result<Reply, String>,
    },
    Title(String),
    Body(text_editor::Action),
    PutBack,
    /// Use the edit offered in place of the message that shows.
    UseEarlier,
    /// Use what GitHub suggests in place of the person's edit.
    UseSuggested,
    Anyway(bool),
    AskAgain,
    Confirm,
    Dismiss,
}

impl Action {
    /// Whether it brings an answer, rather than something the person did.
    pub(super) fn is_answer(&self) -> bool {
        matches!(
            self,
            Self::Answered { .. } | Self::Merged { .. } | Self::Looked { .. }
        )
    }
}

impl Dialog {
    fn new(asked: Asked, ticket: u64) -> Self {
        Self {
            key: asked.pull_request,
            opened: Instant::now(),
            typing: false,
            offered: None,
            shown: asked.shown,
            ticket,
            doing: Doing::Asking,
            question: None,
            title: String::new(),
            body: text_editor::Content::new(),
            edited: false,
            suggested: MergeMessage::default(),
            earlier: Vec::new(),
            back: false,
            put: None,
            left_out: Vec::new(),
            anyway: false,
            acknowledged_local: Vec::new(),
            failure: None,
            second_look: false,
            unclear: false,
        }
    }

    /// Whether what it waits for has to be told even once it is closed.
    fn outlives_closing(&self) -> bool {
        self.doing == Doing::Merging || (self.doing == Doing::Asking && self.unclear)
    }

    /// Takes what GitHub says now. An edited message stays, while the merge
    /// still makes a commit of the same kind, and so does the choice to merge
    /// anyway, unless something else stands against it by now. Otherwise what
    /// was `kept` of the person's is put back into the message GitHub gives.
    fn take(
        &mut self,
        question: Question,
        kept: &[crate::model::UnsentMerge],
        aside: &[crate::model::UnsentMerge],
    ) {
        let earlier = self.question.as_ref().map(|earlier| &earlier.standing);
        let method = question.standing.methods.first();
        let keeps = self.edited && earlier.is_none_or(|earlier| earlier.methods.first() == method);
        self.anyway &= earlier
            .is_some_and(|earlier| unseen(&question.standing.against, &earlier.against).is_empty());
        if !self.anyway {
            self.acknowledged_local.clear();
        }
        if !keeps && let Some(message) = &question.message {
            let (shown, mut earlier) = (kept.iter())
                .find(|kept| unsent::is_same(&kept.pull_request, &self.key))
                .map_or_else(
                    || (message.clone(), Vec::new()),
                    |kept| unsent::put_back_into(kept, message),
                );
            earlier.extend(unsent::aside_earlier_for(
                aside, &self.key, message, &shown, &earlier,
            ));
            self.edited = shown != *message;
            self.back = self.edited;
            self.suggested.clone_from(message);
            self.earlier = earlier;
            self.show(shown, &question.left_out);
        }
        // Any later commit is new to the person from here on.
        (self.shown).get_or_insert_with(|| question.standing.head.clone());
        if question.standing.held == Some(Held::Merged) {
            // However an attempt seemed to end.
            self.failure = None;
        }
        self.question = Some(question);
    }

    /// Shows `message` to edit, offering those of `left_out` it goes without.
    fn show(&mut self, message: MergeMessage, left_out: &[String]) {
        self.left_out = left_out
            .iter()
            .filter(|line| !message.body.lines().any(|has| has.trim() == line.trim()))
            .cloned()
            .collect();
        self.body = text_editor::Content::with_text(&message.body);
        self.title = message.title;
    }

    /// Whether a button put something into the message so lately that a press
    /// may still be meant for it.
    fn just_put(&self) -> bool {
        self.put.is_some_and(|put| put.elapsed() < SEEN)
    }

    /// Goes by what GitHub suggests by now, as do the edits kept.
    fn follow_suggested(&mut self) {
        let Some(now) = (self.question.as_ref()).and_then(|now| now.message.clone()) else {
            return;
        };
        for edit in &mut self.earlier {
            *edit = unsent::following(edit, &now);
        }
        self.suggested = now;
    }

    /// The lines crediting an AI that GitHub's message goes without.
    fn all_left_out(&self) -> Vec<String> {
        (self.question.as_ref())
            .map(|question| question.left_out.clone())
            .unwrap_or_default()
    }

    fn held(&self) -> Option<&Held> {
        self.question.as_ref()?.standing.held.as_ref()
    }

    /// Whether asking again may bring another answer.
    fn may_ask_again(&self) -> bool {
        match self.doing {
            Doing::Unanswered => true,
            Doing::Waiting => matches!(
                self.held(),
                Some(Held::Settling | Held::ReviewsUnread | Held::ChecksUnread)
            ),
            Doing::Asking | Doing::Merging => false,
        }
    }

    /// That nothing checks it, which doesn't stand against it but is no pass
    /// either.
    fn checks_note(&self) -> Option<&'static str> {
        let standing = &self.question.as_ref()?.standing;
        (standing.held.is_none() && standing.without_checks).then_some("No checks")
    }

    /// Whether "Merge anyway" covers all current local warnings too.
    fn anyway_holds(&self, local: &[LocalWarning]) -> bool {
        self.anyway
            && local
                .iter()
                .all(|warning| self.acknowledged_local.contains(warning))
    }

    fn set_anyway(&mut self, anyway: bool, local: Vec<LocalWarning>) {
        self.anyway = anyway;
        if anyway {
            self.acknowledged_local = local;
        } else {
            self.acknowledged_local.clear();
        }
    }

    /// Whether merging it is all that is left to do about it, with nothing the
    /// person should look at first.
    fn ready(&self, local: &[LocalWarning]) -> bool {
        !self.second_look
            && self.earlier.is_empty()
            && !self.back
            && local.is_empty()
            && self.confirmed(local).is_some()
            && (self.question.as_ref()).is_some_and(|question| question.standing.against.is_empty())
    }

    /// Whether the keyboard goes to the merge as it becomes ready.
    fn opens_on_merging(&self, local: &[LocalWarning]) -> bool {
        self.ready(local) && !self.typing
    }

    /// What pressing the button confirms, once there is nothing left to
    /// answer.
    fn confirmed(&self, local: &[LocalWarning]) -> Option<Confirmed> {
        let question = self
            .question
            .as_ref()
            .filter(|_| self.doing == Doing::Waiting && self.held().is_none())?;
        let standing = &question.standing;
        if (!standing.against.is_empty() || !local.is_empty()) && !self.anyway_holds(local) {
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

fn title_focus_id() -> widget::Id {
    widget::Id::new("dialog.merge-pull-request.title")
}

fn body_focus_id() -> widget::Id {
    widget::Id::new("dialog.merge-pull-request.body")
}

fn use_edit_focus_id() -> widget::Id {
    widget::Id::new("dialog.merge-pull-request.use-edit")
}

fn use_suggested_focus_id() -> widget::Id {
    widget::Id::new("dialog.merge-pull-request.use-suggested")
}

fn put_back_focus_id() -> widget::Id {
    widget::Id::new("dialog.merge-pull-request.put-back")
}

fn anyway_focus_id() -> widget::Id {
    widget::Id::new("dialog.merge-pull-request.anyway")
}

/// Asks the daemon, off the UI thread. A merge that may have reached it, and
/// whose answer was lost on the way, is [`Reply::Unknown`].
fn request(
    request: Request,
    answer: impl FnOnce(Result<Reply, String>) -> Action + Send + 'static,
) -> Task<Message> {
    const ACTIVITY: Activity = Activity::MergePullRequest;
    let context = work_ui::transport::Context::capture();
    let merges = matches!(request, Request::Merge(_));
    cosmic::task::future(async move {
        let reply = tokio::task::spawn_blocking(move || {
            let mut client =
                context.connect_for(true, work_ui::transport::Purpose::Mutation, ACTIVITY)?;
            let reply = match client.merge_pull_request(request) {
                Err(error) if merges && may_have_arrived(&error) => {
                    return Ok(unknown(error.reason()));
                }
                reply => reply,
            };
            reply
                .map_err(|error| request_failure::message(error, ACTIVITY, context.is_scoped()))?
                .ok_or_else(|| {
                    crate::device_service::selected_outdated("can't merge pull requests")
                })
        })
        .await
        .unwrap_or_else(|error| {
            if merges {
                Ok(unknown(error))
            } else {
                Err(Failure::of(ACTIVITY, error).into_text())
            }
        });
        Message::MergePullRequest(answer(reply))
    })
}

/// Whether the daemon may have acted on a request that failed with `error`,
/// rather than never having read it or having refused it. A fault of its own
/// that trying again wouldn't mend can come after the merge was sent.
fn may_have_arrived(error: &crate::control::ControlError) -> bool {
    use crate::{control::ControlError, terminal_ipc::ProtocolErrorCode};
    match error {
        ControlError::Remote {
            code, retryable, ..
        } => *code == ProtocolErrorCode::Internal && !retryable,
        ControlError::NotSent(_) | ControlError::DeviceAccess(_) => false,
        _ => true,
    }
}

/// A merge whose answer was lost, for the reason `cause` gives.
fn unknown(cause: impl std::fmt::Display) -> Reply {
    Reply::Unknown(format!(
        "The answer was lost. It may have merged all the same: look on GitHub before you try again.\n{cause}"
    ))
}

impl Cagents {
    /// Asks the person about merging a pull request, the one press before the
    /// one that merges it.
    pub(super) fn ask_merge(&mut self, asked: Asked) -> Task<Message> {
        let state = &mut self.merge_pull_request;
        if state.dialog.as_ref().is_some_and(|dialog| {
            dialog.outlives_closing() && unsent::is_same(&dialog.key, &asked.pull_request)
        }) {
            return self.focus_merge_question();
        }
        let under_way = (state.under_way.iter())
            .position(|dialog| unsent::is_same(&dialog.key, &asked.pull_request));
        if let Some(at) = under_way {
            let resumed = state.under_way.swap_remove(at);
            if let Some(open) = state.dialog.take().filter(Dialog::outlives_closing) {
                state.under_way.push(open);
            }
            state.dialog = Some(resumed);
            return self.focus_merge_question();
        }
        if let Some(open) = state.dialog.take().filter(Dialog::outlives_closing) {
            state.under_way.push(open);
        }
        let focus = self.open_merge_question(asked);
        Task::batch([self.ask_about_merge(), focus])
    }

    fn open_merge_question(&mut self, asked: Asked) -> Task<Message> {
        self.merge_pull_request.dialog = Some(Dialog::new(asked, self.merge_pull_request.ticket));
        self.focus_merge_question()
    }

    fn focus_merge_question(&self) -> Task<Message> {
        self.merge_pull_request_focus()
            .map_or_else(Task::none, |focus| {
                iced::widget::operation::focus(focus).map(cosmic::Action::App)
            })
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
        let asked = Asked {
            pull_request: dialog.key.clone(),
            shown: dialog.shown.clone(),
        };
        request(Request::Ask(asked), move |answer| Action::Answered {
            ticket,
            answer,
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
            Action::Looked { key, answer } => self.looked_answered(&key, answer),
            Action::Dismiss => {
                let state = &mut self.merge_pull_request;
                let Some(dialog) = state.dialog.take() else {
                    return Task::none();
                };
                if dialog.outlives_closing() {
                    state.under_way.push(dialog);
                }
                self.focus_after_dialog()
            }
            Action::AskAgain => {
                if let Some(dialog) = &mut self.merge_pull_request.dialog {
                    dialog.failure = None;
                    // Its button becomes the one that merges, which the press
                    // that is still held must not reach.
                    dialog.second_look = true;
                }
                Task::batch([self.ask_about_merge(), self.focus_merge_question()])
            }
            Action::Confirm => self.merge_confirmed(),
            Action::Anyway(anyway) => {
                let local = if anyway {
                    self.local_merge_warnings_for_dialog()
                } else {
                    Vec::new()
                };
                let state = &mut self.merge_pull_request;
                // What a merge under way was confirmed with stays as it is.
                if let Some(dialog) =
                    (state.dialog.as_mut()).filter(|dialog| dialog.doing != Doing::Merging)
                {
                    dialog.set_anyway(anyway, local);
                }
                Task::none()
            }
            Action::Title(_)
            | Action::Body(_)
            | Action::PutBack
            | Action::UseEarlier
            | Action::UseSuggested => {
                let state = &mut self.merge_pull_request;
                // What a merge under way was confirmed with stays as it is.
                let Some(dialog) =
                    (state.dialog.as_mut()).filter(|dialog| dialog.doing != Doing::Merging)
                else {
                    return Task::none();
                };
                let puts = matches!(
                    action,
                    Action::PutBack | Action::UseEarlier | Action::UseSuggested
                );
                // Another button may have come to where the last one was.
                if puts && dialog.just_put() {
                    return Task::none();
                }
                if !dialog.edit(action) {
                    return Task::none();
                }
                // The button may have gone with the keyboard on it.
                let focus = if puts {
                    dialog.put = Some(Instant::now());
                    iced::widget::operation::focus(title_focus_id()).map(cosmic::Action::App)
                } else {
                    Task::none()
                };
                let key = dialog.key.clone();
                state.keep_message();
                self.carried.forget_unsent_aside_merge(&key);
                Task::batch([self.save_unsent_text_soon(), focus])
            }
        }
    }

    fn merge_question_answered(
        &mut self,
        ticket: u64,
        answer: Result<Reply, String>,
    ) -> Task<Message> {
        let state = &mut self.merge_pull_request;
        let closed = (state.under_way.iter())
            .position(|dialog| dialog.doing == Doing::Asking && dialog.ticket == ticket);
        if let Some(at) = closed {
            let dialog = state.under_way.swap_remove(at);
            return self.closed_merge_looked_at(dialog, answer);
        }
        if !state
            .dialog
            .as_ref()
            .is_some_and(|dialog| dialog.ticket == ticket)
        {
            return Task::none();
        }
        self.apply_merge_question_answer(answer, false)
    }

    fn apply_merge_question_answer(
        &mut self,
        answer: Result<Reply, String>,
        from_closed_look: bool,
    ) -> Task<Message> {
        let state = &mut self.merge_pull_request;
        let Some(dialog) = state.dialog.as_mut() else {
            return Task::none();
        };
        dialog.doing = Doing::Unanswered;
        let question = match answer {
            Ok(Reply::Question(question)) => *question,
            Ok(Reply::Merged { pull_request, read }) => {
                dialog.unclear = false;
                return if from_closed_look {
                    self.say_merged(&pull_request, read)
                } else {
                    self.show_merged(&pull_request, read)
                };
            }
            Ok(Reply::Failed(reason) | Reply::Unknown(reason)) | Err(reason) => {
                // Why a merge failed says more than why asking after it did.
                dialog.failure.get_or_insert(reason);
                dialog.second_look = true;
                return Task::none();
            }
        };
        let (found, read) = (question.pull_request.clone(), question.read);
        let (key, merged, number) = {
            dialog.doing = Doing::Waiting;
            dialog.unclear = false;
            dialog.take(question, &state.unsent, &state.aside);
            (
                dialog.key.clone(),
                dialog.held() == Some(&Held::Merged),
                dialog.key.number,
            )
        };
        let local = self.local_merge_warnings(&key, Some(&found));
        let focus = if let Some(dialog) = self.merge_pull_request.dialog.as_mut()
            && dialog.opens_on_merging(&local)
        {
            dialog.offered = Some(Instant::now());
            dialog_ui::Question::MergePullRequest
                .focus_task_after(close_focus_id(), close_focus_id(), confirm_focus_id())
                .map(cosmic::Action::App)
        } else {
            Task::none()
        };
        if merged {
            return if from_closed_look {
                self.say_merged(&found, read)
            } else {
                self.show_merged(&found, read)
            };
        }
        if from_closed_look
            && self
                .status
                .as_ref()
                .is_some_and(|notice| notice.message == format!("#{number} may have merged"))
        {
            self.status = None;
        }
        self.observe_pull_requests(|seen| seen.take_listed([(&found, read)]));
        focus
    }

    fn merge_confirmed(&mut self) -> Task<Message> {
        let local = self.local_merge_warnings_for_dialog();
        let state = &mut self.merge_pull_request;
        let Some(dialog) = state.dialog.as_mut() else {
            return Task::none();
        };
        // Pressed as the answer arrived, it was meant for what had the
        // keyboard until then.
        if (dialog.offered).is_some_and(|offered| offered.elapsed() < SEEN) {
            return Task::none();
        }
        // So may the second click on a button that put another message in: a
        // shorter one brings the merge to where that button was.
        if dialog.just_put() {
            return Task::none();
        }
        let Some(confirmed) = dialog.confirmed(&local) else {
            return Task::none();
        };
        state.ticket += 1;
        let ticket = state.ticket;
        dialog.ticket = ticket;
        dialog.doing = Doing::Merging;
        dialog.failure = None;
        dialog.unclear = false;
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
        let closed =
            (self.merge_pull_request.under_way.iter()).position(|dialog| dialog.ticket == ticket);
        let closed = closed.map(|at| self.merge_pull_request.under_way.swap_remove(at));
        let (reason, unclear) = match answer {
            Ok(Reply::Merged { pull_request, read }) => {
                (self.merge_pull_request.under_way)
                    .retain(|dialog| !unsent::is_same(&dialog.key, key));
                self.merge_pull_request.forget_message(key);
                self.carried.forget_unsent_aside_merge(key);
                let shown = self.say_merged(&pull_request, read);
                let asked = &mut self.merge_pull_request.dialog;
                // Asked again meanwhile, it has nothing left to ask.
                if asked
                    .take_if(|dialog| unsent::is_same(&dialog.key, key))
                    .is_none()
                {
                    return shown;
                }
                return Task::batch([shown, self.focus_after_dialog()]);
            }
            Ok(Reply::Failed(reason)) | Err(reason) => (reason, false),
            Ok(Reply::Unknown(reason)) => (reason, true),
            Ok(Reply::Question(_)) => ("The answer didn't say whether it merged.".to_owned(), true),
        };
        let Some(dialog) = self
            .merge_pull_request
            .dialog
            .as_mut()
            .filter(|dialog| dialog.ticket == ticket)
        else {
            if !unclear {
                self.status = Some(
                    TransientNotice::warning(
                        Raised::Asked,
                        format!("Couldn't merge #{}", key.number),
                    )
                    .with_details(reason),
                );
                return Task::none();
            }
            self.say_may_have_merged(key, reason.clone());
            let state = &mut self.merge_pull_request;
            state.ticket += 1;
            let look_ticket = state.ticket;
            let mut dialog = closed.unwrap_or_else(|| {
                Dialog::new(
                    Asked {
                        pull_request: key.clone(),
                        shown: None,
                    },
                    look_ticket,
                )
            });
            dialog.ticket = look_ticket;
            dialog.doing = Doing::Asking;
            dialog.failure = Some(reason);
            dialog.unclear = true;
            dialog.second_look = true;
            dialog.anyway = false;
            dialog.acknowledged_local.clear();
            let asked = Asked {
                pull_request: dialog.key.clone(),
                shown: dialog.shown.clone(),
            };
            let key = dialog.key.clone();
            state.under_way.push(dialog);
            return request(Request::Ask(asked), move |answer| Action::Looked {
                key,
                answer,
            });
        };
        dialog.failure = Some(reason);
        dialog.unclear = unclear;
        dialog.second_look = true;
        // Something may stand against it that did not when this was ticked.
        dialog.anyway = false;
        dialog.acknowledged_local.clear();
        Task::batch([self.ask_about_merge(), self.focus_merge_question()])
    }

    /// Settles a follow-up look after an unclear merge whose question was
    /// closed, whether it stayed closed or was opened again meanwhile.
    fn looked_answered(
        &mut self,
        key: &PullRequestKey,
        answer: Result<Reply, String>,
    ) -> Task<Message> {
        let state = &mut self.merge_pull_request;
        let closed = (state.under_way.iter()).position(|dialog| {
            dialog.doing == Doing::Asking && dialog.unclear && unsent::is_same(&dialog.key, key)
        });
        if let Some(at) = closed {
            state.under_way.swap_remove(at);
            return self.unclear_merge_looked_at(key, answer);
        }
        if state.dialog.as_ref().is_some_and(|dialog| {
            dialog.doing == Doing::Asking && dialog.unclear && unsent::is_same(&dialog.key, key)
        }) {
            return self.apply_merge_question_answer(answer, true);
        }
        self.unclear_merge_looked_at(key, answer)
    }

    /// The question about an unclear merge was closed while it looked at what
    /// became of it.
    fn closed_merge_looked_at(
        &mut self,
        dialog: Dialog,
        answer: Result<Reply, String>,
    ) -> Task<Message> {
        if !matches!(answer, Ok(Reply::Question(_) | Reply::Merged { .. })) {
            let reason = dialog.failure.unwrap_or_default();
            self.say_may_have_merged(&dialog.key, reason);
        }
        self.unclear_merge_looked_at(&dialog.key, answer)
    }

    fn say_may_have_merged(&mut self, key: &PullRequestKey, reason: String) {
        self.status = Some(
            TransientNotice::warning(Raised::Asked, format!("#{} may have merged", key.number))
                .with_details(reason),
        );
    }

    /// Says what became of a merge that got no clear answer, if GitHub knows
    /// by now.
    fn unclear_merge_looked_at(
        &mut self,
        key: &PullRequestKey,
        answer: Result<Reply, String>,
    ) -> Task<Message> {
        // What was said before the look still holds.
        let question = match answer {
            Ok(Reply::Question(question)) => *question,
            Ok(Reply::Merged { pull_request, read }) => {
                return self.say_merged(&pull_request, read);
            }
            _ => return Task::none(),
        };
        if question.standing.held == Some(Held::Merged) {
            return self.say_merged(&question.pull_request, question.read);
        }
        self.observe_pull_requests(|seen| {
            seen.take_listed([(&question.pull_request, question.read)])
        });
        self.status = Some(TransientNotice::warning(
            Raised::Asked,
            format!("#{} isn't merged, as far as GitHub says now", key.number),
        ));
        Task::none()
    }

    fn say_merged(
        &mut self,
        merged: &PullRequest,
        read: Option<crate::work::Read>,
    ) -> Task<Message> {
        self.status = Some(TransientNotice::success(
            Raised::Asked,
            format!(
                "Merged #{} into {} on GitHub. Fetch and pull to update your copy.",
                merged.number, merged.base_ref_name
            ),
        ));
        self.show_merged(merged, read)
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
            return self.save_unsent_text_soon();
        };
        self.merge_pull_request.forget_message(&key);
        self.carried.forget_unsent_aside_merge(&key);
        let saved = self.save_unsent_text_soon();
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
        Task::batch(read_again.into_iter().chain([saved]))
    }

    /// Live local-work warnings for the currently open merge dialog.
    fn local_merge_warnings_for_dialog(&self) -> Vec<LocalWarning> {
        let Some(dialog) = self.merge_pull_request.dialog.as_ref() else {
            return Vec::new();
        };
        self.local_merge_warnings(
            &dialog.key,
            dialog
                .question
                .as_ref()
                .map(|question| &question.pull_request),
        )
    }

    /// Inspects live board, steward, sidebar worktree, and open-card state for
    /// local work on this pull request's branch or worktree.
    fn local_merge_warnings(
        &self,
        key: &PullRequestKey,
        pull_request: Option<&PullRequest>,
    ) -> Vec<LocalWarning> {
        let board_items: Vec<&crate::work::Item> = self
            .work_ui
            .board()
            .map(|board| {
                board
                    .items
                    .iter()
                    .filter(|item| {
                        item.pull_request.as_ref().is_some_and(|pr| {
                            PullRequestKey::from_url(&pr.url)
                                .is_ok_and(|pr_key| unsent::is_same(&pr_key, key))
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();

        let mut worktree_paths: Vec<&Path> = Vec::new();
        for item in &board_items {
            if let Some(worktree) = &item.worktree {
                let path = worktree.path.as_path();
                if !worktree_paths.contains(&path) {
                    worktree_paths.push(path);
                }
            }
        }

        let sidebar_pr = self
            .sidebar_model
            .projects
            .iter()
            .flat_map(|project| project.pull_requests.iter())
            .find(|pr| {
                PullRequestKey::from_url(pr.url.as_str())
                    .is_ok_and(|pr_key| unsent::is_same(&pr_key, key))
            });
        let pane_head_repo = self.cards.values().find_map(|runtime| {
            let CardRuntime::PullRequests(pane) = runtime else {
                return None;
            };
            if let Some(target) = pane.review.target().filter(|target| {
                PullRequestKey::from_url(target.pull_request.url.as_str())
                    .is_ok_and(|pr_key| unsent::is_same(&pr_key, key))
            }) {
                return target.pull_request.head_repository_key();
            }
            pane.review
                .listed_target(key.number)
                .filter(|target| {
                    PullRequestKey::from_url(target.pull_request.url.as_str())
                        .is_ok_and(|pr_key| unsent::is_same(&pr_key, key))
                })
                .and_then(|target| target.pull_request.head_repository_key())
        });
        let head_branch = pull_request
            .map(|pr| pr.head_ref_name.as_str())
            .or_else(|| sidebar_pr.map(|pr| pr.head_ref.as_str()));
        let head_repo = pull_request
            .and_then(PullRequest::head_repository_key)
            .or_else(|| sidebar_pr.and_then(|pr| pr.head_repository.clone()))
            .or(pane_head_repo);
        // A same-repository PR cannot merge a branch into itself, so when the
        // head repository is absent and head_ref_name == base_ref_name it is a
        // fork PR: do not fall back to the base repository or match local
        // branches of it.
        let target_repo = match &head_repo {
            Some(repo) => Some(repo),
            None if pull_request.is_some_and(|pr| pr.head_ref_name == pr.base_ref_name) => None,
            None => Some(&key.repository),
        };

        let mut all_roots: Vec<&Path> = self
            .known_worktree_roots
            .iter()
            .map(PathBuf::as_path)
            .collect();
        if let Some(board) = self.work_ui.board() {
            for item in &board.items {
                if let Some(worktree) = &item.worktree {
                    all_roots.push(worktree.path.as_path());
                }
            }
        }

        let mut matched_projects: Vec<&Path> = Vec::new();
        let mut matched_worktrees: Vec<&crate::sidebar::SidebarWorktree> = Vec::new();
        for project in &self.sidebar_model.projects {
            let project_lists_pr = project.pull_requests.iter().any(|pr| {
                PullRequestKey::from_url(pr.url.as_str())
                    .is_ok_and(|pr_key| unsent::is_same(&pr_key, key))
            });
            let project_repo = self
                .repository_load
                .github_availability
                .get(&project.id)
                .and_then(GitHubAvailability::repository_key)
                .or_else(|| self.repository_load.read_repository(project.id))
                .or_else(|| project_lists_pr.then_some(&key.repository));
            let project_matches_target = target_repo.is_some_and(|target_repo| {
                project_repo.is_some_and(|repo| repo.same_repository(target_repo))
            });
            if project_matches_target {
                let repo_path = project.repository.as_path();
                if !matched_projects.contains(&repo_path) {
                    matched_projects.push(repo_path);
                }
            }
            for worktree in project.worktrees.iter() {
                all_roots.push(worktree.path.as_path());
                let by_board = board_items.iter().any(|item| {
                    item.worktree
                        .as_ref()
                        .is_some_and(|wt| wt.path == worktree.path)
                });
                let by_branch = target_repo.is_some_and(|target_repo| {
                    !worktree.detached
                        && head_branch
                            .is_some_and(|branch| worktree.branch.as_deref() == Some(branch))
                        && match &worktree.head_repository {
                            Some(wt_repo) => wt_repo.same_repository(target_repo),
                            None => project_matches_target,
                        }
                });
                if by_board || by_branch {
                    matched_worktrees.push(worktree);
                    let path = worktree.path.as_path();
                    if !worktree_paths.contains(&path) {
                        worktree_paths.push(path);
                    }
                }
            }
        }

        let mut warnings = Vec::new();

        let board_agent_working = board_items
            .iter()
            .any(|item| item.sessions.iter().any(session_is_working));
        let card_agent_working = !worktree_paths.is_empty()
            && self.durable.cards.iter().any(|card| {
                card.existence.is_open()
                    && matches!(card.kind, CardKind::Chat(_) | CardKind::Terminal(_))
                    && worktree_ui::card_directory(card).is_some_and(|dir| {
                        directory_belongs_to_worktrees(dir, &all_roots, &worktree_paths)
                    })
                    && self
                        .sidebar_state
                        .card_activity(card.id)
                        .is_some_and(|activity| activity.state.is_unfinished())
            });
        if board_agent_working || card_agent_working {
            warnings.push(LocalWarning::AgentWorking);
        }

        let steward_active = self.steward.queue.as_deref().is_some_and(|queue| {
            queue.entries.iter().any(|entry| {
                (entry.state == crate::candidates::steward::State::Running || entry.is_held())
                    && steward_entry_matches(
                        entry,
                        key,
                        &board_items,
                        &matched_projects,
                        head_branch,
                        &worktree_paths,
                    )
            })
        });
        if steward_active {
            warnings.push(LocalWarning::StewardActive);
        }

        let pr_head_oid = pull_request
            .map(|pr| pr.head_ref_oid.as_str())
            .filter(|oid| !oid.is_empty());
        let item_matches_pr_head = |item: &crate::work::Item| {
            pr_head_oid
                .is_some_and(|pr_oid| item.head.as_ref().is_some_and(|head| head.oid == pr_oid))
        };

        let mut has_unpushed = false;
        let mut unpushed_count: Option<u64> = None;
        for item in &board_items {
            if item_matches_pr_head(item) {
                continue;
            }
            let item_unpushed = item.head.is_some()
                && match item.head_comparison {
                    Some(compared) => compared.unpushed == Some(true),
                    None => item
                        .pull_request
                        .as_ref()
                        .is_some_and(|pr| !pr.contains_local_head),
                };
            if item_unpushed {
                has_unpushed = true;
            }
        }
        for worktree in &matched_worktrees {
            let matching_item = board_items.iter().copied().find(|item| {
                item.worktree
                    .as_ref()
                    .is_some_and(|wt| wt.path == worktree.path)
            });
            let synced_with_pr = matching_item.is_some_and(|item| {
                item_matches_pr_head(item)
                    || item
                        .head_comparison
                        .is_some_and(|compared| compared.unpushed == Some(false))
                    || (item.head_comparison.is_none()
                        && item.head.as_ref().is_some_and(|head| {
                            item.pull_request
                                .as_ref()
                                .is_some_and(|pr| pr.contains_local_head && head.oid == pr.head_oid)
                        }))
            });
            // Counted against another branch, as one made from `origin/main`
            // that tracks it, it says nothing about the pull request's.
            let counted_against_pr = head_branch.is_some_and(|branch| {
                worktree.upstream.as_deref().is_some_and(|upstream| {
                    upstream
                        .strip_suffix(branch)
                        .is_some_and(|remote| remote.ends_with('/'))
                })
            });
            if !synced_with_pr
                && counted_against_pr
                && let Some(ahead) = worktree.ahead.filter(|&count| count > 0)
            {
                has_unpushed = true;
                unpushed_count = Some(unpushed_count.map_or(ahead, |best| best.max(ahead)));
            }
        }
        if has_unpushed {
            warnings.push(LocalWarning::UnpushedCommits(unpushed_count));
        }

        let board_dirty = board_items
            .iter()
            .any(|item| item.dirty.as_ref().is_some_and(|dirty| dirty.paths > 0));
        let worktree_dirty = matched_worktrees.iter().any(|worktree| {
            worktree
                .dirty
                .as_ref()
                .is_some_and(crate::repository::DirtyState::is_dirty)
        });
        let editor_dirty = !worktree_paths.is_empty()
            && self.cards.values().any(|runtime| match runtime {
                CardRuntime::Repository(runtime) => {
                    runtime.blocks_navigation()
                        && directory_belongs_to_worktrees(
                            runtime.descriptor.worktree.as_path(),
                            &all_roots,
                            &worktree_paths,
                        )
                }
                _ => false,
            });
        if board_dirty || worktree_dirty || editor_dirty {
            warnings.push(LocalWarning::UncommittedChanges);
        }

        warnings
    }

    /// Where the open question takes the keyboard: its merge once that is
    /// ready, or is under way, and otherwise the way out.
    pub(super) fn merge_pull_request_focus(&self) -> Option<widget::Id> {
        let dialog = self.merge_pull_request.dialog.as_ref()?;
        let local = self.local_merge_warnings_for_dialog();
        Some(dialog_ui::Question::MergePullRequest.initial_focus_if(
            dialog.doing == Doing::Merging || dialog.opens_on_merging(&local),
            close_focus_id(),
            confirm_focus_id(),
        ))
    }

    pub(super) fn merge_pull_request_dialog(&self) -> Option<Element<'_, Message>> {
        let dialog = self.merge_pull_request.dialog.as_ref()?;
        let local = self.local_merge_warnings_for_dialog();
        Some(dialog.view(&local))
    }
}

impl Dialog {
    /// Whether `action`, now done, changed what the message says.
    fn edit(&mut self, action: Action) -> bool {
        let edits = match action {
            Action::Title(title) => {
                self.title = title;
                true
            }
            Action::Body(action) => {
                let edits = action.is_edit();
                self.body.perform(action);
                edits
            }
            Action::PutBack => {
                let lines = std::mem::take(&mut self.left_out);
                self.body = text_editor::Content::with_text(&put_back(&self.body.text(), &lines));
                true
            }
            Action::UseEarlier => {
                if self.earlier.is_empty() {
                    return false;
                }
                // What was typed instead isn't lost to it either.
                if let Some(own) = self.own_edit() {
                    self.earlier.insert(0, own);
                }
                self.follow_suggested();
                let Some(earlier) = self.earlier.pop() else {
                    return false;
                };
                self.back = true;
                self.show(earlier.message, &self.all_left_out());
                true
            }
            Action::UseSuggested => {
                let own = self.own_edit();
                self.earlier.extend(own);
                self.follow_suggested();
                self.back = false;
                self.edited = false;
                self.show(self.suggested.clone(), &self.all_left_out());
                return true;
            }
            _ => false,
        };
        self.edited |= edits;
        edits
    }

    fn heading(&self) -> String {
        let number = self.key.number;
        if self.doing == Doing::Unanswered {
            return format!("#{number} can't be merged now");
        }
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
    fn against<'a>(
        &self,
        question: &Question,
        local: &[LocalWarning],
    ) -> Option<Element<'a, Message>> {
        let against = against_lines(&question.standing.against, local);
        if against.is_empty() {
            return None;
        }
        let mut rows: Vec<Element<'a, Message>> = against
            .into_iter()
            .map(|line| match line.tone {
                NoticeTone::Error => notice_error(line.text),
                NoticeTone::Warning => notice_warning(line.text),
                NoticeTone::Muted => notice_muted(line.text),
            })
            .collect();
        rows.push(
            crate::ui_controls::field::checkbox(self.anyway_holds(local))
                .id(anyway_focus_id())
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
        use crate::ui_controls::field;
        let mut rows: Vec<Element<'_, Message>> = vec![
            design::caption("Commit message").into(),
            field::text("Commit title", &self.title)
                .id(title_focus_id())
                .on_input(|title| Message::MergePullRequest(Action::Title(title)))
                .into(),
            field::editor("Commit description", &self.body)
                .on_surface(crate::design::dialog_base)
                .id(body_focus_id())
                .placeholder("Description (optional)")
                .size(design::text_body())
                .height(Length::Shrink)
                .max_height(200.0)
                .on_action(|action| Message::MergePullRequest(Action::Body(action)))
                .into(),
        ];
        rows.extend(self.other_message());
        if !self.left_out.is_empty() {
            let lines = match self.left_out.len() {
                1 => "Left out a line crediting an AI.".to_owned(),
                count => format!("Left out {count} lines crediting an AI."),
            };
            rows.push(offer(
                notice_detail(lines),
                put_back_focus_id(),
                "Put back",
                self.left_out.join("\n"),
                Action::PutBack,
            ));
        }
        widget::column::with_children(rows)
            .spacing(space::XS)
            .into()
    }

    /// The message the commit could have instead of the one that shows: an
    /// edit of the person's, or GitHub's own where an edit was put back.
    fn other_message(&self) -> Option<Element<'_, Message>> {
        let (about, id, label, action) = if let Some(edit) = self.earlier.last() {
            // What the fields hold comes first: it is what would be merged.
            let about = if self.shows_part_of(edit) {
                "Part of your edit is shown. GitHub has changed the rest."
            } else if self.back {
                "Your earlier edit is back. Another one is kept."
            } else if self.edited {
                "Your latest edit is shown. An earlier one is kept."
            } else if !unsent::same_message(&edit.suggested, &self.suggested) {
                "GitHub now suggests another message than the one you edited."
            } else {
                "Your edit is kept."
            };
            (
                about,
                use_edit_focus_id(),
                "Use your edit",
                Action::UseEarlier,
            )
        } else if self.back {
            (
                "Your earlier edit is back.",
                use_suggested_focus_id(),
                "Use GitHub's text",
                Action::UseSuggested,
            )
        } else {
            return None;
        };
        Some(offer(
            design::announced(design::caption(about)).into(),
            id,
            label,
            "Replaces this title and description".to_owned(),
            action,
        ))
    }

    fn view(&self, local: &[LocalWarning]) -> Element<'_, Message> {
        use crate::ui_controls::button;
        let mut rows: Vec<Element<'_, Message>> = vec![design::title(self.heading()).into()];
        rows.extend(
            self.question
                .as_ref()
                .map(|question| self.subject(question)),
        );
        rows.extend(self.failure.as_deref().map(notice_error));
        match &self.question {
            None if self.failure.is_none() => rows.push(notice_detail("Asking GitHub…")),
            None => {}
            Some(question) => match &question.standing.held {
                Some(held) => {
                    rows.push(notice_body(held.reason(&question.standing.base)));
                    // What was typed isn't lost to a merge that has to wait.
                    // An edit that doesn't show is offered beside the message.
                    if (self.edited || !self.earlier.is_empty())
                        && !matches!(held, Held::Merged | Held::Closed)
                    {
                        rows.push(self.message());
                    }
                }
                None => {
                    if question.message.is_some() {
                        rows.push(self.message());
                    } else {
                        rows.push(notice_detail(
                            "Its commits go in as they are and keep their messages.",
                        ));
                    }
                    rows.extend(self.checks_note().map(notice_detail));
                    rows.extend(self.against(question, local));
                }
            },
        }
        let mergeable =
            self.question.is_some() && self.held().is_none() && self.doing != Doing::Unanswered;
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
                Doing::Waiting | Doing::Unanswered => verb,
            };
            button::primary(label)
                .id(confirm_focus_id())
                .on_press_maybe(
                    self.confirmed(local)
                        .map(|_| Message::MergePullRequest(Action::Confirm)),
                )
                .focus_stop(self.doing == Doing::Merging)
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

/// What the commit message could have and doesn't, and the button that puts it
/// in.
fn offer<'a>(
    about: Element<'a, Message>,
    id: widget::Id,
    label: &'static str,
    text: String,
    action: Action,
) -> Element<'a, Message> {
    widget::row::with_children(vec![
        widget::container(about)
            .width(Length::Fill)
            .class(cosmic::theme::Container::custom(|_| Default::default()))
            .into(),
        crate::ui_controls::button::quiet(label)
            .id(id)
            .compact()
            .description(text)
            .on_press(Message::MergePullRequest(action))
            .into(),
    ])
    .spacing(space::S)
    .align_y(Alignment::Center)
    .into()
}

#[cfg(test)]
pub(super) mod tests;
