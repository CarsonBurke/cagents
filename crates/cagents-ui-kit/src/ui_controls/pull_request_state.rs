//! How a pull request's state, checks and review look wherever one is listed:
//! a glyph and its tone, with the words for it on hover and for assistive
//! technology.
//!
//! The glyph alone carries the state, as it does on GitHub, so a row needs no
//! separate badge to say whether its pull request is open, a draft, merged or
//! closed. Checks and review read the same way: a row says at a glance whether
//! they pass and whether anyone has approved, and leaves the counts and words
//! to its tooltip rather than spending a pill of text on each. Every list draws
//! them from here, so one state never reads two ways.

use cosmic::Element;
use cosmic::iced::{self, Color};
use cosmic::widget;

use super::Icon;
use crate::design;
use crate::work::{CheckState, IssueState, Review};

/// Where a pull request stands, as people read it: a draft is its own state
/// rather than an open pull request with a flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WorktreePullRequestState {
    Open,
    Draft,
    Closed,
    Merged,
}

/// Merged has no COSMIC role, so it takes GitHub's purple, darker on a light
/// surface so it keeps its contrast there.
fn merged_color(theme: &cosmic::Theme) -> Color {
    if theme.cosmic().is_dark {
        Color::from_rgb8(163, 113, 247)
    } else {
        Color::from_rgb8(130, 80, 223)
    }
}

impl WorktreePullRequestState {
    pub fn from_work(pull_request: &crate::work::PullRequest) -> Self {
        match pull_request.state {
            crate::work::PullRequestState::Open if pull_request.draft => Self::Draft,
            crate::work::PullRequestState::Open => Self::Open,
            crate::work::PullRequestState::Closed => Self::Closed,
            crate::work::PullRequestState::Merged => Self::Merged,
        }
    }

    pub const fn icon(self) -> Icon {
        match self {
            Self::Open => Icon::PullRequest,
            Self::Draft => Icon::DraftPullRequest,
            Self::Merged => Icon::MergedPullRequest,
            Self::Closed => Icon::ClosedPullRequest,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Open => "Open",
            Self::Draft => "Draft",
            Self::Merged => "Merged",
            Self::Closed => "Closed",
        }
    }

    pub const fn label_in_sentence(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Draft => "draft",
            Self::Merged => "merged",
            Self::Closed => "closed",
        }
    }

    /// The state's tone, as the function a style resolves from the theme a
    /// widget is drawn with, so a row never reaches for the process-wide
    /// theme.
    pub const fn tone(self) -> fn(&cosmic::Theme) -> Color {
        match self {
            Self::Open => design::success_color,
            Self::Draft => design::muted_icon_color,
            Self::Merged => merged_color,
            Self::Closed => design::destructive_color,
        }
    }

    pub fn color(self, theme: &cosmic::Theme) -> Color {
        self.tone()(theme)
    }
}

/// What a reference by number names: GitHub numbers issues and pull
/// requests together.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReferenceKind {
    PullRequest,
    Issue,
    /// Either: the number exists, but nothing here says which it is.
    Numbered,
}

impl ReferenceKind {
    /// The glyph while the state is not known.
    pub const fn icon(self) -> Icon {
        match self {
            Self::PullRequest => Icon::PullRequest,
            Self::Issue => Icon::Issue,
            Self::Numbered => Icon::Open,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::PullRequest => "Pull request",
            Self::Issue => "Issue",
            Self::Numbered => "Issue or pull request",
        }
    }
}

/// Where what a reference names stands: a pull request's state, or an
/// issue's, each with its own glyph as on GitHub.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReferenceState {
    PullRequest(WorktreePullRequestState),
    Issue(IssueState),
}

impl ReferenceState {
    pub const fn kind(self) -> ReferenceKind {
        match self {
            Self::PullRequest(_) => ReferenceKind::PullRequest,
            Self::Issue(_) => ReferenceKind::Issue,
        }
    }

    pub const fn icon(self) -> Icon {
        match self {
            Self::PullRequest(state) => state.icon(),
            Self::Issue(IssueState::Open) => Icon::Issue,
            Self::Issue(IssueState::Completed) => Icon::CompletedIssue,
            Self::Issue(IssueState::NotPlanned | IssueState::Duplicate) => Icon::NotPlannedIssue,
        }
    }

    /// The state in a word or two, as a chip beside the glyph says it.
    pub const fn label(self) -> &'static str {
        match self {
            Self::PullRequest(state) => state.label(),
            Self::Issue(IssueState::Open) => "Open",
            Self::Issue(IssueState::Completed) => "Completed",
            Self::Issue(IssueState::NotPlanned) => "Not planned",
            Self::Issue(IssueState::Duplicate) => "Duplicate",
        }
    }

    /// The state in words that also say what it is of, where nothing beside
    /// them does, as a link's tip and assistive technology read it.
    pub const fn description(self) -> &'static str {
        match self {
            Self::PullRequest(state) => state.label(),
            Self::Issue(IssueState::Open) => "Open issue",
            Self::Issue(IssueState::Completed) => "Closed as completed",
            Self::Issue(IssueState::NotPlanned) => "Closed as not planned",
            Self::Issue(IssueState::Duplicate) => "Closed as duplicate",
        }
    }

    /// As GitHub tints them: an open issue as an open pull request, a
    /// completed one as a merged one, and one closed otherwise muted.
    pub const fn tone(self) -> fn(&cosmic::Theme) -> Color {
        match self {
            Self::PullRequest(state) => state.tone(),
            Self::Issue(IssueState::Open) => design::success_color,
            Self::Issue(IssueState::Completed) => merged_color,
            Self::Issue(IssueState::NotPlanned | IssueState::Duplicate) => design::muted_icon_color,
        }
    }

    pub fn color(self, theme: &cosmic::Theme) -> Color {
        self.tone()(theme)
    }

    /// Whether no later read can change it.
    pub fn is_final(self) -> bool {
        self == Self::PullRequest(WorktreePullRequestState::Merged)
    }
}

/// How long after it was last read an open pull request's or issue's state
/// still shows. Longer than the slowest healthy reader waits: fifteen minutes
/// before the daemon looks again at another author's pull request on a
/// checked-out branch, ten for an idle project or a pull request only
/// mentioned.
pub const OPEN_HOLDS_FOR_MS: u64 = 20 * 60 * 1000;
/// As above for a closed one, which rarely reopens and which the daemon asks
/// about every half hour.
pub const CLOSED_HOLDS_FOR_MS: u64 = 60 * 60 * 1000;

impl ReferenceState {
    /// Until when this state, last read at `read_at`, still shows. A read no
    /// one dated confirms nothing, and a merge is final.
    pub fn holds_until(self, read_at: Option<u64>) -> u64 {
        if self.is_final() {
            return u64::MAX;
        }
        let holds_for = match self {
            Self::PullRequest(WorktreePullRequestState::Open | WorktreePullRequestState::Draft)
            | Self::Issue(IssueState::Open) => OPEN_HOLDS_FOR_MS,
            _ => CLOSED_HOLDS_FOR_MS,
        };
        read_at.map_or(0, |at| at.saturating_add(holds_for))
    }
}

impl WorktreePullRequestState {
    /// [`ReferenceState::holds_until`] for a pull request.
    pub fn holds_until(self, read_at: Option<u64>) -> u64 {
        ReferenceState::PullRequest(self).holds_until(read_at)
    }
}

/// Which pull request states one read still vouches for at a moment, so every
/// list of a project's pull requests shows a state only while the chat's links
/// to it do (see [`ReferenceState::holds_until`]). A state that has lapsed is
/// not shown as current: its glyph loses its tone and its checks and review
/// are not presented as current either.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Holds {
    open_lapsed: bool,
    closed_lapsed: bool,
    /// When the read was, kept only while something has lapsed so the time
    /// of each new read changes nothing that is drawn.
    lapsed_read_at: Option<u64>,
}

impl Holds {
    /// What a read at `read_at` still vouches for at `now`.
    pub fn at(now: u64, read_at: Option<u64>) -> Self {
        let lapsed = |state: WorktreePullRequestState| state.holds_until(read_at) <= now;
        let open_lapsed = lapsed(WorktreePullRequestState::Open);
        let closed_lapsed = lapsed(WorktreePullRequestState::Closed);
        Self {
            open_lapsed,
            closed_lapsed,
            lapsed_read_at: read_at.filter(|_| open_lapsed || closed_lapsed),
        }
    }

    /// When time alone next changes what a read at `read_at` vouches for,
    /// after `now`.
    pub fn next_lapse(now: u64, read_at: Option<u64>) -> Option<u64> {
        [
            WorktreePullRequestState::Open,
            WorktreePullRequestState::Closed,
        ]
        .map(|state| state.holds_until(read_at))
        .into_iter()
        .filter(|&until| until > now)
        .min()
    }

    /// Whether `state` still shows.
    pub fn shows(self, state: WorktreePullRequestState) -> bool {
        match state {
            WorktreePullRequestState::Merged => true,
            WorktreePullRequestState::Closed => !self.closed_lapsed,
            WorktreePullRequestState::Open | WorktreePullRequestState::Draft => !self.open_lapsed,
        }
    }

    /// `state` while it still shows.
    pub fn shown(
        self,
        state: Option<WorktreePullRequestState>,
    ) -> Option<WorktreePullRequestState> {
        state.filter(|state| self.shows(*state))
    }

    /// What a pull request last read as `state` says on hover and to
    /// assistive technology once its state no longer shows: what it was and
    /// when GitHub last confirmed it, as `Open as of Dec 9 at 14:05, not
    /// confirmed since`. The date is absolute, so a tooltip built before
    /// midnight still reads true after it.
    pub fn lapsed_words(self, state: Option<WorktreePullRequestState>) -> String {
        self.format_lapsed_words(state.map(WorktreePullRequestState::label), "Not")
    }

    /// The same status as a fragment inside an accessible name.
    pub fn lapsed_words_in_sentence(self, state: Option<WorktreePullRequestState>) -> String {
        self.format_lapsed_words(
            state.map(WorktreePullRequestState::label_in_sentence),
            "not",
        )
    }

    fn format_lapsed_words(self, state: Option<&str>, not: &str) -> String {
        let at = self
            .lapsed_read_at
            .and_then(|at| jiff::Timestamp::from_millisecond(i64::try_from(at).ok()?).ok());
        match (state, at) {
            (Some(state), Some(at)) => {
                let zone = jiff::tz::TimeZone::system();
                let at = at.to_zoned(zone.clone());
                let format = if at.year() == jiff::Timestamp::now().to_zoned(zone).year() {
                    "%b %-d at %H:%M"
                } else {
                    "%b %-d, %Y at %H:%M"
                };
                format!("{state} as of {}, not confirmed since", at.strftime(format))
            }
            (Some(state), None) => format!("{state}, not yet confirmed by GitHub"),
            (None, _) => format!("{not} yet confirmed by GitHub"),
        }
    }
}

impl From<WorktreePullRequestState> for ReferenceState {
    fn from(state: WorktreePullRequestState) -> Self {
        Self::PullRequest(state)
    }
}

/// A reference's state as a tinted glyph of `size`; `None` when its state
/// is not known, which draws `kind`'s open glyph without a tone.
pub fn reference_state_glyph<'a, Message: 'a>(
    kind: ReferenceKind,
    state: Option<ReferenceState>,
    size: u16,
) -> Element<'a, Message> {
    let icon = state.map_or(kind.icon(), ReferenceState::icon);
    widget::icon(icon.handle())
        .size(size)
        .class(cosmic::theme::Svg::Custom(std::rc::Rc::new(move |theme| {
            iced::widget::svg::Style {
                color: Some(state.map_or_else(
                    || design::muted_icon_color(theme),
                    |state| state.color(theme),
                )),
            }
        })))
        .into()
}

/// What a reference's glyph says, in words, for its tip and for assistive
/// technology: its state and what it is of, or only what it is of while its
/// state is not known.
pub fn reference_state_words(kind: ReferenceKind, state: Option<ReferenceState>) -> String {
    match state {
        Some(ReferenceState::PullRequest(state)) => format!("{} pull request", state.label()),
        Some(state) => state.description().to_owned(),
        None => kind.label().to_owned(),
    }
}

/// [`reference_state_glyph`] that says its state on hover and to assistive
/// technology, for where nothing beside the glyph says it in words.
pub fn named_reference_state_glyph<'a, Message: 'a>(
    kind: ReferenceKind,
    state: Option<ReferenceState>,
    size: u16,
) -> Element<'a, Message> {
    let words = reference_state_words(kind, state);
    crate::interaction::tooltip(
        super::labelled(reference_state_glyph(kind, state, size), words.clone()),
        words,
    )
}

/// A pull request's state as a tinted glyph of `size`; `None` when its state
/// is not known yet, which draws the open glyph without a tone.
pub fn pull_request_state_glyph<'a, Message: 'a>(
    state: Option<WorktreePullRequestState>,
    size: u16,
) -> Element<'a, Message> {
    reference_state_glyph(ReferenceKind::PullRequest, state.map(Into::into), size)
}

/// A tinted glyph that says `label` on hover and to assistive technology.
fn named_glyph<'a, Message: 'a>(
    icon: Icon,
    tone: fn(&cosmic::Theme) -> Color,
    size: u16,
    label: String,
) -> Element<'a, Message> {
    let glyph = widget::icon(icon.handle())
        .size(size)
        .class(cosmic::theme::Svg::Custom(std::rc::Rc::new(move |theme| {
            iced::widget::svg::Style {
                color: Some(tone(theme)),
            }
        })));
    crate::interaction::tooltip(super::labelled(glyph, label.clone()), label)
}

/// The glyph and tone of a check, or of a set of checks by the worst of them.
pub const fn check_state_look(state: CheckState) -> (Icon, fn(&cosmic::Theme) -> Color) {
    match state {
        CheckState::Failed => (Icon::Error, design::destructive_color),
        CheckState::Pending => (Icon::CheckRunning, design::muted_icon_color),
        CheckState::Passed => (Icon::Check, design::success_color),
        CheckState::Cancelled => (Icon::Cancel, design::muted_color),
        CheckState::Skipped => (Icon::Minus, design::muted_color),
    }
}

/// A check's state in a word, as summaries count it: `failing`, `running`.
pub const fn check_state_label(state: CheckState) -> &'static str {
    match state {
        CheckState::Failed => "failing",
        CheckState::Pending => "running",
        CheckState::Passed => "passed",
        CheckState::Cancelled => "cancelled",
        CheckState::Skipped => "skipped",
    }
}

/// What a set of checks comes to: the state most in need of attention, and
/// how many are in each state, in words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChecksSummary {
    pub worst: CheckState,
    /// Every state some check is in, worst first: `2 failing, 10 passed`.
    pub label: String,
}

impl ChecksSummary {
    /// The states in the order a summary names them, worst first.
    const ORDER: [CheckState; 5] = [
        CheckState::Failed,
        CheckState::Pending,
        CheckState::Cancelled,
        CheckState::Passed,
        CheckState::Skipped,
    ];

    /// Summarises the states of a pull request's checks; `None` when it has
    /// none.
    pub fn of(states: impl IntoIterator<Item = CheckState>) -> Option<Self> {
        let mut counts = [0_usize; Self::ORDER.len()];
        for state in states {
            let index = match state {
                CheckState::Failed => 0,
                CheckState::Pending => 1,
                CheckState::Cancelled => 2,
                CheckState::Passed => 3,
                CheckState::Skipped => 4,
            };
            counts[index] += 1;
        }
        Self::of_each(counts)
    }

    /// Summarises the counts a work item keeps of its pull request's checks,
    /// in constant time however many checks there are.
    pub fn of_counts(checks: crate::work::Checks) -> Option<Self> {
        let count = |n: u32| usize::try_from(n).unwrap_or(usize::MAX);
        Self::of_each([
            count(checks.failed),
            count(checks.pending),
            count(checks.cancelled),
            count(checks.passed),
            count(checks.skipped),
        ])
    }

    fn of_each(counts: [usize; Self::ORDER.len()]) -> Option<Self> {
        let worst = Self::ORDER[counts.iter().position(|count| *count > 0)?];
        let label = Self::ORDER
            .iter()
            .zip(counts)
            .filter(|(_, count)| *count > 0)
            .map(|(state, count)| format!("{count} {}", check_state_label(*state)))
            .collect::<Vec<_>>()
            .join(", ");
        Some(Self { worst, label })
    }

    /// The checks' name on hover and to assistive technology:
    /// `Checks: 2 failing, 10 passed`.
    pub fn name(&self) -> String {
        format!("Checks: {}", self.label)
    }
}

/// A check's state as a tinted glyph of `size`, named `label` on hover and to
/// assistive technology.
pub fn check_state_glyph<'a, Message: 'a>(
    state: CheckState,
    label: impl Into<String>,
    size: u16,
) -> Element<'a, Message> {
    let (icon, tone) = check_state_look(state);
    named_glyph(icon, tone, size, label.into())
}

/// A pull request's checks as the glyph of the worst of them, named with
/// every count.
pub fn checks_glyph<'a, Message: 'a>(summary: &ChecksSummary, size: u16) -> Element<'a, Message> {
    check_state_glyph(summary.worst, summary.name(), size)
}

/// How a review decision is said, on hover and to assistive technology.
pub const fn review_label(review: Review) -> &'static str {
    match review {
        Review::Approved => "Approved",
        Review::ChangesRequested => "Changes requested",
        Review::Required => "Review required",
    }
}

/// How a review decision looks: a comment bubble, so the three read as one
/// family apart from the checks' marks. A decision fills the bubble and cuts
/// its mark out, a check or a cross, heavy enough to read at the compact size;
/// a review still required leaves the bubble hollow.
pub const fn review_look(review: Review) -> (Icon, fn(&cosmic::Theme) -> Color) {
    match review {
        Review::Approved => (Icon::ReviewApproved, design::success_color),
        Review::ChangesRequested => (Icon::ReviewChanges, design::destructive_color),
        Review::Required => (Icon::ReviewRequired, design::muted_icon_color),
    }
}

/// A review decision as a tinted glyph of `size`, named on hover and to
/// assistive technology.
pub fn pull_request_review_glyph<'a, Message: 'a>(
    review: Review,
    size: u16,
) -> Element<'a, Message> {
    let (icon, tone) = review_look(review);
    named_glyph(icon, tone, size, review_label(review).to_owned())
}

/// How a worktree's uncommitted changes are said on hover and to assistive
/// technology: `1 uncommitted change`, `4 uncommitted changes, +8 −17`.
/// `lines` is what [`crate::repository::line_change_counts`] says of them,
/// empty when nothing measured them.
pub fn uncommitted_label(count: u64, lines: &str) -> String {
    let noun = if count == 1 { "change" } else { "changes" };
    if lines.is_empty() {
        format!("{count} uncommitted {noun}")
    } else {
        format!("{count} uncommitted {noun}, {lines}")
    }
}

/// A worktree with uncommitted changes, as Projects marks one, with `label`
/// (see [`uncommitted_label`]) on hover. A clean worktree has no mark.
pub fn uncommitted_glyph<'a, Message: 'a>(label: String, size: u16) -> Element<'a, Message> {
    named_glyph(Icon::Changes, design::muted_icon_color, size, label)
}

/// A worktree holding commits its pull request does not have yet: the push
/// glyph, since pushing them is what brings the two together.
pub fn unpushed_glyph<'a, Message: 'a>(size: u16) -> Element<'a, Message> {
    named_glyph(
        Icon::Push,
        design::muted_icon_color,
        size,
        UNPUSHED_LABEL.to_owned(),
    )
}

/// What [`unpushed_glyph`] says.
pub const UNPUSHED_LABEL: &str = "Commits not pushed to the pull request";

/// A pull request holding commits its worktree does not have yet, such as
/// its author's since the worktree was made: the download glyph, since
/// pulling them is what brings the two together.
pub fn unpulled_glyph<'a, Message: 'a>(size: u16) -> Element<'a, Message> {
    named_glyph(
        Icon::Download,
        design::muted_icon_color,
        size,
        UNPULLED_LABEL.to_owned(),
    )
}

/// What [`unpulled_glyph`] says.
pub const UNPULLED_LABEL: &str = "Pull request has commits not pulled here";

/// How a worktree differs from its open pull request, as every list marks
/// it, before the pull request's checks and review.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeadMark {
    /// It holds commits the pull request lacks, as a rework not pushed yet
    /// does.
    Unpushed,
    /// The pull request holds commits it lacks, as after its author pushed
    /// again.
    Unpulled,
}

impl HeadMark {
    /// What `comparison` says for certain, in the order lists show it.
    pub fn of(comparison: crate::work::HeadComparison) -> Vec<Self> {
        [
            comparison.unpushed().then_some(Self::Unpushed),
            comparison.unpulled().then_some(Self::Unpulled),
        ]
        .into_iter()
        .flatten()
        .collect()
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Unpushed => UNPUSHED_LABEL,
            Self::Unpulled => UNPULLED_LABEL,
        }
    }

    pub fn glyph<'a, Message: 'a>(self, size: u16) -> Element<'a, Message> {
        match self {
            Self::Unpushed => unpushed_glyph(size),
            Self::Unpulled => unpulled_glyph(size),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A glyph's words name the state and what it is of, since nothing
    /// beside a lone glyph does.
    #[test]
    fn a_reference_glyph_says_its_state_and_what_it_is_of() {
        let words = |kind, state| reference_state_words(kind, state);
        assert_eq!(
            words(
                ReferenceKind::PullRequest,
                Some(ReferenceState::PullRequest(
                    WorktreePullRequestState::Merged
                ))
            ),
            "Merged pull request"
        );
        assert_eq!(
            words(
                ReferenceKind::Issue,
                Some(ReferenceState::Issue(IssueState::NotPlanned))
            ),
            "Closed as not planned"
        );
        assert_eq!(words(ReferenceKind::Issue, None), "Issue");
    }

    /// Which pixels a bundled glyph covers when drawn at `size`.
    fn silhouette(svg: &[u8], size: u32) -> Vec<bool> {
        let tree = resvg::usvg::Tree::from_data(svg, &resvg::usvg::Options::default())
            .expect("a bundled glyph parses");
        let mut pixmap = resvg::tiny_skia::Pixmap::new(size, size).unwrap();
        let scale = size as f32 / tree.size().width();
        resvg::render(
            &tree,
            resvg::tiny_skia::Transform::from_scale(scale, scale),
            &mut pixmap.as_mut(),
        );
        pixmap
            .pixels()
            .iter()
            .map(|pixel| pixel.alpha() >= 128)
            .collect()
    }

    /// Tone alone must not tell these glyphs apart: someone who cannot see
    /// red from green still reads the decision from the shape, at the
    /// compact size rows draw them.
    #[test]
    fn review_and_running_glyphs_differ_in_shape_at_the_compact_size() {
        let size = u32::from(design::COMPACT_ICON_SIZE);
        let glyphs = [
            (
                "approved",
                &include_bytes!("../icons/review-approved.svg")[..],
            ),
            (
                "changes",
                &include_bytes!("../icons/review-changes.svg")[..],
            ),
            (
                "required",
                &include_bytes!("../icons/review-required.svg")[..],
            ),
            ("running", &include_bytes!("../icons/check-running.svg")[..]),
        ]
        .map(|(name, svg)| (name, silhouette(svg, size)));
        for (index, (name, pixels)) in glyphs.iter().enumerate() {
            let covered = pixels.iter().filter(|covered| **covered).count();
            assert!(covered >= 20, "{name} is too faint to read: {covered} px");
            for (other, other_pixels) in &glyphs[index + 1..] {
                let differing = pixels
                    .iter()
                    .zip(other_pixels)
                    .filter(|(a, b)| a != b)
                    .count();
                assert!(
                    differing >= 12,
                    "{name} and {other} differ in only {differing} px at {size} px"
                );
            }
        }
    }

    #[test]
    fn each_state_draws_its_own_glyph() {
        let states = [
            WorktreePullRequestState::Open,
            WorktreePullRequestState::Draft,
            WorktreePullRequestState::Merged,
            WorktreePullRequestState::Closed,
        ];
        for (index, state) in states.iter().enumerate() {
            for other in &states[index + 1..] {
                assert_ne!(state.icon(), other.icon(), "{state:?} and {other:?}");
                assert_ne!(state.label(), other.label());
            }
        }
    }

    #[test]
    fn checks_name_every_count_worst_first_and_take_the_worst_glyph() {
        let summary = ChecksSummary::of([
            CheckState::Passed,
            CheckState::Skipped,
            CheckState::Failed,
            CheckState::Pending,
            CheckState::Failed,
        ])
        .unwrap();
        assert_eq!(summary.worst, CheckState::Failed);
        assert_eq!(summary.label, "2 failing, 1 running, 1 passed, 1 skipped");
        assert_eq!(
            summary.name(),
            "Checks: 2 failing, 1 running, 1 passed, 1 skipped"
        );
        let counts = |failed, pending, passed| crate::work::Checks {
            passed,
            failed,
            pending,
            ..Default::default()
        };
        let summary = ChecksSummary::of_counts(counts(0, 3, 4)).unwrap();
        assert_eq!(summary.worst, CheckState::Pending);
        assert_eq!(summary.label, "3 running, 4 passed");
        assert_eq!(
            ChecksSummary::of_counts(counts(0, 0, 4)).unwrap().label,
            "4 passed"
        );
        assert!(ChecksSummary::of_counts(counts(0, 0, 0)).is_none());
        assert!(ChecksSummary::of([]).is_none());
    }

    #[test]
    fn board_counts_match_individual_check_states() {
        let counts = crate::work::Checks {
            failed: 1,
            pending: 2,
            cancelled: 3,
            passed: 4,
            skipped: 5,
        };
        let states = [
            (CheckState::Failed, 1),
            (CheckState::Pending, 2),
            (CheckState::Cancelled, 3),
            (CheckState::Passed, 4),
            (CheckState::Skipped, 5),
        ];
        assert_eq!(
            ChecksSummary::of_counts(counts),
            ChecksSummary::of(
                states
                    .into_iter()
                    .flat_map(|(state, count)| std::iter::repeat_n(state, count))
            )
        );
        for (counts, state, label) in [
            (
                crate::work::Checks {
                    cancelled: 1,
                    ..Default::default()
                },
                CheckState::Cancelled,
                "1 cancelled",
            ),
            (
                crate::work::Checks {
                    skipped: 1,
                    ..Default::default()
                },
                CheckState::Skipped,
                "1 skipped",
            ),
        ] {
            let summary = ChecksSummary::of_counts(counts).unwrap();
            assert_eq!(summary.worst, state);
            assert_eq!(summary.label, label);
        }
    }

    #[test]
    fn each_review_decision_draws_its_own_glyph_apart_from_the_checks() {
        let reviews = [Review::Approved, Review::ChangesRequested, Review::Required];
        let checks = [
            CheckState::Failed,
            CheckState::Pending,
            CheckState::Cancelled,
            CheckState::Passed,
            CheckState::Skipped,
        ]
        .map(|state| check_state_look(state).0);
        for (index, review) in reviews.iter().enumerate() {
            let icon = review_look(*review).0;
            assert!(!checks.contains(&icon), "{review:?}");
            for other in &reviews[index + 1..] {
                assert_ne!(icon, review_look(*other).0);
                assert_ne!(review_label(*review), review_label(*other));
            }
        }
    }

    #[test]
    fn a_draft_is_its_own_state_not_an_open_one() {
        let mut pull_request = crate::work::PullRequest {
            number: 1,
            title: String::new(),
            url: String::new(),
            state: crate::work::PullRequestState::Open,
            draft: true,
            head_oid: String::new(),
            contains_local_head: false,
            checks: None,
            review: None,
            updated_at: String::new(),
            read: None,
            size: None,
            created_at: None,
            mergeable: None,
        };
        assert_eq!(
            WorktreePullRequestState::from_work(&pull_request),
            WorktreePullRequestState::Draft
        );
        // GitHub keeps the draft flag on a merged pull request.
        pull_request.state = crate::work::PullRequestState::Merged;
        assert_eq!(
            WorktreePullRequestState::from_work(&pull_request),
            WorktreePullRequestState::Merged
        );
    }

    /// A lapsed state is still named, with when GitHub last confirmed it,
    /// rather than called unknown; a dateless read never confirmed it.
    #[test]
    fn a_lapsed_state_says_what_it_was_and_since_when() {
        use WorktreePullRequestState::Open;
        let read = 1_000;
        let lapsed = Holds::at(read + OPEN_HOLDS_FOR_MS, Some(read));
        assert!(!lapsed.shows(Open));
        let words = lapsed.lapsed_words(Some(Open));
        assert!(words.starts_with("Open as of "), "{words}");
        assert!(words.ends_with(", not confirmed since"), "{words}");
        let dateless = Holds::at(read, None);
        assert_eq!(
            dateless.lapsed_words(Some(Open)),
            "Open, not yet confirmed by GitHub"
        );
        assert_eq!(dateless.lapsed_words(None), "Not yet confirmed by GitHub");
    }
}
