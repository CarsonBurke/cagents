//! Where a review of a worktree's changes starts, and the step that ships
//! them.

use super::*;

/// The worktree's uncommitted changes, counted once per read.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Totals {
    /// Distinct changed paths; a path both staged and unstaged is one.
    pub files: usize,
    pub conflicts: usize,
    /// The read skipped untracked files, so none are counted.
    pub untracked_omitted: bool,
}

/// Where each changed path is first listed, as its group and its place in it,
/// so a digest finds a chat's first change by looking up the files it edited
/// rather than walking every change. The rows it indexes never change once
/// read, so it is built at most once per read, and equal reads stay equal
/// whether or not it has been built.
#[derive(Clone, Default)]
pub(super) struct ChangedIndex(std::sync::OnceLock<HashMap<PathBuf, (usize, usize)>>);

impl ChangedIndex {
    fn of(&self, groups: &[ChangeGroup]) -> &HashMap<PathBuf, (usize, usize)> {
        self.0.get_or_init(|| {
            let mut index = HashMap::new();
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
                    index
                        .entry(row.entry.path.as_path().to_owned())
                        .or_insert((group_index, row_index));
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
        let mut totals = Self {
            untracked_omitted,
            ..Self::default()
        };
        for group in groups {
            for row in &group.rows {
                if paths.insert(&row.entry.path) && group.area == ChangeArea::Conflict {
                    totals.conflicts += 1;
                }
            }
        }
        totals.files = paths.len();
        totals
    }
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

/// Where a review of a worktree's changes starts, and its next step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangesDigest {
    pub key: ActiveWorktreeKey,
    /// The change a review opens on: the first this conversation made, else
    /// the first the list shows.
    pub first: Option<(ChangeArea, RepoPath)>,
    pub next: NextStep,
    /// Where the branch stands whatever is uncommitted: push, publish, up
    /// to date or nothing.
    pub branch: NextStep,
}

/// `"1 conflict"` or `"1,000 conflicts"`, or `None` when `conflicts` is zero.
pub fn conflicts_label(conflicts: u64) -> Option<String> {
    match conflicts {
        0 => None,
        1 => Some("1 conflict".to_owned()),
        conflicts => Some(format!("{} conflicts", grouped_count(conflicts))),
    }
}

impl ChangesDigest {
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

/// The bound worktree's digest. `edited_under` is handed the worktree's
/// root and gives the paths within it, relative to it, that the
/// conversation the inspector follows edited, whose first change leads.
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
    let chat_first = edited.and_then(|edited| {
        let changed = source.changed.of(&source.groups);
        let &(group, row) = edited.iter().filter_map(|path| changed.get(path)).min()?;
        let entry = &source.groups[group].rows[row].entry;
        Some((entry.area, entry.path.clone()))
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

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;

    /// The fixture has a conflict among its changes, and commits to push.
    #[test]
    fn a_conflict_comes_before_the_branchs_own_step() {
        let source = source_control();
        let digest = digest_of(&source, None).expect("a ready worktree has a digest");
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
            digest.first,
            Some((ChangeArea::Unstaged, repo_path("src/actual"))),
            "Review opens the change the edit made, not the link's"
        );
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
            extra_changed_files: 0,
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
            extra_changed_files: 0,
        });
        assert!(state.pending_git_confirmation().is_none());
    }

    #[test]
    fn conflicts_are_counted_in_words() {
        assert_eq!(conflicts_label(0), None);
        assert_eq!(conflicts_label(1).as_deref(), Some("1 conflict"));
        assert_eq!(conflicts_label(1_000).as_deref(), Some("1,000 conflicts"));
    }
}
