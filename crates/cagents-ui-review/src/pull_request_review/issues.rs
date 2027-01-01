//! A repository's issues, listed in place of its pull requests, and one of
//! them with its conversation, where it is answered, closed and reopened.

use super::{
    activity::{
        Row, conversation_row, counted, label_views, listed, names, quiet_caption, read_texts,
        rows, someone, tinted,
    },
    discussion_ui::{SEND_KEYS, is_blank, sends},
    *,
};
use crate::{
    github::{IssueDetail, IssuePage, ListedIssue},
    github_markdown::{self, Article},
    ui_controls::{ReferenceKind, ReferenceState},
    work::IssueState,
};
use cosmic::iced::widget::text_editor;
use std::sync::{LazyLock, Mutex};
use tokio::sync::watch;

/// The least width of a list that has all its controls on one line.
const CONTROLS_ON_ONE_LINE: f32 = 640.0;
/// The least width that has its filter beside what switches lists.
const FILTER_BESIDE_SWITCH: f32 = 340.0;

/// What is known of issues by their address for as long as the application
/// runs, whichever pane shows them: one that closes, or turns to another
/// issue, loses none of it.
#[derive(Default)]
struct Kept {
    /// What was written and not sent.
    drafts: HashMap<String, String>,
    /// What was last posted, handed on or cleared, so that another pane that
    /// still shows it lets go of that and of nothing else.
    settled: HashMap<String, String>,
    /// The drafts the person lets go with the application, as they were then.
    /// They stay drafts, since it may not go after all.
    given_up: HashMap<String, String>,
    /// What GitHub is being asked to do, and what it answers.
    changing: HashMap<String, UnderWayElsewhere>,
}

/// A change any pane can wait for.
#[derive(Clone)]
struct UnderWayElsewhere {
    change: Change,
    /// What was in the comment box when it was asked for.
    written: String,
    answer: watch::Receiver<Option<Answer>>,
}

impl Kept {
    /// What was written on `issue` is no draft any more.
    fn settle(&mut self, issue: &str) {
        if let Some(text) = self.drafts.remove(issue) {
            self.settled.insert(issue.to_owned(), text);
        }
    }

    /// Why the application can't go yet. What was given up holds it only while
    /// it isn't `closing`.
    fn blocker(&self, closing: bool) -> Option<&'static str> {
        let held =
            |(issue, text): (&String, &String)| !closing || self.given_up.get(issue) != Some(text);
        if !self.changing.is_empty() {
            Some("An issue is still being changed on GitHub. Try again once it's done.")
        } else if self.drafts.iter().any(held) {
            Some(UNPOSTED)
        } else {
            None
        }
    }
}

type Answer = Result<(), String>;

static KEPT: LazyLock<Mutex<Kept>> = LazyLock::new(Mutex::default);

/// What the list can be of.
const STATES: &[&str] = &["Open", "Closed"];

fn with_kept<T>(with: impl FnOnce(&mut Kept) -> T) -> T {
    with(
        &mut KEPT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    )
}

/// Why the application can't go yet for what was written on issues or asked of
/// them, whichever pane it was in: none of it is saved on this computer.
pub fn restart_blocker() -> Option<&'static str> {
    with_kept(|kept| kept.blocker(false))
}

/// The same of a window that is closing, which [`give_up_unposted`] lets go.
pub fn close_blocker() -> Option<&'static str> {
    with_kept(|kept| kept.blocker(true))
}

const UNPOSTED: &str =
    "A comment you wrote on an issue isn't posted. Open the issue again, then post it or clear it.";

/// The issues with a comment that isn't posted, where that is what `blocker`
/// is about.
pub fn unposted(blocker: &str) -> Option<String> {
    if blocker != UNPOSTED {
        return None;
    }
    let mut issues: Vec<String> = with_kept(|kept| {
        kept.drafts
            .keys()
            .filter_map(|url| {
                let mut parts = url.rsplit('/');
                let number = parts.next()?;
                let repository = parts.nth(1)?;
                Some(format!("{repository}#{number}"))
            })
            .collect()
    });
    issues.sort();
    let named: Vec<&str> = issues.iter().map(String::as_str).collect();
    match named.len() {
        0 => None,
        1 => Some(format!(
            "Your comment on {} isn't posted. Open the issue to post it or clear it.",
            named[0]
        )),
        _ => Some(format!(
            "Your comments on {} aren't posted. Open the issues to post them or clear them.",
            listed(&named)
        )),
    }
}

/// The person closes the window without the comments that aren't posted. Each
/// is still there if it stays open, and one written on holds it again.
pub fn give_up_unposted() {
    with_kept(|kept| kept.given_up = kept.drafts.clone());
}

/// The window stays after all, so the next close asks about them again.
pub fn keep_unposted() {
    with_kept(|kept| kept.given_up.clear());
}

/// A change on its way to GitHub. Dropped, it is no longer, whatever became
/// of it.
struct UnderWay {
    issue: String,
    answer: Option<Answer>,
    answers: watch::Sender<Option<Answer>>,
}

impl UnderWay {
    fn begin(issue: String, change: Change, written: String) -> Self {
        let (answers, answer) = watch::channel(None);
        let under_way = UnderWayElsewhere {
            change,
            written,
            answer,
        };
        with_kept(|kept| kept.changing.insert(issue.clone(), under_way));
        Self {
            issue,
            answer: None,
            answers,
        }
    }

    /// Takes GitHub's `answer`. A comment it took, which said `sent`, is a
    /// draft no more.
    fn end(mut self, answer: &Answer, sent: Option<&str>) {
        self.answer = Some(answer.clone());
        if answer.is_ok() {
            with_kept(|kept| {
                if kept.drafts.get(&self.issue).map(String::as_str) == sent {
                    kept.settle(&self.issue);
                }
            });
        }
    }
}

impl Drop for UnderWay {
    fn drop(&mut self) {
        // At once, or a change begun on the answer would end with this one.
        with_kept(|kept| {
            kept.changing.remove(&self.issue);
            self.answers.send_replace(self.answer.take());
        });
    }
}

#[derive(Debug, Clone)]
pub enum Action {
    /// Lists the issues, or else the pull requests again.
    Show(bool),
    /// Lists the closed issues, or else the open ones.
    Closed(bool),
    Query(String),
    /// The query has stood long enough to ask GitHub.
    Search(String),
    LoadMore,
    Retry,
    Viewport {
        offset: f32,
        height: f32,
    },
    Listed {
        generation: u64,
        result: Result<IssuePage, String>,
    },
    /// Opens an issue, or the pull request that has the number.
    Open(u64),
    /// Opens the open issue's page on GitHub.
    OnGitHub,
    /// Leaves the open issue, for the pull request it was opened from if any.
    Leave,
    Read {
        generation: u64,
        result: Result<Option<Arc<IssueDetail>>, String>,
    },
    ReadAgain,
    /// What the issue's own text did.
    Body(github_markdown::Action),
    /// What a comment's text did, by the comment's ID.
    Text(String, github_markdown::Action),
    Comment(text_editor::Action),
    Post,
    /// Puts what is in the comment box before an agent, unsent.
    AskAgent,
    /// [`Self::AskAgent`] is answered: `text` of `issue` is in a chat now.
    HandedOver {
        issue: String,
        text: String,
    },
    SetState(IssueState),
    /// Asks how the issue is to be closed, or no longer.
    AskHowToClose(bool),
    /// Stops asking, with the keyboard back on what asked.
    DismissClosing(widget::Id),
    Answered {
        /// The address of the issue it was asked of, which may have been left.
        issue: String,
        number: u64,
        change: Change,
        result: Result<(), String>,
    },
}

impl Action {
    /// Whether this only brings what was already asked for.
    pub fn is_completion(&self) -> bool {
        match self {
            Self::Search(_) | Self::Listed { .. } | Self::Read { .. } | Self::Answered { .. } => {
                true
            }
            Self::Body(action) | Self::Text(_, action) => action.is_completion(),
            _ => false,
        }
    }

    /// What to say of the change this answer refused, away from its issue.
    pub(super) fn refused(&self) -> Option<String> {
        let Self::Answered {
            number,
            change,
            result: Err(error),
            ..
        } = self
        else {
            return None;
        };
        Some(match change {
            Change::Comment => format!("Your comment on #{number} wasn’t confirmed. {error}"),
            Change::State(_) => format!("#{number} may not have changed. {error}"),
        })
    }
}

/// What is asked of GitHub about the open issue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    Comment,
    State(IssueState),
}

#[derive(Default)]
pub(super) struct Issues {
    /// Whether the pane lists issues while no pull request is open in it.
    pub(super) shown: bool,
    closed: bool,
    query: String,
    /// What is listed; `None` until GitHub first answered.
    rows: Option<Vec<ListedIssue>>,
    cursor: Option<String>,
    /// How many requests were made, for either the list or an issue.
    asked: u64,
    request: BrowserRequest,
    viewport: crate::interaction::ListScroll,
    open: Option<OpenIssue>,
}

struct OpenIssue {
    number: u64,
    /// The issue's address, as [`PullRequestKey::issue_url`] writes it.
    url: String,
    detail: Option<Arc<IssueDetail>>,
    /// What happened to it, as shown.
    rows: Vec<Row>,
    body: Article,
    texts: HashMap<String, Article>,
    request: BrowserRequest,
    comment: text_editor::Content<cosmic::Renderer>,
    /// What GitHub is being asked to do.
    changing: Option<Change>,
    /// What the comment box that asked for it held, which may be another
    /// pane's.
    asked_with: String,
    change_error: Option<String>,
    /// The pull request that was open when this was opened from it.
    came_from: Option<u64>,
    page: widget::Id,
    scroll: widget::Id,
    /// Whether it is being asked how the issue is to be closed.
    closing: bool,
    close: widget::Id,
    close_choices: widget::Id,
}

impl OpenIssue {
    fn is_busy(&self) -> bool {
        self.changing.is_some()
    }

    /// Empties the box of what another pane has posted since, or taken back.
    /// Anything else in it is kept as what is written and not sent.
    fn drop_settled_draft(&mut self) {
        if self.is_busy() || is_blank(&self.comment) {
            return;
        }
        let text = self.comment.text();
        let (kept, settled) = with_kept(|kept| {
            (
                kept.drafts.contains_key(&self.url),
                kept.settled.get(&self.url) == Some(&text),
            )
        });
        if kept {
            return;
        }
        if settled {
            self.comment = text_editor::Content::new();
        } else {
            self.keep_draft();
        }
    }

    fn keep_draft(&self) {
        let text = self.comment.text();
        with_kept(|kept| {
            if text.trim().is_empty() {
                kept.settle(&self.url);
            } else {
                kept.drafts.insert(self.url.clone(), text);
            }
        });
    }
}

impl Issues {
    /// Forgets the repository they were of.
    pub(super) fn clear(&mut self) {
        self.request.cancel();
        if let Some(open) = &mut self.open {
            open.request.cancel();
        }
        *self = Self {
            shown: self.shown,
            asked: self.asked,
            ..Self::default()
        };
    }

    pub(super) fn restyle(&mut self, theme: crate::settings::SyntaxTheme) {
        if let Some(open) = &mut self.open {
            open.body.restyle(theme);
            for text in open.texts.values_mut() {
                text.restyle(theme);
            }
        }
    }

    pub(super) fn set_open(&mut self, unfolded: bool) {
        if let Some(open) = &mut self.open {
            open.body.set_open(unfolded);
            for text in open.texts.values_mut() {
                text.set_open(unfolded);
            }
        }
    }

    pub(super) fn arm_catch_up(&mut self, now: Instant) {
        if self.shown {
            self.request.arm_catch_up(now);
        }
        if let Some(open) = &mut self.open {
            open.request.arm_catch_up(now);
        }
    }

    /// The read that the cadence keeps: that of the open issue, or else of the
    /// list, which isn't read again behind one.
    fn watched(&self) -> &BrowserRequest {
        self.open
            .as_ref()
            .map_or(&self.request, |open| &open.request)
    }

    pub(super) fn next_due(&self, host_ready: Option<Instant>) -> Option<Instant> {
        if self.open.as_ref().is_some_and(OpenIssue::is_busy) {
            return None;
        }
        let list = self
            .request
            .loading
            .then(|| self.request.next_due(host_ready))
            .flatten();
        let watched = self.watched().next_due(host_ready);
        match (list, watched) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    fn next_generation(&mut self) -> u64 {
        self.asked = self.asked.wrapping_add(1);
        self.asked
    }
}

fn outcome(
    result: Result<ReviewMutationOutcome<()>, crate::github::GitHubError>,
) -> Result<(), String> {
    match result {
        Ok(ReviewMutationOutcome::Applied(())) => Ok(()),
        Ok(ReviewMutationOutcome::NotApplied { failure }) => {
            Err(format!("GitHub didn’t take it. {}", failure.message))
        }
        Ok(ReviewMutationOutcome::OutcomeUnknown { failure }) => Err(format!(
            "GitHub didn’t say whether it took it, so look before trying again. {}",
            failure.message
        )),
        Err(error) => Err(error.reported_detail()),
    }
}

impl State {
    /// Whether the pane is on the repository's issues.
    pub fn shows_issues(&self) -> bool {
        self.issues.shown && !self.is_open()
    }

    /// What of the issues the pane is on is called, as [`State::tab_title`] is.
    pub(super) fn issues_tab_title(&self) -> &str {
        let Some(open) = &self.issues.open else {
            return "Issues";
        };
        let listed = || {
            let rows = self.issues.rows.as_deref().unwrap_or_default();
            rows.iter()
                .find(|row| row.issue.number == open.number)
                .map(|row| row.issue.title.as_str())
        };
        let read = open
            .detail
            .as_ref()
            .map(|detail| detail.issue.title.as_str());
        read.or_else(listed).unwrap_or("Issue")
    }

    /// The issue the pane is on.
    pub fn open_issue(&self) -> Option<u64> {
        self.shows_issues()
            .then(|| self.issues.open.as_ref().map(|open| open.number))
            .flatten()
    }

    pub(super) fn update_issues(&mut self, action: Action) -> ActionTask {
        match action {
            Action::Show(shown) => {
                if self.issues.shown == shown {
                    return ActionTask::none();
                }
                self.issues.shown = shown;
                if shown {
                    self.open_error = None;
                    if self.issues.rows.is_none() || self.issues.request.due(Instant::now()) {
                        return self.load_issues(false);
                    }
                    ActionTask::none()
                } else {
                    self.leave_issue();
                    self.refresh_if_due(Instant::now())
                }
            }
            Action::Closed(closed) => {
                if self.issues.closed == closed {
                    return ActionTask::none();
                }
                self.issues.closed = closed;
                ActionTask::batch([self.list_other_issues(), self.load_issues(false)])
            }
            Action::Query(query) => {
                let changed = query.trim() != self.issues.query.trim();
                self.issues.query = query.clone();
                if !changed {
                    return ActionTask::none();
                }
                ActionTask::batch([
                    self.list_other_issues(),
                    ActionTask::perform(
                        async move {
                            tokio::time::sleep(Duration::from_millis(350)).await;
                            super::Action::Issues(Action::Search(query))
                        },
                        |action| action,
                    ),
                ])
            }
            Action::Search(query) => {
                if self.issues.query.trim() == query.trim() {
                    self.load_issues(false)
                } else {
                    ActionTask::none()
                }
            }
            Action::LoadMore => self.load_issues(true),
            Action::Retry => self.load_issues(false),
            Action::Viewport { offset, height } => {
                self.issues.viewport.reported(offset, height);
                ActionTask::none()
            }
            Action::Listed { generation, result } => {
                self.issues_listed(generation, result);
                ActionTask::none()
            }
            Action::Open(number) => self.open_issue_numbered(number),
            Action::OnGitHub => {
                if let Some(url) = self
                    .issues
                    .open
                    .as_ref()
                    .and_then(|open| Url::parse(&open.url).ok())
                {
                    self.effects.push(Effect::OpenPage(url));
                }
                ActionTask::none()
            }
            Action::Leave => {
                let came_from = self.issues.open.as_ref().and_then(|open| open.came_from);
                self.leave_issue();
                match came_from {
                    Some(number) => self.open_number(number),
                    None if self.issues.rows.is_none() => self.load_issues(false),
                    None => ActionTask::none(),
                }
            }
            Action::Read { generation, result } => self.issue_read(generation, result),
            Action::ReadAgain => self.load_issue(),
            Action::Body(action) => {
                let link = self
                    .issues
                    .open
                    .as_mut()
                    .and_then(|open| open.body.update(action));
                self.open_text_link(link)
            }
            Action::Text(id, action) => {
                let link = self
                    .issues
                    .open
                    .as_mut()
                    .and_then(|open| open.texts.get_mut(&id))
                    .and_then(|text| text.update(action));
                self.open_text_link(link)
            }
            Action::Comment(action) => {
                if let Some(open) = &mut self.issues.open
                    && open.changing != Some(Change::Comment)
                {
                    let edits = action.is_edit();
                    open.comment.perform(action);
                    if edits {
                        open.keep_draft();
                    }
                }
                ActionTask::none()
            }
            Action::Post => self.change_issue(Change::Comment),
            Action::AskAgent => {
                if let (Some(source), Some(open)) = (&self.source, &mut self.issues.open) {
                    open.drop_settled_draft();
                    if open.detail.is_some() && open.changing != Some(Change::Comment) {
                        self.effects.push(Effect::AskAboutIssue(IssueAsk {
                            repository: source.repository.clone(),
                            number: open.number,
                            url: open.url.clone(),
                            worktree: source.worktree.clone(),
                            text: open.comment.text(),
                        }));
                    }
                }
                ActionTask::none()
            }
            Action::HandedOver { issue, text } => {
                with_kept(|kept| {
                    if kept.drafts.get(&issue) == Some(&text) {
                        kept.settle(&issue);
                    }
                });
                // What was written since stays.
                if let Some(open) = &mut self.issues.open
                    && open.url == issue
                    && open.changing != Some(Change::Comment)
                    && open.comment.text() == text
                {
                    open.comment = text_editor::Content::new();
                    open.keep_draft();
                }
                ActionTask::none()
            }
            Action::AskHowToClose(asking) => {
                let Some(open) = &mut self.issues.open else {
                    return ActionTask::none();
                };
                open.closing = asking;
                if asking {
                    crate::ui_controls::enter_popover(open.close_choices.clone())
                } else {
                    ActionTask::none()
                }
            }
            Action::DismissClosing(id) => {
                if let Some(open) = &mut self.issues.open {
                    open.closing = false;
                }
                crate::ui_controls::return_focus(id)
            }
            Action::SetState(state) => {
                let back = match &mut self.issues.open {
                    Some(open) if open.closing => {
                        open.closing = false;
                        crate::ui_controls::return_focus(open.close.clone())
                    }
                    _ => ActionTask::none(),
                };
                ActionTask::batch([back, self.change_issue(Change::State(state))])
            }
            answered @ Action::Answered { .. } => self.issue_changed(answered),
        }
    }

    fn open_text_link(&mut self, link: Option<String>) -> ActionTask {
        if let Some(url) = link.and_then(|link| Url::parse(&link).ok()) {
            self.effects.push(Effect::OpenUrl(url));
        }
        ActionTask::none()
    }

    /// Drops what is listed, which another list takes the place of.
    fn list_other_issues(&mut self) -> ActionTask {
        self.issues.request.cancel();
        self.issues.request.error = None;
        self.issues.rows = None;
        self.issues.cursor = None;
        self.issues.viewport.reset();
        iced::widget::operation::scroll_to(
            self.issue_list_id(),
            iced::widget::operation::AbsoluteOffset { x: 0.0, y: 0.0 },
        )
    }

    /// The field that searches whichever list shows.
    pub(super) fn search_id(&self) -> widget::Id {
        match &self.lists_of {
            Some(pane) => widget::Id::new(format!("{pane}.search")),
            None => widget::Id::new("review.search"),
        }
    }

    /// [`Self::search_id`], while a list shows with nothing of it open. A pane
    /// that can read no repository has no field to search.
    pub fn list_search(&self) -> Option<widget::Id> {
        (self.source.is_some() && self.subject().is_none() && self.issues.open.is_none())
            .then(|| self.search_id())
    }

    fn issue_list_id(&self) -> widget::Id {
        match &self.lists_of {
            Some(pane) => widget::Id::new(format!("{pane}.issues")),
            None => widget::Id::new("review.issues"),
        }
    }

    /// Reads the list, as deep as it was, or with `append` its next page.
    pub(super) fn load_issues(&mut self, append: bool) -> ActionTask {
        let Some(source) = self.source.clone() else {
            return ActionTask::none();
        };
        if append && (self.issues.request.loading || self.issues.cursor.is_none()) {
            return ActionTask::none();
        }
        if let Some(message) = browser_paused(self.api.as_ref(), &source) {
            let request = &mut self.issues.request;
            request.error = Some(message);
            request.paused = true;
            request.arm_catch_up(Instant::now());
            return ActionTask::none();
        }
        let generation = self.issues.next_generation();
        let search = self.issues.query.trim().to_owned();
        let open = !self.issues.closed;
        let loaded = self.issues.rows.as_ref().map_or(0, Vec::len);
        let mut cursor = append.then(|| self.issues.cursor.clone()).flatten();
        let cancellation = self
            .issues
            .request
            .start(generation, append, search.clone());
        let api = Arc::clone(&self.api);
        ActionTask::perform(
            async move {
                let result = tokio::task::spawn_blocking(move || {
                    let mut issues = Vec::new();
                    for _ in 0..page_limit(append, loaded) {
                        let page = api
                            .issue_page(
                                &source.repository,
                                open,
                                &search,
                                cursor.as_deref(),
                                &cancellation,
                            )
                            .map_err(|error| error.reported_detail())?;
                        issues.extend(page.issues);
                        cursor = page.next_cursor;
                        if cursor.is_none() {
                            break;
                        }
                    }
                    Ok(IssuePage {
                        issues,
                        next_cursor: cursor,
                    })
                })
                .await
                .unwrap_or_else(|error| Err(error.to_string()));
                super::Action::Issues(Action::Listed { generation, result })
            },
            |action| action,
        )
    }

    fn issues_listed(&mut self, generation: u64, result: Result<IssuePage, String>) {
        let request = &mut self.issues.request;
        if !request.answers(generation) {
            return;
        }
        request.loading = false;
        request.started_instant = None;
        let page = match result {
            Ok(page) => page,
            Err(error) => {
                request.error = Some(error);
                return;
            }
        };
        request.error = None;
        request.read_ms = Some(crate::live_read::now_ms());
        self.issues.cursor = page.next_cursor;
        match &mut self.issues.rows {
            // One opened since the first page was read moves the pages on by
            // one, and the next then repeats a row.
            Some(rows) if request.appending => {
                let known: HashSet<u64> = rows.iter().map(|row| row.issue.number).collect();
                rows.extend(
                    page.issues
                        .into_iter()
                        .filter(|row| !known.contains(&row.issue.number)),
                );
            }
            rows => *rows = Some(page.issues),
        }
    }

    fn leave_issue(&mut self) {
        if let Some(mut open) = self.issues.open.take() {
            open.request.cancel();
            // Written here while another pane posted what it held.
            open.drop_settled_draft();
        }
        self.drop_rows_of_other_state();
    }

    /// Leaves out of the list what was closed or reopened since it was read,
    /// which stays in it only while its page is open.
    fn drop_rows_of_other_state(&mut self) {
        let closed = self.issues.closed;
        if let Some(rows) = &mut self.issues.rows {
            rows.retain(|row| (row.issue.state != IssueState::Open) == closed);
        }
    }

    /// Turns to the pull requests, one of which is opening: leaving it goes
    /// back to them.
    pub(super) fn leave_issues(&mut self) {
        self.leave_issue();
        self.issues.shown = false;
    }

    fn open_issue_numbered(&mut self, number: u64) -> ActionTask {
        let (Some(source), Some(description)) = (&self.source, &self.description) else {
            return ActionTask::none();
        };
        if self.open_issue() == Some(number) {
            return ActionTask::none();
        }
        let Ok(key) = PullRequestKey::new(source.repository.clone(), number) else {
            return ActionTask::none();
        };
        let url = key.issue_url();
        let (draft, under_way) = with_kept(|kept| {
            (
                kept.drafts.get(&url).cloned().unwrap_or_default(),
                kept.changing.get(&url).cloned(),
            )
        });
        // The pane that asked may have closed, so this one hears it too.
        let (changing, asked_with, answered) = match under_way {
            Some(under_way) => (
                Some(under_way.change),
                under_way.written,
                answered(url.clone(), number, under_way.change, under_way.answer),
            ),
            None => (None, String::new(), ActionTask::none()),
        };
        let open = OpenIssue {
            number,
            page: widget::Id::new(format!("{url}.page")),
            scroll: widget::Id::new(format!("{url}.scroll")),
            closing: false,
            close: widget::Id::new(format!("{url}.close")),
            close_choices: widget::Id::new(format!("{url}.close.choices")),
            url,
            detail: None,
            rows: Vec::new(),
            body: description.another(self.syntax_theme),
            texts: HashMap::new(),
            request: BrowserRequest::default(),
            comment: text_editor::Content::with_text(&draft),
            changing,
            asked_with,
            change_error: None,
            came_from: match self.subject() {
                Some((_, number)) => Some(number),
                // On from an issue that a pull request led to.
                None => self.issues.open.as_ref().and_then(|open| open.came_from),
            },
        };
        // A pull request that can't be left yet says why, and stays.
        let closed = self.close();
        if self.is_open() {
            return closed;
        }
        self.leave_issue();
        self.issues.shown = true;
        self.issues.open = Some(open);
        // The list may be beside it, and never read where a link led here.
        let list = if self.issues.rows.is_none() && !self.issues.request.loading {
            self.load_issues(false)
        } else {
            ActionTask::none()
        };
        ActionTask::batch([closed, list, self.load_issue(), answered])
    }

    fn load_issue(&mut self) -> ActionTask {
        let Some(source) = self.source.clone() else {
            return ActionTask::none();
        };
        let generation = self.issues.next_generation();
        let Some(open) = &mut self.issues.open else {
            return ActionTask::none();
        };
        if let Some(message) = browser_paused(self.api.as_ref(), &source) {
            open.request.error = Some(message);
            open.request.paused = true;
            open.request.arm_catch_up(Instant::now());
            return ActionTask::none();
        }
        let cancellation = open.request.start(generation, false, String::new());
        let number = open.number;
        let api = Arc::clone(&self.api);
        ActionTask::perform(
            async move {
                let result = tokio::task::spawn_blocking(move || {
                    api.issue(&source.repository, number, &cancellation)
                        .map(|issue| issue.map(Arc::new))
                        .map_err(|error| error.reported_detail())
                })
                .await
                .unwrap_or_else(|error| Err(error.to_string()));
                super::Action::Issues(Action::Read { generation, result })
            },
            |action| action,
        )
    }

    fn issue_read(
        &mut self,
        generation: u64,
        result: Result<Option<Arc<IssueDetail>>, String>,
    ) -> ActionTask {
        let Some(open) = &mut self.issues.open else {
            return ActionTask::none();
        };
        if !open.request.answers(generation) {
            return ActionTask::none();
        }
        open.request.loading = false;
        open.request.started_instant = None;
        open.drop_settled_draft();
        let detail = match result {
            Ok(Some(detail)) => detail,
            Ok(None) => {
                // The number is a pull request's.
                let number = open.number;
                return self.open_number(number);
            }
            Err(error) => {
                open.request.error = Some(error);
                return ActionTask::none();
            }
        };
        open.request.error = None;
        open.request.read_ms = Some(crate::live_read::now_ms());
        if open.detail.as_ref() == Some(&detail) {
            return ActionTask::none();
        }
        // Its row says the same without waiting for the list.
        if let Some(row) = self
            .issues
            .rows
            .iter_mut()
            .flatten()
            .find(|row| row.issue.number == detail.issue.number)
        {
            row.issue = detail.issue.clone();
            row.comments = detail.comments;
        }
        let (Some(source), Some(description)) = (&self.source, &self.description) else {
            return ActionTask::none();
        };
        open.rows = rows(&detail.entries, ReferenceKind::Issue);
        open.body.look_again();
        let at = (&source.repository, source.worktree.as_path());
        let body = open
            .body
            .show(&detail.body, Some(at.0), at.1)
            .map(|action| super::Action::Issues(Action::Body(action)));
        let texts = read_texts(
            &mut open.texts,
            &detail.entries,
            || description.another(self.syntax_theme),
            at,
            text_action,
        );
        open.detail = Some(detail);
        ActionTask::batch([body, texts])
    }

    fn change_issue(&mut self, change: Change) -> ActionTask {
        let (Some(source), Some(open)) = (&self.source, &mut self.issues.open) else {
            return ActionTask::none();
        };
        let Some(detail) = open.detail.as_ref().filter(|_| !open.is_busy()) else {
            return ActionTask::none();
        };
        let (id, locked) = (detail.id.clone(), detail.locked);
        // Another pane may be at it already, or have posted this.
        if let Some(under_way) = with_kept(|kept| kept.changing.get(&open.url).cloned()) {
            open.changing = Some(under_way.change);
            open.asked_with = under_way.written;
            open.change_error = None;
            return answered(
                open.url.clone(),
                open.number,
                under_way.change,
                under_way.answer,
            );
        }
        open.drop_settled_draft();
        if change == Change::Comment && (is_blank(&open.comment) || locked) {
            return ActionTask::none();
        }
        let body = open.comment.text();
        open.changing = Some(change);
        open.asked_with.clone_from(&body);
        open.change_error = None;
        let (issue, number) = (open.url.clone(), open.number);
        let repository = source.repository.clone();
        let api = Arc::clone(&self.api);
        // Leaving the issue doesn't take back what was asked for.
        let cancellation = CancellationToken::new();
        let under_way = UnderWay::begin(issue.clone(), change, body.clone());
        ActionTask::perform(
            async move {
                let result = tokio::task::spawn_blocking(move || {
                    let answer = outcome(match change {
                        Change::Comment => {
                            api.add_comment(&repository, &id, body.trim_end(), &cancellation)
                        }
                        Change::State(state) => {
                            api.set_issue_state(&repository, &id, state, &cancellation)
                        }
                    });
                    under_way.end(
                        &answer,
                        (change == Change::Comment).then_some(body.as_str()),
                    );
                    answer
                })
                .await
                .unwrap_or_else(|error| Err(error.to_string()));
                super::Action::Issues(Action::Answered {
                    issue,
                    number,
                    change,
                    result,
                })
            },
            |action| action,
        )
    }

    fn issue_changed(&mut self, answered: Action) -> ActionTask {
        let refused = answered.refused();
        let Action::Answered {
            issue,
            number,
            change,
            result,
        } = answered
        else {
            return ActionTask::none();
        };
        let Some(open) = self.issues.open.as_mut().filter(|open| open.url == issue) else {
            self.effects.extend(refused.map(Effect::Refused));
            // GitHub's own address of it can differ, so its row goes by number.
            let listed = self.source.as_ref().is_some_and(|source| {
                PullRequestKey::new(source.repository.clone(), number)
                    .is_ok_and(|key| key.issue_url() == issue)
            });
            if let (true, Ok(()), Change::State(state)) = (listed, &result, change) {
                let mut rows = self.issues.rows.iter_mut().flatten();
                if let Some(row) = rows.find(|row| row.issue.number == number) {
                    row.issue.state = state;
                }
                if self.issues.open.is_none() {
                    self.drop_rows_of_other_state();
                }
            }
            return ActionTask::none();
        };
        // Left and opened again, it hears the answer twice.
        if open.changing != Some(change) {
            return ActionTask::none();
        }
        open.changing = None;
        match result {
            // What this box holds may not be what another pane posted.
            Ok(()) if change == Change::Comment && open.comment.text() == open.asked_with => {
                open.comment = text_editor::Content::new();
            }
            Ok(()) => {}
            Err(error) => open.change_error = Some(error),
        }
        // Whatever became of it, the page then shows it.
        self.load_issue()
    }

    /// Reads again what is due of the issues on show at `now`.
    pub(super) fn refresh_issues_if_due(&mut self, now: Instant) -> ActionTask {
        self.issues.request.abandon_if_stuck(now);
        if let Some(open) = &mut self.issues.open {
            open.request.abandon_if_stuck(now);
        }
        let ready = self.source.as_ref().is_some_and(|source| {
            self.api
                .polling_ready(&source.repository.authority(), false)
        });
        if !ready
            || !self.issues.watched().due(now)
            || self.issues.open.as_ref().is_some_and(OpenIssue::is_busy)
        {
            ActionTask::none()
        } else if self.issues.open.is_some() {
            self.load_issue()
        } else {
            self.load_issues(false)
        }
    }

    /// What picks between the pull requests and the issues, in shells that
    /// have a page to show an issue on.
    pub(super) fn list_switch(&self, modal_open: bool) -> Option<Element<'_, super::Action>> {
        self.description.as_ref()?;
        let segment = |label: &'static str, issues: bool| {
            crate::ui_controls::segmented::Segment::new(label, self.issues.shown == issues)
                .on_press_maybe(
                    (!modal_open).then_some(super::Action::Issues(Action::Show(issues))),
                )
        };
        Some(crate::ui_controls::segmented::segmented_tabs(vec![
            segment("Pull requests", false),
            segment("Issues", true),
        ]))
    }

    /// `find` and `filter` over a list `width` wide, with what switches lists
    /// and then what is said of the rows: on one line where there is room.
    pub(super) fn list_controls<'a>(
        &'a self,
        width: f32,
        find: Element<'a, super::Action>,
        filter: Element<'a, super::Action>,
        notes: Vec<String>,
        modal_open: bool,
    ) -> Element<'a, super::Action> {
        let mut controls = widget::column::with_capacity(4)
            .spacing(space::S)
            .padding(space::M);
        let line = || {
            widget::row::with_capacity(3)
                .spacing(space::S)
                .align_y(Alignment::Center)
        };
        controls = match self.list_switch(modal_open) {
            Some(switch) if width >= CONTROLS_ON_ONE_LINE => {
                controls.push(line().push(switch).push(find).push(filter))
            }
            Some(switch) if width >= FILTER_BESIDE_SWITCH => controls
                .push(
                    line()
                        .push(widget::container(switch).width(Length::Fill))
                        .push(filter),
                )
                .push(find),
            switch => controls.push_maybe(switch).push(find).push(filter),
        };
        if !notes.is_empty() {
            controls = controls.push(quiet_caption(notes.join(" · ")));
        }
        controls.into()
    }

    pub(super) fn issue_browser(&self, width: f32, modal_open: bool) -> Element<'_, super::Action> {
        let issues = &self.issues;
        let find = field::clearable(
            field::search("Search title, #123, @author", &issues.query)
                .id(self.search_id())
                .on_input(|query| super::Action::Issues(Action::Query(query))),
            &issues.query,
            (!modal_open).then(|| super::Action::Issues(Action::Query(String::new()))),
        );
        let filter = field::select(STATES, Some(usize::from(issues.closed)), |index| {
            super::Action::Issues(Action::Closed(index == 1))
        })
        .name("Filter issues");
        let controls = self.list_controls(width, find, filter.into(), Vec::new(), modal_open);
        let listed = issues.rows.as_deref().unwrap_or_default();
        let note = |text: &'static str| {
            widget::container(quiet_caption(text)).padding([space::S, space::M])
        };
        let mut windowed = 0;
        let rows: Vec<Element<'_, super::Action>> = match &issues.rows {
            None if issues.request.error.is_some() => Vec::new(),
            None => vec![note("Loading issues…").into()],
            Some(rows) if rows.is_empty() => vec![
                note(match (issues.query.trim().is_empty(), issues.closed) {
                    (false, _) => "No matching issues.",
                    (true, false) => "No open issues.",
                    (true, true) => "No closed issues.",
                })
                .into(),
            ],
            Some(rows) => {
                windowed = rows.len();
                let view = match issues.viewport.view() {
                    view if view > 0.0 => view,
                    _ => BROWSER_VIEW,
                };
                let window = BROWSER_ROWS.built(issues.viewport.offset(), view, rows.len());
                let height = design::PULL_REQUEST_BROWSER_ROW_HEIGHT;
                let mut shown = vec![
                    widget::Space::new()
                        .height(window.start as f32 * height)
                        .into(),
                ];
                shown.extend(rows[window.clone()].iter().map(|row| {
                    widget::container(self.issue_row(row, modal_open))
                        .height(height)
                        .align_y(Alignment::Center)
                        .into()
                }));
                shown.push(
                    widget::Space::new()
                        .height((rows.len() - window.end) as f32 * height)
                        .into(),
                );
                shown
            }
        };
        let list = BROWSER_ROWS.report_scroll(
            crate::interaction::overflow_fade_y(
                widget::scrollable(
                    widget::container(widget::column::with_children(rows))
                        .padding(design::with_vertical_rail(Padding::from([
                            space::XS,
                            space::S,
                        ])))
                        .width(Length::Fill),
                )
                .id(self.issue_list_id())
                .class(cosmic::style::iced::Scrollable::Minimal)
                .width(Length::Fill)
                .height(Length::Fill),
                design::base,
            ),
            &issues.viewport,
            windowed,
            |offset, height| super::Action::Issues(Action::Viewport { offset, height }),
        );
        let error = issues.request.error.as_ref().map(|error| {
            let said = if issues.request.paused || issues.rows.is_none() {
                Cow::Borrowed(error.as_str())
            } else {
                Cow::Owned(crate::live_read::stale_text(
                    "issues",
                    issues.request.read_ms,
                    crate::live_read::now_ms(),
                    error,
                ))
            };
            Self::browser_error(
                [said],
                self.issue_retry(&issues.request, Action::Retry, modal_open),
                None,
            )
        });
        let more = issues.cursor.is_some().then(|| {
            widget::container(
                crate::ui_controls::button::secondary("Load more issues").on_press_maybe(
                    (!modal_open && !issues.request.loading && !listed.is_empty())
                        .then_some(super::Action::Issues(Action::LoadMore)),
                ),
            )
            .padding([0.0, space::M, space::S, space::M])
        });
        let numbered = number_in(&issues.query).map(|number| {
            opens_number(
                number,
                (!modal_open).then_some(super::Action::Issues(Action::Open(number))),
            )
        });
        widget::column::with_capacity(5)
            .push(controls)
            .push_maybe(numbered)
            .push(list)
            .push_maybe(error)
            .push_maybe(more)
            .height(Length::Fill)
            .width(Length::Fill)
            .into()
    }

    /// What tries `request` again, unless GitHub's pacing holds it, which
    /// lifts on its own.
    fn issue_retry(
        &self,
        request: &BrowserRequest,
        again: Action,
        modal_open: bool,
    ) -> Option<crate::live_read::Retry<super::Action>> {
        (!request.paused).then_some(if request.loading {
            crate::live_read::Retry::Trying
        } else if modal_open {
            crate::live_read::Retry::Blocked
        } else {
            crate::live_read::Retry::Ready(super::Action::Issues(again))
        })
    }

    fn issue_row<'a>(
        &'a self,
        row: &'a ListedIssue,
        modal_open: bool,
    ) -> Element<'a, super::Action> {
        let issue = &row.issue;
        let state = ReferenceState::Issue(issue.state);
        let mut facts: Vec<(Cow<'a, str>, Option<FactTone>)> =
            vec![(Cow::Owned(format!("#{}", issue.number)), None)];
        if let Some(author) = &issue.author {
            facts.push((Cow::Borrowed(author.as_str()), None));
        }
        if let Ok(opened) = row.opened_at.parse() {
            let calendar = crate::ui_controls::Calendar::now();
            facts.push((Cow::Owned(calendar.date(opened)), None));
        }
        if row.comments > 0 {
            facts.push((
                Cow::Owned(counted(row.comments, "comment", "comments")),
                None,
            ));
        }
        BrowserRow {
            opens: "Read issue",
            number: issue.number,
            title: &issue.title,
            glyph: tinted(state.icon(), ROW_ICON_SIZE, state.tone()),
            status: Some(state.label().to_lowercase()),
            facts,
            selected: self.open_issue() == Some(issue.number),
        }
        .view((!modal_open).then_some(super::Action::Issues(Action::Open(issue.number))))
    }

    /// What stands over the open issue.
    fn issue_header<'a>(
        &'a self,
        open: &'a OpenIssue,
        modal_open: bool,
    ) -> Element<'a, super::Action> {
        let back = match open.came_from {
            Some(number) => format!("Back to pull request #{number}"),
            None => "Back to issues".to_owned(),
        };
        let detail = open.detail.as_ref();
        let mut said = format!("#{}", open.number);
        if let Some(detail) = detail {
            said.push_str(&format!(" · {}", someone(detail.issue.author.as_ref())));
            if let Ok(opened) = detail.opened_at.parse() {
                let calendar = crate::ui_controls::Calendar::now();
                said.push_str(&format!(" · {}", calendar.recent(opened).text));
            }
        }
        page_header::Masthead {
            back: icon_button(Icon::ChevronLeft, back)
                .on_press_maybe((!modal_open).then_some(super::Action::Issues(Action::Leave)))
                .into(),
            title: detail.map_or_else(
                || Cow::Owned(format!("Issue #{}", open.number)),
                |detail| Cow::Borrowed(detail.issue.title.as_str()),
            ),
            state: detail.map(|detail| {
                let state = ReferenceState::Issue(detail.issue.state);
                (state.label(), design::Tone::Themed(state.tone()))
            }),
            said,
            actions: icon_button(Icon::PopOut, "Open on GitHub")
                .on_press_maybe((!modal_open).then_some(super::Action::Issues(Action::OnGitHub)))
                .into(),
            beside: true,
            notes: Vec::new(),
            tabs: None,
        }
        .view()
    }

    /// The open issue on a page `width` wide, with the box to answer it in at
    /// its foot.
    pub fn issue_page(&self, width: f32, modal_open: bool) -> Option<Element<'_, super::Action>> {
        let open = self.issues.open.as_ref().filter(|_| self.shows_issues())?;
        let error = open.request.error.as_ref().map(|error| {
            let said = match &open.detail {
                Some(_) if !open.request.paused => Cow::Owned(crate::live_read::stale_text(
                    "this issue",
                    open.request.read_ms,
                    crate::live_read::now_ms(),
                    error,
                )),
                Some(_) => Cow::Borrowed(error.as_str()),
                None => Cow::Owned(format!("Couldn’t read #{}. {error}", open.number)),
            };
            Self::browser_error(
                [said],
                self.issue_retry(&open.request, Action::ReadAgain, modal_open),
                None,
            )
        });
        let Some(detail) = &open.detail else {
            let said = error.unwrap_or_else(|| {
                widget::container(quiet_caption("Loading the issue…"))
                    .padding(space::M)
                    .into()
            });
            return Some(
                widget::column::with_capacity(4)
                    .push(self.issue_header(open, modal_open))
                    .push(design::horizontal_rule())
                    .push(said)
                    // What was written on it is still there to copy or clear.
                    .push_maybe(
                        (open.request.error.is_some() && !is_blank(&open.comment)).then(|| {
                            let room = page_header::room(width, false);
                            self.issue_answer(open, None, room, modal_open)
                        }),
                    )
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .into(),
            );
        };
        let details = page_header::details(vec![
            ("Assignees", names(&detail.assignees)),
            ("Labels", label_views(&detail.labels).collect()),
            ("Milestone", names(detail.milestone.as_slice())),
        ]);
        let room = page_header::room(width, details.is_some());
        let page = page_header::with_details(width, details, |width, beside| {
            let mut facts: Vec<Element<'_, super::Action>> = Vec::new();
            if !beside {
                facts.extend(label_views(&detail.labels));
                if !detail.assignees.is_empty() {
                    let names: Vec<&str> = detail.assignees.iter().map(String::as_str).collect();
                    facts.push(quiet_caption(format!("Assigned to {}", listed(&names))));
                }
                if let Some(milestone) = &detail.milestone {
                    facts.push(quiet_caption(format!("Milestone {milestone}")));
                }
            }
            let facts = (!facts.is_empty()).then(|| {
                widget::container(
                    widget::row::with_children(facts)
                        .spacing(space::M)
                        .align_y(Alignment::Center)
                        .wrap(),
                )
                .padding([0.0, space::S])
            });
            let body: Element<'_, super::Action> = if detail.body.trim().is_empty() {
                widget::container(quiet_caption("No description"))
                    .padding([0.0, space::S])
                    .into()
            } else {
                open.body
                    .view(width)
                    .map(|action| super::Action::Issues(Action::Body(action)))
            };
            let mut said = widget::column::with_capacity(1 + open.rows.len()).spacing(space::M);
            if detail.earlier {
                said = said.push(
                    crate::ui_controls::button::quiet("Earlier activity on GitHub")
                        .on_press(super::Action::Issues(Action::OnGitHub)),
                );
            }
            for row in &open.rows {
                said = said.push(conversation_row(row, &open.texts, width, text_action));
            }
            let mut page = widget::column::with_capacity(4)
                .push_maybe(facts)
                .push(body)
                .spacing(space::L);
            if detail.earlier || !open.rows.is_empty() {
                page = page.push(design::horizontal_rule()).push(said);
            }
            page.into()
        });
        let page = crate::ui_controls::keyboard_scroll::keyboard_page(
            crate::interaction::overflow_fade_y(
                widget::scrollable(
                    widget::container(page)
                        .width(Length::Fill)
                        .padding(design::with_vertical_rail(Padding::ZERO)),
                )
                .id(open.scroll.clone())
                .class(cosmic::style::iced::Scrollable::Minimal)
                .width(Length::Fill)
                .height(Length::Fill),
                design::base,
            ),
            open.page.clone(),
            "Issue",
        );
        Some(
            widget::column::with_capacity(6)
                .push(self.issue_header(open, modal_open))
                .push(design::horizontal_rule())
                .push(page)
                .push_maybe(error)
                .push(design::horizontal_rule())
                .push(self.issue_answer(open, Some(detail), room, modal_open))
                .height(Length::Fill)
                .into(),
        )
    }

    /// The box to answer `open` in, `room` wide, and what closes or reopens it.
    /// Without its `detail` nothing can be asked about it yet.
    fn issue_answer<'a>(
        &'a self,
        open: &'a OpenIssue,
        detail: Option<&'a IssueDetail>,
        room: f32,
        modal_open: bool,
    ) -> Element<'a, super::Action> {
        let idle = !modal_open && !open.is_busy();
        let locked = detail.is_some_and(|detail| detail.locked);
        let posts = (idle && detail.is_some() && !locked && !is_blank(&open.comment))
            .then_some(Action::Post);
        let commenting = open.changing == Some(Change::Comment);
        let writes = !modal_open && !commenting;
        let asks = (writes && detail.is_some()).then_some(Action::AskAgent);
        // An agent can be asked about a locked one, which takes no comments.
        let (name, placeholder) = if locked {
            (
                "Message to an agent",
                "Write what an agent should do. Comments are locked.",
            )
        } else {
            ("Comment", "Write a comment, or what an agent should do")
        };
        let mut editor = sends(
            field::editor(name, &open.comment)
                .placeholder(placeholder)
                .height(discussion_ui::comment_box_height(&open.comment)),
            asks.clone(),
            open.comment.selection_span().selection.is_some(),
        );
        if writes {
            editor = editor.on_action(Action::Comment);
        }
        let editor: Element<'_, Action> = editor.into();
        let mut answer = widget::column::with_capacity(3)
            .push(editor.map(super::Action::Issues))
            .spacing(space::S);
        if let Some(error) = &open.change_error {
            answer = answer.push(
                design::caption(error.as_str())
                    .live(Live::Polite)
                    .class(cosmic::theme::Text::Custom(design::warning_text))
                    .wrapping(iced::widget::text::Wrapping::Word),
            );
        }
        let mut buttons = widget::row::with_capacity(4)
            .push(widget::Space::new().width(Length::Fill))
            .spacing(space::S)
            .align_y(Alignment::Center);
        if let Some(detail) = detail.filter(|detail| detail.can_change_state) {
            buttons = buttons.push(if detail.issue.state == IssueState::Open {
                self.close_control(open, idle)
            } else {
                crate::ui_controls::button::secondary("Reopen")
                    .instead(
                        "Reopening…",
                        open.changing == Some(Change::State(IssueState::Open)),
                    )
                    .on_press_maybe(
                        idle.then_some(super::Action::Issues(Action::SetState(IssueState::Open))),
                    )
                    .into()
            });
        }
        buttons = buttons.push(crate::interaction::tooltip(
            crate::ui_controls::button::secondary("Ask an agent")
                .on_press_maybe(asks.map(super::Action::Issues)),
            crate::interaction::RichTip::new("Puts this in a chat, where you send it")
                .shortcut(SEND_KEYS),
        ));
        if !locked {
            buttons = buttons.push(crate::interaction::tooltip(
                crate::ui_controls::button::secondary("Comment on GitHub")
                    .instead("Posting…", commenting)
                    .on_press_maybe(posts.map(super::Action::Issues)),
                match detail {
                    Some(detail) => format!("Posts to #{} as {}", open.number, detail.viewer),
                    None => format!("Posts to #{} once it can be read", open.number),
                },
            ));
        }
        widget::container(answer.push(buttons))
            .width(Length::Fill)
            .max_width(room + 2.0 * space::M)
            .padding([space::S, space::M])
            .into()
    }

    /// What closes the open issue, once it is said as what.
    fn close_control<'a>(&self, open: &'a OpenIssue, idle: bool) -> Element<'a, super::Action> {
        use crate::{
            interaction::{keyboard_list, keyboard_list_row},
            ui_controls::{Close, pointer_moves_focus, popover, popover_item},
        };

        let under_way = matches!(open.changing, Some(Change::State(_)));
        let asking = open.closing && idle;
        let asks = |asking| super::Action::Issues(Action::AskHowToClose(asking));
        let anchor = crate::ui_controls::button::secondary("Close issue")
            .instead("Closing…", under_way)
            .id(open.close.clone())
            .on_press_maybe(idle.then(|| asks(!asking)));
        let choice = |state: IssueState, title: &'static str| {
            keyboard_list_row(popover_item(
                ReferenceState::Issue(state).icon().handle(),
                title,
                "",
                super::Action::Issues(Action::SetState(state)),
            ))
        };
        let choices = asking.then(|| {
            let choices = widget::column::with_children(vec![
                choice(IssueState::Completed, "Close as completed"),
                choice(IssueState::NotPlanned, "Close as not planned"),
            ]);
            widget::container(pointer_moves_focus(keyboard_list(
                choices.width(crate::steward_ui::MENU_WIDTH),
                true,
            )))
            .id(open.close_choices.clone())
            .into()
        });
        popover(
            anchor,
            choices,
            widget::popover::Position::BelowEnd {
                gap: space::XS,
                room: 2.0 * (design::ROW_HEIGHT + space::S),
            },
            Close::new(asks(false), open.close.clone(), |id| {
                super::Action::Issues(Action::DismissClosing(id))
            }),
        )
    }
}

/// Hears what GitHub answers to a `change` that another pane may have asked for.
fn answered(
    issue: String,
    number: u64,
    change: Change,
    mut answer: watch::Receiver<Option<Answer>>,
) -> ActionTask {
    ActionTask::perform(
        async move {
            let result = match answer.wait_for(Option::is_some).await {
                Ok(answer) => answer.clone(),
                Err(_) => None,
            };
            super::Action::Issues(Action::Answered {
                issue,
                number,
                change,
                result: result.unwrap_or_else(|| {
                    Err("GitHub’s answer was lost, so look before trying again.".into())
                }),
            })
        },
        |action| action,
    )
}

/// What the text of the comment `id` did.
fn text_action(id: String, action: github_markdown::Action) -> super::Action {
    super::Action::Issues(Action::Text(id, action))
}

#[cfg(test)]
mod tests {
    use super::{super::test_support, *};
    use crate::{
        github::Issue,
        process::{ProcessFailure, ProcessFailureKind},
    };
    use cosmic::iced::futures::StreamExt;

    /// A pane on the issues of a repository of its own, so that drafts, which
    /// the application shares, are one test's.
    fn pane(repository: &str) -> (State, Arc<ScriptedApi>) {
        let (state, api) = test_support::state();
        let mut state = state.with_descriptions(false);
        state.source = Some(ReviewSource {
            repository: GitHubRepoKey::new("issues-test.invalid", None, "o", repository).unwrap(),
            worktree: "/srv/demo".into(),
        });
        state.issues.shown = true;
        (state, api)
    }

    fn issue(number: u64) -> Issue {
        Issue {
            number,
            title: format!("Issue {number}"),
            url: format!("https://issues-test.invalid/o/r/issues/{number}"),
            state: IssueState::Open,
            author: Some("ann".into()),
            updated_at: "2026-10-14T00:00:00Z".into(),
        }
    }

    fn detail(number: u64) -> IssueDetail {
        IssueDetail {
            id: format!("I_{number}"),
            issue: issue(number),
            body: "Steps".into(),
            opened_at: "2026-10-13T00:00:00Z".into(),
            labels: Vec::new(),
            assignees: Vec::new(),
            milestone: None,
            viewer: "me".into(),
            can_change_state: true,
            locked: false,
            comments: 0,
            entries: Vec::new(),
            earlier: false,
        }
    }

    fn page(numbers: &[u64], next: Option<&str>) -> IssuePage {
        IssuePage {
            issues: numbers
                .iter()
                .map(|&number| ListedIssue {
                    issue: issue(number),
                    opened_at: "2026-10-13T00:00:00Z".into(),
                    comments: 0,
                })
                .collect(),
            next_cursor: next.map(str::to_owned),
        }
    }

    fn act(state: &mut State, action: Action) {
        let task = state.update_issues(action);
        run(state, task);
    }

    fn run(state: &mut State, task: ActionTask) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        // An answer can ask for more, as a change has its issue read again.
        let mut tasks = vec![task];
        while let Some(task) = tasks.pop() {
            let Some(mut stream) = iced::runtime::task::into_stream(task) else {
                continue;
            };
            while let Some(action) = runtime.block_on(stream.next()) {
                if let iced::runtime::Action::Output(action) = action {
                    tasks.push(state.update_inner(action));
                }
            }
        }
    }

    fn numbers(state: &State) -> Vec<u64> {
        let rows = state.issues.rows.iter().flatten();
        rows.map(|row| row.issue.number).collect()
    }

    fn write(state: &mut State, text: &str) {
        act(
            state,
            Action::Comment(text_editor::Action::Edit(text_editor::Edit::Paste(
                Arc::new(text.to_owned()),
            ))),
        );
    }

    fn written(state: &State) -> String {
        let open = state.issues.open.as_ref().unwrap();
        open.comment.text().trim_end().to_owned()
    }

    #[test]
    fn pages_follow_on_and_another_list_starts_over() {
        let (mut state, api) = pane("pages");
        *api.issue_pages.lock().unwrap() = [
            page(&[9, 8], Some("c1")),
            // One was opened meanwhile, so the page repeats a row.
            page(&[8, 7], None),
            page(&[3], None),
        ]
        .into();
        act(&mut state, Action::Retry);
        assert_eq!(numbers(&state), [9, 8]);
        act(&mut state, Action::LoadMore);
        assert_eq!(numbers(&state), [9, 8, 7]);
        // There is no further page to ask for.
        act(&mut state, Action::LoadMore);
        act(&mut state, Action::Closed(true));
        assert_eq!(numbers(&state), [3]);
        assert_eq!(
            *api.issue_reads.lock().unwrap(),
            [
                (true, String::new(), None),
                (true, String::new(), Some("c1".to_owned())),
                (false, String::new(), None),
            ]
        );
    }

    #[test]
    fn an_answer_for_another_list_is_ignored() {
        let (mut state, _) = pane("stale");
        drop(state.load_issues(false));
        let generation = state.issues.asked;
        drop(state.update_issues(Action::Closed(true)));
        act(
            &mut state,
            Action::Listed {
                generation,
                result: Ok(page(&[9], None)),
            },
        );
        assert!(state.issues.rows.is_none());
        assert!(state.issues.request.loading);
    }

    #[test]
    fn a_draft_outlasts_leaving_its_issue_until_it_is_posted() {
        let (mut state, api) = pane("drafts");
        *api.issues.lock().unwrap() = vec![detail(9), detail(8)];
        act(&mut state, Action::Open(9));
        write(&mut state, "On it.");
        assert!(restart_blocker().is_some(), "an update would lose it");
        assert!(unposted(UNPOSTED).unwrap().contains("drafts#9"));
        assert_eq!(unposted("Something else"), None);
        act(&mut state, Action::Open(8));
        assert_eq!(written(&state), "");
        act(&mut state, Action::Open(9));
        assert_eq!(written(&state), "On it.");
        act(&mut state, Action::Post);
        assert_eq!(
            *api.comments.lock().unwrap(),
            [("I_9".to_owned(), "On it.".to_owned())]
        );
        assert_eq!(written(&state), "");
        act(&mut state, Action::Open(8));
        act(&mut state, Action::Open(9));
        assert_eq!(written(&state), "");
    }

    /// A close can still be taken back after its question about the comments
    /// was answered, as at the next question, so they are there until then.
    #[test]
    fn a_comment_given_up_for_a_close_is_there_if_the_window_stays() {
        // Not the application's own, which every test shares.
        let mut kept = Kept::default();
        kept.drafts.insert("o/r/issues/9".into(), "On it.".into());
        assert_eq!(kept.blocker(true), Some(UNPOSTED));
        kept.given_up = kept.drafts.clone();
        assert_eq!(kept.blocker(true), None, "asked once");
        assert_eq!(kept.blocker(false), Some(UNPOSTED), "an update asks");
        assert_eq!(kept.drafts["o/r/issues/9"], "On it.");
        kept.drafts
            .insert("o/r/issues/9".into(), "On it. Soon.".into());
        assert_eq!(kept.blocker(true), Some(UNPOSTED), "written on since");
        kept.given_up = kept.drafts.clone();
        kept.given_up.clear();
        assert_eq!(kept.blocker(true), Some(UNPOSTED), "the window stayed");
    }

    #[test]
    fn an_issue_opened_while_its_comment_is_posted_hears_what_became_of_it() {
        let (mut state, api) = pane("posting");
        *api.issues.lock().unwrap() = vec![detail(9), detail(8)];
        let (mut other, elsewhere) = pane("posting");
        *elsewhere.issues.lock().unwrap() = vec![detail(9)];
        act(&mut state, Action::Open(9));
        write(&mut state, "On it.");
        let posting = state.update_issues(Action::Post);
        act(&mut state, Action::Open(8));
        let again = state.update_issues(Action::Open(9));
        let opening = other.update_issues(Action::Open(9));
        for state in [&mut state, &mut other] {
            assert_eq!(written(state), "On it.");
            assert!(state.issues.open.as_ref().unwrap().is_busy());
        }
        run(&mut state, posting);
        run(&mut state, again);
        run(&mut other, opening);
        for state in [&mut state, &mut other] {
            assert_eq!(written(state), "");
            assert!(!state.issues.open.as_ref().unwrap().is_busy());
        }
        assert_eq!(api.comments.lock().unwrap().len(), 1);
        act(&mut state, Action::Open(8));
        act(&mut state, Action::Open(9));
        assert_eq!(written(&state), "", "it is a draft no more");
    }

    #[test]
    fn a_comment_another_pane_posted_is_not_posted_twice() {
        let (mut state, api) = pane("two-panes");
        *api.issues.lock().unwrap() = vec![detail(9), detail(8)];
        let (mut other, elsewhere) = pane("two-panes");
        *elsewhere.issues.lock().unwrap() = vec![detail(9), detail(8)];
        act(&mut state, Action::Open(9));
        write(&mut state, "On it.");
        act(&mut other, Action::Open(9));

        let posting = other.update_issues(Action::Post);
        let hearing = state.update_issues(Action::Post);
        assert!(state.issues.open.as_ref().unwrap().is_busy());
        run(&mut other, posting);
        run(&mut state, hearing);
        assert_eq!(written(&state), "");

        write(&mut state, "Done.");
        act(&mut other, Action::Open(8));
        act(&mut other, Action::Open(9));
        act(&mut other, Action::Post);
        assert_eq!(written(&state), "Done.");
        act(&mut state, Action::Post);
        assert_eq!(written(&state), "");
        assert!(api.comments.lock().unwrap().is_empty());
        assert_eq!(elsewhere.comments.lock().unwrap().len(), 2);
    }

    #[test]
    fn what_a_pane_holds_is_not_lost_to_another_text_posted_from_elsewhere() {
        let (mut state, api) = pane("two-texts");
        *api.issues.lock().unwrap() = vec![detail(9)];
        let (mut other, elsewhere) = pane("two-texts");
        *elsewhere.issues.lock().unwrap() = vec![detail(9)];
        act(&mut state, Action::Open(9));
        act(&mut other, Action::Open(9));
        write(&mut state, "Mine.");
        write(&mut other, "Another.");

        let posting = other.update_issues(Action::Post);
        let hearing = state.update_issues(Action::Post);
        run(&mut other, posting);
        run(&mut state, hearing);
        assert_eq!(
            (written(&other), written(&state)),
            ("".into(), "Mine.".into())
        );
        // It is a draft again, though the other's was the last one kept.
        let url = state.issues.open.as_ref().unwrap().url.clone();
        let kept = with_kept(|kept| kept.drafts.get(&url).cloned());
        assert_eq!(kept.as_deref().map(str::trim_end), Some("Mine."));
        act(&mut state, Action::Post);
        assert_eq!(api.comments.lock().unwrap().len(), 1);
        assert_eq!(written(&state), "");
    }

    #[test]
    fn a_draft_on_an_issue_that_cannot_be_read_is_still_shown() {
        let (mut state, api) = pane("unreadable");
        *api.issues.lock().unwrap() = vec![detail(9), detail(8)];
        act(&mut state, Action::Open(9));
        write(&mut state, "On it.");
        let boxes = |state: &State| {
            let texts = super::super::tests::element_texts(state.issue_page(900.0, false).unwrap());
            texts.iter().any(|text| text == "Comment on GitHub")
        };
        let open = state.issues.open.as_mut().unwrap();
        open.detail = None;
        assert!(!boxes(&state), "it is still being read");
        let open = state.issues.open.as_mut().unwrap();
        open.request.error = Some("offline".into());
        assert!(boxes(&state));
        act(&mut state, Action::Post);
        act(&mut state, Action::AskAgent);
        assert!(state.take_effects().is_empty());
        assert!(api.comments.lock().unwrap().is_empty());
    }

    #[test]
    fn a_space_after_a_search_doesn_t_call_it_off() {
        let (mut state, api) = pane("spaced");
        *api.issue_pages.lock().unwrap() = [page(&[9], None)].into();
        drop(state.update_issues(Action::Query("cache".into())));
        drop(state.update_issues(Action::Query("cache ".into())));
        let search = Action::Search("cache".into());
        assert!(super::super::Action::Issues(search.clone()).allowed_while_modal());
        act(&mut state, search);
        assert_eq!(numbers(&state), [9]);
    }

    #[test]
    fn an_issue_a_link_opened_has_the_list_read_beside_it() {
        let (mut state, api) = pane("linked");
        *api.issue_pages.lock().unwrap() = [page(&[9, 8], None)].into();
        *api.issues.lock().unwrap() = vec![detail(9)];
        state.issues.shown = false;
        act(&mut state, Action::Open(9));
        assert_eq!(state.open_issue(), Some(9));
        assert_eq!(numbers(&state), [9, 8]);
    }

    #[test]
    fn a_comment_github_refuses_stays_to_be_sent_again() {
        let (mut state, api) = pane("refused");
        *api.issues.lock().unwrap() = vec![detail(9)];
        act(&mut state, Action::Open(9));
        write(&mut state, "On it.");
        *api.comment_outcome.lock().unwrap() = ReviewMutationOutcome::NotApplied {
            failure: ProcessFailure {
                kind: ProcessFailureKind::Exit,
                program: "gh".into(),
                exit_code: Some(1),
                signal: None,
                stdout: Vec::new(),
                stderr: Vec::new(),
                message: "Too fast.".into(),
                started: true,
            },
        };
        act(&mut state, Action::Post);
        assert_eq!(written(&state), "On it.");
        let open = state.issues.open.as_ref().unwrap();
        assert!(open.change_error.as_ref().unwrap().contains("Too fast."));
        assert!(!open.is_busy());
    }

    #[test]
    fn an_agent_is_asked_with_what_is_written_which_stays_until_a_chat_has_it() {
        let (mut state, api) = pane("asking");
        *api.issue_pages.lock().unwrap() = [page(&[9], None)].into();
        *api.issues.lock().unwrap() = vec![detail(9)];
        act(&mut state, Action::Retry);
        act(&mut state, Action::Open(9));
        write(&mut state, "Why twice?");
        act(&mut state, Action::AskAgent);
        let effects = state.take_effects();
        let [Effect::AskAboutIssue(ask)] = &effects[..] else {
            panic!("{effects:?}");
        };
        assert_eq!((ask.number, ask.text.trim_end()), (9, "Why twice?"));
        assert_eq!(ask.worktree, Path::new("/srv/demo"));
        assert_eq!(written(&state), "Why twice?");
        assert!(api.comments.lock().unwrap().is_empty());
        let handed = |text: &str| Action::HandedOver {
            issue: ask.url.clone(),
            text: text.to_owned(),
        };
        act(&mut state, handed("Something else"));
        assert_eq!(written(&state), "Why twice?");
        act(&mut state, handed(&ask.text));
        assert_eq!(written(&state), "");
        act(&mut state, Action::Leave);
        act(&mut state, Action::Open(9));
        assert_eq!(written(&state), "", "it isn't kept as a draft either");
    }

    #[test]
    fn closing_an_issue_shows_on_its_page_and_its_row() {
        let (mut state, api) = pane("closing");
        *api.issue_pages.lock().unwrap() = [page(&[9], None)].into();
        *api.issues.lock().unwrap() = vec![detail(9)];
        act(&mut state, Action::Retry);
        act(&mut state, Action::Open(9));
        act(&mut state, Action::SetState(IssueState::NotPlanned));
        let open = state.issues.open.as_ref().unwrap();
        assert_eq!(
            open.detail.as_ref().unwrap().issue.state,
            IssueState::NotPlanned
        );
        let row = &state.issues.rows.as_ref().unwrap()[0];
        assert_eq!(row.issue.state, IssueState::NotPlanned);
        // It leaves the open issues once it is left.
        act(&mut state, Action::Leave);
        assert!(numbers(&state).is_empty());
    }

    #[test]
    fn an_issue_left_while_it_is_being_closed_leaves_the_open_ones_too() {
        let (mut state, api) = pane("closing-left");
        *api.issue_pages.lock().unwrap() = [page(&[9, 8], None)].into();
        *api.issues.lock().unwrap() = vec![detail(9)];
        act(&mut state, Action::Retry);
        act(&mut state, Action::Open(9));
        let closing = state.update_issues(Action::SetState(IssueState::Completed));
        act(&mut state, Action::Leave);
        assert_eq!(numbers(&state), [9, 8]);
        run(&mut state, closing);
        assert_eq!(numbers(&state), [8]);
    }

    #[test]
    fn closing_an_issue_asks_as_what_first() {
        let (mut state, api) = pane("closing-asks");
        *api.issue_pages.lock().unwrap() = [page(&[9], None)].into();
        *api.issues.lock().unwrap() = vec![detail(9)];
        act(&mut state, Action::Retry);
        act(&mut state, Action::Open(9));
        drop(state.update_issues(Action::AskHowToClose(true)));
        let open = state.issues.open.as_ref().unwrap();
        assert!(open.closing);
        assert_eq!(open.changing, None);
        drop(state.update_issues(Action::SetState(IssueState::Completed)));
        let open = state.issues.open.as_ref().unwrap();
        assert!(!open.closing);
        assert_eq!(open.changing, Some(Change::State(IssueState::Completed)));
    }

    #[test]
    fn the_number_of_a_pull_request_opens_that() {
        let (mut state, _) = pane("numbered");
        drop(state.update_issues(Action::Open(7)));
        assert_eq!(state.open_issue(), Some(7));
        let generation = state.issues.asked;
        drop(state.update_issues(Action::Read {
            generation,
            result: Ok(None),
        }));
        assert_eq!(state.open_issue(), None);
        assert_eq!(state.subject().map(|(_, number)| number), Some(7));
        assert!(!state.shows_issues());
    }
}
