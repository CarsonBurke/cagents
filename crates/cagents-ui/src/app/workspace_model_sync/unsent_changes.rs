//! What of the person's changes to the shared sidebar is still on its way to
//! the background service. The publisher keeps them in memory until they are
//! answered. The window saves the names and orders among them too, and sends
//! those that still apply when it is opened again. A window that goes first
//! loses the rest, and says so.

use super::*;
use crate::workspace_model::unsent_sidebar::{
    KeptName, UnsentChannelName, UnsentContents, UnsentMove, UnsentOrder, UnsentSidebar,
};
use std::sync::Weak;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

/// How long a change may take to be answered before it counts as held up. A
/// window closed right after a change that is going through asks nothing.
const ANSWERED_WITHIN: Duration = Duration::from_secs(2);

/// How many changes the question names before it only counts them.
const NAMED: usize = 5;

/// How much of a name the question shows, so that it fits all it names.
const NAME_CHARS: usize = 80;

/// Ends the refusal of an update that would lose changes. The window that
/// shows it finds it by this, and can be another build than the one that
/// refused, so it stays as released.
pub(in crate::app) const START_UPDATE_AGAIN: &str = "To go ahead anyway, start the update again.";

/// Leads every answer that refuses an update.
const REFUSED: &str = "error: ";

fn shown_name(name: &str) -> std::borrow::Cow<'_, str> {
    match name.char_indices().nth(NAME_CHARS) {
        Some((end, _)) => format!("{}…", &name[..end]).into(),
        None => name.into(),
    }
}

/// Joins the first `named` of `names` and counts the others. Says too whether
/// there is only one.
fn listed(names: impl ExactSizeIterator<Item = String>, named: usize) -> Option<(String, bool)> {
    let count = names.len();
    let mut names: Vec<_> = names.take(named).collect();
    if count > named {
        names.push(format!("{} more", count - named));
    }
    let last = names.pop()?;
    Some(if names.is_empty() {
        (last, true)
    } else {
        (format!("{} and {last}", names.join(", ")), false)
    })
}

/// A change the person made that only its request holds: the request carries
/// this wherever it waits, and drops it once the registry took or refused it.
#[derive(Debug)]
pub(super) struct UnsentChange {
    change: Change,
    /// What the window saves of it, together with the unanswered ones before
    /// it that it adds to. `None` for a deletion, and for a change of
    /// something the window has not read from the registry.
    kept: Option<KeptChange>,
    /// The registry took or refused it, though its request may not be gone.
    answered: AtomicBool,
    queued: Instant,
    /// The [`Leaving::bit`]s the person chose knowing it goes. One that then
    /// fails to happen settles nothing for another.
    given_up: AtomicU8,
}

impl UnsentChange {
    fn give_up(&self, leaving: &Leaving) {
        self.given_up.fetch_or(leaving.bit(), Ordering::Relaxed);
    }
}

#[derive(Debug, Clone)]
enum KeptChange {
    Name(UnsentChannelName),
    Projects(UnsentOrder<PathBuf>),
    Contents(UnsentContents),
}

/// What a change is of. A later one of the same thing replaces it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target<'a> {
    Channel(ChannelId),
    Projects,
    Contents(&'a Path),
}

impl<'a> Target<'a> {
    /// `None` for an edit that is no change of the person's.
    fn of(edit: &'a ModelEdit) -> Option<Self> {
        match edit {
            ModelEdit::RetitleChannel { id, .. } | ModelEdit::DeleteChannel { id } => {
                Some(Self::Channel(*id))
            }
            ModelEdit::ReorderProjects { .. } => Some(Self::Projects),
            ModelEdit::ReorderNavigation { repository, .. }
            | ModelEdit::ResetNavigation { repository } => Some(Self::Contents(repository)),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Change {
    ChannelNamed {
        id: ChannelId,
        name: String,
    },
    ChannelNameRemoved {
        id: ChannelId,
        name: String,
    },
    ChannelDeleted {
        id: ChannelId,
        name: String,
    },
    ProjectsReordered,
    SidebarReordered {
        repository: PathBuf,
        project: String,
    },
}

impl Change {
    /// Whether this leaves nothing of `earlier` to lose.
    fn replaces(&self, earlier: &Self) -> bool {
        self.target() == earlier.target()
    }

    fn target(&self) -> Target<'_> {
        match self {
            Self::ChannelNamed { id, .. }
            | Self::ChannelNameRemoved { id, .. }
            | Self::ChannelDeleted { id, .. } => Target::Channel(*id),
            Self::ProjectsReordered => Target::Projects,
            Self::SidebarReordered { repository, .. } => Target::Contents(repository),
        }
    }

    /// Names the first `named` of `changes` and counts the others. Says too
    /// whether there is only one.
    fn list<'a>(
        changes: impl ExactSizeIterator<Item = &'a Self>,
        named: usize,
    ) -> Option<(String, bool)> {
        listed(changes.map(Self::describe), named)
    }

    fn describe(&self) -> String {
        match self {
            Self::ChannelNamed { name, .. } => format!("naming a channel “{}”", shown_name(name)),
            Self::ChannelNameRemoved { name, .. } if name.is_empty() => {
                "removing a channel's name".into()
            }
            Self::ChannelNameRemoved { name, .. } => {
                format!("removing the channel name “{}”", shown_name(name))
            }
            Self::ChannelDeleted { name, .. } if name.is_empty() => {
                "deleting an unnamed channel".into()
            }
            Self::ChannelDeleted { name, .. } => {
                format!("deleting the channel “{}”", shown_name(name))
            }
            Self::ProjectsReordered => "reordering the projects".into(),
            Self::SidebarReordered { project, .. } => {
                format!("reordering the contents of “{}”", shown_name(project))
            }
        }
    }
}

/// The window's side of the changes its publisher still holds.
#[derive(Default)]
pub(super) struct UnsentChanges {
    queued: Vec<Weak<UnsentChange>>,
    /// What the window kept since it was last open, until it has read the
    /// registry.
    kept: UnsentSidebar,
    /// The projects whose contents the person moved again before that, which
    /// leaves no place for the kept moves.
    moved_again: Vec<PathBuf>,
}

impl UnsentChanges {
    pub(super) fn queued(&mut self, change: &Arc<UnsentChange>) {
        self.queued.retain(|change| change.strong_count() > 0);
        self.queued.push(Arc::downgrade(change));
        // This one is sent before what the window kept, which must not go out
        // after it.
        match change.change.target() {
            // It holds what the kept name replaced.
            Target::Channel(id) => self.kept.names.retain(|name| name.channel != id),
            Target::Contents(repository) => {
                let kept = self.kept.contents.len();
                self.kept
                    .contents
                    .retain(|contents| contents.repository != repository);
                if self.kept.contents.len() < kept {
                    self.moved_again.push(repository.to_path_buf());
                }
            }
            // They can't be moved before the registry was read.
            Target::Projects => {}
        }
    }

    pub(super) fn restore(&mut self, kept: UnsentSidebar) {
        self.kept = kept;
    }

    /// Those not answered, oldest first.
    fn iter(&self) -> impl Iterator<Item = Arc<UnsentChange>> + '_ {
        self.queued
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|change| !change.answered.load(Ordering::Relaxed))
    }

    fn latest(&self, target: Target<'_>) -> Option<Arc<UnsentChange>> {
        self.iter()
            .filter(|unsent| unsent.change.target() == target)
            .last()
    }

    /// Those the person hasn't given up for the [`Leaving::bit`] `bit`.
    fn lost_by(&self, bit: u8) -> impl Iterator<Item = Arc<UnsentChange>> + '_ {
        self.iter()
            .filter(move |change| change.given_up.load(Ordering::Relaxed) & bit == 0)
    }
}

impl Cagents {
    /// What the person loses if `edit`, about to be queued, is never answered.
    /// `None` for what the window sends by itself.
    pub(super) fn unsent_change(&self, edit: &ModelEdit) -> Option<Arc<UnsentChange>> {
        let shared_name = |id| {
            self.workspace_model
                .channel(id)
                .map(|channel| channel.title.clone())
        };
        let change = match edit {
            ModelEdit::RetitleChannel { id, title } if title.is_empty() => {
                Change::ChannelNameRemoved {
                    id: *id,
                    name: shared_name(*id).unwrap_or_default(),
                }
            }
            ModelEdit::RetitleChannel { id, title } => Change::ChannelNamed {
                id: *id,
                name: title.clone(),
            },
            ModelEdit::DeleteChannel { id } if self.channel_ui.deletion_requested_here(*id) => {
                Change::ChannelDeleted {
                    id: *id,
                    // One the registry doesn't list doesn't come back.
                    name: shared_name(*id)?,
                }
            }
            ModelEdit::ReorderProjects { .. } => Change::ProjectsReordered,
            ModelEdit::ReorderNavigation { repository, .. }
            | ModelEdit::ResetNavigation { repository } => Change::SidebarReordered {
                repository: repository.clone(),
                project: self.project_name(repository),
            },
            _ => return None,
        };
        Some(Arc::new(UnsentChange {
            kept: self.kept_change(change.target(), edit),
            change,
            answered: AtomicBool::new(false),
            queued: Instant::now(),
            given_up: AtomicU8::new(0),
        }))
    }

    /// What to save of `edit`, for the window to compare with the registry
    /// when it is next open.
    fn kept_change(&self, target: Target<'_>, edit: &ModelEdit) -> Option<KeptChange> {
        let model = &self.workspace_model;
        let registry = model.identity;
        let unsent = &self.workspace_model_tx.unsent;
        let latest = unsent.latest(target);
        let latest = latest.as_deref().and_then(|unsent| unsent.kept.as_ref());
        if let ModelEdit::RetitleChannel { id, title } = edit {
            let earlier = match latest {
                Some(KeptChange::Name(name)) => Some(name),
                _ => unsent.kept.names.iter().find(|name| name.channel == *id),
            };
            let mut name = match earlier {
                Some(earlier) if registry == NO_REGISTRY || earlier.registry == registry => {
                    earlier.clone()
                }
                _ if registry == NO_REGISTRY => return None,
                _ => UnsentChannelName {
                    registry,
                    channel: *id,
                    seen: Vec::new(),
                    name: model.channel(*id)?.person_title().to_owned(),
                },
            };
            let shown = std::mem::replace(&mut name.name, title.clone());
            if !name.seen.contains(&shown) {
                name.seen.push(shown);
            }
            return Some(KeptChange::Name(name));
        }
        if registry == NO_REGISTRY {
            return None;
        }
        match edit {
            ModelEdit::ReorderProjects {
                source,
                before,
                fallback,
            } => {
                let mut order = match latest {
                    Some(KeptChange::Projects(order)) if order.registry == registry => {
                        order.clone()
                    }
                    _ => UnsentOrder {
                        registry,
                        seen: model.project_order.clone(),
                        moves: Vec::new(),
                    },
                };
                order.moves.push(UnsentMove {
                    source: Some(source.clone()),
                    before: before.clone(),
                    fallback: fallback.clone(),
                });
                Some(KeptChange::Projects(order))
            }
            ModelEdit::ReorderNavigation { repository, .. }
            | ModelEdit::ResetNavigation { repository } => {
                let mut contents = match latest {
                    Some(KeptChange::Contents(contents)) if contents.order.registry == registry => {
                        contents.clone()
                    }
                    _ => UnsentContents {
                        repository: repository.clone(),
                        order: UnsentOrder {
                            registry,
                            seen: self.contents_order(repository).to_vec(),
                            moves: Vec::new(),
                        },
                    },
                };
                contents.order.moves.push(match edit {
                    ModelEdit::ReorderNavigation {
                        source,
                        before,
                        fallback,
                        ..
                    } => UnsentMove {
                        source: Some(source.clone()),
                        before: before.clone(),
                        fallback: fallback.clone(),
                    },
                    _ => UnsentMove {
                        source: None,
                        before: None,
                        fallback: Vec::new(),
                    },
                });
                Some(KeptChange::Contents(contents))
            }
            _ => None,
        }
    }

    /// The order the registry holds of a project's channels and worktrees,
    /// empty while nobody has arranged them.
    fn contents_order(&self, repository: &Path) -> &[crate::workspace_model::NavigationItem] {
        self.workspace_model
            .navigation_orders
            .iter()
            .find(|order| order.repository == repository)
            .map(|order| order.items.as_slice())
            .unwrap_or_default()
    }

    /// What the window saves of the changes not answered yet. One that nothing
    /// opens again drops what the person gave up as it went: a later window
    /// that happened to take its place would send it.
    pub(in crate::app) fn unsent_sidebar(&self) -> UnsentSidebar {
        let unsent = &self.workspace_model_tx.unsent;
        let gone = if self.window_comes_back {
            0
        } else {
            Leaving::Close.bit() | Leaving::FinishSwitch.bit()
        };
        let mut saved = unsent.kept.clone();
        for change in unsent.iter() {
            if change.given_up.load(Ordering::Relaxed) & gone != 0 {
                continue;
            }
            match &change.kept {
                Some(KeptChange::Name(name)) => {
                    saved.names.retain(|other| other.channel != name.channel);
                    saved.names.push(name.clone());
                }
                Some(KeptChange::Projects(order)) => saved.projects = Some(order.clone()),
                Some(KeptChange::Contents(contents)) => {
                    saved
                        .contents
                        .retain(|other| other.repository != contents.repository);
                    saved.contents.push(contents.clone());
                }
                None => {}
            }
        }
        saved
    }

    /// Whether channel `id` shows a name this window kept, which the registry
    /// has still to answer, rather than the registry's.
    pub(super) fn keeps_channel_name(&self, id: ChannelId) -> bool {
        let kept = &self.workspace_model_tx.unsent.kept;
        kept.names.iter().any(|name| name.channel == id) || self.shows_kept_channel_name(id)
    }

    /// Notes the registry's answer to a change of the person's. The publisher
    /// sends them in order and each is answered once, so it is the oldest of
    /// its kind. Whether there was one.
    pub(super) fn note_change_answered(&self, update: &ModelUpdate) -> bool {
        let mut unsent = self.workspace_model_tx.unsent.iter();
        let answered = match update {
            ModelUpdate::Committed { edit, .. } => {
                let Some(target) = Target::of(edit) else {
                    return false;
                };
                unsent.find(|unsent| unsent.change.target() == target)
            }
            ModelUpdate::RetitleRefused { channel, .. }
            | ModelUpdate::DeletionRefused { channel, .. } => {
                unsent.find(|unsent| unsent.change.target() == Target::Channel(*channel))
            }
            // It doesn't say which order.
            ModelUpdate::NavigationFailed(_) => {
                unsent.find(|unsent| !matches!(unsent.change.target(), Target::Channel(_)))
            }
            _ => None,
        };
        answered.is_some_and(|unsent| {
            unsent.answered.store(true, Ordering::Relaxed);
            true
        })
    }

    /// Compares what this window kept since it was last open with the registry
    /// it has just read: sends what the registry still waits for, and says
    /// what it no longer applies to. A change someone else makes after this
    /// read and before these are sent is overwritten, as by any change made
    /// here.
    pub(super) fn settle_kept_changes(&mut self) -> Task<Message> {
        let unsent = &self.workspace_model_tx.unsent;
        if (unsent.kept.is_empty() && unsent.moved_again.is_empty()) || self.workspace_write_held()
        {
            return Task::none();
        }
        let UnsentSidebar {
            names,
            projects,
            contents,
        } = std::mem::take(&mut self.workspace_model_tx.unsent.kept);
        let registry = self.workspace_model.identity;
        let moved_again = std::mem::take(&mut self.workspace_model_tx.unsent.moved_again);
        let mut replaced = Vec::new();
        for kept in names {
            let held = self
                .workspace_model
                .channel(kept.channel)
                .filter(|_| kept.registry == registry);
            match kept.settle(held.map(ModelChannel::person_title)) {
                KeptName::Arrived => {}
                KeptName::Unsent => {
                    let id = kept.channel;
                    let title = kept.name;
                    if self.publish_model_edit(ModelEdit::RetitleChannel { id, title }) {
                        self.show_kept_channel_name(id);
                    }
                }
                KeptName::Replaced if kept.name.is_empty() => {
                    replaced.push(Change::ChannelNameRemoved {
                        id: kept.channel,
                        name: kept.seen.into_iter().next().unwrap_or_default(),
                    });
                }
                KeptName::Replaced => replaced.push(Change::ChannelNamed {
                    id: kept.channel,
                    name: kept.name,
                }),
            }
        }
        if let Some(kept) = projects {
            let left = (kept.registry == registry)
                .then(|| kept.projects_left(&self.workspace_model.project_order))
                .flatten();
            match left {
                Some(moves) => {
                    for step in moves {
                        if let Some(source) = &step.source {
                            self.publish_project_move(
                                source.clone(),
                                step.before.clone(),
                                step.fallback.clone(),
                            );
                        }
                    }
                }
                None => replaced.push(Change::ProjectsReordered),
            }
        }
        for UnsentContents { repository, order } in contents {
            let held = self.workspace_model.project(&repository).is_some();
            let left = (held && order.registry == registry)
                .then(|| order.contents_left(self.contents_order(&repository)))
                .flatten();
            match left {
                Some(moves) => {
                    for step in moves {
                        let repository = repository.clone();
                        self.publish_model_edit(match &step.source {
                            Some(source) => ModelEdit::ReorderNavigation {
                                repository,
                                source: source.clone(),
                                before: step.before.clone(),
                                fallback: step.fallback.clone(),
                            },
                            None => ModelEdit::ResetNavigation { repository },
                        });
                    }
                }
                None => replaced.push(Change::SidebarReordered {
                    project: self.project_name(&repository),
                    repository,
                }),
            }
        }
        let mut said = Vec::new();
        let projects = moved_again
            .iter()
            .map(|repository| format!("“{}”", shown_name(&self.project_name(repository))));
        if let Some((projects, one)) = listed(projects, NAMED) {
            said.push(if one {
                format!("Your newer order of {projects} was sent instead of the earlier one.")
            } else {
                format!("Your newer orders of {projects} were sent instead of the earlier ones.")
            });
        }
        if let Some((named, one)) = Change::list(replaced.iter(), NAMED) {
            let these = if one {
                "this change wasn't"
            } else {
                "these changes weren't"
            };
            said.push(format!(
                "The sidebar changed since this window was last open, so {these} sent again: \
                 {named}."
            ));
        }
        if !said.is_empty() {
            self.status = Some(TransientNotice::warning(Raised::Background, said.join(" ")));
        }
        self.save_unsent_text_soon()
    }

    fn project_name(&self, repository: &Path) -> String {
        self.workspace_model.project(repository).map_or_else(
            || super::super::file_ui::file_name(repository),
            |project| project.name.clone(),
        )
    }

    /// Names the changes that closing the window loses, while there are any:
    /// the background service can't take them, or is taking too long to.
    pub(in crate::app) fn unsent_changes_at_close(&self) -> Option<String> {
        self.unsent_changes_lost_by(&Leaving::Close)
    }

    /// As [`Self::unsent_changes_at_close`], for any way this window goes.
    pub(in crate::app) fn unsent_changes_lost_by(&self, leaving: &Leaving) -> Option<String> {
        self.unsent_changes_at(leaving, Instant::now())
    }

    fn unsent_changes_at(&self, leaving: &Leaving, now: Instant) -> Option<String> {
        name_lost(&self.changes_lost_at(leaving, now), NAMED, leaving)
    }

    /// What leaving now loses, oldest first, without what a later change
    /// replaces. Nothing while the changes are going through.
    fn changes_lost_at(&self, leaving: &Leaving, now: Instant) -> Vec<Arc<UnsentChange>> {
        let mut lost: Vec<Arc<UnsentChange>> = Vec::new();
        // They go in order, so one held up holds up those behind it.
        let mut held_up = self.daemon_health_ui.health.unavailable();
        // It opens again with what it saved, and sends that then.
        let reopens =
            self.window_comes_back || matches!(leaving, Leaving::Update | Leaving::Reopen);
        let keeps = reopens && self.session.is_some();
        for unsent in self.workspace_model_tx.unsent.lost_by(leaving.bit()) {
            held_up |= now.saturating_duration_since(unsent.queued) >= ANSWERED_WITHIN;
            let kept = unsent.kept.as_ref().filter(|_| keeps);
            // A kept name replaces one the window could not keep. A kept move
            // doesn't carry an earlier one that it couldn't, which is lost.
            if !matches!(
                kept,
                Some(KeptChange::Projects(_) | KeptChange::Contents(_))
            ) {
                lost.retain(|earlier| !unsent.change.replaces(&earlier.change));
            }
            if kept.is_none() {
                lost.push(unsent);
            }
        }
        if held_up { lost } else { Vec::new() }
    }

    /// The person leaves although it loses these. A change made after this
    /// asks again.
    pub(in crate::app) fn give_up_unsent_changes(&self, leaving: &Leaving) {
        for change in self.workspace_model_tx.unsent.iter() {
            change.give_up(leaving);
        }
    }

    /// Refuses an update that would lose changes nobody was asked about here,
    /// and returns whether it did: it was started in another window or a
    /// terminal, or they were made since. Who starts it again has read which
    /// changes it loses, so those don't hold it again. That takes an answer
    /// that names them and that the updater still waits for.
    pub(in crate::app) fn refuse_update_for_unsent_changes(
        &self,
        answer: &std::sync::mpsc::SyncSender<String>,
    ) -> bool {
        let lost = self.changes_lost_at(&Leaving::Update, Instant::now());
        let refusal = |named| {
            let lost = name_lost(&lost, named, &Leaving::Update)?.replace(['\n', '\r'], " ");
            Some((named, format!("{REFUSED}{lost} {START_UPDATE_AGAIN}")))
        };
        // As many as fit the one line that answers an update.
        let Some((named, refusal)) = (1..=lost.len())
            .map_while(refusal)
            .take_while(|(named, refusal)| {
                *named == 1 || refusal.len() <= crate::instance::MAX_UPDATE_ANSWER_BYTES
            })
            .last()
        else {
            return false;
        };
        if answer.send(refusal).is_ok() {
            for change in self.workspace_model_tx.unsent.iter() {
                if lost[..named].iter().any(|named| {
                    Arc::ptr_eq(named, &change) || named.change.replaces(&change.change)
                }) {
                    change.give_up(&Leaving::Update);
                }
            }
        }
        true
    }
}

/// Says that `leaving` loses these changes, if there are any, and names the
/// first `named`.
fn name_lost(lost: &[Arc<UnsentChange>], named: usize, leaving: &Leaving) -> Option<String> {
    let (names, one) = Change::list(lost.iter().map(|unsent| &unsent.change), named)?;
    let (these, have) = if one {
        ("This change", "hasn't")
    } else {
        ("These changes", "haven't")
    };
    let place = crate::device::selected().map_or("the background service".into(), |device| {
        shown_name(&device.name)
    });
    let leave = leaving.verb();
    Some(format!(
        "{these} {have} reached {place} and will be lost if you {leave} now: {names}."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::tests::DAEMON_OUTAGE;
    use crate::app::tests::window_close::{chat_window, close_save_reply};

    /// A window whose registry lists `Parser` in `project`, and whose
    /// publisher holds what is taken from the returned queue.
    fn fixture() -> (
        Cagents,
        window::Id,
        ChannelId,
        TestModelRequests,
        tempfile::TempDir,
    ) {
        let (mut app, window, _card, directory) = chat_window();
        let (publisher, requests) = test_model_channel();
        app.workspace_model_tx = publisher;
        let channel = ChannelId::new();
        app.workspace_model.channels.push(ModelChannel {
            id: channel,
            repository: "/repo/project".into(),
            title: "Parser".into(),
            title_source: Default::default(),
            ordinal: 1,
            checkout: None,
            internal: false,
            agent_title: None,
        });
        (app, window, channel, requests, directory)
    }

    fn rename(app: &mut Cagents, id: ChannelId, title: &str) {
        assert!(app.publish_model_edit(ModelEdit::RetitleChannel {
            id,
            title: title.into(),
        }));
    }

    #[tokio::test]
    async fn closing_names_a_rename_the_unreachable_service_never_took() {
        let (mut app, window, channel, requests, _directory) = fixture();
        app.daemon_health_ui.health = DAEMON_OUTAGE;
        rename(&mut app, channel, "Lexer");

        drop(app.update(Message::WindowCloseRequested(window)));
        assert_eq!(app.dialogs.transient_work_close, Some(window));
        assert!(app.window_exit.window_close_save.is_none());
        assert_eq!(
            app.unsent_changes_at_close().as_deref(),
            Some(
                "This change hasn't reached the background service and will be lost if you \
                 close now: naming a channel “Lexer”."
            )
        );
        drop(app.update(Message::CancelTransientWorkClose));
        assert!(app.dialogs.transient_work_close.is_none());

        // The publisher took it and is still trying.
        let trying = requests.try_recv_request().unwrap();
        drop(app.update(Message::WindowCloseRequested(window)));
        assert_eq!(app.dialogs.transient_work_close, Some(window));
        let asked = app.dialogs.automation_close_generation;
        drop(app.update(Message::DiscardUnsentChangesAndLeave(asked - 1)));
        assert_eq!(
            app.dialogs.transient_work_close,
            Some(window),
            "an answer to an earlier question gives nothing up"
        );
        drop(app.update(Message::DiscardUnsentChangesAndLeave(asked)));
        assert!(app.dialogs.transient_work_close.is_none());

        let saving = app.update(Message::WindowCloseRequested(window));
        assert!(app.dialogs.transient_work_close.is_none(), "asked once");
        drop(app.update(close_save_reply(saving).await));
        assert_eq!(app.window_exit.exit.unwrap().closing, Some(window));
        drop(trying);
    }

    #[tokio::test]
    async fn closing_asks_nothing_when_no_change_is_lost() {
        let (mut app, window, channel, requests, _directory) = fixture();
        app.daemon_health_ui.health = DAEMON_OUTAGE;
        // Sent by the window itself, not a change the person would miss.
        assert!(app.publish_model_edit(ModelEdit::SuggestChannelTitle {
            id: channel,
            title: "Suggested".into(),
            source: Default::default(),
        }));
        assert!(app.publish_model_edit(ModelEdit::DeleteChannel { id: channel }));
        assert_eq!(app.unsent_changes_at_close(), None);

        // Answered, whether taken or refused.
        rename(&mut app, channel, "Lexer");
        assert!(app.unsent_changes_at_close().is_some());
        while requests.try_recv_request().is_ok() {}
        assert_eq!(app.unsent_changes_at_close(), None);

        let saving = app.update(Message::WindowCloseRequested(window));
        assert!(app.dialogs.transient_work_close.is_none());
        drop(app.update(close_save_reply(saving).await));
        assert_eq!(app.window_exit.exit.unwrap().closing, Some(window));
    }

    /// A change on its way to a service that answers isn't lost by closing
    /// right after it, but one that waits is, whatever the health says.
    #[test]
    fn a_change_counts_once_its_answer_is_overdue() {
        let (mut app, _window, channel, _requests, _directory) = fixture();
        rename(&mut app, channel, "Lexer");
        let made = Instant::now();
        assert_eq!(app.unsent_changes_at(&Leaving::Close, made), None);
        assert!(
            app.unsent_changes_at(&Leaving::Close, made + ANSWERED_WITHIN)
                .is_some()
        );
    }

    #[test]
    fn the_question_names_each_lost_change_once_as_it_was_left() {
        let (mut app, _window, channel, _requests, _directory) = fixture();
        app.daemon_health_ui.health = DAEMON_OUTAGE;
        rename(&mut app, channel, "Lexer");
        rename(&mut app, channel, "");
        for _ in 0..2 {
            assert!(app.publish_model_edit(ModelEdit::ReorderProjects {
                source: "/repo/project".into(),
                before: None,
                fallback: Vec::new(),
            }));
        }
        assert!(app.publish_model_edit(ModelEdit::ResetNavigation {
            repository: "/repo/project".into(),
        }));
        assert_eq!(
            app.unsent_changes_at_close().as_deref(),
            Some(
                "These changes haven't reached the background service and will be lost if you \
                 close now: removing the channel name “Parser”, reordering the projects and \
                 reordering the contents of “project”."
            )
        );

        // A change made after the others were given up asks again, alone.
        app.give_up_unsent_changes(&Leaving::Close);
        assert_eq!(app.unsent_changes_at_close(), None);
        for name in 0..NAMED + 2 {
            rename(&mut app, ChannelId::new(), &format!("Channel {name}"));
        }
        let lost = app.unsent_changes_at_close().unwrap();
        assert!(!lost.contains("reordering"), "{lost}");
        assert!(
            lost.ends_with("naming a channel “Channel 4” and 2 more."),
            "{lost}"
        );
    }

    fn prepare_update(app: &mut Cagents) -> Option<String> {
        let (response, answer) = std::sync::mpsc::sync_channel(1);
        drop(
            app.update(Message::UiUpdate(crate::instance::UiUpdateRequest {
                action: crate::instance::UiUpdateAction::Prepare,
                response,
            })),
        );
        answer.try_recv().ok()
    }

    /// The person agreed in this window, so the update they then start isn't
    /// held for what they gave up.
    #[tokio::test]
    async fn updating_asks_first_and_then_goes_through() {
        let (mut app, window, channel, requests, _directory) = fixture();
        app.daemon_health_ui.health = DAEMON_OUTAGE;
        drop(
            app.update(Message::UpdateUi(update_ui::Action::InstallationInspected(
                Some("/nonexistent/current/bin/cagents-ui".into()),
            ))),
        );
        rename(&mut app, channel, "Lexer");

        let reopen = || Message::UpdateUi(update_ui::Action::Restart);
        drop(app.update(reopen()));
        assert_eq!(app.dialogs.transient_work_close, Some(window));
        assert_eq!(app.dialogs.leaving, Leaving::Reopen);
        assert!(!app.update_ui.updating());
        assert!(
            app.unsent_changes_lost_by(&Leaving::Reopen)
                .unwrap()
                .contains("will be lost if you reopen now: naming a channel “Lexer”")
        );
        let asked = app.dialogs.automation_close_generation;
        drop(app.update(Message::DiscardUnsentChangesAndLeave(asked)));
        assert!(app.dialogs.transient_work_close.is_none());
        drop(app.update(reopen()));
        assert!(app.dialogs.transient_work_close.is_none(), "asked once");

        // An update that then goes wrong leaves closing to ask for itself.
        assert!(app.unsent_changes_at_close().is_some());
        assert_eq!(prepare_update(&mut app), None, "it is saving the window");
        assert!(app.window_exit.update_prepared);
        drop(requests);
    }

    /// An update started elsewhere reads what this window would lose, and is
    /// held once for each change.
    #[tokio::test]
    async fn an_update_started_elsewhere_is_refused_once_for_each_change() {
        let (mut app, _window, channel, requests, _directory) = fixture();
        app.daemon_health_ui.health = DAEMON_OUTAGE;
        rename(&mut app, channel, "Lexer");

        let refused = |name: &str| {
            Some(format!(
                "error: This change hasn't reached the background service and will be lost if \
                 you update now: naming a channel “{name}”. To go ahead anyway, start the \
                 update again."
            ))
        };
        assert_eq!(prepare_update(&mut app), refused("Lexer"));
        assert!(!app.window_exit.update_prepared);
        assert!(app.dialogs.transient_work_close.is_none());

        // One made since is news, and named by itself.
        rename(&mut app, ChannelId::new(), "Later");
        assert_eq!(prepare_update(&mut app), refused("Later"));
        assert_eq!(prepare_update(&mut app), None);
        assert!(app.window_exit.update_prepared);
        app.window_exit.cancel_update_prepare();

        // So is one made in a later outage, after all of those were sent.
        while requests.try_recv_request().is_ok() {}
        rename(&mut app, channel, "Tokens");
        assert_eq!(prepare_update(&mut app), refused("Tokens"));
        assert_eq!(prepare_update(&mut app), None);
        assert!(app.window_exit.update_prepared);
    }

    /// The updater went before this window could answer, so nobody has read
    /// what the update loses.
    #[test]
    fn a_refusal_nobody_waited_for_gives_nothing_up() {
        let (mut app, _window, channel, _requests, _directory) = fixture();
        app.daemon_health_ui.health = DAEMON_OUTAGE;
        rename(&mut app, channel, "Lexer");

        let (late, gone) = std::sync::mpsc::sync_channel(1);
        drop(gone);
        assert!(app.refuse_update_for_unsent_changes(&late));
        assert!(prepare_update(&mut app).unwrap().contains("“Lexer”"));
    }

    /// A refusal is one line the updater can read, and names more than the
    /// question does. What doesn't fit holds the next start.
    #[tokio::test]
    async fn a_refused_update_names_every_change_before_it_goes_ahead() {
        let (mut app, _window, _channel, _requests, _directory) = fixture();
        app.daemon_health_ui.health = DAEMON_OUTAGE;
        for _ in 0..NAMED + 2 {
            rename(&mut app, ChannelId::new(), "short");
        }
        let refused = prepare_update(&mut app).unwrap();
        assert_eq!(refused.matches("“short”").count(), NAMED + 2);
        assert!(!refused.contains(" more"), "{refused}");

        const LONG: usize = 40;
        for name in 0..LONG {
            rename(
                &mut app,
                ChannelId::new(),
                &format!("{name:02}{}", "长\n".repeat(400)),
            );
        }
        let mut names = Vec::new();
        while let Some(refused) = prepare_update(&mut app) {
            assert!(refused.len() <= crate::instance::MAX_UPDATE_ANSWER_BYTES);
            assert!(!refused.contains('\n'));
            assert!(refused.ends_with(START_UPDATE_AGAIN));
            let named: Vec<_> = refused
                .split("naming a channel “")
                .skip(1)
                .map(|name| name[..2].to_owned())
                .collect();
            assert!(named.len() > NAMED, "{refused}");
            let left = LONG - names.len() - named.len();
            assert_eq!(refused.contains(&format!(" and {left} more.")), left > 0);
            names.extend(named);
        }
        let every: Vec<_> = (0..LONG).map(|name| format!("{name:02}")).collect();
        assert_eq!(names, every);
        assert!(app.window_exit.update_prepared);
    }

    /// As [`fixture`], in a window that has read registry 1.
    fn connected() -> (Cagents, ChannelId, TestModelRequests, tempfile::TempDir) {
        let (mut app, _window, channel, requests, directory) = fixture();
        app.workspace_model.identity = uuid::Uuid::from_u128(1);
        app.workspace_model.projects.push(ModelProject {
            repository: "/repo/project".into(),
            name: "project".into(),
            kind: crate::model::ProjectKind::default(),
            ordinal: 1,
        });
        (app, channel, requests, directory)
    }

    fn sent(requests: &TestModelRequests) -> Vec<ModelEdit> {
        std::iter::from_fn(|| requests.try_recv().ok()).collect()
    }

    #[test]
    fn only_what_the_window_cannot_keep_is_asked_about() {
        let (mut app, channel, _requests, _directory) = connected();
        app.daemon_health_ui.health = DAEMON_OUTAGE;
        rename(&mut app, channel, "Lexer");
        assert!(app.publish_model_edit(ModelEdit::ResetNavigation {
            repository: "/repo/project".into(),
        }));
        for leaving in [Leaving::Close, Leaving::FinishSwitch, Leaving::Update] {
            assert_eq!(app.unsent_changes_lost_by(&leaving), None, "{leaving:?}");
        }
        // As one asked for in this window is queued.
        let delete = ModelEdit::DeleteChannel { id: channel };
        let change = Change::ChannelDeleted {
            id: channel,
            name: "Parser".into(),
        };
        let deletion = Arc::new(UnsentChange {
            kept: app.kept_change(change.target(), &delete),
            change,
            answered: AtomicBool::new(false),
            queued: Instant::now(),
            given_up: AtomicU8::new(0),
        });
        app.workspace_model_tx.unsent.queued(&deletion);
        assert!(
            app.unsent_changes_at_close()
                .unwrap()
                .ends_with("close now: deleting the channel “Parser”.")
        );

        // Nothing opens this window again, but an update does.
        app.window_comes_back = false;
        let both = "reordering the contents of “project” and deleting the channel “Parser”.";
        assert!(app.unsent_changes_at_close().unwrap().ends_with(both));
        let updating = app.unsent_changes_lost_by(&Leaving::Update).unwrap();
        assert!(!updating.contains("reordering"), "{updating}");
        assert!(!app.unsent_sidebar().is_empty());
        app.give_up_unsent_changes(&Leaving::Close);
        assert!(
            app.unsent_sidebar().is_empty(),
            "a new window in this one's place must not send them"
        );
    }

    /// What was done before the first read can't be kept. A name kept since
    /// replaces it; a move kept since doesn't.
    #[test]
    fn a_name_that_a_kept_one_replaced_is_not_asked_about() {
        let (mut app, channel, _requests, _directory) = connected();
        app.daemon_health_ui.health = DAEMON_OUTAGE;
        app.workspace_model.identity = NO_REGISTRY;
        rename(&mut app, channel, "Lexer");
        assert!(app.unsent_changes_at_close().is_some());
        app.workspace_model.identity = uuid::Uuid::from_u128(1);
        rename(&mut app, channel, "Tokens");
        assert_eq!(app.unsent_changes_at_close(), None);

        let reset = || ModelEdit::ResetNavigation {
            repository: "/repo/project".into(),
        };
        app.workspace_model.identity = NO_REGISTRY;
        assert!(app.publish_model_edit(reset()));
        app.workspace_model.identity = uuid::Uuid::from_u128(1);
        assert!(app.publish_model_edit(reset()));
        assert!(
            app.unsent_changes_at_close()
                .unwrap()
                .ends_with("close now: reordering the contents of “project”.")
        );
    }

    /// The window goes with a rename unanswered, and opens again on a registry
    /// that holds `held` for the channel.
    fn reopened(
        registry: u128,
        held: Option<&str>,
    ) -> (Vec<ModelEdit>, Option<String>, Cagents, ChannelId) {
        let (mut app, channel, _requests, _directory) = connected();
        rename(&mut app, channel, "Lexer");
        rename(&mut app, channel, "Tokens");
        let saved = app.unsent_sidebar();
        assert_eq!(saved.names.len(), 1, "one for the channel");
        assert_eq!(saved.names[0].seen, ["Parser", "Lexer"]);

        let (mut app, _, requests, _directory) = connected();
        app.workspace_model.identity = uuid::Uuid::from_u128(registry);
        let shared = &mut app.workspace_model.channels[0];
        shared.id = if held.is_some() {
            channel
        } else {
            ChannelId::new()
        };
        shared.title = held.unwrap_or_default().into();
        app.workspace_model_tx.restore_unsent(saved);
        assert!(app.keeps_channel_name(channel));
        drop(app.settle_kept_changes());
        let said = app.status.as_ref().map(|notice| notice.message.clone());
        assert!(app.workspace_model_tx.unsent.kept.is_empty());
        (sent(&requests), said, app, channel)
    }

    #[test]
    fn a_kept_name_is_sent_over_what_the_window_had_seen() {
        for held in ["Parser", "Lexer"] {
            let (sent, said, app, channel) = reopened(1, Some(held));
            assert!(
                matches!(
                    sent.as_slice(),
                    [ModelEdit::RetitleChannel { id, title }]
                        if *id == channel && title == "Tokens"
                ),
                "{sent:?}"
            );
            assert_eq!(said, None);
            assert!(app.keeps_channel_name(channel), "until it is answered");
        }
    }

    /// The registry took it, and the window went before it heard so.
    #[test]
    fn a_kept_name_that_arrived_is_not_sent_again() {
        let (sent, said, app, channel) = reopened(1, Some("Tokens"));
        assert!(sent.is_empty(), "{sent:?}");
        assert_eq!(said, None);
        assert!(!app.keeps_channel_name(channel));
    }

    /// Someone else named or deleted the channel, or the device was forgotten
    /// and its name now belongs to another.
    #[test]
    fn a_kept_name_something_replaced_is_dropped_and_said_once() {
        for (registry, held) in [(1, Some("Grammar")), (1, None), (2, Some("Parser"))] {
            let (sent, said, mut app, channel) = reopened(registry, held);
            assert!(sent.is_empty(), "{sent:?}");
            assert_eq!(
                said.as_deref(),
                Some(
                    "The sidebar changed since this window was last open, so this change \
                     wasn't sent again: naming a channel “Tokens”."
                )
            );
            assert!(!app.keeps_channel_name(channel));
            assert!(app.unsent_sidebar().is_empty());
            app.status = None;
            drop(app.settle_kept_changes());
            assert!(app.status.is_none());
        }
    }

    /// The answer reaches the window before the publisher lets go of the
    /// request, and what is saved then must not hold the change any more.
    #[test]
    fn an_answered_change_is_no_longer_kept() {
        let (mut app, channel, requests, _directory) = connected();
        rename(&mut app, channel, "Lexer");
        rename(&mut app, channel, "Tokens");
        let requests = [
            requests.try_recv_request().unwrap(),
            requests.try_recv_request().unwrap(),
        ];
        let refused = |channel| ModelUpdate::RetitleRefused {
            channel,
            error: "refused".into(),
        };
        assert!(!app.note_change_answered(&refused(ChannelId::new())));
        assert!(app.note_change_answered(&refused(channel)));
        assert_eq!(app.unsent_sidebar().names[0].name, "Tokens");
        assert!(app.note_change_answered(&refused(channel)));
        assert!(app.unsent_sidebar().is_empty());
        assert!(!app.note_change_answered(&refused(channel)));
        drop(requests);
    }

    #[test]
    fn a_name_given_before_the_first_read_replaces_the_kept_one() {
        let (mut app, channel, _requests, _directory) = connected();
        rename(&mut app, channel, "Lexer");
        let saved = app.unsent_sidebar();

        let (mut app, _window, _channel, requests, _directory) = fixture();
        app.workspace_model_tx.restore_unsent(saved);
        rename(&mut app, channel, "Tokens");
        let kept = app.unsent_sidebar();
        assert_eq!(kept.names.len(), 1);
        assert_eq!(kept.names[0].name, "Tokens");
        assert_eq!(kept.names[0].seen, ["Parser", "Lexer"]);
        app.workspace_model.identity = uuid::Uuid::from_u128(1);
        drop(app.settle_kept_changes());
        assert_eq!(
            sent(&requests).len(),
            1,
            "the older one isn't sent after it"
        );
    }

    /// The contents of a project can be moved before the first read too, and
    /// the kept moves can't be told apart from those afterwards.
    #[test]
    fn contents_moved_before_the_first_read_replace_the_kept_moves() {
        let reset = || ModelEdit::ResetNavigation {
            repository: "/repo/project".into(),
        };
        let (mut app, _channel, _requests, _directory) = connected();
        assert!(app.publish_model_edit(reset()));
        let saved = app.unsent_sidebar();
        assert_eq!(saved.contents.len(), 1);

        let (mut app, _channel, requests, _directory) = connected();
        app.workspace_model.identity = NO_REGISTRY;
        app.workspace_model_tx.restore_unsent(saved);
        assert!(app.publish_model_edit(reset()));
        assert!(app.unsent_sidebar().is_empty());
        app.workspace_model.identity = uuid::Uuid::from_u128(1);
        drop(app.settle_kept_changes());
        assert_eq!(
            sent(&requests).len(),
            1,
            "the older ones aren't sent after it"
        );
        assert_eq!(
            app.status.take().unwrap().message,
            "Your newer order of “project” was sent instead of the earlier one."
        );
        drop(app.settle_kept_changes());
        assert!(app.status.is_none(), "said once");
    }

    #[test]
    fn kept_moves_continue_from_where_the_registry_is() {
        let paths = ["/repo/project", "/repo/b", "/repo/c"].map(PathBuf::from);
        let open = |app: &mut Cagents, order: [usize; 3]| {
            for path in &paths[1..] {
                app.workspace_model.projects.push(ModelProject {
                    repository: path.clone(),
                    name: "other".into(),
                    kind: crate::model::ProjectKind::default(),
                    ordinal: 2,
                });
            }
            app.workspace_model.project_order = order.map(|index| paths[index].clone()).into();
        };
        let (mut app, _channel, _requests, _directory) = connected();
        open(&mut app, [0, 1, 2]);
        for (source, before) in [(2, Some(0)), (0, None)] {
            assert!(app.publish_project_move(
                paths[source].clone(),
                before.map(|index: usize| paths[index].clone()),
                paths.to_vec(),
            ));
        }
        let saved = app.unsent_sidebar();
        assert_eq!(saved.projects.as_ref().unwrap().moves.len(), 2);

        for (held, left) in [([0, 1, 2], 2), ([2, 0, 1], 1), ([2, 1, 0], 0)] {
            let (mut app, _channel, requests, _directory) = connected();
            open(&mut app, held);
            app.workspace_model_tx.restore_unsent(saved.clone());
            drop(app.settle_kept_changes());
            assert_eq!(sent(&requests).len(), left);
            assert_eq!(app.shared_views.project_moves_in_flight, left);
            assert_eq!(
                app.workspace_model.project_order,
                [2, 1, 0].map(|index: usize| paths[index].clone())
            );
            assert!(app.status.is_none());
        }

        let (mut app, _channel, requests, _directory) = connected();
        open(&mut app, [1, 0, 2]);
        app.workspace_model_tx.restore_unsent(saved);
        drop(app.settle_kept_changes());
        assert!(sent(&requests).is_empty());
        assert!(
            app.status
                .unwrap()
                .message
                .ends_with("reordering the projects.")
        );
    }

    /// The name stays on screen from the start, and gives way to the
    /// registry's once that has answered.
    #[test]
    fn a_kept_name_stays_shown_until_the_registry_answers() {
        let (_, _, mut app, channel) = reopened(1, Some("Parser"));
        Arc::make_mut(&mut app.durable)
            .channels
            .push(ProjectChannel {
                id: channel,
                project_id: ProjectId::new(),
                title: "Tokens".into(),
                title_source: Default::default(),
                ordinal: 1,
                checkout: None,
                shared: true,
                cards: Vec::new(),
                focused: None,
            });
        let shared = app.workspace_model.channel(channel).unwrap().clone();
        let index = app.durable.channels.len() - 1;
        app.absorb_shared_channel(index, &shared);
        assert_eq!(app.durable.channels[index].title, "Tokens");
        app.note_channel_retitle_answered(channel);
        app.absorb_shared_channel(index, &shared);
        assert_eq!(app.durable.channels[index].title, "Parser");
    }
}
