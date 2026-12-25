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
        /// How many of those it is behind by the branch replaced, as amending
        /// does.
        replaces: u64,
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
    pub conflicts: usize,
    pub operation: Option<OperationKind>,
    pub untracked_omitted: bool,
    /// Files the branch has changed in its commits, once they were read.
    pub committed: usize,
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
    /// "Merge in progress", "Rebase in progress", etc., when Git stopped
    /// part-way through a multi-step operation.
    pub fn operation_note(&self) -> Option<&'static str> {
        self.operation.map(|kind| match kind {
            OperationKind::Merge => "Merge in progress",
            OperationKind::Rebase => "Rebase in progress",
            OperationKind::CherryPick => "Cherry-pick in progress",
            OperationKind::Revert => "Revert in progress",
        })
    }

    /// "1 conflict" or "2 conflicts" while Git lists unresolved paths.
    pub fn conflict_note(&self) -> Option<String> {
        match self.conflicts {
            0 => None,
            1 => Some("1 conflict".to_owned()),
            conflicts => Some(format!("{} conflicts", grouped_count(conflicts as u64))),
        }
    }

    /// Conflict or in-progress Git operation detail shown beneath the
    /// headline when it did not already lead the summary.
    pub fn attention_note(&self) -> Option<String> {
        if self.conflicts > 0 && self.conflicts == self.files {
            return self.operation_note().map(str::to_owned);
        }
        if self.conflicts == 0 {
            return None;
        }
        match (self.conflict_note(), self.operation_note()) {
            (Some(conflicts), Some(operation)) => Some(format!("{conflicts} · {operation}")),
            (Some(conflicts), None) => Some(conflicts),
            (None, _) => None,
        }
    }

    /// Combined conflict and in-progress operation note for tooltips.
    fn attention_summary(&self) -> Option<String> {
        match (self.operation_note(), self.conflict_note()) {
            (Some(operation), Some(conflicts)) => Some(format!("{operation} · {conflicts}")),
            (Some(operation), None) => Some(operation.to_owned()),
            (None, Some(conflicts)) => Some(conflicts),
            (None, None) => None,
        }
    }

    /// Whether the headline itself carries an attention tone rather than a
    /// plain file count.
    fn headline_tone(&self) -> Option<BadgeTone> {
        if self.conflicts > 0 && self.conflicts == self.files {
            Some(BadgeTone::Danger)
        } else if self.conflicts == 0 && self.operation.is_some() {
            Some(BadgeTone::Warning)
        } else {
            None
        }
    }

    fn files_headline(&self) -> String {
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

    /// "13 files changed", "1 conflict", "Merge in progress", or
    /// "No uncommitted changes". A read that skipped untracked files counts
    /// tracked ones only, and says so.
    pub fn headline(&self) -> String {
        if self.conflicts > 0 && self.conflicts == self.files {
            return self.conflict_note().unwrap_or_default();
        }
        if self.conflicts == 0
            && let Some(operation) = self.operation_note()
        {
            return operation.to_owned();
        }
        self.files_headline()
    }

    /// "+1,912 −40", or empty where nothing was measured.
    pub fn lines(&self) -> String {
        lines_label(self.added, self.removed)
    }

    /// "3 files changed on this branch" where all of it is committed, as an
    /// agent that commits its own work leaves it.
    pub fn committed_note(&self) -> Option<String> {
        match (self.files, self.committed) {
            (0, 1) => Some("1 file changed on this branch".to_owned()),
            (0, files @ 2..) => Some(format!(
                "{} files changed on this branch",
                grouped_count(files as u64)
            )),
            _ => None,
        }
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
        if self.conflicts == 0 && self.operation.is_some() && self.files > 0 {
            spoken.push_str(", ");
            spoken.push_str(&self.files_headline());
        }
        if let Some(attention) = self.attention_note() {
            spoken.push_str(", ");
            spoken.push_str(&attention.replace(" · ", ", "));
        }
        if let Some(lines) = spoken_lines(self.added, self.removed) {
            spoken.push_str(", ");
            spoken.push_str(&lines);
        }
        for note in [self.committed_note(), self.unmeasured_note()]
            .into_iter()
            .flatten()
        {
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
                replaces,
                destination,
            } => Some(if *replaces > 0 {
                format!(
                    "{} to push · {}",
                    commits(*ahead),
                    replaced(*replaces, *behind, destination)
                )
            } else if *behind > 0 {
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
                replaces,
                destination,
                ..
            } if beside_push => Some(if *replaces > 0 {
                replaced(*replaces, *behind, destination)
            } else if *behind > 0 {
                format!("{} to pull from {destination}", commits(*behind))
            } else {
                format!("Not on {destination} yet")
            }),
            _ => self.branch_state(),
        }
    }
}

/// What `destination` has that the branch replaced, and beside it what is
/// someone else's.
fn replaced(count: u64, behind: u64, destination: &str) -> String {
    match behind.saturating_sub(count) {
        0 => format!("{} replaced on {destination}", commits(count)),
        new => format!("{} replaced and {new} new on {destination}", commits(count)),
    }
}

pub(super) fn commits(count: u64) -> String {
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
    changes_digest_for(source, edited_under)
}

/// A specific worktree's digest; see [`changes_digest`].
pub fn changes_digest_for<S: std::borrow::Borrow<HashSet<PathBuf>>>(
    source: &SourceControlModel,
    edited_under: impl FnOnce(&Path) -> Option<S>,
) -> Option<ChangesDigest> {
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
        conflicts: totals.conflicts,
        operation: source.operation.as_ref().map(|operation| operation.kind),
        untracked_omitted: totals.untracked_omitted,
        committed: match &source.branch_changes {
            BranchChanges::Ready(branch) if source.branch.is_some() => branch.rows.len(),
            _ => 0,
        },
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
                    replaces: source.upstream_replaced,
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

/// What the summary offers.
pub struct SummaryActions<'a, M> {
    /// Inline: pressing the summary shows or hides the list beneath it,
    /// with whether it is shown.
    pub disclosure: Option<(bool, M)>,
    /// A review in an editor pane: the icon button's tooltip/accessible label
    /// and what it sends.
    pub review: Option<(Cow<'a, str>, M)>,
    pub enabled: bool,
}

/// The inspector's summary of a worktree's changes: one compact row showing
/// how many files and lines changed (with optional chat provenance beneath),
/// clicking the row toggles the file list beneath, and a dense diff icon
/// button opens the first change in an editor pane.
///
/// Remote/upstream divergence stays in tooltips (and the header's quiet push
/// icon when commits are ahead) rather than cluttering the summary.
pub fn changes_summary<'a, M: Clone + 'a>(
    digest: &ChangesDigest,
    actions: SummaryActions<'a, M>,
) -> Element<'a, M> {
    let mut counts: Vec<Element<'a, M>> = Vec::with_capacity(2);
    if digest.added > 0 {
        counts.push(
            design::caption(format!("+{}", grouped_count(digest.added)))
                .wrapping(cosmic::iced::widget::text::Wrapping::None)
                .class(theme::Text::Custom(design::added_text))
                .into(),
        );
    }
    if digest.removed > 0 {
        counts.push(
            design::caption(format!("−{}", grouped_count(digest.removed)))
                .wrapping(cosmic::iced::widget::text::Wrapping::None)
                .class(theme::Text::Custom(design::removed_text))
                .into(),
        );
    }
    // The line counts stay whole where the row is short, and the words give
    // way after the number of files that leads them.
    let headline_tone = digest.headline_tone();
    let headline_text = match headline_tone {
        Some(BadgeTone::Danger) => crate::ui_controls::fade_text(digest.headline())
            .class(theme::Text::Custom(design::destructive_text)),
        Some(BadgeTone::Warning) => crate::ui_controls::fade_text(digest.headline())
            .class(theme::Text::Custom(design::warning_text)),
        _ => crate::ui_controls::fade_text(digest.headline()),
    };
    let headline: Element<'a, M> = match headline_tone {
        Some(tone) => widget::row::with_children(vec![
            toned_icon_sized(Icon::Warning, tone, design::LEADING_ICON_SIZE),
            headline_text.into(),
        ])
        .spacing(space::XS)
        .align_y(Alignment::Center)
        .into(),
        None => headline_text.into(),
    };
    let mut lines: Vec<Element<'a, M>> = vec![if counts.is_empty() {
        headline
    } else {
        crate::ui_controls::trailing(
            headline,
            widget::row::with_children(counts)
                .spacing(space::XS)
                .align_y(Alignment::Center),
            space::XS,
        )
    }];
    if let Some(attention) = digest.attention_note() {
        let (tone, text_style): (
            BadgeTone,
            fn(&cosmic::Theme) -> cosmic::iced::widget::text::Style,
        ) = if digest.conflicts > 0 && headline_tone.is_none() {
            (BadgeTone::Danger, design::destructive_text)
        } else {
            (BadgeTone::Warning, design::warning_text)
        };
        let caption = crate::ui_controls::FadeText::caption(attention)
            .class(theme::Text::Custom(text_style))
            .width(Length::Fill);
        lines.push(if headline_tone.is_none() {
            widget::row::with_children(vec![
                toned_icon_sized(Icon::Warning, tone, design::COMPACT_ICON_SIZE),
                caption.into(),
            ])
            .spacing(space::XS)
            .align_y(Alignment::Center)
            .width(Length::Fill)
            .into()
        } else {
            caption.into()
        });
    }
    let mut details = Vec::with_capacity(4);
    if digest.files > 0 {
        if digest.conflicts == 0 && digest.operation.is_some() {
            details.push(digest.files_headline());
        }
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
    details.extend(digest.committed_note());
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
    let enabled = actions.enabled;
    let what = if digest.files > 0 { "files" } else { "details" };
    let headline: Element<'a, M> = match actions.disclosure {
        Some((shown, message)) => {
            let chevron = widget::container(crate::ui_controls::passive_icon(
                if shown {
                    Icon::ChevronDown
                } else {
                    Icon::ChevronRight
                }
                .handle(),
                design::LEADING_ICON_SIZE,
            ))
            .center_x(Length::Fixed(design::list::ICON))
            .center_y(Length::Shrink);
            let base_tip = format!("{} {what}", if shown { "Hide" } else { "Show" });
            let attention = if shown {
                None
            } else {
                digest.attention_summary()
            };
            let tip: crate::interaction::TipBody<'static> = match attention {
                Some(attention) if digest.conflicts > 0 => {
                    crate::interaction::RichTip::new(base_tip)
                        .error(attention)
                        .into()
                }
                Some(attention) => crate::interaction::RichTip::new(base_tip)
                    .warning(attention)
                    .into(),
                None => base_tip.into(),
            };
            let button = widget::button::custom(
                widget::row::with_children(vec![chevron.into(), text.into()])
                    .spacing(design::list::GAP)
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
            .on_press_maybe(enabled.then_some(message));
            crate::interaction::tooltip(button, tip)
        }
        None => widget::container(text)
            .padding([space::XS, design::list::INSET])
            .width(Length::Fill)
            .into(),
    };
    let mut row: Vec<Element<'a, M>> = Vec::with_capacity(2);
    row.push(headline);
    if let Some((label, message)) = actions.review.filter(|_| digest.files > 0) {
        row.push(
            crate::ui_controls::icon_button(Icon::Diff, label)
                .dense()
                .on_press_maybe(enabled.then_some(message))
                .into(),
        );
    }
    widget::row::with_children(row)
        .spacing(space::XS)
        .align_y(Alignment::Center)
        .width(Length::Fill)
        .into()
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;

    #[test]
    fn summary_stays_single_row_with_icon_review_and_no_divergence_noise() {
        use crate::ui_controls::accessibility_probe::headless_renderer;
        use cosmic::iced::{
            Size,
            advanced::{Layout, layout, widget::Tree},
            mouse,
        };

        let renderer = headless_renderer();
        let mut digest = digest_of(&source_control(), None).unwrap();
        digest.branch = NextStep::Push {
            ahead: 5,
            behind: 401,
            replaces: 0,
            destination: "origin/fix/very-long-branch-name".into(),
        };
        for inspector_width in [design::INSPECTOR_MIN_WIDTH, design::INSPECTOR_DEFAULT_WIDTH] {
            let mut summary = changes_summary(
                &digest,
                SummaryActions {
                    disclosure: Some((false, ())),
                    review: Some((Cow::Borrowed("Review changes"), ())),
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
            let labels: Vec<String> = accessible
                .root()
                .iter()
                .chain(accessible.children())
                .filter_map(|node| node.node().label().map(ToOwned::to_owned))
                .collect();
            assert!(
                !labels
                    .iter()
                    .any(|label| label.contains("to pull") || label.contains("Push")),
                "divergence and push clutter must stay out of the summary: {labels:?}"
            );
            let bounds = |label: &str| {
                accessible
                    .root()
                    .iter()
                    .chain(accessible.children())
                    .find(|node| node.node().label() == Some(label))
                    .unwrap_or_else(|| panic!("missing {label} at {width}px in {labels:?}"))
                    .node()
                    .bounds()
                    .unwrap()
            };
            let disclosure = bounds(&format!("{}, files hidden", digest.spoken()));
            let review = bounds("Review changes");
            assert!(review.x1 <= f64::from(width));
            assert!(disclosure.x1 <= review.x0);
            assert!(
                ((disclosure.y0 + disclosure.y1) - (review.y0 + review.y1)).abs() < 2.0,
                "disclosure and review icon stay aligned on one row at {inspector_width}px"
            );
            assert!(
                (review.width() - f64::from(design::DENSE_ROW_HEIGHT)).abs() < 0.5
                    && (review.height() - f64::from(design::DENSE_ROW_HEIGHT)).abs() < 0.5,
                "review control uses dense icon sizing: {review:?}"
            );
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
            "4 files changed, 1 conflict, 12 lines added, 3 removed, 2 files without line counts"
        );
        assert_eq!(digest.conflicts, 1);
        assert_eq!(digest.attention_note().as_deref(), Some("1 conflict"));
        assert_eq!(digest.untracked, 1);
        assert_eq!(digest.provenance(), None, "no conversation, no share");
        assert_eq!(digest.next, NextStep::Resolve(1), "a conflict comes first");
        assert_eq!(
            digest.branch_state().as_deref(),
            Some("2 commits not pushed to origin/main"),
            "where the branch stands is said whatever is uncommitted"
        );
    }

    /// An agent that commits its own work leaves nothing uncommitted, and the
    /// summary still says there is work to look at.
    #[test]
    fn a_clean_branch_says_what_it_has_committed() {
        let mut snapshot = snapshot();
        snapshot.status.entries.clear();
        let mut source = SourceControlModel::ready(main_key(), &snapshot);
        let digest = digest_of(&source, None).unwrap();
        assert_eq!(digest.committed_note(), None);
        assert_eq!(digest.spoken(), "No uncommitted changes");

        let entries = ["a.rs", "b.rs"].map(|path| crate::repository::DiffEntry {
            path: repo_path(path),
            old_path: None,
            kind: ChangeKind::Modified,
            added_lines: Some(1),
            removed_lines: Some(0),
        });
        source.branch_changes = BranchChanges::Ready(Arc::new(BranchChangesModel::new(
            crate::repository::BranchComparison {
                base_ref: ref_name("refs/heads/trunk"),
                base_oid: oid_of(0x22),
                head: oid_of(0x11),
                merge_base: oid_of(0x22),
                entries: entries.into(),
            },
        )));
        let digest = digest_of(&source, None).unwrap();
        assert_eq!(digest.headline(), "No uncommitted changes");
        assert_eq!(
            digest.spoken(),
            "No uncommitted changes, 2 files changed on this branch"
        );

        source.branch = None;
        let detached = digest_of(&source, None).unwrap();
        assert_eq!(detached.committed_note(), None, "there is no branch");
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

    #[test]
    fn a_branch_that_replaced_its_upstreams_commits_has_none_to_pull() {
        let mut snapshot = snapshot();
        snapshot.status.tracking = TrackingState::Compared {
            upstream: "refs/remotes/origin/main".into(),
            ahead: 1,
            behind: 1,
        };
        snapshot.upstream_replaced = 1;
        let source = SourceControlModel::ready(main_key(), &snapshot);
        let digest = digest_of(&source, None).unwrap();
        assert_eq!(
            digest.branch_state().as_deref(),
            Some("1 commit to push · 1 commit replaced on origin/main")
        );
        assert_eq!(
            digest.branch_caption(true).as_deref(),
            Some("1 commit replaced on origin/main")
        );
        // Someone has pushed on top of it since.
        snapshot.status.tracking = TrackingState::Compared {
            upstream: "refs/remotes/origin/main".into(),
            ahead: 1,
            behind: 3,
        };
        let source = SourceControlModel::ready(main_key(), &snapshot);
        assert_eq!(
            digest_of(&source, None).unwrap().branch_state().as_deref(),
            Some("1 commit to push · 1 commit replaced and 2 new on origin/main")
        );
    }

    #[test]
    fn inspector_header_push_is_quiet_icon_and_hidden_when_only_behind() {
        use crate::ui_controls::accessibility_probe::headless_renderer;
        let renderer = headless_renderer();

        // Ahead and behind: inspector header shows a quiet icon-only Push button
        // (tooltip/name names the destination, no "↑5 ↓401" text clutter).
        let mut ahead = snapshot();
        ahead.status.tracking = TrackingState::Compared {
            upstream: "refs/remotes/origin/main".into(),
            ahead: 5,
            behind: 401,
        };
        let ahead_source = SourceControlModel::ready(main_key(), &ahead);
        let model = panel_model().with_source_control(Some(ahead_source));
        let state = panel_state(&model);
        let panel = git_inspector_panel_for(
            &model,
            &state,
            model.source_control.as_ref(),
            PanelScope::Pane(CardId::new()),
            false,
        );
        let mut upload = panel
            .upload
            .expect("ahead branch keeps a quiet push icon in header");
        let names = {
            use cosmic::iced::{
                Size,
                advanced::{Layout, layout, widget::Tree},
                mouse,
            };
            let mut tree = Tree::new(&upload);
            let root = upload.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(300.0, 100.0)),
            );
            let accessible = upload.as_widget().a11y_nodes(
                Layout::new(&root),
                &tree,
                mouse::Cursor::Unavailable,
            );
            accessible
                .root()
                .iter()
                .chain(accessible.children())
                .filter_map(|node| node.node().label().map(ToOwned::to_owned))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            names.len(),
            1,
            "inspector push must be icon-only with no divergence text beside it: {names:?}"
        );
        assert!(names[0].starts_with("Push 5 commits"), "{names:?}");

        // Behind only (ahead == 0, behind == 401): inspector header hides Push entirely.
        let mut behind_only = snapshot();
        behind_only.status.tracking = TrackingState::Compared {
            upstream: "refs/remotes/origin/main".into(),
            ahead: 0,
            behind: 401,
        };
        let behind_source = SourceControlModel::ready(main_key(), &behind_only);
        let behind_model = panel_model().with_source_control(Some(behind_source));
        let behind_panel = git_inspector_panel_for(
            &behind_model,
            &state,
            behind_model.source_control.as_ref(),
            PanelScope::Pane(CardId::new()),
            false,
        );
        assert!(
            behind_panel.upload.is_none(),
            "behind-only branch should not show push clutter in inspector header"
        );
    }

    #[test]
    fn commit_drafts_and_confirmations_isolate_primary_and_secondary_worktrees() {
        let model = panel_model();
        let mut state = panel_state(&model);
        let primary = state.active_worktree().unwrap().clone();
        let secondary = ActiveWorktreeKey {
            project_id: primary.project_id,
            worktree_id: WorktreeId::new(),
            canonical_path: PathBuf::from("/repo/other-worktree"),
        };
        state.set_secondary_worktrees(HashSet::from([secondary.clone()]));

        // Typing in the secondary worktree's commit box does not overwrite the
        // primary worktree's draft, and each settles its own submitted revision.
        state.apply(&SidebarAction::CommitMessageChanged {
            key: primary.clone(),
            message: "Primary commit".into(),
        });
        state.apply(&SidebarAction::CommitMessageChanged {
            key: secondary.clone(),
            message: "Secondary commit".into(),
        });
        assert_eq!(state.commit_message_for(&primary), "Primary commit");
        assert_eq!(state.commit_message_for(&secondary), "Secondary commit");

        let rev = state
            .submitted_commit_revision(&secondary, "Secondary commit", false)
            .expect("secondary worktree commit tracks its own revision");
        state.clear_submitted_commit(&secondary, rev);
        assert_eq!(state.commit_message_for(&secondary), "");
        assert_eq!(
            state.commit_message_for(&primary),
            "Primary commit",
            "clearing the secondary draft must leave the primary draft intact"
        );

        // Secondary worktrees accept abort and conflict-marker confirmations,
        // while unknown/closed worktrees are still rejected.
        state.apply(&SidebarAction::RequestAbortOperation {
            key: secondary.clone(),
            kind: OperationKind::Rebase,
        });
        assert!(state.pending_git_confirmation().is_some());
        state.apply(&SidebarAction::CancelGitConfirmation);
        assert!(state.pending_git_confirmation().is_none());

        let unknown = ActiveWorktreeKey {
            project_id: primary.project_id,
            worktree_id: WorktreeId::new(),
            canonical_path: PathBuf::from("/repo/closed-worktree"),
        };
        state.apply(&SidebarAction::RequestAbortOperation {
            key: unknown,
            kind: OperationKind::Rebase,
        });
        assert!(state.pending_git_confirmation().is_none());
    }

    #[test]
    fn active_merge_conflict_surfaces_in_collapsed_summary_instead_of_plain_file_count() {
        use crate::ui_controls::accessibility_probe::headless_renderer;
        use cosmic::iced::{
            Size,
            advanced::{Layout, layout, widget::Tree},
            mouse,
        };

        let mut snap = snapshot();
        snap.status.dirty = DirtyState {
            staged: 0,
            unstaged: 0,
            untracked: 0,
            conflicted: 1,
            submodule: 0,
        };
        snap.status.entries = vec![ChangedPath {
            conflict: Some(ConflictKind::BothModified),
            ..changed(
                repo_path("app.py"),
                ChangeArea::Conflict,
                ChangeKind::Unmerged,
                None,
            )
        }];
        snap.operation = Some(InProgressOperation {
            kind: OperationKind::Merge,
            pending_commit: true,
            sequence: false,
            subject: None,
            progress: None,
            message: Some("Merge branch 'main'".into()),
        });

        let source = SourceControlModel::ready(main_key(), &snap);
        let digest = digest_of(&source, None).expect("digest");
        assert_eq!(digest.conflicts, 1);
        assert_eq!(digest.operation, Some(OperationKind::Merge));
        assert_eq!(digest.headline(), "1 conflict");
        assert_ne!(digest.headline(), "1 file changed");
        assert_eq!(digest.headline_tone(), Some(BadgeTone::Danger));
        assert_eq!(
            digest.attention_note().as_deref(),
            Some("Merge in progress")
        );
        assert_eq!(digest.spoken(), "1 conflict, Merge in progress");

        let renderer = headless_renderer();
        for inspector_width in [design::INSPECTOR_MIN_WIDTH, design::INSPECTOR_DEFAULT_WIDTH] {
            let mut summary = changes_summary(
                &digest,
                SummaryActions {
                    disclosure: Some((false, ())),
                    review: Some((Cow::Borrowed("Review changes"), ())),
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
            let labels: Vec<String> = accessible
                .root()
                .iter()
                .chain(accessible.children())
                .filter_map(|node| node.node().label().map(ToOwned::to_owned))
                .collect();
            assert!(
                labels
                    .iter()
                    .any(|label| label == "1 conflict, Merge in progress, files hidden"),
                "collapsed toggle must announce the conflict and merge at {inspector_width}px: {labels:?}"
            );
        }
    }

    #[test]
    fn partial_conflicts_during_operation_keep_file_count_and_show_conflict_attention() {
        let mut snap = snapshot();
        snap.status.dirty = DirtyState {
            staged: 1,
            unstaged: 1,
            untracked: 1,
            conflicted: 2,
            submodule: 0,
        };
        snap.status.entries.push(ChangedPath {
            conflict: Some(ConflictKind::BothModified),
            ..changed(
                repo_path("src/other.rs"),
                ChangeArea::Conflict,
                ChangeKind::Unmerged,
                None,
            )
        });
        snap.operation = Some(InProgressOperation {
            kind: OperationKind::Rebase,
            pending_commit: false,
            sequence: true,
            subject: Some("main".into()),
            progress: Some((2, 4)),
            message: None,
        });

        let source = SourceControlModel::ready(main_key(), &snap);
        let digest = digest_of(&source, None).expect("digest");
        assert_eq!(digest.files, 5);
        assert_eq!(digest.conflicts, 2);
        assert_eq!(digest.headline(), "5 files changed");
        assert_eq!(digest.headline_tone(), None);
        assert_eq!(
            digest.attention_note().as_deref(),
            Some("2 conflicts · Rebase in progress")
        );
        assert_eq!(
            digest.spoken(),
            "5 files changed, 2 conflicts, Rebase in progress, 12 lines added, 3 removed, 2 files without line counts"
        );
    }

    #[test]
    fn in_progress_operation_with_zero_conflicts_surfaces_operation_status() {
        for (kind, expected) in [
            (OperationKind::Merge, "Merge in progress"),
            (OperationKind::Rebase, "Rebase in progress"),
            (OperationKind::CherryPick, "Cherry-pick in progress"),
            (OperationKind::Revert, "Revert in progress"),
        ] {
            let mut snap = snapshot();
            snap.status.dirty = DirtyState::default();
            snap.status.entries.clear();
            snap.operation = Some(InProgressOperation {
                kind,
                pending_commit: kind == OperationKind::Merge,
                sequence: kind != OperationKind::Merge,
                subject: None,
                progress: None,
                message: None,
            });
            let source = SourceControlModel::ready(main_key(), &snap);
            let digest = digest_of(&source, None).expect("digest");
            assert_eq!(digest.headline(), expected);
            assert_eq!(digest.headline_tone(), Some(BadgeTone::Warning));
            assert_eq!(digest.attention_note(), None);
            assert_eq!(digest.spoken(), expected);
        }

        // Resolved merge with a staged file ready to commit still leads with
        // the in-progress merge while keeping the file count in the summary.
        let mut snap = snapshot();
        snap.status.dirty = DirtyState {
            staged: 1,
            unstaged: 0,
            untracked: 0,
            conflicted: 0,
            submodule: 0,
        };
        snap.status.entries = vec![changed(
            repo_path("app.py"),
            ChangeArea::Staged,
            ChangeKind::Modified,
            Some((4, 1)),
        )];
        snap.operation = Some(InProgressOperation {
            kind: OperationKind::Merge,
            pending_commit: true,
            sequence: false,
            subject: None,
            progress: None,
            message: Some("Merge branch 'main'".into()),
        });
        let source = SourceControlModel::ready(main_key(), &snap);
        let digest = digest_of(&source, None).expect("digest");
        assert_eq!(digest.headline(), "Merge in progress");
        assert_eq!(digest.headline_tone(), Some(BadgeTone::Warning));
        assert_eq!(digest.attention_note(), None);
        assert_eq!(
            digest.spoken(),
            "Merge in progress, 1 file changed, 4 lines added, 1 removed"
        );
    }

    #[test]
    fn ordinary_edits_without_conflicts_or_operations_keep_plain_headline() {
        let mut snap = snapshot();
        snap.status.dirty = DirtyState {
            staged: 0,
            unstaged: 1,
            untracked: 0,
            conflicted: 0,
            submodule: 0,
        };
        snap.status.entries = vec![changed(
            repo_path("app.py"),
            ChangeArea::Unstaged,
            ChangeKind::Modified,
            Some((3, 1)),
        )];
        snap.operation = None;

        let source = SourceControlModel::ready(main_key(), &snap);
        let digest = digest_of(&source, None).expect("digest");
        assert_eq!(digest.conflicts, 0);
        assert_eq!(digest.operation, None);
        assert_eq!(digest.headline(), "1 file changed");
        assert_eq!(digest.headline_tone(), None);
        assert_eq!(digest.attention_note(), None);
        assert_eq!(digest.spoken(), "1 file changed, 3 lines added, 1 removed");
    }
}
