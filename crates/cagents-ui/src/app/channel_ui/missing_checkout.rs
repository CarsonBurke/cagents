//! A channel whose worktree is gone from disk.
//!
//! A channel records the worktree it works in. When that worktree is removed
//! outside this window, or a strip whose worktree was already gone was moved
//! into a channel when the daemon started, the channel keeps its panes and
//! their conversations, and they start in the project's main checkout. The
//! window says so while the channel is shown, and offers the two ways out:
//! make the worktree again where it was, or delete the channel.
use super::*;
use crate::app::shared_views::{CheckoutRefusal, SavedCheckoutWait};
use crate::app::worktree_dialog::WorktreeDraft;
use crate::app::worktree_ui::listed_worktree;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Opens the new-worktree dialog on the channel's branch and folder.
    Recreate(ChannelId),
    /// Rechecks the saved checkout before offering the channel to the registry.
    RetrySharing(ChannelId),
    /// Ends the moment a retry shows as in progress.
    RetryShown(ChannelId),
    /// Shows or hides why sharing failed, in technical terms.
    ToggleDetails(ChannelId),
    /// Deletes the channel, closing its panes, once confirmed.
    Close(ChannelId),
}

/// Why a channel's saved worktree is out of reach.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::app) enum Absence {
    /// The worktree is no longer listed: it was removed, and can be made
    /// again where it was.
    Removed,
    /// Another folder is at its saved path, so it cannot be made there and
    /// the channel is held in this window until that folder moves.
    Occupied,
    /// Its folder still points at the repository, but Git no longer lists
    /// it: no retry confirms it while the folder is there, so the channel is
    /// held in this window until it moves and the worktree is made again.
    Forgotten,
    /// The worktree is listed but couldn't be confirmed, so the channel is
    /// held in this window until a retry succeeds.
    Unverified,
}

/// What the notice needs about the missing worktree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::app) struct Missing {
    pub(in crate::app) channel: ChannelId,
    pub(in crate::app) project_id: ProjectId,
    pub(in crate::app) project: String,
    pub(in crate::app) repository: PathBuf,
    pub(in crate::app) path: PathBuf,
    /// The branch the worktree was last seen on, when this window listed it.
    /// A channel's name is no guide: it may be the folder's, or the user's.
    pub(in crate::app) branch: Option<String>,
    pub(in crate::app) absence: Absence,
    /// Whether the channel is held in this window, refused by the registry.
    pub(in crate::app) refused: bool,
    /// Whether the person's last Retry sharing failed too.
    pub(in crate::app) retry_failed: bool,
    /// Whether a Retry sharing is in progress, or was chosen a moment ago.
    pub(in crate::app) retrying: bool,
    /// Why the checkout couldn't be confirmed, in technical terms, when no
    /// plainer explanation covers it.
    pub(in crate::app) detail: Option<String>,
    label: String,
}

const RETRY_SHARING_ID: &str = "missing-checkout.retry-sharing";

/// The most of a path the banner shows before eliding its middle.
const SHORT_PATH_CHARS: usize = 40;

/// How long a retry shows as in progress, at least.
const RETRY_FEEDBACK: std::time::Duration = std::time::Duration::from_millis(700);

impl Missing {
    /// What the worktree is called: its branch, else its folder's name.
    pub(in crate::app) fn label(&self) -> &str {
        &self.label
    }

    /// Whether the worktree can be made again where it was: not while
    /// another folder holds that place, nor while it is still listed.
    pub(in crate::app) fn recreatable(&self) -> bool {
        self.absence == Absence::Removed
    }

    /// What the window says about it, in the banner over the panes: one
    /// sentence naming the folder and why the channel isn't shared.
    pub(in crate::app) fn notice(&self) -> String {
        let label = self.label();
        let path = short_path(&self.path);
        if !self.held() {
            return format!(
                "The {label} worktree at {path} was removed. New terminals open in {}'s main checkout.",
                self.project
            );
        }
        let reason = match self.absence {
            Absence::Removed => format!("the {label} worktree at {path} was removed"),
            Absence::Occupied => format!("{path} is a different folder, not the {label} worktree"),
            Absence::Forgotten => {
                format!("Git no longer lists {path} as the {label} worktree")
            }
            Absence::Unverified => format!("the {label} worktree at {path} couldn't be confirmed"),
        };
        // A retry under way shows on its button; the text keeps saying what
        // was last found until the retry answers.
        let lead = if self.retry_failed {
            "Still blocked"
        } else {
            "This channel isn't shared"
        };
        format!("{lead}: {reason}.")
    }

    /// What the inspector says in place of the worktree's changes: a heading
    /// and what to do about it.
    pub(in crate::app) fn explanation(&self) -> (String, String) {
        let label = self.label();
        let project = &self.project;
        let meanwhile = format!("Until then, new terminals open in {project}'s main checkout.");
        match self.absence {
            Absence::Removed if !self.held() => (
                format!("{label} was removed"),
                "Its changes and files show here again once the worktree is recreated.".to_owned(),
            ),
            Absence::Removed => (
                format!("{label} was removed"),
                format!("Recreate the worktree, then choose Retry sharing. {meanwhile}"),
            ),
            Absence::Occupied => (
                format!("A different folder is where {label} was"),
                format!(
                    "Move {} elsewhere, then choose Retry sharing. {meanwhile}",
                    crate::ui_controls::display_path(&self.path)
                ),
            ),
            Absence::Forgotten => (
                format!("Git no longer lists {label}"),
                format!(
                    "Its files are still in {}, but Git can't use that folder as a worktree again. Move it elsewhere and choose Retry sharing, then recreate the worktree and copy back any changes you need. {meanwhile}",
                    crate::ui_controls::display_path(&self.path)
                ),
            ),
            Absence::Unverified => (
                format!("{label} couldn't be confirmed"),
                format!("Choose Retry sharing to check it again. {meanwhile}"),
            ),
        }
    }

    /// Whether the channel is held in this window rather than shared.
    fn held(&self) -> bool {
        self.refused
    }
}

/// `path` with the home directory as `~`, its middle elided to keep it short
/// while the folder's own name and its nearest parents stay.
fn short_path(path: &Path) -> String {
    let full = crate::ui_controls::display_path(path);
    if full.chars().count() <= SHORT_PATH_CHARS {
        return full.into_owned();
    }
    let mut parts = full.split('/');
    let head = parts.next().unwrap_or_default();
    let rest = parts.collect::<Vec<_>>();
    let mut length = head.chars().count() + "/…".chars().count();
    let mut kept = 0;
    for part in rest.iter().rev() {
        let added = part.chars().count() + 1;
        if kept > 0 && length + added > SHORT_PATH_CHARS {
            break;
        }
        length += added;
        kept += 1;
    }
    if kept == rest.len() {
        return full.into_owned();
    }
    format!("{head}/…/{}", rest[rest.len() - kept..].join("/"))
}

fn label(branch: Option<&str>, path: &Path) -> String {
    branch.map_or_else(
        || {
            path.file_name().map_or_else(
                || path.display().to_string(),
                |name| name.to_string_lossy().into_owned(),
            )
        },
        str::to_owned,
    )
}

impl Cagents {
    pub(in crate::app) fn checkout_sharing_refused(&self, id: ChannelId) -> bool {
        self.shared_views
            .refused_saved_checkouts
            .contains_key(&crate::workspace_model::views::Scope::Channel(id))
    }

    /// Records the branch of each worktree `project_id` lists, for the
    /// channel whose worktree is later removed.
    pub(in crate::app) fn remember_worktree_branches(&mut self, project_id: ProjectId) {
        let Some(project) = self.sidebar_model.project(project_id) else {
            return;
        };
        for worktree in &project.worktrees {
            if let Some(branch) = &worktree.branch {
                let branch = branch.strip_prefix("refs/heads/").unwrap_or(branch);
                self.channel_ui
                    .known_branches
                    .insert(worktree.path.clone(), branch.to_owned());
            }
        }
    }

    /// The worktree channel `id` records, when its project's worktrees have
    /// been listed and none of them is it. A project still loading, or one
    /// whose checkout cannot be read, says nothing yet.
    pub(in crate::app) fn missing_checkout(&self, id: ChannelId) -> Option<Missing> {
        let channel = self
            .durable
            .channels
            .iter()
            .find(|channel| channel.id == id)?;
        let path = channel.checkout.as_deref()?;
        let project = self.sidebar_model.project(channel.project_id)?;
        let scope = crate::workspace_model::views::Scope::Channel(id);
        // A held channel says so whatever its project's listing shows.
        let refusal = self.shared_views.refused_saved_checkouts.get(&scope);
        let refused = refusal.is_some();
        // A reload keeps the last listing until the new one lands, and that
        // listing still answers: the notice must not lapse for a refresh.
        let unread = project.kind != ProjectKind::Git
            || project.worktrees.is_empty()
            || project.unreachable.is_some();
        if !refused && unread {
            return None;
        }
        let listed = listed_worktree(project, &self.known_worktree_roots, path).is_some();
        let present = matches!(refusal, Some(CheckoutRefusal::Failed { present: true, .. }));
        let absence = if refusal == Some(&CheckoutRefusal::Occupied) {
            Absence::Occupied
        } else if listed && refused {
            Absence::Unverified
        } else if present {
            // Only a listing can say that Git forgot the folder.
            if unread {
                Absence::Unverified
            } else {
                Absence::Forgotten
            }
        } else if listed {
            return None;
        } else {
            Absence::Removed
        };
        let branch = self.channel_ui.known_branches.get(path).cloned();
        Some(Missing {
            channel: id,
            project_id: project.id,
            project: project.name.clone(),
            repository: project.repository.clone(),
            path: path.to_path_buf(),
            label: label(branch.as_deref(), path),
            branch,
            absence,
            refused,
            retry_failed: self
                .shared_views
                .saved_checkout_retry_failures
                .contains(&scope),
            retrying: self.channel_ui.retrying_checkouts.contains(&id)
                || matches!(
                    self.shared_views.awaiting_saved_checkouts.get(&scope),
                    Some(SavedCheckoutWait::Publication { retry: true, .. })
                ),
            detail: match refusal {
                Some(CheckoutRefusal::Failed { error, .. }) => Some(error.clone()),
                _ => None,
            },
        })
    }

    /// What the source-control panel binds while worktree channel `id` is
    /// shown: its listed checkout, or nothing while that checkout is missing
    /// or not yet confirmed. `None` for a channel that names no worktree.
    pub(in crate::app) fn channel_checkout_focus(&self, id: ChannelId) -> Option<SidebarFocus> {
        let channel = self
            .durable
            .channels
            .iter()
            .find(|channel| channel.id == id)?;
        let checkout = channel.checkout.as_deref()?;
        if self.checkout_sharing_refused(id) {
            return Some(SidebarFocus::Removed);
        }
        let listed = self
            .sidebar_model
            .project(channel.project_id)
            .and_then(|project| listed_worktree(project, &self.known_worktree_roots, checkout));
        Some(
            listed.map_or(SidebarFocus::Removed, |worktree| SidebarFocus::Repository {
                worktree: worktree.to_path_buf(),
            }),
        )
    }

    /// [`Self::missing_checkout`] for the channel holding `card`.
    pub(in crate::app) fn card_missing_checkout(&self, card: CardId) -> Option<Missing> {
        self.durable
            .channels
            .iter()
            .filter(|channel| channel.checkout.is_some())
            .find(|channel| channel.cards.contains(&card))
            .and_then(|channel| self.missing_checkout(channel.id))
    }

    pub(in crate::app) fn update_missing_checkout(&mut self, action: Action) -> Task<Message> {
        // Recreating, sharing and closing act on the primary and this
        // computer's Git.
        if let Action::Recreate(id) | Action::RetrySharing(id) | Action::Close(id) = action
            && self.refuse_channel_elsewhere(id)
        {
            return Task::none();
        }
        match action {
            Action::Recreate(id) => {
                let Some(missing) = self.missing_checkout(id).filter(Missing::recreatable) else {
                    return Task::none();
                };
                // A device's worktree is on the device: neither this
                // computer's Git records nor its worktree dialog reach it.
                if crate::device::is_remote() {
                    return self.recreate_device_worktree(missing);
                }
                // A folder deleted without Git still names its branch in
                // Git's records; one Git removed does not, and then the
                // dialog asks for it rather than guess.
                let branch = missing.branch.or_else(|| {
                    cagents::workspace_model::checkout_branch(&missing.repository, &missing.path)
                });
                self.open_worktree_dialog(
                    missing.project_id,
                    missing.repository,
                    WorktreeDraft {
                        branch: branch.unwrap_or_default(),
                        destination: missing.path.display().to_string(),
                        recreates: Some(missing.label),
                        ..WorktreeDraft::default()
                    },
                    None,
                )
            }
            Action::Close(id) => self.update(Message::Sidebar(SidebarAction::DeleteChannel {
                channel_id: id,
            })),
            Action::RetrySharing(id) => {
                let retry = match self.retry_saved_checkout_sharing(id) {
                    Ok(retry) => retry,
                    Err(reason) => {
                        self.status = Some(TransientNotice::warning(Raised::Asked, reason));
                        return Task::none();
                    }
                };
                self.channel_ui.retrying_checkouts.insert(id);
                let shown = cosmic::task::future(async move {
                    tokio::time::sleep(RETRY_FEEDBACK).await;
                    Message::MissingCheckout(Action::RetryShown(id))
                });
                Task::batch([retry, shown])
            }
            Action::RetryShown(id) => {
                self.channel_ui.retrying_checkouts.remove(&id);
                Task::none()
            }
            Action::ToggleDetails(id) => {
                if !self.channel_ui.checkout_details_open.remove(&id) {
                    self.channel_ui.checkout_details_open.insert(id);
                }
                Task::none()
            }
        }
    }

    /// `content`, which holds the notice and the panes below it. Once sharing
    /// works, Retry sharing is gone and the pane in front has the keyboard.
    pub(in crate::app) fn hand_on_from_missing_checkout<'a>(
        &self,
        content: impl Into<Element<'a, Message>>,
    ) -> Element<'a, Message> {
        let offered = self
            .durable
            .active_channel
            .and_then(|id| self.missing_checkout(id))
            .is_some_and(|missing| missing.refused);
        let next = self.workspace.focused().map_or_else(
            || widget::Id::new(TOOLBAR_FOCUS_ID),
            |card| self.card_keyboard_focus(card),
        );
        crate::interaction::focus_fallbacks(
            content,
            vec![(offered.then(|| widget::Id::new(RETRY_SHARING_ID)), next)],
        )
    }

    /// Recovery controls for the selected channel's missing or refused checkout.
    pub(in crate::app) fn missing_checkout_banner(&self) -> Element<'_, Message> {
        let Some(id) = self.durable.active_channel else {
            return iced::widget::Space::new().height(Length::Shrink).into();
        };
        let Some(missing) = self.missing_checkout(id) else {
            return iced::widget::Space::new().height(Length::Shrink).into();
        };
        let refused = missing.refused;
        let severity = NoticeSeverity::Warning;
        let enabled = !self.modal_is_open();
        // Recreating, sharing and deleting act with this computer's Git and
        // on the primary; for another device's channel each says why not.
        let elsewhere = self
            .channel_elsewhere_device(id)
            .map(super::super::device_refusals::elsewhere_notice);
        let acts = enabled && elsewhere.is_none();
        let explained = |button: Element<'static, Message>| -> Element<'static, Message> {
            match &elsewhere {
                Some(reason) => crate::interaction::tooltip(button, reason.clone()),
                None => button,
            }
        };
        let text = missing.notice();
        let mut actions = Vec::new();
        if missing.recreatable() {
            // A device window waits on the device to make it.
            let recreating = self.recreating_device_worktree(&missing.path);
            actions.push(crate::interaction::tooltip(
                widget::button::text(if recreating {
                    "Recreating worktree…"
                } else {
                    "Recreate worktree"
                })
                .id(widget::Id::new("missing-checkout.recreate"))
                .name("Make the worktree again on its branch, where it was")
                .class(notice_surface_button())
                .on_press_maybe(
                    (acts && !recreating)
                        .then_some(Message::MissingCheckout(Action::Recreate(missing.channel))),
                ),
                elsewhere
                    .clone()
                    .unwrap_or_else(|| missing.path.display().to_string()),
            ));
        }
        if refused {
            // Any publication under way, the person's or a reload's, answers
            // for this channel before another retry could.
            let publishing = matches!(
                self.shared_views
                    .awaiting_saved_checkouts
                    .get(&crate::workspace_model::views::Scope::Channel(id)),
                Some(SavedCheckoutWait::Publication { .. })
            );
            actions.push(explained(
                widget::button::text(if missing.retrying {
                    "Retrying…"
                } else {
                    "Retry sharing"
                })
                .id(widget::Id::new(RETRY_SHARING_ID))
                .class(notice_surface_button())
                .on_press_maybe(
                    (acts && !missing.retrying && !publishing)
                        .then_some(Message::MissingCheckout(Action::RetrySharing(id))),
                )
                .into(),
            ));
        }
        let details_open = self.channel_ui.checkout_details_open.contains(&id);
        if missing.detail.is_some() {
            actions.push(
                widget::button::text(if details_open {
                    "Hide details"
                } else {
                    "Details"
                })
                .id(widget::Id::new("missing-checkout.details"))
                .name(if details_open {
                    "Hide why sharing failed"
                } else {
                    "Show why sharing failed"
                })
                .class(notice_surface_button())
                .on_press_maybe(
                    enabled.then_some(Message::MissingCheckout(Action::ToggleDetails(id))),
                )
                .into(),
            );
        }
        actions.push(explained(
            widget::button::text("Delete channel")
                .id(widget::Id::new("missing-checkout.close"))
                .name("Delete this channel and close its panes")
                .class(notice_surface_button())
                .on_press_maybe(acts.then_some(Message::MissingCheckout(Action::Close(id))))
                .into(),
        ));
        let footer = missing
            .detail
            .filter(|_| details_open)
            .map(notice_surface_details);
        notice_surface_with_footer(
            severity,
            design::body(text).width(Length::Fill).into(),
            Some(
                widget::row::with_children(actions)
                    .spacing(space::XS)
                    .align_y(Alignment::Center)
                    .wrap()
                    .into(),
            ),
            footer,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home() -> PathBuf {
        directories::UserDirs::new()
            .expect("tests run with a home directory")
            .home_dir()
            .to_owned()
    }

    fn missing(absence: Absence, refused: bool) -> Missing {
        let path = home().join(".local/state/cagents-fixture/atlas/reporting");
        Missing {
            channel: ChannelId::new(),
            project_id: ProjectId::new(),
            project: "Atlas".to_owned(),
            repository: home().join("atlas/.git"),
            label: label(Some("reporting"), &path),
            path,
            branch: Some("reporting".to_owned()),
            absence,
            refused,
            retry_failed: false,
            retrying: false,
            detail: None,
        }
    }

    #[test]
    fn a_short_path_names_home_and_keeps_the_folder_when_eliding_the_middle() {
        assert_eq!(
            short_path(&home().join("atlas/reporting")),
            "~/atlas/reporting"
        );
        assert_eq!(
            short_path(&home().join(".local/state/cev/pr6325-absence/fixture/reporting")),
            "~/…/cev/pr6325-absence/fixture/reporting"
        );
        assert_eq!(
            short_path(Path::new(
                "/srv/checkouts/a-very-long-folder-name/nested/deeper/reporting"
            )),
            "/…/nested/deeper/reporting"
        );
        // A name too long to keep anything else still shows whole.
        let long = "a".repeat(SHORT_PATH_CHARS + 5);
        assert_eq!(
            short_path(&home().join("projects").join(&long)),
            format!("~/…/{long}")
        );
    }

    #[test]
    fn an_occupied_checkout_names_the_folder_in_one_sentence() {
        let mut held = missing(Absence::Occupied, true);
        assert_eq!(
            held.notice(),
            "This channel isn't shared: ~/…/cagents-fixture/atlas/reporting is a different folder, not the reporting worktree."
        );
        let (heading, caption) = held.explanation();
        assert_eq!(heading, "A different folder is where reporting was");
        assert_eq!(
            caption,
            "Move ~/.local/state/cagents-fixture/atlas/reporting elsewhere, then choose Retry sharing. Until then, new terminals open in Atlas's main checkout."
        );

        // A failed retry says it is still blocked, and why.
        held.retry_failed = true;
        assert_eq!(
            held.notice(),
            "Still blocked: ~/…/cagents-fixture/atlas/reporting is a different folder, not the reporting worktree."
        );
    }

    #[test]
    fn removed_and_unverified_checkouts_explain_themselves_the_same_way() {
        let removed = missing(Absence::Removed, false);
        assert_eq!(
            removed.notice(),
            "The reporting worktree at ~/…/cagents-fixture/atlas/reporting was removed. New terminals open in Atlas's main checkout."
        );
        assert_eq!(removed.explanation().0, "reporting was removed");

        let mut held = missing(Absence::Removed, true);
        held.retry_failed = true;
        assert_eq!(
            held.notice(),
            "Still blocked: the reporting worktree at ~/…/cagents-fixture/atlas/reporting was removed."
        );
        assert!(
            held.explanation()
                .1
                .starts_with("Recreate the worktree, then choose Retry sharing.")
        );

        let unverified = missing(Absence::Unverified, true);
        assert_eq!(
            unverified.notice(),
            "This channel isn't shared: the reporting worktree at ~/…/cagents-fixture/atlas/reporting couldn't be confirmed."
        );
        assert_eq!(
            unverified.explanation().0,
            "reporting couldn't be confirmed"
        );
    }

    #[test]
    fn a_forgotten_worktree_says_to_move_its_folder_rather_than_retry_alone() {
        let forgotten = missing(Absence::Forgotten, true);
        assert!(!forgotten.recreatable());
        assert_eq!(
            forgotten.notice(),
            "This channel isn't shared: Git no longer lists ~/…/cagents-fixture/atlas/reporting as the reporting worktree."
        );
        let (heading, caption) = forgotten.explanation();
        assert_eq!(heading, "Git no longer lists reporting");
        assert_eq!(
            caption,
            "Its files are still in ~/.local/state/cagents-fixture/atlas/reporting, but Git can't use that folder as a worktree again. Move it elsewhere and choose Retry sharing, then recreate the worktree and copy back any changes you need. Until then, new terminals open in Atlas's main checkout."
        );
    }
}
