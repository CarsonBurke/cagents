//! What a worktree's changes come to, in a line, and the step that ships
//! them.
//!
//! The inspector leads with this rather than the file list: the reader's
//! questions are what the agent changed, whether it is right, and how it
//! gets to the branch's remote, and a list of every path answers none of
//! them at a glance. The list stays one action away.

use super::*;

/// The worktree's uncommitted changes, counted once per read.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Totals {
    /// Distinct changed paths; a path both staged and unstaged is one.
    pub files: usize,
    pub added: u64,
    pub removed: u64,
    /// Paths with a change Git gave no line counts for, such as a binary
    /// file, so the totals are at least what they say. Conflicts are said as
    /// such instead.
    pub unmeasured: usize,
    pub untracked: usize,
    pub conflicts: usize,
    /// The read skipped untracked files, so none are counted.
    pub untracked_omitted: bool,
}

/// Each changed path's lines and where it is first listed, so a summary
/// finds a chat's share by looking up the files it edited rather than
/// walking every change on each frame. The rows it indexes never change
/// once read, so it is built at most once per read, and equal reads stay
/// equal whether or not it has been built.
#[derive(Clone, Default)]
pub(super) struct ChangedIndex(std::sync::OnceLock<HashMap<PathBuf, Changed>>);

#[derive(Clone, Copy)]
struct Changed {
    /// The first row naming the path, as the groups list them: its group
    /// and its place in it.
    first: (usize, usize),
    added: u64,
    removed: u64,
}

impl ChangedIndex {
    fn of(&self, groups: &[ChangeGroup]) -> &HashMap<PathBuf, Changed> {
        self.0.get_or_init(|| {
            let mut index = HashMap::<PathBuf, Changed>::new();
            for (group_index, group) in groups.iter().enumerate() {
                // A change whose diff shows a link, or a link's own type
                // unknown, isn't what an edit written through the link
                // changed, so it isn't credited to one.
                let credited = group
                    .rows
                    .iter()
                    .enumerate()
                    .filter(|(_, row)| row.entry.link == Some(false));
                for (row_index, row) in credited {
                    let (added, removed) = (
                        row.entry.added_lines.unwrap_or(0),
                        row.entry.removed_lines.unwrap_or(0),
                    );
                    index
                        .entry(row.entry.path.as_path().to_owned())
                        .and_modify(|changed| {
                            changed.added += added;
                            changed.removed += removed;
                        })
                        .or_insert(Changed {
                            first: (group_index, row_index),
                            added,
                            removed,
                        });
                }
            }
            index
        })
    }
}

impl PartialEq for ChangedIndex {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for ChangedIndex {}

impl std::fmt::Debug for ChangedIndex {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ChangedIndex")
    }
}

impl Totals {
    pub(super) fn of(groups: &[ChangeGroup], untracked_omitted: bool) -> Self {
        let mut paths = BTreeSet::new();
        let mut unmeasured = BTreeSet::new();
        let mut totals = Self {
            untracked_omitted,
            ..Self::default()
        };
        for group in groups {
            for row in &group.rows {
                // A path staged and unstaged has two diffs, HEAD to index
                // and index to worktree; their sum is close to, though not
                // always exactly, its diff from HEAD.
                totals.added += row.entry.added_lines.unwrap_or(0);
                totals.removed += row.entry.removed_lines.unwrap_or(0);
                if group.area != ChangeArea::Conflict
                    && row.entry.added_lines.is_none()
                    && row.entry.removed_lines.is_none()
                {
                    unmeasured.insert(&row.entry.path);
                }
                if paths.insert(&row.entry.path) {
                    match group.area {
                        ChangeArea::Untracked => totals.untracked += 1,
                        ChangeArea::Conflict => totals.conflicts += 1,
                        ChangeArea::Staged | ChangeArea::Unstaged => {}
                    }
                }
            }
        }
        totals.files = paths.len();
        totals.unmeasured = unmeasured.len();
        totals
    }
}

/// The part of the changes this conversation made.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ChatShare {
    pub files: usize,
    pub added: u64,
    pub removed: u64,
}

/// What ships the branch next, in the order a reader takes the steps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NextStep {
    /// Git refuses to commit until these are resolved.
    Resolve(usize),
    /// Uncommitted changes wait to be committed.
    Commit,
    /// Commits wait to be pushed to `destination`.
    Push {
        ahead: u64,
        behind: u64,
        destination: String,
    },
    /// The branch has no upstream yet.
    Publish,
    /// Nothing waits: the branch matches `destination`.
    UpToDate { destination: String },
    /// The branch has an upstream that Git could not compare it with, such
    /// as one deleted from the remote.
    Uncompared { destination: String },
    /// A detached head, a folder, or a branch this cannot push.
    Nothing,
}

/// A worktree's changes and its next step, for the inspector's summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangesDigest {
    pub key: ActiveWorktreeKey,
    pub files: usize,
    pub added: u64,
    pub removed: u64,
    pub unmeasured: usize,
    pub untracked: usize,
    pub untracked_omitted: bool,
    /// `None` when no conversation's edits were given to compare with.
    pub chat: Option<ChatShare>,
    /// The change a review opens on: the first this conversation made, else
    /// the first the list shows.
    pub first: Option<(ChangeArea, RepoPath)>,
    pub next: NextStep,
    /// Where the branch stands whatever is uncommitted: push, publish, up
    /// to date or nothing.
    pub branch: NextStep,
}

impl ChangesDigest {
    /// "13 files changed", or "No uncommitted changes". A read that skipped
    /// untracked files counts tracked ones only, and says so.
    pub fn headline(&self) -> String {
        let tracked = if self.untracked_omitted {
            "tracked "
        } else {
            ""
        };
        match self.files {
            0 if self.untracked_omitted => "No tracked changes".to_owned(),
            0 => "No uncommitted changes".to_owned(),
            1 => format!("1 {tracked}file changed"),
            files => format!("{} {tracked}files changed", grouped_count(files as u64)),
        }
    }

    /// "+1,912 −40", or empty where nothing was measured.
    pub fn lines(&self) -> String {
        lines_label(self.added, self.removed)
    }

    /// "2 files without line counts" for changed files Git measured no
    /// lines in, such as binary files, so the line totals read as a lower
    /// bound.
    pub fn unmeasured_note(&self) -> Option<String> {
        match self.unmeasured {
            0 => None,
            1 => Some("1 file without line counts".to_owned()),
            files => Some(format!(
                "{} files without line counts",
                grouped_count(files as u64)
            )),
        }
    }

    /// Which changes this chat edited: "3 edited in this chat", "All edited
    /// in this chat", or `None` when it edited none of them or its edits are
    /// not known in full. A change the chat's edits don't name may still be
    /// one it made some other way, as by a command, so none is said to be
    /// older.
    pub fn provenance(&self) -> Option<String> {
        let chat = self.chat?;
        match chat.files {
            0 => None,
            files if files >= self.files => Some("All edited in this chat".to_owned()),
            files => Some(format!(
                "{} edited in this chat",
                grouped_count(files as u64)
            )),
        }
    }

    /// The one sentence a screen reader hears for the summary.
    pub fn spoken(&self) -> String {
        let mut spoken = self.headline();
        if let Some(lines) = spoken_lines(self.added, self.removed) {
            spoken.push_str(", ");
            spoken.push_str(&lines);
        }
        if let Some(note) = self.unmeasured_note() {
            spoken.push_str(", ");
            spoken.push_str(&note);
        }
        if let Some(provenance) = self.provenance() {
            spoken.push_str(", ");
            spoken.push_str(&provenance.replace(" · ", ", "));
        }
        spoken
    }

    /// Where the branch stands after its changes: "1,797 commits not
    /// pushed to origin/main".
    pub fn branch_state(&self) -> Option<String> {
        match &self.branch {
            NextStep::Push {
                ahead,
                behind,
                destination,
            } => Some(if *behind > 0 {
                format!(
                    "{} to push · {} to pull from {destination}",
                    commits(*ahead),
                    commits(*behind)
                )
            } else {
                format!("{} not pushed to {destination}", commits(*ahead))
            }),
            NextStep::UpToDate { destination } => Some(format!("Up to date with {destination}")),
            NextStep::Uncompared { destination } => {
                Some(format!("Can't compare with {destination}"))
            }
            NextStep::Publish => Some("Not published".to_owned()),
            NextStep::Resolve(_) | NextStep::Commit | NextStep::Nothing => None,
        }
    }

    /// The branch state beside a control that already names the commits to
    /// push, so the caption says only where they go and what to pull.
    pub fn branch_caption(&self, beside_push: bool) -> Option<String> {
        match &self.branch {
            NextStep::Push {
                behind,
                destination,
                ..
            } if beside_push => Some(if *behind > 0 {
                format!("{} to pull from {destination}", commits(*behind))
            } else {
                format!("Not on {destination} yet")
            }),
            _ => self.branch_state(),
        }
    }
}

fn commits(count: u64) -> String {
    match count {
        1 => "1 commit".to_owned(),
        count => format!("{} commits", grouped_count(count)),
    }
}

fn lines_label(added: u64, removed: u64) -> String {
    match (added, removed) {
        (0, 0) => String::new(),
        (added, 0) => format!("+{}", grouped_count(added)),
        (0, removed) => format!("−{}", grouped_count(removed)),
        (added, removed) => format!("+{} −{}", grouped_count(added), grouped_count(removed)),
    }
}

/// "12 lines added, 3 removed", as a screen reader says the totals.
fn spoken_lines(added: u64, removed: u64) -> Option<String> {
    let lines = |count: u64| match count {
        1 => "1 line".to_owned(),
        count => format!("{} lines", grouped_count(count)),
    };
    match (added, removed) {
        (0, 0) => None,
        (added, 0) => Some(format!("{} added", lines(added))),
        (0, removed) => Some(format!("{} removed", lines(removed))),
        (added, removed) => Some(format!(
            "{} added, {} removed",
            lines(added),
            grouped_count(removed)
        )),
    }
}

/// The bound worktree's digest. `edited_under` is handed the worktree's
/// root and gives the paths within it, relative to it, that the
/// conversation the inspector follows edited; without them, no share is
/// counted.
pub fn changes_digest<S: std::borrow::Borrow<HashSet<PathBuf>>>(
    model: &SidebarModel,
    state: &SidebarState,
    edited_under: impl FnOnce(&Path) -> Option<S>,
) -> Option<ChangesDigest> {
    let source = bound_source_control(model, state)?;
    let edited = edited_under(&source.key.canonical_path);
    digest_of(source, edited.as_ref().map(std::borrow::Borrow::borrow))
}

/// `edited` holds the paths the conversation edited, relative to the
/// worktree as its rows are.
fn digest_of(
    source: &SourceControlModel,
    edited: Option<&HashSet<PathBuf>>,
) -> Option<ChangesDigest> {
    if source.folder || !matches!(source.data_state, SidebarDataState::Ready) {
        return None;
    }
    let totals = source.totals;
    // A review starts at what this conversation changed, else at the
    // first change listed.
    let mut chat_first = None;
    let chat = edited.map(|edited| {
        let changed = source.changed.of(&source.groups);
        let mut share = ChatShare::default();
        for path in edited {
            if let Some(change) = changed.get(path) {
                share.files += 1;
                share.added += change.added;
                share.removed += change.removed;
                chat_first = Some(chat_first.map_or(change.first, |first: (usize, usize)| {
                    first.min(change.first)
                }));
            }
        }
        share
    });
    let chat_first = chat_first.map(|(group, row)| {
        let entry = &source.groups[group].rows[row].entry;
        (entry.area, entry.path.clone())
    });
    let first = chat_first.or_else(|| {
        source.groups.iter().find_map(|group| {
            group
                .rows
                .first()
                .map(|row| (row.entry.area, row.entry.path.clone()))
        })
    });
    Some(ChangesDigest {
        key: source.key.clone(),
        files: totals.files,
        added: totals.added,
        removed: totals.removed,
        unmeasured: totals.unmeasured,
        untracked: totals.untracked,
        untracked_omitted: totals.untracked_omitted,
        chat,
        first,
        next: next_step(source, totals),
        branch: branch_step(source),
    })
}

fn next_step(source: &SourceControlModel, totals: Totals) -> NextStep {
    if totals.conflicts > 0 {
        return NextStep::Resolve(totals.conflicts);
    }
    if totals.files > 0 {
        return NextStep::Commit;
    }
    branch_step(source)
}

/// The branch's own next step, as if nothing were uncommitted.
fn branch_step(source: &SourceControlModel) -> NextStep {
    if source.branch.is_none() || source.unpushable_reason().is_some() {
        return NextStep::Nothing;
    }
    match (&source.upstream, &source.tracking) {
        (Some(target), TrackingState::Compared { ahead, behind, .. }) => {
            let destination = destination(target);
            if *ahead > 0 || *behind > 0 {
                NextStep::Push {
                    ahead: *ahead,
                    behind: *behind,
                    destination,
                }
            } else {
                NextStep::UpToDate { destination }
            }
        }
        (Some(target), _) => NextStep::Uncompared {
            destination: destination(target),
        },
        (None, _) if source.remotes.is_empty() => NextStep::Nothing,
        (None, _) => NextStep::Publish,
    }
}

/// `origin/main` for a push target, as the reader names a remote branch.
pub(super) fn destination(target: &PushTarget) -> String {
    match target.remote_side_ref() {
        Ok(reference) => {
            let reference = reference.as_str();
            let name = reference.strip_prefix("refs/heads/").unwrap_or(reference);
            format!("{}/{name}", target.remote())
        }
        Err(_) => target.remote().to_owned(),
    }
}

/// The control that takes the branch's next step once nothing is
/// uncommitted: push, or publish. The commit step is the summary's own.
pub fn next_step_control<'a>(
    model: &'a SidebarModel,
    state: &'a SidebarState,
    modal_open: bool,
    inspector_width: f32,
) -> Option<Element<'a, SidebarAction>> {
    let source = bound_source_control(model, state)?;
    let branch = source.branch.as_ref()?;
    let button = match branch_step(source) {
        NextStep::Push { ahead, .. } if ahead > 0 => {
            let target = source.upstream.as_ref()?;
            crate::ui_controls::button::secondary(format!("Push {}", commits(ahead)))
                .icon(Icon::Push.handle())
                .name(push_label(branch.as_str(), target, &source.tracking))
                .on_press_maybe(
                    (source.can_push() && !modal_open).then(|| SidebarAction::Push {
                        key: source.key.clone(),
                        branch: branch.clone(),
                        target: target.clone(),
                    }),
                )
        }
        NextStep::Publish => crate::ui_controls::button::secondary("Publish branch")
            .icon(Icon::Push.handle())
            .on_press_maybe((source.can_publish() && !modal_open).then(|| {
                SidebarAction::OpenPublish {
                    key: source.key.clone(),
                    branch: branch.clone(),
                    remotes: source.remotes.clone(),
                }
            })),
        _ => return None,
    };
    let button = if stack_summary_controls(inspector_width) {
        button.compact()
    } else {
        button
    };
    Some(button.into())
}

fn stack_summary_controls(inspector_width: f32) -> bool {
    // Keep the controls beside the headline at the default inspector width.
    // Moving them below at narrower widths gives the headline and counts room.
    inspector_width < 352.0
}

/// What the summary offers.
pub struct SummaryActions<'a, M> {
    /// Inline: pressing the summary shows or hides the list beneath it,
    /// with whether it is shown.
    pub disclosure: Option<(bool, M)>,
    /// A review in an editor pane: the button's label and what it sends.
    pub review: Option<(Cow<'a, str>, M)>,
    /// What takes the branch's next step once nothing is uncommitted; see
    /// [`next_step_control`].
    pub next: Option<Element<'a, M>>,
    pub enabled: bool,
}

/// The inspector's summary of a worktree's changes: how many files and
/// lines, who made them, where the branch stands, and the one step that
/// comes next. A row of text a reader takes in at a glance; the file list
/// is the disclosure or review behind it.
pub fn changes_summary<'a, M: Clone + 'a>(
    digest: &ChangesDigest,
    inspector_width: f32,
    actions: SummaryActions<'a, M>,
) -> Element<'a, M> {
    let mut first: Vec<Element<'a, M>> = Vec::with_capacity(4);
    first.push(
        design::body(digest.headline())
            .wrapping(cosmic::iced::widget::text::Wrapping::None)
            .into(),
    );
    if digest.added > 0 {
        first.push(
            design::caption(format!("+{}", grouped_count(digest.added)))
                .wrapping(cosmic::iced::widget::text::Wrapping::None)
                .class(theme::Text::Custom(design::added_text))
                .into(),
        );
    }
    if digest.removed > 0 {
        first.push(
            design::caption(format!("−{}", grouped_count(digest.removed)))
                .wrapping(cosmic::iced::widget::text::Wrapping::None)
                .class(theme::Text::Custom(design::removed_text))
                .into(),
        );
    }
    let mut lines: Vec<Element<'a, M>> = vec![
        widget::row::with_children(first)
            .spacing(space::XS)
            .align_y(Alignment::Center)
            .into(),
    ];
    let mut details = Vec::with_capacity(2);
    if digest.files > 0 {
        if let Some(provenance) = digest.provenance() {
            details.push(provenance);
        }
        if digest.untracked > 0 && digest.untracked < digest.files {
            details.push(format!("{} new", grouped_count(digest.untracked as u64)));
        }
        if let Some(note) = digest.unmeasured_note() {
            details.push(note);
        }
    }
    if !details.is_empty() {
        lines.push(
            crate::ui_controls::FadeText::caption(details.join(" · "))
                .class(theme::Text::Custom(design::muted_text))
                .width(Length::Fill)
                .into(),
        );
    }
    let text = widget::column::with_children(lines)
        .spacing(space::XXS)
        .width(Length::Fill);
    let stacked = stack_summary_controls(inspector_width);
    let enabled = actions.enabled;
    let what = if digest.files > 0 { "files" } else { "details" };
    let mut controls: Vec<Element<'a, M>> = Vec::with_capacity(3);
    let headline = match actions.disclosure {
        Some((shown, message)) if !stacked => {
            let chevron = crate::ui_controls::passive_icon(
                if shown {
                    Icon::ChevronDown
                } else {
                    Icon::ChevronRight
                }
                .handle(),
                design::COMPACT_ICON_SIZE,
            );
            widget::button::custom(
                widget::row::with_children(vec![
                    text.into(),
                    design::caption(format!("{} {what}", if shown { "Hide" } else { "Show" }))
                        .class(theme::Text::Custom(design::muted_text))
                        .wrapping(cosmic::iced::widget::text::Wrapping::None)
                        .into(),
                    chevron,
                ])
                .spacing(space::XS)
                .align_y(Alignment::Center),
            )
            .name(format!(
                "{}, {what} {}",
                digest.spoken(),
                if shown { "shown" } else { "hidden" }
            ))
            .class(crate::ui_controls::control_style(false, None))
            .padding([space::XS, design::list::INSET])
            .width(Length::Fill)
            .on_press_maybe(enabled.then_some(message))
            .into()
        }
        disclosure => {
            if let Some((shown, message)) = disclosure {
                controls.push(
                    crate::ui_controls::button::disclosure(
                        format!("Show {what}"),
                        format!("Hide {what}"),
                        shown,
                    )
                    .compact()
                    .description(digest.spoken())
                    .on_press_maybe(enabled.then_some(message))
                    .into(),
                );
            }
            widget::container(text)
                .padding([space::XS, design::list::INSET])
                .width(Length::Fill)
                .into()
        }
    };
    if let Some((label, message)) = actions.review.filter(|_| digest.files > 0) {
        let review =
            crate::ui_controls::button::secondary(label).on_press_maybe(enabled.then_some(message));
        controls.push(if stacked { review.compact() } else { review }.into());
    }

    let mut next = actions.next;
    let caption = digest.branch_caption(next.is_some());
    let mut column = widget::column::with_capacity(3);
    if stacked {
        controls.extend(next.take());
        column = column.push(headline);
        if !controls.is_empty() {
            column = column.push(
                widget::container(
                    widget::row::with_children(controls)
                        .spacing(space::XS)
                        .align_y(Alignment::Center)
                        .wrap(),
                )
                .padding([0.0, design::list::INSET])
                .width(Length::Fill),
            );
        }
    } else {
        column = column.push(
            widget::row::with_children(std::iter::once(headline).chain(controls))
                .spacing(space::XS)
                .align_y(Alignment::Center)
                .width(Length::Fill),
        );
    }
    if let Some(state) = caption {
        let caption = |text| crate::ui_controls::FadeText::caption(text).width(Length::Fill);
        let label = if stacked {
            crate::interaction::tooltip(
                caption(state.clone()).edge(crate::ui_controls::FadeEdge::Middle),
                state,
            )
        } else {
            caption(state).into()
        };
        column = column.push(
            widget::container(
                widget::row::with_children(std::iter::once(label).chain(next))
                    .spacing(space::XS)
                    .align_y(Alignment::Center),
            )
            .padding([0.0, design::list::INSET])
            .width(Length::Fill),
        );
    }
    column.spacing(space::XXS).width(Length::Fill).into()
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;

    #[test]
    fn summary_controls_and_caption_fit_the_inspector_width() {
        use crate::ui_controls::{accessibility_probe::headless_renderer, button};
        use cosmic::iced::{
            Size,
            advanced::{Layout, layout, widget::Tree},
            mouse,
        };

        let renderer = headless_renderer();
        let mut digest = digest_of(&source_control(), None).unwrap();
        let destination = "origin/feature/some-long-branch-name-for-cache-settings";
        for with_push in [false, true] {
            digest.branch = if with_push {
                NextStep::Push {
                    ahead: 1,
                    behind: 0,
                    destination: destination.into(),
                }
            } else {
                NextStep::UpToDate {
                    destination: destination.into(),
                }
            };
            let caption = digest.branch_caption(with_push).unwrap();
            for inspector_width in [design::INSPECTOR_MIN_WIDTH, design::INSPECTOR_DEFAULT_WIDTH] {
                let mut summary = changes_summary(
                    &digest,
                    inspector_width,
                    SummaryActions {
                        disclosure: Some((false, ())),
                        review: Some((Cow::Borrowed("Review"), ())),
                        next: with_push.then(|| {
                            let push = button::secondary("Push 1 commit")
                                .icon(Icon::Push.handle())
                                .on_press(());
                            if inspector_width == design::INSPECTOR_MIN_WIDTH {
                                push.compact().into()
                            } else {
                                push.into()
                            }
                        }),
                        enabled: true,
                    },
                );
                let mut tree = Tree::new(&summary);
                let width = inspector_width - 2.0 * design::list::GUTTER;
                let root = summary.as_widget_mut().layout(
                    &mut tree,
                    &renderer,
                    &layout::Limits::new(Size::ZERO, Size::new(width, 300.0)),
                );
                let accessible = summary.as_widget().a11y_nodes(
                    Layout::new(&root),
                    &tree,
                    mouse::Cursor::Unavailable,
                );
                let bounds = |label: &str| {
                    accessible
                        .root()
                        .iter()
                        .chain(accessible.children())
                        .find(|node| node.node().label() == Some(label))
                        .unwrap_or_else(|| panic!("missing {label} at {width}px"))
                        .node()
                        .bounds()
                        .unwrap()
                };
                let same_line =
                    |a: iced_accessibility::accesskit::Rect,
                     b: iced_accessibility::accesskit::Rect| {
                        (a.y0 + a.y1 - b.y0 - b.y1).abs() < 2.0
                    };
                let review = bounds("Review");
                let branch = bounds(&caption);
                assert!(review.x1 <= f64::from(width));
                assert!(branch.x1 <= f64::from(width));
                if inspector_width == design::INSPECTOR_MIN_WIDTH {
                    let headline = bounds("4 files changed");
                    let disclosure = bounds("Show files");
                    assert!(headline.y1 <= disclosure.y0);
                    assert!(disclosure.x1 <= review.x0);
                    assert!(same_line(disclosure, review));
                    assert!(review.y1 <= branch.y0);
                    if with_push {
                        let push = bounds("Push 1 commit");
                        assert!(review.x1 <= push.x0 && push.x1 <= f64::from(width));
                        assert!(same_line(push, review));
                    }
                } else {
                    let disclosure = bounds(&format!("{}, files hidden", digest.spoken()));
                    assert!(disclosure.x1 <= review.x0);
                    assert!(same_line(disclosure, review));
                    if with_push {
                        let push = bounds("Push 1 commit");
                        assert!(branch.x1 <= push.x0 && push.x1 <= f64::from(width));
                        assert!(same_line(push, branch));
                    }
                }
            }
        }
    }

    /// The fixture has four changed paths: a new file, a conflict and a
    /// binary file among them. The binary file and the untracked file leave
    /// the line totals short, and the summary says so.
    #[test]
    fn the_summary_counts_files_and_lines_once() {
        let source = source_control();
        let digest = digest_of(&source, None).expect("a ready worktree has a digest");
        assert_eq!(digest.headline(), "4 files changed");
        assert_eq!((digest.added, digest.removed), (12, 3));
        assert_eq!(digest.lines(), "+12 −3");
        assert_eq!(
            digest.unmeasured_note().as_deref(),
            Some("2 files without line counts"),
            "the binary and untracked files' lines are not counted, and the summary says so"
        );
        assert_eq!(
            digest.spoken(),
            "4 files changed, 12 lines added, 3 removed, 2 files without line counts"
        );
        assert_eq!(digest.untracked, 1);
        assert_eq!(digest.provenance(), None, "no conversation, no share");
        assert_eq!(digest.next, NextStep::Resolve(1), "a conflict comes first");
        assert_eq!(
            digest.branch_state().as_deref(),
            Some("2 commits not pushed to origin/main"),
            "where the branch stands is said whatever is uncommitted"
        );
    }

    /// An edit written through a link changed its target, so a change
    /// whose diff shows a link, or whose type is unknown, is not credited
    /// to it, whatever the path is on disk now.
    #[test]
    fn an_edit_is_not_credited_to_a_link_s_own_change() {
        let mut snapshot = snapshot();
        snapshot.status.entries = vec![
            ChangedPath {
                link: Some(true),
                ..changed(
                    repo_path("alias"),
                    ChangeArea::Staged,
                    ChangeKind::Added,
                    Some((1, 0)),
                )
            },
            ChangedPath {
                link: None,
                ..changed(
                    repo_path("unknown"),
                    ChangeArea::Untracked,
                    ChangeKind::Untracked,
                    None,
                )
            },
            changed(
                repo_path("src/actual"),
                ChangeArea::Unstaged,
                ChangeKind::Modified,
                Some((4, 1)),
            ),
        ];
        let source = SourceControlModel::ready(main_key(), &snapshot);
        let edited = ["alias", "unknown", "src/actual"].map(PathBuf::from).into();
        let digest = digest_of(&source, Some(&edited)).expect("digest");
        assert_eq!(
            digest.chat,
            Some(ChatShare {
                files: 1,
                added: 4,
                removed: 1
            })
        );
        assert_eq!(
            digest.first,
            Some((ChangeArea::Unstaged, repo_path("src/actual"))),
            "Review opens the change the edit made, not the link's"
        );
    }

    #[test]
    fn the_summary_says_which_changes_the_chat_made() {
        let source = source_control();
        let edited = HashSet::from([PathBuf::from("src/app.rs"), PathBuf::from("elsewhere.rs")]);
        let digest = digest_of(&source, Some(&edited)).expect("digest");
        assert_eq!(
            digest.chat,
            Some(ChatShare {
                files: 1,
                added: 12,
                removed: 3
            })
        );
        assert_eq!(
            digest.provenance().as_deref(),
            Some("1 edited in this chat")
        );
        let none = HashSet::new();
        let digest = digest_of(&source, Some(&none)).expect("digest");
        assert_eq!(
            digest.provenance(),
            None,
            "a change the chat's edits don't name may still be its own, so nothing is claimed"
        );
        let all = source
            .groups
            .iter()
            .flat_map(|group| &group.rows)
            .map(|row| row.entry.path.as_path().to_owned())
            .collect();
        let digest = digest_of(&source, Some(&all)).expect("digest");
        assert_eq!(
            digest.provenance().as_deref(),
            Some("All edited in this chat")
        );
    }

    /// Where untracked files were left out of the status, the counts are
    /// said to be of tracked files only.
    #[test]
    fn omitted_untracked_files_qualify_the_counts() {
        let mut snapshot = snapshot();
        snapshot.status.untracked_omitted = true;
        let source = SourceControlModel::ready(main_key(), &snapshot);
        let digest = digest_of(&source, None).expect("digest");
        assert!(
            digest.headline().contains("tracked files changed"),
            "{}",
            digest.headline()
        );
        snapshot.status.entries.clear();
        let source = SourceControlModel::ready(main_key(), &snapshot);
        let digest = digest_of(&source, None).expect("digest");
        assert_eq!(digest.headline(), "No tracked changes");
    }

    /// An upstream that can't be compared, as one deleted on the remote, is
    /// not said to be up to date.
    #[test]
    fn an_upstream_that_cannot_be_compared_is_not_up_to_date() {
        let mut snapshot = snapshot();
        snapshot.status.entries.clear();
        snapshot.status.tracking = TrackingState::Unknown {
            upstream: Some("refs/remotes/origin/main".into()),
        };
        let source = SourceControlModel::ready(main_key(), &snapshot);
        let digest = digest_of(&source, None).expect("digest");
        assert_eq!(
            digest.branch_state().as_deref(),
            Some("Can't compare with origin/main")
        );
    }

    /// Once nothing is uncommitted, the next step is the branch's: pushing
    /// what it has, said in commits and the remote branch.
    #[test]
    fn a_clean_branch_ahead_of_its_upstream_is_pushed_next() {
        let mut snapshot = snapshot();
        snapshot.status.entries.clear();
        snapshot.status.tracking = TrackingState::Compared {
            upstream: "refs/remotes/origin/main".into(),
            ahead: 1797,
            behind: 0,
        };
        let source = SourceControlModel::ready(main_key(), &snapshot);
        let digest = digest_of(&source, None).expect("digest");
        assert_eq!(digest.headline(), "No uncommitted changes");
        assert_eq!(
            digest.branch_state().as_deref(),
            Some("1,797 commits not pushed to origin/main")
        );
        assert_eq!(
            digest.branch_caption(true).as_deref(),
            Some("Not on origin/main yet"),
            "beside the push button, which counts the commits, the caption names only the destination"
        );
        snapshot.status.tracking = TrackingState::Compared {
            upstream: "refs/remotes/origin/main".into(),
            ahead: 0,
            behind: 0,
        };
        let source = SourceControlModel::ready(main_key(), &snapshot);
        assert_eq!(
            digest_of(&source, None)
                .and_then(|digest| digest.branch_state())
                .as_deref(),
            Some("Up to date with origin/main")
        );
    }
}
