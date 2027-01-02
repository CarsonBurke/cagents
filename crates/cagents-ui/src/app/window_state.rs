//! Window bootstrap, persisted view/settings save lanes, inspector transition,
//! close-confirmation state, and pull-request dialog draft models.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use cosmic::iced::{self, window};

use crate::github::{GitHubAvailability, GitHubRepoKey};
use crate::model::{CardId, ProjectId, ProjectState, WorkspaceState, WorktreeState};
use crate::session::SessionRuntime;
use crate::settings::{self, AppSettings};
use crate::sidebar::{self, ActiveWorktreeKey};
use crate::workspace::StripPlace;

use super::{
    DIALOG_TRANSITION_DURATION, SaveHealthState, SettingsCategory, WindowFrame, context_sections,
    pane_inspector, pull_request_branch::BranchState, pull_request_ui, slots,
};

/// Per-project GitHub availability with a monotonic revision counter so
/// postlude stages can skip per-project board refresh scans in O(1) when
/// nothing changed.
#[derive(Debug, Default)]
pub(super) struct GitHubAvailabilityMap {
    map: HashMap<ProjectId, GitHubAvailability>,
    revision: u64,
}

impl GitHubAvailabilityMap {
    pub(super) fn revision(&self) -> u64 {
        self.revision
    }

    pub(super) fn insert(
        &mut self,
        project: ProjectId,
        availability: GitHubAvailability,
    ) -> Option<GitHubAvailability> {
        self.revision = self.revision.wrapping_add(1);
        self.map.insert(project, availability)
    }

    pub(super) fn remove(&mut self, project: &ProjectId) -> Option<GitHubAvailability> {
        let removed = self.map.remove(project);
        if removed.is_some() {
            self.revision = self.revision.wrapping_add(1);
        }
        removed
    }
}

impl std::ops::Deref for GitHubAvailabilityMap {
    type Target = HashMap<ProjectId, GitHubAvailability>;

    fn deref(&self) -> &Self::Target {
        &self.map
    }
}

impl std::ops::Index<&ProjectId> for GitHubAvailabilityMap {
    type Output = GitHubAvailability;

    fn index(&self, index: &ProjectId) -> &Self::Output {
        &self.map[index]
    }
}

/// A startup failure the window opened in spite of: what it means for the
/// person, and the component's own report.
pub(crate) struct StartupFailure {
    pub(super) headline: &'static str,
    pub(super) cause: String,
    /// What withdraws the report once the failure is over.
    pub(super) key: Option<super::NoticeKey>,
}

impl StartupFailure {
    pub(super) fn notice(self) -> super::TransientNotice {
        let notice =
            super::TransientNotice::failure(super::Raised::Background, self.headline, self.cause);
        match self.key {
            Some(key) => notice.with_key(key),
            None => notice,
        }
    }
}

/// Everything `bootstrap` resolves before iced exists, named rather than
/// positional: this used to be a nine-wide tuple mutated through `bootstrap.7`.
pub(crate) struct Bootstrap {
    pub(super) workspace: WorkspaceState,
    pub(super) session: Option<SessionRuntime>,
    pub(super) projects: Vec<ProjectState>,
    pub(super) worktrees: Vec<WorktreeState>,
    pub(super) settings: AppSettings,
    pub(super) settings_path: Option<PathBuf>,
    pub(super) settings_write_blocked: bool,
    /// What could not be read, which the window opened without.
    pub(super) status: Vec<StartupFailure>,
    pub(super) save_health: Option<SaveHealthState>,
    /// Cards that storage held but could not restore. Advisory, never fatal.
    pub(super) restore_warnings: Vec<cagents_window_store::RestoreWarning>,
    /// How many other devices' saved layouts could not be restored. Advisory.
    pub(super) unread_device_layouts: usize,
    /// Where this window's database is kept that was damaged, if this start
    /// replaced it.
    pub(super) damaged_copy: Option<PathBuf>,
    /// Whether this window opens on Home because it kept stopping.
    pub(super) keeps_stopping: bool,
    /// Settings the file holds that this build could not use. Advisory.
    pub(super) settings_problem: Option<settings::FileProblem>,
}

/// Loaded before iced starts: session restoration and file locks never wait on
/// the native event loop. Only successfully restored launches can report ready.
pub struct Startup {
    pub(super) first_frame_probe: bool,
    pub(super) bootstrap: Bootstrap,
    pub(super) window_view: Option<WindowView>,
    pub(super) pull_request_memory: pull_request_ui::PullRequestMemory,
    /// Nothing for a window that keeps nothing, and so goes to no other
    /// program.
    pub succession: Option<crate::take_over::Succession>,
    pub(super) carried: super::carried_state::State,
}

impl Startup {
    /// `settings` for this window, which opens as it was last. A program that
    /// is replaced saves that right before.
    pub fn placed(&self, settings: iced::window::Settings) -> iced::window::Settings {
        WindowFrame::of(self.window_view.as_ref()).placed(settings)
    }

    /// The theme the window opens in.
    pub fn app_theme(&self) -> crate::settings::AppTheme {
        self.bootstrap.settings.app_theme
    }

    /// Holds database writes until the taking-over window presents its first
    /// frame, so a withdrawn or failed hand-over leaves the lent store
    /// untouched.
    pub fn hold_session_writes(&self) -> Option<cagents_window_store::session::WriteHold> {
        self.bootstrap
            .session
            .as_ref()
            .map(SessionRuntime::hold_writes)
    }
}

impl Startup {
    /// Says why window `slot` of this computer opened here, when it may have
    /// been on a device but that couldn't be read. A device removed since is
    /// no failure, and one who asked for this computer by name got it.
    pub fn note_lost_placement(&mut self, slot: &str) {
        use crate::device::placement;
        if crate::device::local_chosen() {
            return;
        }
        let (headline, error) = match placement::device(slot) {
            Err(error) => (
                "Couldn't read whether this window was on another device, so it opened on this computer.",
                error,
            ),
            Ok(Some(device)) => match crate::device::saved(&device) {
                Err(error) => (
                    "Couldn't use the device this window was on, so it opened on this computer.",
                    error,
                ),
                Ok(_) => return,
            },
            Ok(None) => return,
        };
        self.bootstrap.status.push(StartupFailure {
            headline,
            cause: error.to_string(),
            key: None,
        });
    }
}

#[derive(Debug, Clone, Default)]
pub(super) struct PullRequestDescription(pub(super) iced::widget::text_editor::Content);

impl From<String> for PullRequestDescription {
    fn from(value: String) -> Self {
        Self(iced::widget::text_editor::Content::with_text(&value))
    }
}

impl From<&str> for PullRequestDescription {
    fn from(value: &str) -> Self {
        value.to_owned().into()
    }
}

impl PartialEq for PullRequestDescription {
    fn eq(&self, other: &Self) -> bool {
        self.0.text() == other.0.text()
    }
}
impl Eq for PullRequestDescription {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PullRequestBranchField {
    Head,
    Base,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRequestDialog {
    pub(super) repository: GitHubRepoKey,
    pub(super) project_id: ProjectId,
    /// The worktree this draft was opened against, when it was opened from one.
    pub(super) worktree: Option<PathBuf>,
    /// The branch checked out there when it was opened, or empty.
    pub(super) branch: String,
    pub(super) base: String,
    pub(super) head: String,
    pub(super) title: String,
    pub(super) body: PullRequestDescription,
    pub(super) draft: bool,
    /// An uncertain remote outcome requires reconciliation before another create.
    pub(super) retry_confirmation: Option<bool>,
    /// The candidate this pull request is opened from, which becomes it.
    pub(super) candidate: Option<crate::candidates::CandidateId>,
    /// Whether the person changed it, now or before it was put back.
    pub(super) edited: bool,
    /// The branch as Git has it; `None` without a worktree on one, and where
    /// the device is too old to be asked.
    pub(super) reading: Option<Box<BranchState>>,
}

impl PullRequestDialog {
    pub(super) fn can_submit(&self) -> bool {
        !self.title.trim().is_empty()
            && !self.head.trim().is_empty()
            && !self.base.trim().is_empty()
            && self.retry_confirmation != Some(false)
            && !self.held()
    }
}

/// A checkout as a dialog names it: its directory, which tells it from the
/// project's other checkouts without spelling out where it is.
pub(super) fn checkout_name(path: &Path) -> std::borrow::Cow<'_, str> {
    path.file_name()
        .map_or_else(|| path.to_string_lossy(), |name| name.to_string_lossy())
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct WindowView {
    #[serde(default)]
    pub(super) user_titles: HashMap<CardId, String>,
    /// [`super::chrome_ui::State::published_titles`]. Absent from a window saved
    /// before a pane's name could be cleared, whose names are then published
    /// again where the registry lacks them, as they were.
    #[serde(default)]
    pub(super) published_titles: HashSet<CardId>,
    /// Whether this window has completed the one-time migration clearing legacy
    /// `card.title == user_title` copies into separate own titles (#7854).
    /// Absent (`false`) on views saved before this migration finished.
    #[serde(default)]
    pub(super) titles_separated: bool,
    #[serde(default)]
    pub(super) projects_sidebar_collapsed: bool,
    pub(super) sidebar_width: f32,
    pub(super) inspector_width: f32,
    #[serde(default)]
    pub(super) inspector_fit: crate::settings::InspectorFit,
    /// Whether the window's one inspector was open, from before each pane
    /// had its own; still written, for an older version reading this back.
    #[serde(default)]
    pub(super) context_inspector_open: bool,
    /// The panes whose inspectors are open. Absent from a window saved
    /// before each pane had its own. Still written, for an older version
    /// reading this back; this one reads `inspector_choices` when present.
    #[serde(default)]
    pub(super) open_inspectors: Option<Vec<CardId>>,
    /// The panes whose inspectors the user opened or closed. Absent from a
    /// window saved while inspectors were closed until opened, where a
    /// closed one was not a choice.
    #[serde(default)]
    pub(super) inspector_choices: Option<pane_inspector::Choices>,
    #[serde(default)]
    pub(super) context_sections: context_sections::Sections,
    pub(super) sidebar: sidebar::SidebarView,
    /// Older views used the workspace snapshot's scope as their binding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) sidebar_binding: Option<WindowSidebarBinding>,
    pub(super) worktree_offsets: HashMap<PathBuf, f32>,
    /// Each channel's strip offset. Absent from a window saved before
    /// channels kept their own.
    #[serde(default)]
    pub(super) channel_offsets: HashMap<crate::model::ChannelId, f32>,
    /// Absent from a window saved before Settings kept its page.
    #[serde(default, deserialize_with = "sidebar::known_or_default")]
    pub(super) settings_category: Option<SettingsCategory>,
    #[serde(default)]
    pub(super) settings_search: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) acknowledged_merged_worktree_notices: BTreeMap<crate::model::WorktreeId, String>,
    /// Whether the person saw here that the disk is almost full, since it
    /// last had room.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) saw_disk_is_full: bool,
    /// Absent from a window saved before it had a workspace.
    #[serde(default, skip_serializing_if = "slots::Slots::is_empty")]
    pub(super) slots: slots::Slots,
    /// The panes whose tabs were closed while their chats carry on. Absent
    /// from a window saved when closing a tab always closed the chat.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) put_away: Vec<CardId>,
    /// Absent from a window saved before it kept its size and place.
    #[serde(default, deserialize_with = "sidebar::known_or_default")]
    pub(super) frame: WindowFrame,
    /// How far the strip of the workspace's slots is scrolled, while it is
    /// the one that shows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) slots_offset: Option<f32>,
    /// The places of the offsets above by their panes, as the widths can
    /// differ when they are read. Absent from a window saved before this was
    /// kept. See [`strip_place`].
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub(super) worktree_places: HashMap<PathBuf, StripPlace>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub(super) channel_places: HashMap<crate::model::ChannelId, StripPlace>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) slots_place: Option<StripPlace>,
    /// What only another version of cagents knows of this view; see
    /// [`Whole`].
    #[serde(skip)]
    pub(super) unknown: Option<Arc<serde_json::Value>>,
}

impl WindowView {
    /// Reads a saved view, with what this version doesn't know of it.
    pub(super) fn read(saved: serde_json::Value) -> serde_json::Result<Self> {
        let mut view = <Self as serde::Deserialize>::deserialize(&saved)?;
        view.unknown = missing_from(saved, &serde_json::to_value(&view)?).map(Arc::new);
        // Some of it may be known, under a name it had once. With both names
        // the view couldn't be read.
        if view.unknown.is_some()
            && <Self as serde::Deserialize>::deserialize(&serde_json::to_value(Whole(&view))?)
                .is_err()
        {
            view.unknown = None;
        }
        Ok(view)
    }

    /// Has the strip it shows, that of the `slots` or else the channel's or the
    /// worktree's, resting at `place`.
    pub(super) fn scroll_strip(
        &mut self,
        slots: bool,
        channel: Option<crate::model::ChannelId>,
        worktree: Option<&Path>,
        place: StripPlace,
    ) {
        if slots {
            self.slots_offset = Some(place.offset);
            self.slots_place = Some(place);
        } else if let Some(channel) = channel {
            self.channel_offsets.insert(channel, place.offset);
            self.channel_places.insert(channel, place);
        } else if let Some(worktree) = worktree {
            self.worktree_offsets
                .insert(worktree.to_owned(), place.offset);
            self.worktree_places.insert(worktree.to_owned(), place);
        }
    }
}

/// The place saved with `offset`. An earlier version moves the offset alone and
/// leaves the place it doesn't know, which then is of another offset and out
/// of date.
pub(super) fn strip_place(offset: f32, saved: Option<&StripPlace>) -> StripPlace {
    saved
        .copied()
        .filter(|place| place.offset == offset)
        .unwrap_or(StripPlace { offset, pane: None })
}

/// [`strip_place`] for each of `offsets`.
pub(super) fn strip_places<K: Clone + Eq + std::hash::Hash>(
    offsets: &HashMap<K, f32>,
    saved: &HashMap<K, StripPlace>,
) -> HashMap<K, StripPlace> {
    offsets
        .iter()
        .map(|(key, &offset)| (key.clone(), strip_place(offset, saved.get(key))))
        .collect()
}

/// The offsets of `places`, which earlier versions read.
pub(super) fn strip_offsets<K: Clone + Eq + std::hash::Hash>(
    places: &HashMap<K, StripPlace>,
) -> HashMap<K, f32> {
    places
        .iter()
        .map(|(key, place)| (key.clone(), place.offset))
        .collect()
}

pub(super) fn hash_strip_place(place: &StripPlace, stamp: &mut impl std::hash::Hasher) {
    use std::hash::Hash;
    place.offset.to_bits().hash(stamp);
    place
        .pane
        .map(|pane| (pane.card, pane.fraction.to_bits(), pane.whole))
        .hash(stamp);
}

/// A view as it is saved: with what an earlier or a later version wrote in it
/// and this one doesn't know, so that a window which goes back to that version
/// finds it as it was.
pub(super) struct Whole<'a>(pub(super) &'a WindowView);

impl serde::Serialize for Whole<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let Some(unknown) = &self.0.unknown else {
            return self.0.serialize(serializer);
        };
        let mut whole = serde_json::to_value(self.0).map_err(serde::ser::Error::custom)?;
        add_missing(&mut whole, unknown);
        whole.serialize(serializer)
    }
}

/// The fields of `saved`, at any depth, that `known` doesn't have.
fn missing_from(saved: serde_json::Value, known: &serde_json::Value) -> Option<serde_json::Value> {
    let (serde_json::Value::Object(saved), serde_json::Value::Object(known)) = (saved, known)
    else {
        return None;
    };
    let missing: serde_json::Map<_, _> = saved
        .into_iter()
        .filter_map(|(name, value)| {
            let value = match known.get(&name) {
                Some(known) => missing_from(value, known)?,
                None => value,
            };
            Some((name, value))
        })
        .collect();
    (!missing.is_empty()).then_some(serde_json::Value::Object(missing))
}

/// Gives `view` the fields of `missing` that it doesn't have.
fn add_missing(view: &mut serde_json::Value, missing: &serde_json::Value) {
    let (serde_json::Value::Object(view), serde_json::Value::Object(missing)) = (view, missing)
    else {
        return;
    };
    for (name, value) in missing {
        match view.get_mut(name) {
            Some(known) => add_missing(known, value),
            None => {
                view.insert(name.clone(), value.clone());
            }
        }
    }
}

/// Has a window open on Home rather than with the panes it showed last. They
/// all stay in the sidebar.
pub(super) fn show_home(workspace: &mut WorkspaceState, view: Option<&mut WindowView>) {
    workspace.active_channel = None;
    workspace.active_worktree = None;
    workspace.focused = None;
    if let Some(view) = view {
        view.slots.hide();
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct WindowSidebarBinding {
    pub(super) worktree: Option<ActiveWorktreeKey>,
}

/// The window's view on its way to the window's own store, which takes only
/// a newer one than it holds.
pub(super) struct WindowViewSave {
    pub(super) store: Arc<crate::persistence::StateStore>,
    pub(super) view: WindowView,
    pub(super) carried: Option<u64>,
    pub(super) revision: u64,
    pub(super) committed: Arc<std::sync::Mutex<u64>>,
}

impl WindowViewSave {
    pub(super) fn write(&self) -> Result<(), String> {
        let mut committed = self
            .committed
            .lock()
            .map_err(|_| "window view save lane unavailable")?;
        if *committed >= self.revision {
            return Ok(());
        }
        let value = serde_json::to_string(&Whole(&self.view)).map_err(|error| error.to_string())?;
        self.store
            .save_window_view_carried(&value, self.carried)
            .map_err(|error| error.to_string())?;
        *committed = self.revision;
        Ok(())
    }
}

/// Captured on the event loop; all storage work runs on the blocking pool.
pub(super) struct SettingsSave {
    pub(super) generation: u64,
    pub(super) path: PathBuf,
    pub(super) base: Arc<AppSettings>,
    pub(super) desired: AppSettings,
    pub(super) lane: Arc<std::sync::Mutex<Option<SettingsSaved>>>,
    /// Where a save that fails leaves its generation.
    pub(super) failed: Arc<AtomicU64>,
    /// Where a save that makes a reset leaves the reset's generation.
    pub(super) made_reset: Arc<AtomicU64>,
    pub(super) chat_preferences: HashMap<settings::ChatPreference, u64>,
    pub(super) reset_generation: Option<u64>,
    /// The copy the settings a pending reset replaces are kept in.
    pub(super) kept_copy: Option<PathBuf>,
    /// Whether a reset leaves which projects chats trust as the file has it.
    pub(super) keeps_trust: bool,
}

#[derive(Clone, Debug)]
pub struct SettingsSaved {
    pub(super) generation: u64,
    pub(super) path: PathBuf,
    /// Shared with the save lane and, once acknowledged, the window's base.
    pub(super) settings: Arc<AppSettings>,
    /// Set when this save replaced the file for a reset.
    pub(super) reset: Option<SettingsReset>,
}

#[derive(Clone, Debug)]
pub struct SettingsReset {
    pub(super) generation: u64,
    /// The copy holding what the reset replaced, if there was a file.
    pub(super) kept: Option<PathBuf>,
}

impl SettingsSave {
    pub(super) fn run(self) -> Result<SettingsSaved, String> {
        let generation = self.generation;
        let failed = Arc::clone(&self.failed);
        self.write().inspect_err(|_| {
            failed.fetch_max(generation, Ordering::AcqRel);
        })
    }

    fn write(self) -> Result<SettingsSaved, String> {
        let mut lane = self
            .lane
            .lock()
            .map_err(|_| "settings save lane unavailable")?;
        if let Some(saved) = lane.as_ref()
            && saved.generation > self.generation
        {
            return Ok(saved.clone());
        }
        let already_saved = lane.as_ref().map_or(0, |saved| saved.generation);
        let reset = if let Some(generation) = self
            .reset_generation
            .filter(|generation| *generation > already_saved)
        {
            settings::reset(
                &self.path,
                &self.desired,
                self.kept_copy.as_deref(),
                self.keeps_trust,
            )
            .map(|kept| Some(SettingsReset { generation, kept }))
        } else {
            let base = lane.as_ref().map_or(&self.base, |saved| &saved.settings);
            let explicit =
                self.chat_preferences
                    .into_iter()
                    .filter_map(|(preference, generation)| {
                        (generation > already_saved).then_some(preference)
                    });
            settings::save_merged_with_chat_preferences(&self.path, base, &self.desired, explicit)
                .map(|()| None)
        }
        .map_err(|error| error.to_string())?;
        if let Some(reset) = &reset {
            self.made_reset
                .fetch_max(reset.generation, Ordering::AcqRel);
        }
        let saved = SettingsSaved {
            generation: self.generation,
            path: self.path,
            settings: Arc::new(self.desired),
            reset,
        };
        *lane = Some(saved.clone());
        Ok(saved)
    }
}

pub(super) struct WorkspaceSave {
    /// The unsaved text of open files, where nothing else has it once this
    /// process is gone.
    pub(super) edits: Vec<crate::editor::unsaved::Unwritten>,
    /// What settings.toml is to hold, or why this window can't write it. The
    /// workspace is saved either way.
    pub(super) settings: Result<SettingsSave, String>,
    pub(super) view: Option<WindowViewSave>,
    pub(super) flush: std::sync::mpsc::Receiver<Result<(), String>>,
}

impl WorkspaceSave {
    /// Saves the settings and the workspace, and says of each on its own
    /// whether it was: a settings file that can't be written holds back
    /// nothing else. The workspace has to be saved `within`, counted from
    /// here.
    pub(super) fn run(
        self,
        within: Duration,
    ) -> (Result<SettingsSaved, String>, Result<(), String>) {
        let until = Instant::now() + within;
        let saved = self.settings.and_then(SettingsSave::run);
        let result = self
            .view
            .map_or(Ok(()), |view| view.write())
            .and_then(|()| {
                self.flush
                    .recv_timeout(until.saturating_duration_since(Instant::now()))
                    .map_err(|error| format!("this window did not finish saving: {error}"))?
            })
            .and_then(|()| {
                let kept = self.edits.iter().all(|edits| edits.write());
                kept.then_some(()).ok_or_else(|| {
                    "the unsaved text of an open file couldn't be kept, so save it first".into()
                })
            });
        (saved, result)
    }
}

/// [`WorkspaceSave::run`] off the event loop.
pub(super) async fn flush_workspace(
    save: Result<WorkspaceSave, String>,
) -> (Result<SettingsSaved, String>, Result<(), String>) {
    let outcome = tokio::task::spawn_blocking(move || match save {
        Ok(save) => save.run(Duration::from_secs(20)),
        Err(error) => (Err(error.clone()), Err(error)),
    })
    .await;
    outcome.unwrap_or_else(|error| {
        let error = error.to_string();
        (Err(error.clone()), Err(error))
    })
}

#[derive(Debug, Clone, Copy)]
pub(super) struct InspectorTransition {
    pub(super) started_at: Instant,
    pub(super) from: f32,
    pub(super) to: f32,
}

impl InspectorTransition {
    pub(super) fn duration(self) -> Duration {
        DIALOG_TRANSITION_DURATION.mul_f32((self.to - self.from).abs())
    }

    pub(super) fn progress(self, now: Instant) -> f32 {
        let duration = self.duration();
        if duration.is_zero() {
            return self.to;
        }
        let elapsed = now.saturating_duration_since(self.started_at);
        let linear = (elapsed.as_secs_f32() / duration.as_secs_f32()).clamp(0.0, 1.0);
        cosmic::anim::slerp(self.from, self.to, linear)
    }

    pub(super) fn is_complete(self, now: Instant) -> bool {
        now.saturating_duration_since(self.started_at) >= self.duration()
    }
}

pub(super) struct WindowCloseSave {
    pub(super) window: window::Id,
    pub(super) writer: crate::session::WriterIdentity,
    pub(super) snapshot: Arc<WorkspaceState>,
    pub(super) revision: u64,
    pub(super) ready: bool,
}

/// An application exit in progress.
///
/// The window closes as soon as the exit is committed. The process ends only
/// after the window is gone, servers are reaped and pending daemon requests
/// finish or run out of time.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct ApplicationExit {
    /// The window the exit closed, until iced reports it gone.
    pub(super) closing: Option<window::Id>,
    pub(super) servers_reaped: bool,
    /// Every chat closed before the exit has been stopped, or the exit gave up
    /// waiting for the daemon to say so.
    pub(super) chats_closed: bool,
    pub(super) permission_changes_finished: bool,
}

impl ApplicationExit {
    pub(super) fn is_complete(self) -> bool {
        self.closing.is_none()
            && self.servers_reaped
            && self.chats_closed
            && self.permission_changes_finished
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DirtyCloseIntent {
    PaneGroup,
    Card(CardId),
    Application(window::Id),
    /// A confirmed channel deletion, which continues once its editors are
    /// saved or discarded.
    Channel(crate::model::ChannelId),
    /// The same for the channels selected together in the sidebar.
    SelectedChannels,
    /// Closing every open pane belonging to a missing/unreadable project.
    ProjectPanes(ProjectId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DirtyCloseControl {
    Cancel,
    Discard,
    Save,
}

/// A source-control row's navigation, held until the repository card it is
/// aimed at has a file list to resolve the path against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PendingPanelOpen {
    pub(super) card: CardId,
    /// Worktree-relative, exactly as the card's own file list names paths.
    pub(super) path: PathBuf,
    pub(super) ignored: bool,
    /// The match of a search to show in it, and whether to give the editor
    /// the keyboard.
    pub(super) found: Option<(Box<crate::repository_widget::MatchTarget>, bool)>,
}

pub(super) struct DirtyRepositoryClose {
    pub(super) card: CardId,
    pub(super) remaining: VecDeque<CardId>,
    pub(super) intent: DirtyCloseIntent,
}

impl DirtyRepositoryClose {
    pub(super) fn next_unresolved(
        &mut self,
        mut unresolved: impl FnMut(CardId) -> bool,
    ) -> Option<CardId> {
        while let Some(card) = self.remaining.pop_front() {
            if unresolved(card) {
                self.card = card;
                return Some(card);
            }
        }
        None
    }
}
