//! What surrounds a pull request's changes: who and what it is linked to, its
//! checks, and its conversation, read from GitHub apart from the review.

mod failed_check;

use super::*;
use crate::{
    github::{
        ActivityEntry, FailedStep, GitHubLabel, Happened, Issue, PullRequestActivity,
        PullRequestReviewThread, Reviewer, ReviewerAnswer, merging::Against,
    },
    github_markdown::{self, Article},
    ui_controls::{
        ChecksSummary, MONOGRAM, ReferenceKind, ReferenceState, badge, list_row, monogram,
    },
    work::{CheckState, IssueState},
};
use jiff::Timestamp;

/// How long one read stands while nothing says that it changed. Checks finish
/// and labels change without the pull request itself being touched.
const STANDS_FOR: Duration = Duration::from_secs(90);
/// How soon a read that failed, or left checks running, is asked for again.
const LOOKS_AGAIN: Duration = Duration::from_secs(10);

#[derive(Debug, Clone)]
pub enum Action {
    Loaded {
        generation: u64,
        /// Which read this answers; only the last one asked for counts.
        read: u64,
        result: Result<Arc<PullRequestActivity>, String>,
    },
    Retry,
    /// What a comment's text did, by the comment's ID.
    Text(String, github_markdown::Action),
    /// Shows why the Actions job of a check failed, or hides it.
    ShowLog(u64),
    /// Reads a job's log once more, which couldn't be.
    ReadLogAgain(u64),
    LogRead {
        generation: u64,
        job: u64,
        result: Result<Vec<FailedStep>, String>,
    },
    /// Has every run with jobs that failed run those again.
    Rerun,
    RerunAnswered {
        generation: u64,
        /// The pull request it was asked for, which may have been left.
        number: u64,
        run: u64,
        result: Result<(), failed_check::NotAsked>,
    },
}

impl Action {
    /// Whether this only brings what was already asked for.
    pub fn is_completion(&self) -> bool {
        match self {
            Self::Loaded { .. } | Self::LogRead { .. } | Self::RerunAnswered { .. } => true,
            Self::Text(_, action) => action.is_completion(),
            Self::Retry | Self::ShowLog(_) | Self::ReadLogAgain(_) | Self::Rerun => false,
        }
    }

    /// What to say of the jobs this answer didn't have run again, and of which
    /// pull request, away from it.
    pub(super) fn refused(&self) -> Option<(u64, String)> {
        match self {
            Self::RerunAnswered {
                number,
                result: Err(why),
                ..
            } => Some((*number, why.said().to_owned())),
            _ => None,
        }
    }
}

#[derive(Default)]
pub(super) struct Activity {
    pub(super) read: Option<Arc<PullRequestActivity>>,
    /// What the conversation shows of it, oldest first.
    rows: Vec<Row>,
    /// Where the discussions of the changes come among them: after how many
    /// rows, and which of the conversation's threads.
    threads: Vec<(usize, usize)>,
    /// Its checks, those most in need of attention first.
    checks: Vec<Check>,
    summary: Option<ChecksSummary>,
    /// The comments' texts, by the comments' IDs.
    texts: HashMap<String, Article>,
    asked: u64,
    loading: bool,
    /// When the last read was asked for, and the last that succeeded.
    asked_at: Option<Instant>,
    read_from: Option<Instant>,
    pub(super) failed: Option<String>,
    /// Whether the conversation is to go to its end once the next read is
    /// in it, since the person just added to it.
    follow: bool,
    /// Why jobs failed, by the job, of those that were looked at.
    logs: HashMap<u64, failed_check::Log>,
    /// The Actions runs asked to run again, by the run.
    reruns: HashMap<u64, failed_check::Rerun>,
}

struct Check {
    state: Option<CheckState>,
    name: String,
    took: Option<String>,
    link: Url,
    /// The Actions run and job of this repository it is, which GitHub has a
    /// log of.
    run_and_job: Option<(u64, u64)>,
}

#[derive(Debug, PartialEq)]
pub(super) enum Row {
    /// A comment, or a review that says something.
    Said {
        id: String,
        by: String,
        at: Option<Timestamp>,
        /// What the review answered, unless it is a plain comment.
        answer: Option<Answer>,
        url: Option<Url>,
    },
    /// Anything else, in a line.
    Did {
        icon: Icon,
        by: String,
        did: String,
        at: Option<Timestamp>,
        url: Option<Url>,
        /// It is a review, whose comments on the changes follow it.
        review: bool,
    },
}

impl Row {
    /// Whether it is `by`'s review, submitted at `at` or later.
    fn reviewed_since(&self, by: &str, at: Option<Timestamp>) -> bool {
        let (who, when) = match self {
            Self::Said {
                by,
                at,
                answer: Some(_),
                ..
            }
            | Self::Did {
                by,
                at,
                review: true,
                ..
            } => (by, *at),
            _ => return false,
        };
        who == by && when >= at
    }

    const fn at(&self) -> Option<Timestamp> {
        match self {
            Self::Said { at, .. } | Self::Did { at, .. } => *at,
        }
    }
}

/// After how many of `rows` each of `threads` comes, in order: with the review
/// it was written in, which is submitted after it, or else by its time. One
/// that only waits to be submitted isn't among them.
fn placed(rows: &[Row], threads: &[PullRequestReviewThread]) -> Vec<(usize, usize)> {
    let mut placed: Vec<(usize, usize)> = threads
        .iter()
        .enumerate()
        .filter_map(|(index, thread)| {
            let first = thread
                .comments
                .first()
                .filter(|first| !first.is_pending())?;
            let by = someone(first.author.as_ref().map(|author| &author.login));
            let at = first.created_at.parse().ok();
            let after = rows
                .iter()
                .position(|row| row.reviewed_since(&by, at))
                .or_else(|| rows.iter().rposition(|row| row.at() <= at))
                .map_or(0, |row| row + 1);
            Some((after, index))
        })
        .collect();
    placed.sort_unstable();
    placed
}

pub(super) fn someone(login: Option<&String>) -> String {
    login.map_or_else(|| "Deleted account".to_owned(), Clone::clone)
}

pub(super) fn counted(count: usize, one: &str, many: &str) -> String {
    if count == 1 {
        format!("1 {one}")
    } else {
        format!("{count} {many}")
    }
}

/// The space beside what was said, where the face of who said it is.
pub(super) const GUTTER: f32 = MONOGRAM + space::S;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Answer {
    Approved,
    Changes,
    Dismissed,
    Commented,
}

impl Answer {
    fn of(state: &str) -> Self {
        match state {
            "APPROVED" => Self::Approved,
            "CHANGES_REQUESTED" => Self::Changes,
            "DISMISSED" => Self::Dismissed,
            _ => Self::Commented,
        }
    }

    /// As a verb.
    const fn did(self) -> &'static str {
        match self {
            Self::Approved => "approved",
            Self::Changes => "asked for changes",
            Self::Dismissed => "gave a review since dismissed",
            Self::Commented => "reviewed",
        }
    }

    /// Beside who gave it. Only one that still counts has a colour.
    fn view<'a>(self) -> Element<'a, super::Action> {
        match self {
            Self::Approved => badge("Approved", design::Tone::Themed(design::success_color)),
            Self::Changes => badge(
                "Asked for changes",
                design::Tone::Themed(design::destructive_color),
            ),
            Self::Dismissed => quiet_caption("review dismissed"),
            Self::Commented => quiet_caption("reviewed"),
        }
    }
}

/// The conversation as it is shown: neighbouring commits by one person are one
/// line, as are neighbouring reviews that only comment on the changes, and a
/// merge isn't followed by the closing it brings. `of` is what it happened to.
pub(super) fn rows(entries: &[ActivityEntry], of: ReferenceKind) -> Vec<Row> {
    let (closed, reopened) = match of {
        ReferenceKind::Issue => (Icon::CompletedIssue, Icon::Issue),
        _ => (Icon::ClosedPullRequest, Icon::PullRequest),
    };
    let mut rows: Vec<Row> = Vec::with_capacity(entries.len());
    let mut entries = entries.iter().peekable();
    let mut merged = false;
    while let Some(entry) = entries.next() {
        let by = someone(entry.by.as_ref());
        let mut at = entry.at.parse().ok();
        let mut link = None;
        let (icon, did) = match &entry.what {
            Happened::Commented {
                hidden: true, url, ..
            } => {
                link = Url::parse(url).ok();
                (Icon::Hide, "wrote a comment that was hidden".to_owned())
            }
            Happened::Commented { id, url, .. } => {
                rows.push(Row::Said {
                    id: id.clone(),
                    by,
                    at,
                    answer: None,
                    url: Url::parse(url).ok(),
                });
                continue;
            }
            Happened::Reviewed {
                id,
                state,
                body,
                url,
                hidden: false,
                ..
            } if !body.trim().is_empty() => {
                rows.push(Row::Said {
                    id: id.clone(),
                    by,
                    at,
                    answer: Some(Answer::of(&state.0)),
                    url: Url::parse(url).ok(),
                });
                continue;
            }
            Happened::Reviewed {
                state,
                url,
                comments,
                ..
            } => {
                link = Url::parse(url).ok();
                let mut comments = *comments;
                if state.0 == "COMMENTED" {
                    while let Some(next) = entries.next_if(|next| {
                        next.by == entry.by
                            && matches!(&next.what, Happened::Reviewed { state, body, .. }
                                if state.0 == "COMMENTED" && body.trim().is_empty())
                    }) {
                        if let Happened::Reviewed { comments: more, .. } = &next.what {
                            comments += more;
                        }
                        at = next.at.parse().ok();
                    }
                }
                let icon = match state.0.as_str() {
                    "APPROVED" => Icon::ReviewApproved,
                    "CHANGES_REQUESTED" => Icon::ReviewChanges,
                    _ => Icon::Comment,
                };
                let on_changes = counted(comments, "comment", "comments");
                let did = match (state.0.as_str(), comments) {
                    (state, 0) => Answer::of(state).did().to_owned(),
                    ("COMMENTED", _) => format!("left {on_changes} on the changes"),
                    (state, _) => format!(
                        "{}, with {on_changes} on the changes",
                        Answer::of(state).did()
                    ),
                };
                (icon, did)
            }
            Happened::Committed { headline, .. } => {
                let mut count = 1;
                while let Some(next) = entries.next_if(|next| {
                    next.by == entry.by && matches!(next.what, Happened::Committed { .. })
                }) {
                    count += 1;
                    at = next.at.parse().ok();
                }
                let did = if count == 1 {
                    format!("committed “{headline}”")
                } else {
                    format!("added {count} commits")
                };
                (Icon::Commit, did)
            }
            Happened::ForcePushed => {
                let mut count = 1;
                while let Some(next) = entries
                    .next_if(|next| next.by == entry.by && next.what == Happened::ForcePushed)
                {
                    count += 1;
                    at = next.at.parse().ok();
                }
                let did = if count == 1 {
                    "force-pushed".to_owned()
                } else {
                    format!("force-pushed {count} times")
                };
                (Icon::Push, did)
            }
            Happened::Merged { into } => {
                merged = true;
                (Icon::MergedPullRequest, format!("merged this into {into}"))
            }
            Happened::Closed { .. } if merged => continue,
            Happened::Closed { state } => (
                state.map_or(closed, |state| ReferenceState::Issue(state).icon()),
                match state {
                    Some(IssueState::Completed) => "closed this as completed",
                    Some(IssueState::NotPlanned) => "closed this as not planned",
                    Some(IssueState::Duplicate) => "closed this as a duplicate",
                    Some(IssueState::Open) | None => "closed this",
                }
                .to_owned(),
            ),
            Happened::Reopened => (reopened, "reopened this".to_owned()),
            Happened::Readied => (
                Icon::PullRequest,
                "marked this as ready for review".to_owned(),
            ),
            Happened::Drafted => (Icon::DraftPullRequest, "made this a draft".to_owned()),
            Happened::Requested { .. } => {
                let mut asked = Vec::new();
                let mut request = Some(entry);
                while let Some(Happened::Requested { reviewer }) =
                    request.map(|request| &request.what)
                {
                    let reviewer = reviewer.as_deref().unwrap_or("a team");
                    if !asked.contains(&reviewer) {
                        asked.push(reviewer);
                    }
                    request = entries.next_if(|next| {
                        next.by == entry.by && matches!(next.what, Happened::Requested { .. })
                    });
                }
                let did = format!("asked {} for a review", listed(&asked));
                (Icon::ReviewRequired, did)
            }
            Happened::Renamed { to } => (Icon::Rename, format!("renamed this to “{to}”")),
            Happened::Unknown => continue,
        };
        rows.push(Row::Did {
            icon,
            by,
            did,
            at,
            url: link,
            review: matches!(entry.what, Happened::Reviewed { .. }),
        });
    }
    rows
}

/// `a`, `a and b`, `a, b and c`.
pub(super) fn listed(names: &[&str]) -> String {
    match names {
        [] => String::new(),
        [one] => (*one).to_owned(),
        [first @ .., last] => format!("{} and {last}", first.join(", ")),
    }
}

/// Where the reviewers stand: `Approved by cat · Review asked of ben`. That one asked
/// for changes is said beside the pull request and in its conversation.
fn reviewers_said(reviewers: &[Reviewer]) -> Option<String> {
    let of = |answer| {
        let names: Vec<&str> = reviewers
            .iter()
            .filter(|reviewer| reviewer.answer == answer)
            .map(|reviewer| reviewer.name.as_deref().unwrap_or("a team"))
            .collect();
        (!names.is_empty()).then(|| listed(&names))
    };
    let said: Vec<String> = [
        of(ReviewerAnswer::Approved).map(|names| format!("Approved by {names}")),
        of(ReviewerAnswer::Waiting).map(|names| format!("Review asked of {names}")),
    ]
    .into_iter()
    .flatten()
    .collect();
    (!said.is_empty()).then(|| said.join(" · "))
}

/// How long a check ran, to the second under an hour: `48s`, `3m 5s`, `1h 2m`.
fn took(started: Option<&str>, completed: Option<&str>) -> Option<String> {
    let started: Timestamp = started?.parse().ok()?;
    let completed: Timestamp = completed?.parse().ok()?;
    let seconds = completed.as_second().checked_sub(started.as_second())?;
    // GitHub dates what never ran in the year 1.
    if !(0..30 * 24 * 3600).contains(&seconds) {
        return None;
    }
    Some(match (seconds / 3600, seconds / 60 % 60, seconds % 60) {
        (0, 0, seconds) => format!("{seconds}s"),
        (0, minutes, 0) => format!("{minutes}m"),
        (0, minutes, seconds) => format!("{minutes}m {seconds}s"),
        (hours, 0, _) => format!("{hours}h"),
        (hours, minutes, _) => format!("{hours}h {minutes}m"),
    })
}

fn checks(activity: &PullRequestActivity, repository: Option<&GitHubRepoKey>) -> Vec<Check> {
    let mut checks: Vec<Check> = activity
        .checks
        .iter()
        .map(|check| Check {
            state: check.work_state(),
            name: if check.workflow.is_empty() || check.workflow == check.name {
                check.name.clone()
            } else {
                format!("{} / {}", check.workflow, check.name)
            },
            took: (check.work_state() != Some(CheckState::Skipped))
                .then(|| took(check.started_at.as_deref(), check.completed_at.as_deref()))
                .flatten(),
            link: check.link.clone(),
            run_and_job: repository
                .filter(|repository| failed_check::is_of(&check.link, repository))
                .and_then(|_| check.run_and_job()),
        })
        .collect();
    // One in a state this build doesn't know comes last.
    checks.sort_by(|a, b| {
        (a.state.is_none(), a.state, &a.name).cmp(&(b.state.is_none(), b.state, &b.name))
    });
    checks
}

impl Check {
    /// Its row, which opens its page, or shows its `log` where that is known to
    /// be shown or not.
    fn view<'a>(&self, log: Option<(u64, bool)>) -> Element<'a, super::Action> {
        let state = self
            .state
            .map_or("unknown", crate::ui_controls::check_state_label);
        let mut row = list_row(None, self.name.clone())
            .name(match log {
                Some(_) => format!("Why the {} check failed", self.name),
                None => format!("Open the {} check, {state}", self.name),
            })
            .dense()
            .on_press(match log {
                Some((job, _)) => super::Action::Activity(Action::ShowLog(job)),
                None => super::Action::OpenUrl(self.link.clone()),
            });
        row = match self.state {
            Some(shown) => row.icon_element(crate::ui_controls::check_state_glyph(
                shown,
                state,
                design::COMPACT_ICON_SIZE,
            )),
            None => row,
        };
        if let Some(took) = &self.took {
            row = row.trailing(quiet_caption(took.clone()));
        }
        // One that opens in place says so.
        if let Some((_, open)) = log {
            let chevron = if open {
                Icon::ChevronDown
            } else {
                Icon::ChevronRight
            };
            let row = row.trailing(tinted(
                chevron,
                design::COMPACT_ICON_SIZE,
                design::muted_icon_color,
            ));
            return crate::interaction::expanded(row, open);
        }
        row.into()
    }
}

pub(super) fn quiet_caption<'a>(text: impl Into<Cow<'a, str>> + 'a) -> Element<'a, super::Action> {
    design::caption(text)
        .class(cosmic::theme::Text::Custom(design::muted_text))
        .into()
}

pub(super) fn when<'a>(
    calendar: &crate::ui_controls::Calendar,
    at: Option<Timestamp>,
) -> Option<Element<'a, super::Action>> {
    at.map(|at| crate::ui_controls::time_caption(calendar, at))
}

/// Produces a stable, unique `u64` key for a culled timeline entry.
pub(super) fn unique_timeline_key(
    used: &mut std::collections::HashSet<u64>,
    seed: impl std::hash::Hash,
    fallback_index: usize,
) -> u64 {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    seed.hash(&mut hasher);
    let mut key = hasher.finish();
    if !used.insert(key) {
        let mut salt = 0u64;
        loop {
            let mut hasher = DefaultHasher::new();
            (key, fallback_index, salt).hash(&mut hasher);
            key = hasher.finish();
            if used.insert(key) {
                break;
            }
            salt += 1;
        }
    }
    key
}

pub(super) fn tinted<'a>(
    icon: Icon,
    size: u16,
    tone: fn(&cosmic::Theme) -> iced::Color,
) -> Element<'a, super::Action> {
    widget::icon(icon.handle())
        .size(size)
        .class(cosmic::theme::Svg::Custom(std::rc::Rc::new(move |theme| {
            iced::widget::svg::Style {
                color: Some(tone(theme)),
            }
        })))
        .into()
}

/// The colour GitHub gives a label, as `d73a4a`.
fn label_color(hex: &str) -> Option<iced::Color> {
    let value = (hex.len() == 6)
        .then(|| u32::from_str_radix(hex, 16).ok())
        .flatten()?;
    let [_, red, green, blue] = value.to_be_bytes();
    Some(iced::Color::from_rgb8(red, green, blue))
}

impl Activity {
    /// Forgets the pull request it was about.
    pub(super) fn clear(&mut self) {
        // One still under way answers a read this no longer waits for.
        *self = Self {
            asked: self.asked,
            ..Self::default()
        };
    }

    pub(super) fn restyle(&mut self, theme: crate::settings::SyntaxTheme) {
        for text in self.texts.values_mut() {
            text.restyle(theme);
        }
    }

    pub(super) fn set_open(&mut self, open: bool) {
        for text in self.texts.values_mut() {
            text.set_open(open);
        }
    }

    /// Has the next look at the page read it again, whatever a read already
    /// under way answers.
    fn outdate(&mut self) {
        self.read_from = None;
        self.asked = self.asked.wrapping_add(1);
        self.loading = false;
    }

    /// Whether a read at `now` could say something new.
    fn is_due(&self, now: Instant) -> bool {
        let past = |since: Option<Instant>, wait| {
            since.is_none_or(|since| now.saturating_duration_since(since) >= wait)
        };
        if self.failed.is_some() {
            return past(self.asked_at, LOOKS_AGAIN);
        }
        let moves = self.awaits_rerun()
            || (self.checks.iter()).any(|check| check.state == Some(CheckState::Pending));
        past(self.read_from, if moves { LOOKS_AGAIN } else { STANDS_FOR })
    }

    fn adopt(&mut self, read: Arc<PullRequestActivity>, repository: Option<&GitHubRepoKey>) {
        self.rows = rows(&read.entries, ReferenceKind::PullRequest);
        self.checks = checks(&read, repository);
        self.forget_replaced_jobs();
        self.summary = ChecksSummary::of(self.checks.iter().filter_map(|check| check.state));
        self.read = Some(read);
    }
}

/// What the text of the comment `id` did.
fn text_action(id: String, action: github_markdown::Action) -> super::Action {
    super::Action::Activity(Action::Text(id, action))
}

/// Has the text of every comment among `entries` read into `texts`, and the
/// others forgotten. Links in them are of the repository and checkout `at`.
pub(super) fn read_texts(
    texts: &mut HashMap<String, Article>,
    entries: &[ActivityEntry],
    blank: impl Fn() -> Article,
    at: (&GitHubRepoKey, &Path),
    did: fn(String, github_markdown::Action) -> super::Action,
) -> ActionTask {
    let mut before = std::mem::take(texts);
    let mut reading = Vec::new();
    for entry in entries {
        let (Happened::Commented { id, body, .. } | Happened::Reviewed { id, body, .. }) =
            &entry.what
        else {
            continue;
        };
        let mut text = before.remove(id).unwrap_or_else(&blank);
        text.look_again();
        let shown = id.clone();
        reading.push(
            text.show(body, Some(at.0), at.1)
                .map(move |action| did(shown.clone(), action)),
        );
        texts.insert(id.clone(), text);
    }
    ActionTask::batch(reading)
}

impl State {
    /// Something was said or done, as a read of the review begun at `since`
    /// found. An activity read asked for since then says it too.
    pub(super) fn activity_touched(&mut self, since: Option<Instant>) -> ActionTask {
        if since.is_some_and(|since| self.activity.asked_at.is_some_and(|asked| asked >= since)) {
            return ActionTask::none();
        }
        self.activity.outdate();
        if self.shows_description() {
            // In place of one under way, which began before.
            self.load_activity()
        } else {
            ActionTask::none()
        }
    }

    /// Reads the activity again if that could say something new. While a file
    /// covers it, that waits until it is back.
    pub(super) fn refresh_activity(&mut self, asked_for: bool) -> ActionTask {
        if !self.shows_description() {
            if asked_for {
                self.activity.outdate();
            }
            return ActionTask::none();
        }
        let due = asked_for || self.activity.is_due(Instant::now());
        if due && !self.activity.loading {
            self.load_activity()
        } else {
            ActionTask::none()
        }
    }

    /// The person's comment was posted: the conversation shows it, once it
    /// is read again.
    pub(super) fn follow_comment(&mut self) -> ActionTask {
        self.activity.follow = true;
        let page = self.show_page(Page::Conversation);
        page.chain(self.show_latest())
    }

    pub(super) fn load_activity(&mut self) -> ActionTask {
        // Only the description's page shows it.
        let (Some(_), Some(target)) = (&self.description, &self.target) else {
            return ActionTask::none();
        };
        let Ok(key) = PullRequestKey::new(target.repository.clone(), target.pull_request.number)
        else {
            return ActionTask::none();
        };
        self.activity.asked = self.activity.asked.wrapping_add(1);
        self.activity.asked_at = Some(Instant::now());
        self.activity.loading = true;
        let read = self.activity.asked;
        let generation = self.generation;
        let api = Arc::clone(&self.api);
        let cancellation = self.cancellation.clone();
        ActionTask::perform(
            async move {
                let result = tokio::task::spawn_blocking(move || {
                    api.activity(&key, &cancellation)
                        .map(Arc::new)
                        .map_err(|error| error.reported_detail())
                })
                .await
                .unwrap_or_else(|error| Err(error.to_string()));
                super::Action::Activity(Action::Loaded {
                    generation,
                    read,
                    result,
                })
            },
            |action| action,
        )
    }

    pub(super) fn update_activity(&mut self, action: Action) -> ActionTask {
        match action {
            Action::Loaded {
                generation,
                read,
                result,
            } => {
                if generation != self.generation || read != self.activity.asked {
                    return ActionTask::none();
                }
                self.activity.loading = false;
                match result {
                    Ok(activity) => {
                        self.activity.failed = None;
                        self.activity.settle_reruns();
                        self.activity.read_from = self.activity.asked_at;
                        let first = self.activity.read.is_none();
                        let follow = std::mem::take(&mut self.activity.follow);
                        if self.activity.read.as_ref() != Some(&activity) {
                            let repository = self.target.as_ref().map(|target| &target.repository);
                            self.activity.adopt(activity, repository);
                            self.place_threads();
                        }
                        let texts = self.read_texts();
                        let log = if first {
                            self.show_only_failure()
                        } else {
                            ActionTask::none()
                        };
                        let texts = if follow {
                            texts.chain(self.show_latest())
                        } else {
                            texts
                        };
                        ActionTask::batch([texts, log])
                    }
                    Err(error) => {
                        self.activity.failed = Some(error);
                        ActionTask::none()
                    }
                }
            }
            Action::Retry => self.refresh_activity(true),
            Action::ShowLog(job) => self.show_log(job),
            Action::ReadLogAgain(job) => self.read_log(job),
            Action::LogRead {
                generation,
                job,
                result,
            } => self.log_read(generation, job, result),
            Action::Rerun => self.rerun_failed(),
            Action::RerunAnswered {
                generation,
                number,
                run,
                result,
            } => self.rerun_answered(generation, number, run, result),
            Action::Text(id, action) => {
                if let Some(link) = self
                    .activity
                    .texts
                    .get_mut(&id)
                    .and_then(|text| text.update(action))
                    && let Ok(url) = Url::parse(&link)
                {
                    self.effects.push(Effect::OpenUrl(url));
                }
                ActionTask::none()
            }
        }
    }

    /// Has the text of every comment shown read, and the others forgotten.
    fn read_texts(&mut self) -> ActionTask {
        let (Some(description), Some(target), Some(read)) =
            (&self.description, &self.target, &self.activity.read)
        else {
            return ActionTask::none();
        };
        read_texts(
            &mut self.activity.texts,
            &read.entries,
            || description.another(self.syntax_theme),
            (&target.repository, &target.worktree),
            text_action,
        )
    }

    /// Has the open pull request's activity be `activity`, its texts read at
    /// once, for tests that look at the result.
    #[cfg(any(test, feature = "test-support"))]
    pub fn show_activity_now(&mut self, activity: PullRequestActivity) {
        let repository = self.target.as_ref().map(|target| &target.repository);
        self.activity.adopt(Arc::new(activity), repository);
        self.place_threads();
        drop(self.read_texts());
        let Some(read) = &self.activity.read else {
            return;
        };
        for entry in &read.entries {
            if let Happened::Commented { id, body, .. } | Happened::Reviewed { id, body, .. } =
                &entry.what
                && let Some(text) = self.activity.texts.get_mut(id)
            {
                text.show_now(body, None);
            }
        }
    }

    /// How the checks stand, in the words that lead to their list, by the
    /// activity read or, until then, by what the review said of merging.
    pub(super) fn checks_mark(&self) -> Option<(Option<CheckState>, String)> {
        let of = |state: CheckState, count: usize| {
            let label = crate::ui_controls::check_state_label(state);
            let said = match state {
                CheckState::Passed | CheckState::Skipped => label.to_owned(),
                _ => format!("{count} {label}"),
            };
            (Some(state), said)
        };
        if self.activity.read.is_some() {
            let Some(summary) = &self.activity.summary else {
                return Some((None, "none".to_owned()));
            };
            let worst = Some(summary.worst);
            let count = self
                .activity
                .checks
                .iter()
                .filter(|check| check.state == worst);
            return Some(of(summary.worst, count.count()));
        }
        let standing = self.standing()?;
        let count = |of: fn(&Against) -> bool| standing.against.iter().filter(|it| of(it)).count();
        let failed = count(|it| matches!(it, Against::FailedCheck(_)));
        let running = count(|it| matches!(it, Against::RunningCheck(_)));
        if failed > 0 {
            Some(of(CheckState::Failed, failed))
        } else if standing.against.contains(&Against::Checks) {
            Some((
                Some(CheckState::Failed),
                crate::ui_controls::check_state_label(CheckState::Failed).to_owned(),
            ))
        } else if running > 0 {
            Some(of(CheckState::Pending, running))
        } else {
            standing.without_checks.then(|| (None, "none".to_owned()))
        }
    }

    /// Whether nothing failed as far as the checks were read, which may say so
    /// before the review does, as when they run again.
    pub(super) fn no_check_fails(&self) -> bool {
        let fails = |check: &Check| {
            matches!(
                check.state,
                Some(CheckState::Failed | CheckState::Cancelled)
            )
        };
        self.activity.read.is_some() && !self.activity.checks.iter().any(fails)
    }

    /// How many comments and reviews with something to say there are.
    pub(super) fn comment_count(&self) -> usize {
        let said = |row: &&Row| matches!(row, Row::Said { .. });
        let on_changes: usize = (self.activity.threads.iter())
            .filter_map(|(_, thread)| self.review_thread(*thread))
            .map(|thread| thread.comments.iter().filter(|it| !it.is_pending()).count())
            .sum();
        self.activity.rows.iter().filter(said).count() + on_changes
    }

    /// Puts the discussions of the changes among what was said and done, to be
    /// called when either was read.
    pub(super) fn place_threads(&mut self) {
        self.activity.threads = placed(&self.activity.rows, self.review_threads());
    }

    /// Who has it, how it is labelled and what it closes.
    pub(super) fn facts(&self) -> Element<'static, super::Action> {
        let body = self
            .target
            .as_ref()
            .and_then(|target| target.pull_request.body.as_deref());
        facts(self.activity.read.as_deref(), body.unwrap_or_default())
    }

    /// What a page says in place of what isn't read yet, couldn't be, or
    /// isn't there: `none`.
    fn unread(&self, icon: Icon, none: &'static str) -> Element<'_, super::Action> {
        let activity = &self.activity;
        let said = crate::ui_controls::placeholder;
        let page = match &activity.failed {
            _ if activity.read.is_some() => said(none).icon(icon),
            Some(error) => said("Couldn’t read this from GitHub")
                .icon(icon)
                .detail(error.as_str())
                .action(
                    crate::ui_controls::button::secondary("Try again")
                        .instead("Trying…", activity.loading)
                        .on_press_maybe(
                            (!activity.loading).then_some(super::Action::Activity(Action::Retry)),
                        ),
                ),
            None => said("Loading…").icon(icon),
        };
        widget::container(page.height(Length::Shrink))
            .center_x(Length::Fill)
            .padding([space::XL, 0.0])
            .into()
    }

    /// Every check, those most in need of attention first.
    pub(super) fn checks_page(&self) -> Element<'_, super::Action> {
        let activity = &self.activity;
        let ask = self.can_ask_about_failure().then(|| {
            crate::interaction::tooltip(
                crate::ui_controls::button::secondary("Ask an agent")
                    .on_press(self.review_action(discussion_ui::Action::AskAboutChecks)),
                "Puts the failed checks in a chat, where you send it",
            )
        });
        let Some(read) = activity
            .read
            .as_ref()
            .filter(|read| !activity.checks.is_empty() || read.unlisted_checks > 0)
        else {
            let unread = self.unread(Icon::Check, "No checks");
            // The review itself may know what failed.
            let ask = ask.filter(|_| activity.failed.is_some());
            return widget::column::with_capacity(2)
                .push(unread)
                .push_maybe(ask)
                .align_x(Alignment::Center)
                .into();
        };
        // None of those listed says how it stands.
        let summary = activity
            .summary
            .as_ref()
            .map_or("", |summary| summary.label.as_str());
        let head = widget::row::with_capacity(3)
            .push(widget::container(quiet_caption(summary)).width(Length::Fill))
            .push_maybe(self.rerun_control())
            .push_maybe(ask)
            .spacing(space::S)
            .align_y(Alignment::Center)
            .padding([0.0, space::S]);
        let mut page = widget::column::with_capacity(3)
            .push(head)
            .push_maybe(self.rerun_refused())
            .push(widget::column::with_children(
                activity.checks.iter().map(|check| self.check_view(check)),
            ))
            .spacing(space::S);
        if read.unlisted_checks > 0
            && let Some(target) = &self.target
            && let Ok(all) = Url::parse(&format!("{}/checks", target.pull_request.url))
        {
            page = page.push(
                list_row(
                    Some(Icon::PopOut),
                    format!("{} more on GitHub", read.unlisted_checks),
                )
                .name("Open every check on GitHub")
                .dense()
                .on_press(super::Action::OpenUrl(all)),
            );
        }
        page.into()
    }

    /// What was said and done, oldest first, `width` wide.
    pub(super) fn timeline(&self, width: f32) -> Element<'_, super::Action> {
        let activity = &self.activity;
        let Some(read) = activity.read.as_ref().filter(|_| !activity.rows.is_empty()) else {
            return self.unread(Icon::Comment, "No comments yet");
        };
        enum TimelineEntry {
            Earlier,
            Row(usize),
            Thread(usize),
        }
        let capacity = usize::from(read.earlier && self.target.is_some())
            + activity.rows.len()
            + activity.threads.len();
        let mut entries = Vec::with_capacity(capacity);
        let mut keys = Vec::with_capacity(capacity);
        let mut used = std::collections::HashSet::with_capacity(capacity);
        if read.earlier && self.target.is_some() {
            entries.push(TimelineEntry::Earlier);
            keys.push(unique_timeline_key(&mut used, (0u8,), 0));
        }
        let mut threads = activity.threads.iter().peekable();
        for shown in 0..=activity.rows.len() {
            if let Some(row_index) = shown.checked_sub(1).filter(|&i| i < activity.rows.len()) {
                entries.push(TimelineEntry::Row(row_index));
                keys.push(match &activity.rows[row_index] {
                    Row::Said { id, .. } if !id.is_empty() => {
                        unique_timeline_key(&mut used, (1u8, id.as_str()), row_index)
                    }
                    _ => unique_timeline_key(&mut used, (2u8, row_index), row_index),
                });
            }
            while let Some((_, thread_index)) = threads.next_if(|(after, _)| *after <= shown) {
                if let Some(thread) = self.review_thread(*thread_index) {
                    entries.push(TimelineEntry::Thread(*thread_index));
                    keys.push(unique_timeline_key(
                        &mut used,
                        (3u8, thread.id.as_str()),
                        *thread_index,
                    ));
                }
            }
        }
        let calendar = crate::ui_controls::Calendar::now();
        crate::ui_controls::culled_column(keys, move |at| match entries[at] {
            TimelineEntry::Earlier => {
                let url = self
                    .target
                    .as_ref()
                    .expect("target present for earlier link")
                    .pull_request
                    .url
                    .clone();
                crate::ui_controls::button::quiet("Earlier activity on GitHub")
                    .on_press(super::Action::OpenUrl(url))
                    .into()
            }
            TimelineEntry::Row(row) => conversation_row(
                &activity.rows[row],
                &activity.texts,
                width,
                &calendar,
                text_action,
            ),
            TimelineEntry::Thread(thread) => self
                .review_thread(thread)
                .map(|thread| self.thread_among_what_was_said(thread, &calendar))
                .unwrap_or_else(|| widget::Space::new().height(0).into()),
        })
        .spacing(space::M)
        .estimate(96.0)
        .section(0.0)
        .into()
    }

    /// Who is to look at it, and how it is filed, a group for each. While it
    /// is read, an empty group keeps the page as wide as it will be.
    pub(super) fn details(&self) -> Option<Element<'static, super::Action>> {
        let Some(read) = self.activity.read.as_deref() else {
            return (self.activity.failed.is_none()).then(|| widget::Space::new().into());
        };
        let reviewers = read.reviewers.iter().map(|reviewer| {
            let (icon, tone, said): (_, fn(&cosmic::Theme) -> iced::Color, _) =
                match reviewer.answer {
                    ReviewerAnswer::Approved => {
                        (Icon::ReviewApproved, design::success_color, "Approved")
                    }
                    ReviewerAnswer::ChangesRequested => (
                        Icon::ReviewChanges,
                        design::destructive_color,
                        "Asked for changes",
                    ),
                    ReviewerAnswer::Waiting => (
                        Icon::Pending,
                        design::muted_icon_color,
                        "Hasn’t reviewed yet",
                    ),
                    _ => (Icon::Comment, design::muted_icon_color, "Reviewed"),
                };
            let name = reviewer.name.clone().unwrap_or_else(|| "A team".to_owned());
            crate::interaction::tooltip(
                widget::row::with_capacity(2)
                    .push(tinted(icon, design::COMPACT_ICON_SIZE, tone))
                    .push(crate::ui_controls::FadeText::caption(name).width(Length::Fill))
                    .spacing(space::S)
                    .align_y(Alignment::Center),
                said,
            )
        });
        page_header::details(vec![
            ("Reviewers", reviewers.collect()),
            ("Assignees", names(&read.assignees)),
            ("Labels", label_views(&read.labels).collect()),
            ("Milestone", names(read.milestone.as_slice())),
            (
                "Closes when merged",
                read.closes
                    .iter()
                    .map(|issue| {
                        let title = format!("#{} {}", issue.number, issue.title);
                        closes_view(issue, quiet_caption(title))
                    })
                    .collect(),
            ),
        ])
    }
}

/// `names`, a line each.
pub(super) fn names(names: &[String]) -> Vec<Element<'static, super::Action>> {
    names
        .iter()
        .map(|name| {
            crate::ui_controls::FadeText::caption(name.clone())
                .width(Length::Fill)
                .into()
        })
        .collect()
}

/// `row`, with the text it says from `texts`, whose actions `did_in` carries.
pub(super) fn conversation_row<'a>(
    row: &'a Row,
    texts: &'a HashMap<String, Article>,
    width: f32,
    calendar: &crate::ui_controls::Calendar,
    did_in: fn(String, github_markdown::Action) -> super::Action,
) -> Element<'a, super::Action> {
    match row {
        Row::Said {
            id,
            by,
            at,
            answer,
            url,
        } => {
            let said = texts.get(id);
            let unseen = said.and_then(|text| {
                if text.leaves_out() {
                    Some("Parts written in HTML aren't shown.")
                } else {
                    text.is_blank().then_some("No visible text")
                }
            });
            let unseen =
                unseen.map(|said| widget::container(quiet_caption(said)).padding([0.0, space::S]));
            let text = said.filter(|text| !text.is_blank()).map(|text| {
                text.view(width - GUTTER - 2.0 * space::XS)
                    .map(move |action| did_in(id.clone(), action))
            });
            let head = widget::row::with_capacity(4)
                .push(design::heading(by.as_str()))
                .push_maybe(answer.map(Answer::view))
                .push(widget::Space::new().width(Length::Fill))
                .push_maybe(when(calendar, *at).map(|at| {
                    match url {
                        // Its time leads to it, as on GitHub.
                        Some(url) => widget::button::custom(at)
                            .class(crate::sidebar::sidebar_button_style(false))
                            .name(format!("Open what {by} said on GitHub"))
                            .padding(0)
                            .on_press(super::Action::OpenUrl(url.clone()))
                            .into(),
                        None => at,
                    }
                }))
                .spacing(space::S)
                .align_y(Alignment::Center)
                .padding([0.0, space::S]);
            let card = widget::container(
                widget::column::with_capacity(3)
                    .push(head)
                    .push_maybe(text)
                    .push_maybe(unseen)
                    .spacing(space::XS)
                    .width(Length::Fill),
            )
            .padding([space::S, space::XS])
            .width(Length::Fill)
            .class(design::surface(
                Some(design::raised),
                [design::RADIUS_M; 4],
                false,
            ));
            widget::row::with_capacity(2)
                .push(widget::container(monogram(by)).padding(Padding::ZERO.top(space::XS)))
                .push(card)
                .spacing(space::S)
                .into()
        }
        Row::Did {
            icon,
            by,
            did,
            at,
            url,
            review: _,
        } => {
            let line = widget::row::with_capacity(3)
                .push(
                    widget::container(tinted(
                        *icon,
                        design::COMPACT_ICON_SIZE,
                        design::muted_icon_color,
                    ))
                    .center_x(Length::Fixed(MONOGRAM)),
                )
                .push(
                    design::caption(format!("{by} {did}"))
                        .class(cosmic::theme::Text::Custom(design::muted_text))
                        .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                        .width(Length::Fill),
                )
                .push_maybe(when(calendar, *at))
                .spacing(space::S)
                .align_y(Alignment::Center);
            match url {
                Some(url) => widget::button::custom(line)
                    .class(crate::sidebar::sidebar_button_style(false))
                    .name(format!("{by} {did}. Open on GitHub"))
                    .padding(Padding::from([space::XXS, space::S + space::XS]).left(0.0))
                    .width(Length::Fill)
                    .on_press(super::Action::OpenUrl(url.clone()))
                    .into(),
                None => widget::container(line)
                    .padding(Padding::from([space::XXS, space::S + space::XS]).left(0.0))
                    .into(),
            }
        }
    }
}

/// Who has it, how it is labelled and what it closes besides what `body` says,
/// in one quiet line, or more where it is narrow. As high while it is read, so
/// that the text beneath stays where it is.
fn facts(read: Option<&PullRequestActivity>, body: &str) -> Element<'static, super::Action> {
    let mut facts: Vec<Element<'static, super::Action>> = Vec::new();
    if let Some(read) = read {
        facts.extend(label_views(&read.labels));
        let mut said = Vec::new();
        if !read.assignees.is_empty() {
            let names: Vec<&str> = read.assignees.iter().map(String::as_str).collect();
            said.push(format!("Assigned to {}", listed(&names)));
        }
        said.extend(reviewers_said(&read.reviewers));
        said.extend(
            read.milestone
                .as_ref()
                .map(|milestone| format!("Milestone {milestone}")),
        );
        facts.extend(said.into_iter().map(quiet_caption));
        let unsaid = read
            .closes
            .iter()
            .filter(|issue| !names_issue(body, issue.number));
        facts.extend(
            unsaid.map(|issue| {
                closes_view(issue, quiet_caption(format!("Closes #{}", issue.number)))
            }),
        );
    }
    if facts.is_empty() {
        facts.push(quiet_caption(" "));
    }
    widget::container(
        widget::row::with_children(facts)
            .spacing(space::M)
            .align_y(Alignment::Center)
            .wrap(),
    )
    .padding([0.0, space::S])
    .into()
}

/// Whether `body` names the issue `number`, as `#41` or by its address.
fn names_issue(body: &str, number: u64) -> bool {
    [format!("#{number}"), format!("/issues/{number}")]
        .iter()
        .any(|name| {
            body.match_indices(name.as_str()).any(|(at, _)| {
                !body[at + name.len()..].starts_with(|next: char| next.is_ascii_digit())
            })
        })
}

/// An issue that merging it closes, as `said`, which opens it.
fn closes_view(
    issue: &Issue,
    said: Element<'static, super::Action>,
) -> Element<'static, super::Action> {
    let shown: Element<'static, super::Action> = match Url::parse(&issue.url) {
        Ok(url) => widget::button::custom(said)
            .class(crate::sidebar::sidebar_button_style(false))
            .name(format!("Closes #{}: {}", issue.number, issue.title))
            .padding(0)
            .on_press(super::Action::OpenUrl(url))
            .into(),
        Err(_) => said,
    };
    crate::interaction::tooltip(shown, issue.title.clone())
}

/// Each label with its colour, as quiet as what is said beside it.
pub(super) fn label_views(
    labels: &[GitHubLabel],
) -> impl Iterator<Item = Element<'static, super::Action>> + use<'_> {
    labels.iter().map(|label| {
        let color = label_color(&label.color);
        let dot = widget::container(widget::Space::new().width(8.0).height(8.0)).class(
            cosmic::theme::Container::custom(move |theme| widget::container::Style {
                background: Some(
                    color
                        .unwrap_or_else(|| design::muted_icon_color(theme))
                        .into(),
                ),
                border: iced::Border {
                    radius: 4.0.into(),
                    ..Default::default()
                },
                ..Default::default()
            }),
        );
        let shown = widget::row::with_capacity(2)
            .push(dot)
            .push(quiet_caption(label.name.clone()))
            .spacing(space::XS)
            .align_y(Alignment::Center);
        match label.description.clone().filter(|said| !said.is_empty()) {
            Some(description) => crate::interaction::tooltip(shown, description),
            None => shown.into(),
        }
    })
}

#[cfg(test)]
pub(super) mod tests {
    use super::{super::test_support, *};
    use crate::github::RemoteValue;

    fn did(by: &str, what: Happened) -> ActivityEntry {
        ActivityEntry {
            by: Some(by.into()),
            at: "2026-10-13T00:00:00Z".into(),
            what,
        }
    }

    fn reviewed(state: &str, body: &str, comments: usize) -> Happened {
        Happened::Reviewed {
            id: format!("PRR_{state}_{comments}"),
            state: RemoteValue(state.into()),
            body: body.into(),
            url: "https://github.com/o/r/pull/1".into(),
            comments,
            hidden: false,
        }
    }

    fn commit() -> Happened {
        Happened::Committed {
            oid: "a".repeat(40),
            headline: "fix it".into(),
        }
    }

    #[test]
    fn neighbouring_activity_of_one_person_is_one_line() {
        let said = rows(
            &[
                did("ann", commit()),
                did("ann", commit()),
                did("ben", commit()),
                did("cat", reviewed("COMMENTED", "", 1)),
                did("cat", reviewed("COMMENTED", " ", 2)),
                did("cat", reviewed("COMMENTED", "Read this first", 1)),
                did("cat", reviewed("APPROVED", "", 0)),
                did(
                    "ann",
                    Happened::Requested {
                        reviewer: Some("dan".into()),
                    },
                ),
                did("ann", Happened::Requested { reviewer: None }),
                did(
                    "ann",
                    Happened::Merged {
                        into: "main".into(),
                    },
                ),
                did("ann", Happened::Closed { state: None }),
            ],
            ReferenceKind::PullRequest,
        )
        .into_iter()
        .map(|row| match row {
            Row::Did { by, did, .. } => format!("{by} {did}"),
            Row::Said { by, answer, .. } => {
                format!("{by}: {}", answer.map_or("", Answer::did))
            }
        })
        .collect::<Vec<_>>();
        assert_eq!(
            said,
            [
                "ann added 2 commits",
                "ben committed “fix it”",
                "cat left 3 comments on the changes",
                "cat: reviewed",
                "cat approved",
                "ann asked dan and a team for a review",
                "ann merged this into main",
            ]
        );
    }

    pub(in crate::pull_request_review) fn nothing_said() -> PullRequestActivity {
        PullRequestActivity {
            head_oid: "a".repeat(40),
            labels: Vec::new(),
            assignees: Vec::new(),
            milestone: None,
            reviewers: Vec::new(),
            closes: Vec::new(),
            checks: Vec::new(),
            unlisted_checks: 0,
            entries: Vec::new(),
            earlier: false,
        }
    }

    #[test]
    fn what_a_file_covers_is_read_once_it_is_back() {
        let (state, _) = test_support::state();
        let mut state = state.with_descriptions(true);
        state.target = Some(test_support::target(7));
        state.show_activity_now(nothing_said());
        state.activity.read_from = Some(Instant::now());
        state.selected = Some(RepoPath::parse("a.rs").unwrap());
        drop(state.refresh_activity(true));
        drop(state.activity_touched(None));
        assert!(!state.activity.loading);
        // One already under way began before what it is outdated by.
        state.activity.loading = true;
        let read = state.activity.asked;
        drop(state.activity_touched(None));
        let late = Action::Loaded {
            generation: state.generation,
            read,
            result: Ok(Arc::new(nothing_said())),
        };
        drop(state.update(super::super::Action::Activity(late)));
        assert!(state.activity.read_from.is_none());

        drop(state.update(super::super::Action::ShowDescription(7)));
        assert!(state.selected.is_none() && state.activity.loading);
    }

    #[test]
    fn a_read_asked_for_with_the_review_is_not_asked_for_twice() {
        let (state, _) = test_support::state();
        let mut state = state.with_descriptions(true);
        state.target = Some(test_support::target(7));
        let began = Instant::now();
        drop(state.refresh_activity(true));
        let asked = state.activity.asked;
        drop(state.activity_touched(Some(began)));
        assert_eq!(state.activity.asked, asked);
        // One from before may not say it.
        drop(state.activity_touched(Some(Instant::now() + Duration::from_secs(1))));
        assert_ne!(state.activity.asked, asked);
    }

    #[test]
    fn a_posted_comment_leads_to_the_conversation_as_does_another_pull_request() {
        let (state, _) = test_support::state();
        let mut state = state.with_descriptions(true);
        drop(state.update(super::super::Action::Open(test_support::target(1))));
        state.show_activity_now(PullRequestActivity {
            entries: vec![did("ann", commit())],
            ..nothing_said()
        });
        drop(state.update(super::super::Action::ShowPage(2, Page::Checks)));
        assert_eq!(
            state.shown_page(),
            Page::Conversation,
            "asked of another one"
        );
        drop(state.update(super::super::Action::ShowPage(1, Page::Checks)));
        assert_eq!(state.shown_page(), Page::Checks);
        assert!(state.sections_open().is_none(), "no description is shown");

        drop(state.follow_comment());
        assert_eq!(state.shown_page(), Page::Conversation);
        let reads = |state: &mut State| {
            drop(state.load_activity());
            let read = Action::Loaded {
                generation: state.generation,
                read: state.activity.asked,
                result: Ok(Arc::new(nothing_said())),
            };
            state.update_activity(read).units()
        };
        assert_eq!(reads(&mut state), 1, "it goes to what was posted");
        assert_eq!(reads(&mut state), 0, "and stays where it is read");
        drop(state.update(super::super::Action::ShowPage(1, Page::Checks)));
        drop(state.update(super::super::Action::Open(test_support::target(2))));
        assert_eq!(state.shown_page(), Page::Conversation);
    }

    #[test]
    fn a_page_says_when_there_is_nothing_or_it_could_not_be_read() {
        let (state, _) = test_support::state();
        let mut state = state.with_descriptions(true);
        state.target = Some(test_support::target(1));
        let texts = super::super::tests::element_texts;
        assert_eq!(texts(state.checks_page()), ["Loading…"]);
        assert_eq!(state.checks_mark(), None);
        state.activity.failed = Some("offline".into());
        assert!(texts(state.timeline(600.0)).contains(&"offline".to_owned()));
        state.show_activity_now(nothing_said());
        assert_eq!(texts(state.checks_page()), ["No checks"]);
        assert_eq!(texts(state.timeline(600.0)), ["No comments yet"]);
        assert_eq!(state.checks_mark(), Some((None, "none".to_owned())));
    }

    #[test]
    fn a_discussion_of_the_changes_follows_the_review_it_was_written_in() {
        let mut state = test_support::state().0.with_descriptions(false);
        drop(state.update(super::super::Action::Open(test_support::target(1))));
        test_support::finish_load(
            &mut state,
            test_support::loaded(
                vec![test_support::entry(
                    "file.rs",
                    crate::repository::ChangeKind::Modified,
                )],
                Vec::new(),
            ),
        );
        let at = |by: &str, minute: u64, what| ActivityEntry {
            at: format!("2026-10-14T10:{minute:02}:00Z"),
            ..did(by, what)
        };
        let said = |by: &str, minute: u64, body: &str| {
            let comment: crate::github::PullRequestComment =
                serde_json::from_value(serde_json::json!({
                    "id": null, "author": {"login": by}, "body": body,
                    "createdAt": format!("2026-10-14T10:{minute:02}:00Z"),
                    "url": "https://github.com/o/r/pull/1#discussion_r1",
                }))
                .unwrap();
            comment
        };
        let thread = |id: &str, path: &str, comments| PullRequestReviewThread {
            id: id.into(),
            path: path.into(),
            line: Some(7),
            start_line: None,
            side: crate::github::ReviewDiffSide::Right,
            start_side: None,
            outdated: false,
            resolved: id == "settled",
            collapsed: false,
            viewer_can_resolve: true,
            viewer_can_unresolve: true,
            comments,
            truncated: false,
        };
        let mut waiting = said("me", 3, "Not yet");
        waiting.comment_state = Some(RemoteValue("PENDING".into()));
        state.discussion.conversation = Some(Arc::new(crate::github::PullRequestConversation {
            threads: vec![
                thread(
                    "open",
                    "file.rs",
                    vec![said("cat", 2, "Why?"), said("ann", 8, "So.")],
                ),
                thread("settled", "gone.rs", vec![said("cat", 3, "Typo")]),
                thread("mine", "file.rs", vec![waiting]),
            ],
            ..Default::default()
        }));
        state.show_activity_now(PullRequestActivity {
            entries: vec![
                at("ann", 1, commit()),
                at("ben", 4, reviewed("COMMENTED", "Hm.", 0)),
                at("cat", 5, reviewed("CHANGES_REQUESTED", "", 2)),
                at("ann", 9, Happened::ForcePushed),
            ],
            ..nothing_said()
        });
        assert_eq!(state.activity.threads, [(3, 0), (3, 1)]);
        assert_eq!(state.comment_count(), 4);
        let shown = super::super::tests::element_texts(state.timeline(600.0));
        let of = |text: &str| shown.iter().position(|shown| shown == text);
        assert!(
            of("file.rs:7").is_some() && of("file.rs:7") < of("Why?"),
            "{shown:?}"
        );
        assert!(of("Why?") < of("So.") && of("So.") < of("ann force-pushed"));
        assert!(of("Resolved · 1 comment").is_some() && of("Typo").is_none());
        assert_eq!(of("Not yet"), None);

        let mut show = |id: &str| {
            drop(state.take_effects());
            drop(state.update_discussion(discussion_ui::Action::ShowThread(id.into())));
            state.take_effects()
        };
        let effects = show("open");
        assert!(
            matches!(effects.first(), Some(Effect::OpenFile { .. })),
            "{effects:?}"
        );
        assert!(matches!(
            effects.last(),
            Some(Effect::RevealLineDiscussion { line: 7, .. })
        ));
        assert!(
            matches!(&show("settled")[..], [Effect::OpenUrl(_)]),
            "its file isn't changed"
        );
    }

    #[test]
    fn a_check_says_how_long_it_took() {
        let took = |to| took(Some("2026-10-13T00:00:00Z"), Some(to));
        assert_eq!(took("2026-10-13T00:00:48Z").as_deref(), Some("48s"));
        assert_eq!(took("2026-10-13T00:03:05Z").as_deref(), Some("3m 5s"));
        assert_eq!(took("2026-10-13T01:02:05Z").as_deref(), Some("1h 2m"));
        // GitHub's date for one that never finished.
        assert_eq!(took("0001-01-01T00:00:00Z"), None);
    }

    #[test]
    fn reviewers_who_approved_come_before_those_still_asked() {
        let reviewer = |name: &str, answer| Reviewer {
            name: Some(name.into()),
            answer,
        };
        assert_eq!(
            reviewers_said(&[
                reviewer("ben", ReviewerAnswer::Waiting),
                Reviewer {
                    name: None,
                    answer: ReviewerAnswer::Waiting
                },
                reviewer("cat", ReviewerAnswer::Approved),
                reviewer("dan", ReviewerAnswer::ChangesRequested),
            ])
            .as_deref(),
            Some("Approved by cat · Review asked of ben and a team")
        );
        assert_eq!(reviewers_said(&[]), None);
    }

    #[test]
    fn an_issue_the_description_names_is_not_said_again() {
        assert!(names_issue("Closes #41.", 41));
        assert!(names_issue("See https://github.com/o/r/issues/41", 41));
        assert!(!names_issue("Closes #412", 41));
        assert!(!names_issue("", 41));
    }

    #[test]
    fn long_timeline_only_mounts_visible_window() {
        let mut state = test_support::state().0.with_descriptions(false);
        drop(state.update(super::super::Action::Open(test_support::target(1))));
        let entries: Vec<ActivityEntry> = (0..100)
            .map(|index| ActivityEntry {
                at: format!("2026-10-14T10:{:02}:{:02}Z", index / 60, index % 60),
                ..did(
                    "ann",
                    Happened::Commented {
                        id: format!("IC_{index}"),
                        body: format!("Marker comment number {index}"),
                        url: format!("https://github.com/o/r/pull/1#issuecomment-{index}"),
                        hidden: false,
                    },
                )
            })
            .collect();
        state.show_activity_now(PullRequestActivity {
            entries,
            ..nothing_said()
        });
        let shown = super::super::tests::element_texts(state.timeline(600.0));
        assert!(
            shown
                .iter()
                .any(|text| text.contains("Marker comment number 0")),
            "leading comments should be mounted"
        );
        assert!(
            !shown
                .iter()
                .any(|text| text.contains("Marker comment number 99")),
            "far off-screen comments should be culled rather than built eagerly"
        );
    }
}
