//! Where a new chat starts: the project and device chosen above its composer.
//!
//! Both choices move an unstarted draft, with what is written in it, rather
//! than open another beside it. A project is a directory of this window's
//! device, so the draft moves to a channel of that project here. Another
//! device's chats live in that device's own window, so
//! [`Cagents::place_new_chat_on_device`] hands the draft to it. A window that
//! comes to host several devices' panes only needs that one function to put
//! the draft in its own strip instead; nothing else here knows how a device
//! is reached.

use super::draft_permissions::{draft_permission_modes, set_draft_permission_mode};
use super::*;
use crate::account::routing::Hold;
use crate::app::device_ui::{self, OpenFailure};
use crate::app::sidebar::SidebarProject;
pub(super) use crate::chat::PROJECT_UNCHOSEN;
use crate::instance::new_chat::{self, Answer, NewChat};
use std::io;

/// The controls' ids, by role.
pub(super) const PROJECT_CONTROL: &str = "chat-scope-project";
pub(super) const DEVICE_CONTROL: &str = "chat-scope-device";
pub(super) const SCOPE_SEARCH_CONTROL: &str = "chat-scope-search";
pub(super) const SCOPE_LIST: &str = "chat-scope-list";
/// The row under either list that adds to it.
pub(super) const SCOPE_ADD_CONTROL: &str = "chat-scope-add";

/// The most choices listed without a search field.
const CHOICES_WITHOUT_SEARCH: usize = 6;

/// How long the other device's window has to open the chat once it is up.
/// It may still be reading its projects, or be under a dialog.
const HANDOFF_WAIT: Duration = Duration::from_secs(20);
/// How often a window looks again at a chat it can't open yet.
const RECEIVE_RETRY: Duration = Duration::from_millis(400);
/// How long a chat waits for a window that is still learning its device's
/// projects. Its source waits longer, so that it hears why there is no chat.
const PROJECTS_WAIT: Duration = Duration::from_secs(15);
/// How long a window has to save a chat it was handed, within the time its
/// source waits for one that is claimed.
const SAVE_WAIT: Duration = Duration::from_secs(8);
/// Why a chat with attachments can't go to another device.
pub(super) const FILES_STAY_HERE: &str = "Attached files stay on this device. Remove them, then choose the device again; your message is kept.";

/// Leaves `to`, which replaces the draft `from` in the same folder, waiting
/// for a project if `from` does.
pub(super) fn carry_project_unchosen(from: &chat::Session, to: &mut chat::Session) {
    if let Some(marker) = from.launch.recipe.environment.get(PROJECT_UNCHOSEN) {
        to.launch
            .recipe
            .environment
            .insert(PROJECT_UNCHOSEN.into(), marker.clone());
    }
}

/// A new chat on its way to another device's window.
#[derive(Debug)]
pub(super) struct Placing {
    pub(super) device: String,
    /// Set to take the chat back, once that window has been offered it.
    /// Until then forgetting this is enough.
    pub(super) offered: Option<Arc<AtomicBool>>,
}

impl Placing {
    /// Whether it was taken back, and the window's answer is still to come.
    pub(super) fn cancelled(&self) -> bool {
        self.offered
            .as_ref()
            .is_some_and(|cancelled| cancelled.load(Ordering::Relaxed))
    }
}

impl Runtime {
    /// Whether its draft has attachments that another device's window can't
    /// be given: attached, still loading, or not received by this window's
    /// device.
    fn holds_files_here(&self) -> bool {
        !self.attachments.is_empty()
            || self.attachment_inserts.count() != 0
            || self.attachment_inserts.owes_device()
    }
}

/// Why no project here is certainly the one a chat was written for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NoProject {
    Missing,
    Unreadable,
    Several,
}

/// Whether this window can open a chat another one left for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Reception {
    /// Not yet, but perhaps soon.
    Wait,
    /// It can't, for this reason.
    Refuse(&'static str),
    Open,
}

/// Which of a new chat's two choices is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeKind {
    Project,
    Device,
}

impl ScopeKind {
    pub(super) fn control(self) -> &'static str {
        match self {
            Self::Project => PROJECT_CONTROL,
            Self::Device => DEVICE_CONTROL,
        }
    }
}

/// The open choice, and what its search holds when it lists enough to need one.
#[derive(Debug, Clone)]
pub(super) struct ScopePicker {
    pub(super) kind: ScopeKind,
    pub(super) query: Option<String>,
}

/// What choosing a row does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ScopeChoice {
    Project(ProjectId),
    Device(String),
}

/// One row of the open choice.
#[derive(Debug, Clone)]
pub(super) struct ScopeRow {
    pub(super) choice: ScopeChoice,
    pub(super) label: String,
    /// A project's own picture, where it has one.
    pub(super) avatar: Option<widget::image::Handle>,
    pub(super) detail: Option<String>,
    pub(super) selected: bool,
    /// A project that can't be read takes no new chat.
    pub(super) available: bool,
}

impl ScopeRow {
    /// What is written under the row's name among `rows`, searched for
    /// `query`. A project's folder is left out where it would only repeat the
    /// name: it tells projects of one name apart, says where one named
    /// otherwise is, and shows why a search found it.
    pub(super) fn shown_detail(&self, rows: &[ScopeRow], query: &str) -> Option<&str> {
        let detail = self.detail.as_deref()?;
        let name = self.label.to_lowercase();
        let repeats = matches!(self.choice, ScopeChoice::Project(_))
            && self.available
            && Path::new(detail)
                .file_name()
                .is_some_and(|folder| folder == self.label.as_str())
            && rows
                .iter()
                .filter(|row| row.label.to_lowercase() == name)
                .count()
                == 1
            && query
                .to_lowercase()
                .split_whitespace()
                .all(|word| name.contains(word));
        (!repeats).then_some(detail)
    }
}

/// What the row above a new chat's composer shows.
#[derive(Debug, Clone)]
pub(super) struct NewChatScope {
    /// `None` until one is chosen, where the project it was for isn't here.
    pub(super) project: Option<String>,
    /// `None` where there is nothing to choose: over the window, and while
    /// this computer is the only one and the status bar can connect others.
    pub(super) device: Option<String>,
    /// Whether the choices also offer a folder or a device not listed yet.
    pub(super) adds: bool,
    pub(super) local: bool,
    /// The open choice's rows; empty while neither is open.
    pub(super) rows: Vec<ScopeRow>,
}

/// The rows whose name or detail holds every word of `query`, with each
/// one's place in the full list, those whose name starts with it first.
pub(super) fn matching_rows<'a>(rows: &'a [ScopeRow], query: &str) -> Vec<(usize, &'a ScopeRow)> {
    let query = query.trim().to_lowercase();
    let words: Vec<&str> = query.split_whitespace().collect();
    let mut found: Vec<_> = rows
        .iter()
        .enumerate()
        .filter(|(_, row)| {
            let mut name = row.label.to_lowercase();
            if let Some(detail) = &row.detail {
                name.push(' ');
                name.push_str(&detail.to_lowercase());
            }
            words.iter().all(|word| name.contains(word))
        })
        .collect();
    found.sort_by_key(|(_, row)| !row.label.to_lowercase().starts_with(&query));
    found
}

pub(super) fn scope_row_control(card: CardId, index: usize) -> widget::Id {
    card_control_id(card, &format!("chat-scope-choice-{index}"))
}

/// The name this window's device is listed by.
fn current_device() -> &'static str {
    crate::device::selected().map_or("local", |device| device.name.as_str())
}

/// A window is ready to be handed the chat, or why it isn't.
#[derive(Debug, Clone)]
pub struct DeviceWindow(pub(super) Result<String, OpenFailure>);

impl Runtime {
    pub(super) fn close_scope_picker(&mut self) {
        self.scope_picker = None;
    }

    /// Why this draft can't be sent, or moved again, while where it starts is
    /// unsettled.
    pub(super) fn scope_refusal(&self) -> Option<(SendRefusal, String)> {
        if let Some(Placing { device, .. }) = &self.placing {
            return Some((
                SendRefusal::OpeningOnDevice,
                format!(
                    "This chat is opening on {}. Your message goes with it.",
                    device_ui::device_label(device)
                ),
            ));
        }
        self.project_unchosen().then(|| {
            (
                SendRefusal::ProjectUnchosen,
                "Choose a project for this chat first. Your message is kept.".into(),
            )
        })
    }

    /// Whether this chat came from a device whose project isn't here, so it
    /// can't start until one is chosen.
    pub(super) fn project_unchosen(&self) -> bool {
        self.is_draft()
            && self
                .session
                .launch
                .recipe
                .environment
                .contains_key(PROJECT_UNCHOSEN)
    }
}

impl Cagents {
    /// What the row above `runtime`'s composer shows, while it is a new chat
    /// whose project and device can still change.
    pub(super) fn new_chat_scope(&self, runtime: &Runtime) -> Option<NewChatScope> {
        // What a page's message is about says where it works.
        if self.page_boxes.card(runtime.target.card).is_some()
            || !runtime.is_draft()
            || runtime.queued.is_some()
            || runtime.closed_elsewhere
            || self.chat_start_pending(runtime.target.card)
            // This window's devices and projects aren't that pane's.
            || self.card_elsewhere_device(runtime.target.card).is_some()
        {
            return None;
        }
        let directory = &runtime.session.launch.recipe.working_directory;
        let project = (!runtime.project_unchosen()).then(|| {
            self.project_for_directory(directory).map_or_else(
                || {
                    // A bot's own folder is named by a number nobody chose.
                    if crate::automations::folder_bot(directory).is_some() {
                        return "No project".to_owned();
                    }
                    directory.file_name().map_or_else(
                        || directory.display().to_string(),
                        |name| name.to_string_lossy().into_owned(),
                    )
                },
                |(_, name, _)| name.to_owned(),
            )
        });
        let device = current_device();
        // Over the window it is only written: the project is all it asks.
        let in_box = self.quick_chat.card(runtime.target.card).is_some();
        // Naming the only computer there is says nothing. It stays where the
        // status bar's device menu isn't there to connect another from, and
        // while its choice is open, which reads the devices again.
        let names_device = !in_box
            && (device != "local"
                || self.device_ui.devices.len() > 1
                || !self.settings.show_status_bar
                || runtime
                    .scope_picker
                    .as_ref()
                    .is_some_and(|picker| picker.kind == ScopeKind::Device));
        Some(NewChatScope {
            project,
            device: names_device.then(|| device_ui::device_label(device).to_owned()),
            adds: !in_box,
            local: device == "local",
            rows: runtime
                .scope_picker
                .as_ref()
                .map(|picker| self.scope_rows(runtime, picker.kind))
                .unwrap_or_default(),
        })
    }

    pub(super) fn scope_rows(&self, runtime: &Runtime, kind: ScopeKind) -> Vec<ScopeRow> {
        match kind {
            ScopeKind::Project => {
                let current = self
                    .project_for_directory(&runtime.session.launch.recipe.working_directory)
                    .filter(|_| !runtime.project_unchosen())
                    .map(|(id, ..)| id);
                self.sidebar_model
                    .projects
                    .iter()
                    .map(|project| {
                        let available = self.project_takes_chats(project);
                        let checkout = worktree_ui::project_main_checkout(project);
                        ScopeRow {
                            choice: ScopeChoice::Project(project.id),
                            label: project.name.clone(),
                            avatar: project.avatar.clone(),
                            detail: Some(if available {
                                crate::ui_controls::display_path(&checkout).into_owned()
                            } else {
                                "Can't be read right now".into()
                            }),
                            selected: current == Some(project.id),
                            available,
                        }
                    })
                    .collect()
            }
            ScopeKind::Device => self
                .device_ui
                .devices
                .iter()
                .map(|name| ScopeRow {
                    choice: ScopeChoice::Device(name.clone()),
                    label: device_ui::device_label(name).to_owned(),
                    avatar: None,
                    detail: self.device_ui.host(name).map(str::to_owned),
                    selected: name == current_device(),
                    available: true,
                })
                .collect(),
        }
    }

    pub(super) fn project_takes_chats(&self, project: &SidebarProject) -> bool {
        project.unreachable.is_none() && !self.project_ui.removing.contains_key(&project.repository)
    }

    /// The controls the arrows walk in the open choice, as drawn.
    pub(super) fn scope_ring(&self, runtime: &Runtime) -> Vec<widget::Id> {
        let Some(picker) = &runtime.scope_picker else {
            return Vec::new();
        };
        let card = runtime.target.card;
        let rows = self.scope_rows(runtime, picker.kind);
        picker
            .query
            .iter()
            .map(|_| card_control_id(card, SCOPE_SEARCH_CONTROL))
            .chain(
                matching_rows(&rows, picker.query.as_deref().unwrap_or_default())
                    .into_iter()
                    .filter(|(_, row)| row.available)
                    .map(|(index, _)| scope_row_control(card, index)),
            )
            .chain(
                self.quick_chat
                    .card(card)
                    .is_none()
                    .then(|| card_control_id(card, SCOPE_ADD_CONTROL)),
            )
            .collect()
    }

    /// Opens or closes the project or device choice.
    pub(super) fn open_scope_picker(
        &mut self,
        target: Target,
        kind: ScopeKind,
        open: bool,
    ) -> Task<Message> {
        if open && kind == ScopeKind::Device {
            // Another process may have saved or removed one since.
            match crate::device::list() {
                Ok(devices) => {
                    self.device_ui.set_devices(devices);
                    self.device_mirrors.relist();
                }
                Err(error) => {
                    tracing::warn!(%error, "could not read the saved devices");
                }
            }
        }
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        runtime.close_footer_menus();
        runtime.model_picker = None;
        runtime.close_account_picker();
        runtime.permission_picker = false;
        runtime.picker_keyboard = false;
        runtime.picker_opener = None;
        runtime.close_scope_picker();
        if !open {
            return Task::none();
        }
        if let Some(note) = self.scope_change_refusal(target, kind) {
            self.say_in_chat(target.card, note);
            return Task::none();
        }
        let Some(runtime) = self.chat_runtime(target) else {
            return Task::none();
        };
        let rows = self.scope_rows(runtime, kind);
        let query = (rows.len() > CHOICES_WITHOUT_SEARCH).then(String::new);
        let searches = query.is_some();
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        runtime.scope_picker = Some(ScopePicker { kind, query });
        // Without a search, a click leaves the keyboard alone, and no choice
        // is ringed for a reader who isn't on it.
        if !searches && crate::interaction::pointer_pressed_last() {
            return Task::none();
        }
        runtime.picker_keyboard = true;
        // The search leads; without one the keyboard starts on the choice in
        // use, so Enter straight away changes nothing.
        let ring = self
            .chat_runtime(target)
            .map(|runtime| self.scope_ring(runtime))
            .unwrap_or_default();
        let start = if searches {
            0
        } else {
            rows.iter()
                .position(|row| row.selected)
                .map(|index| scope_row_control(target.card, index))
                .and_then(|control| ring.iter().position(|id| *id == control))
                .unwrap_or(0)
        };
        if let Some(runtime) = self.chat_runtime_mut(target) {
            runtime.picker_focus = start;
        }
        ring.get(start).map_or_else(Task::none, |id| {
            iced::widget::operation::focus(id.clone()).map(cosmic::Action::App)
        })
    }

    pub(super) fn search_scope(&mut self, target: Target, query: String) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        let Some(current) = runtime
            .scope_picker
            .as_mut()
            .and_then(|picker| picker.query.as_mut())
        else {
            return Task::none();
        };
        *current = query;
        runtime.picker_focus = 0;
        iced::widget::operation::snap_to(
            card_control_id(target.card, SCOPE_LIST),
            iced::widget::scrollable::RelativeOffset::START,
        )
        .map(cosmic::Action::App)
    }

    /// Why this draft's project or device can't change now.
    fn scope_change_refusal(&self, target: Target, kind: ScopeKind) -> Option<String> {
        let what = match kind {
            ScopeKind::Project => "the project",
            ScopeKind::Device => "the device",
        };
        let runtime = self.chat_runtime(target)?;
        if runtime.placing.is_some() {
            return runtime.scope_refusal().map(|(_, note)| note);
        }
        if self.chat_start_pending(target.card) || !runtime.is_draft() {
            return Some(format!(
                "This chat has started, so {what} can't change. Start a new chat instead."
            ));
        }
        if runtime.attachment_inserts.count() != 0 {
            return Some(format!(
                "Wait for the attachments to finish loading before changing {what}."
            ));
        }
        runtime.draft_choice_refusal(what)
    }

    /// Closes the choice and returns the keyboard to the composer, where the
    /// key that chose, pressed twice, starts no chat.
    fn finish_scope_choice(&mut self, target: Target) -> Task<Message> {
        if let Some(runtime) = self.chat_runtime_mut(target) {
            runtime.close_scope_picker();
            runtime.picker_keyboard = false;
            runtime.picker_opener = None;
            runtime.rest_composer_keys();
        }
        iced::widget::operation::focus(card_control_id(target.card, "chat-composer"))
            .map(cosmic::Action::App)
    }

    /// Moves a new chat to `project`, on a channel of its own there.
    pub(super) fn choose_chat_project(
        &mut self,
        target: Target,
        project: ProjectId,
    ) -> Task<Message> {
        let focus = self.finish_scope_choice(target);
        if let Some(note) = self.scope_change_refusal(target, ScopeKind::Project) {
            self.say_in_chat(target.card, note);
            return focus;
        }
        let Some(runtime) = self.chat_runtime(target) else {
            return Task::none();
        };
        let directory = runtime.session.launch.recipe.working_directory.clone();
        if self
            .project_for_directory(&directory)
            .is_some_and(|(current, ..)| current == project)
        {
            return Task::batch([focus, self.settle_chat_project(target)]);
        }
        if self.workspace_write_held() {
            self.say_in_chat(target.card, WAITING_FOR_WORKSPACE);
            return focus;
        }
        if let Some(moved) = self.move_quick_chat(target, project) {
            return Task::batch([focus, moved]);
        }
        let Some(checkout) = self
            .sidebar_model
            .project(project)
            .filter(|project| self.project_takes_chats(project))
            .map(worktree_ui::project_main_checkout)
        else {
            self.say_in_chat(target.card, "That project can't be read right now.");
            return focus;
        };
        let session = match self.redraft_in(target, checkout) {
            Ok(session) => session,
            Err(note) => {
                self.say_in_chat(target.card, note);
                return focus;
            }
        };
        let ephemeral = self.chat_is_unused(target.card);
        let Some(channel) = self.create_channel(project, String::new(), Default::default(), None)
        else {
            return focus;
        };
        let shown = self.show_channel(channel, DurableChange::Navigation);
        if self.durable.active_channel != Some(channel) {
            return shown;
        }
        let moved = self.move_new_chat_here(target.card, session, ephemeral);
        Task::batch([
            shown,
            moved,
            crate::app::sidebar::reveal(crate::app::sidebar::selection_row_focus_id(
                crate::app::sidebar::SelectionRow::Channel(channel),
            ))
            .map(cosmic::Action::App),
        ])
    }

    /// The draft in `target` starts in the project it is in, now that it has
    /// been chosen.
    fn settle_chat_project(&mut self, target: Target) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        runtime.drop_attempt_note();
        if runtime
            .session
            .launch
            .recipe
            .environment
            .remove(PROJECT_UNCHOSEN)
            .is_none()
        {
            return Task::none();
        }
        let session = runtime.session.clone();
        self.replace_chat_conversation(target.card, session);
        // What was read for the marked launch isn't accepted for this one.
        self.load_draft_details(target)
    }

    /// The draft in `target` as a new one in `directory`. It keeps its
    /// provider, model, permissions and an account chosen for it. One that
    /// nobody chose an account for takes the one its new folder starts on.
    pub(super) fn redraft_in(
        &self,
        target: Target,
        directory: PathBuf,
    ) -> Result<chat::Session, String> {
        if let Some(reason) = self.missing_checkout_reason(&directory) {
            return Err(reason.into());
        }
        let source = &self
            .chat_runtime(target)
            .ok_or("This draft changed. Choose the project again.")?
            .session;
        let provider = source.launch.provider;
        let follows_folder = match Hold::recorded(&source.launch.recipe) {
            Some(hold) => hold == Hold::Preferred,
            // Its project chose for it, unless it is on another account.
            None => self
                .new_draft_session(provider, source.launch.recipe.working_directory.clone())
                .is_ok_and(|usual| {
                    chat_account_home(&usual) == chat_account_home(source)
                        && Hold::recorded(&usual.launch.recipe).is_none()
                }),
        };
        let mut session = source.clone();
        session.id = TerminalId::new();
        session.launch.recipe.working_directory = directory.clone();
        session.launch.recipe.environment.remove(PROJECT_UNCHOSEN);
        draft_choice::carry(source, &mut session);
        if follows_folder {
            let account = self.default_account_for_directory(provider, &directory);
            let recipe = &mut session.launch.recipe;
            bind_chat_account(recipe, &account).map_err(|error| {
                format!("Couldn't use that project's account, so the chat wasn't moved. {error}")
            })?;
            if self.project_leaves_account(provider, &directory) {
                Hold::Preferred.record(recipe);
            } else {
                recipe
                    .environment
                    .remove(account::routing::AUTOMATIC_MARKER);
            }
        }
        Ok(session)
    }

    /// Opens `session` in the channel on screen with the draft `source`
    /// holds, and lets `source` go. Its other panes stay as they are.
    fn move_new_chat_here(
        &mut self,
        source: CardId,
        session: chat::Session,
        ephemeral: bool,
    ) -> Task<Message> {
        self.stash_unsent_chat(source);
        let mut mode = None;
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&source) {
            mode = Some(runtime.picked_mode());
            runtime.replace_draft(text_editor::Content::new());
            runtime.replace_attachments(Vec::new());
            runtime.attachment_inserts.unsent = None;
        }
        let title = self.chrome_ui.user_titles.get(&source).cloned();
        let (card, opened) =
            self.insert_chat_card_as(session, None, ephemeral, Some(source), title, None, false);
        if let Some(CardRuntime::Chat(moved)) = self.cards.get_mut(&card)
            && let Some(mode) = mode
        {
            moved.carry_picked_mode(mode);
        }
        // The key that chose the project, pressed twice, doesn't start it.
        self.rest_pane_keys(card);
        let closed = self.let_moved_chat_go(source);
        self.persist();
        Task::batch([closed, opened])
    }

    /// Opens a folder as a project, for the draft in `target` to move to.
    pub(super) fn open_folder_for_chat(&mut self, target: Target) -> Task<Message> {
        let focus = self.finish_scope_choice(target);
        let open = self.update(Message::OpenRepository);
        // Set after, since opening a folder for anything else forgets it.
        self.chat_ui.awaiting_folder = Some(target);
        Task::batch([focus, open])
    }

    /// Opens the project folder just chosen, with the new chat it was chosen
    /// for, if one still waits, and otherwise the pane a channel starts with.
    pub(in crate::app) fn open_chosen_project(&mut self, path: PathBuf) -> Task<Message> {
        let waiting = self
            .chat_ui
            .awaiting_folder
            .take()
            .filter(|target| {
                self.scope_change_refusal(*target, ScopeKind::Project)
                    .is_none()
            })
            .filter(|target| self.chat_runtime(*target).is_some());
        let Some(target) = waiting else {
            return self.open_checkout(path, true, DurableChange::Content).1;
        };
        let ephemeral = self.chat_is_unused(target.card);
        let session = match self.redraft_in(target, path.clone()) {
            Ok(session) => session,
            Err(note) => {
                self.say_in_chat(target.card, note);
                return Task::none();
            }
        };
        let (shown, scope) = self.open_checkout(path, false, DurableChange::Content);
        if !shown {
            return scope;
        }
        Task::batch([
            scope,
            self.move_new_chat_here(target.card, session, ephemeral),
        ])
    }

    /// Saves another device, then puts the draft in `target` there.
    pub(super) fn connect_device_for_chat(&mut self, target: Target) -> Task<Message> {
        let focus = self.finish_scope_choice(target);
        if let Some(note) = self.device_change_refusal(target) {
            self.say_in_chat(target.card, note);
            return focus;
        }
        let task = self.update_device(device_ui::Action::Configure);
        // Set after, since adding a device for anything else forgets it.
        self.device_ui.connecting_for = Some(target);
        task
    }

    fn device_change_refusal(&self, target: Target) -> Option<String> {
        if let Some(note) = self.scope_change_refusal(target, ScopeKind::Device) {
            return Some(note);
        }
        self.chat_runtime(target)?
            .holds_files_here()
            .then(|| FILES_STAY_HERE.into())
    }

    /// Puts the new chat in `target` on `device`: in that device's window,
    /// opened when it isn't already. The draft stays here, still editable,
    /// until that window has it.
    pub(in crate::app) fn place_new_chat_on_device(
        &mut self,
        target: Target,
        device: String,
    ) -> Task<Message> {
        let focus = self.finish_scope_choice(target);
        if device == current_device() {
            return focus;
        }
        if let Some(note) = self.device_change_refusal(target) {
            self.say_in_chat(target.card, note);
            return focus;
        }
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        runtime.drop_attempt_note();
        runtime.placing = Some(Placing {
            device: device.clone(),
            offered: None,
        });
        let open = cosmic::task::future(async move {
            let name = device.clone();
            let opened = tokio::task::spawn_blocking(move || device_ui::open_counterpart(&name))
                .await
                .unwrap_or_else(|error| Err(OpenFailure::Other(error.to_string())));
            Message::ChatUi(Action::DeviceWindowOpened(
                target,
                device,
                DeviceWindow(opened),
            ))
        });
        Task::batch([focus, open])
    }

    /// Keeps the new chat in `target` here instead of on the device whose
    /// window it is on its way to. One that window already has is in both.
    pub(super) fn keep_new_chat_here(&mut self, target: Target) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        match runtime.placing.as_ref().map(|placing| &placing.offered) {
            Some(Some(offered)) => offered.store(true, Ordering::Relaxed),
            Some(None) => runtime.placing = None,
            None => return Task::none(),
        }
        runtime.drop_attempt_note();
        runtime.rest_composer_keys();
        iced::widget::operation::focus(card_control_id(target.card, "chat-composer"))
            .map(cosmic::Action::App)
    }

    /// The device's window is up, so it gets the draft as it now reads.
    pub(super) fn hand_chat_to_window(
        &mut self,
        target: Target,
        device: String,
        window: DeviceWindow,
    ) -> Task<Message> {
        // Kept here since, or already offered to the window by an earlier
        // answer.
        if !self
            .chat_runtime(target)
            .and_then(|runtime| runtime.placing.as_ref())
            .is_some_and(|placing| placing.device == device && placing.offered.is_none())
        {
            return Task::none();
        }
        let slot = match window.0 {
            Ok(slot) => slot,
            Err(failure) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.placing = None;
                }
                return match failure {
                    OpenFailure::Needs { need, blocked } => {
                        self.say_in_chat(
                            target.card,
                            format!("{device} needs a cagents update first. Your message is kept."),
                        );
                        self.update_device_update(crate::app::device_update_ui::Action::Offer {
                            device,
                            need,
                            blocked,
                            replace: false,
                        })
                    }
                    OpenFailure::Other(reason) => {
                        self.say_in_chat(
                            target.card,
                            format!(
                                "{} Your message is kept.",
                                crate::ui_controls::sentence(&reason)
                            ),
                        );
                        Task::none()
                    }
                };
            }
        };
        let Some(chat) = self
            .chat_runtime(target)
            .map(|runtime| self.portable_chat(runtime))
        else {
            return Task::none();
        };
        if let Some(runtime) = self
            .chat_runtime_mut(target)
            .filter(|runtime| runtime.holds_files_here())
        {
            runtime.placing = None;
            self.say_in_chat(target.card, FILES_STAY_HERE);
            return Task::none();
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        if let Some(placing) = self
            .chat_runtime_mut(target)
            .and_then(|runtime| runtime.placing.as_mut())
        {
            placing.offered = Some(cancelled.clone());
        }
        Self::switch_activation_token(self.core.main_window_id()).then(move |token| {
            let (slot, chat, device) = (slot.clone(), chat.clone(), device.clone());
            let cancelled = cancelled.clone();
            cosmic::task::future(async move {
                let sent = Box::new(chat.clone());
                let result = tokio::task::spawn_blocking(move || {
                    deliver(&slot, &chat, token.as_deref(), &cancelled)
                })
                .await
                .unwrap_or_else(|error| Err(io::Error::other(error)))
                .map_err(|error| error.to_string());
                Message::ChatUi(Action::ChatHandedOver(target, device, sent, result))
            })
        })
    }

    pub(super) fn portable_chat(&self, runtime: &Runtime) -> NewChat {
        let launch = &runtime.session.launch;
        // What new chats start with here is no choice made for this one: the
        // other device's window starts it with what new chats have there.
        // One that differs only since those changed may never have been chosen
        // either, so it goes along unless it acts without asking.
        let differs =
            !new_defaults::starts_as_a_new_one_would(&runtime.session, &self.new_chat_defaults());
        let brings = |mode: &str| {
            runtime.draft_mode_chosen
                || differs
                    && crate::agent_execution::permission::acts_unasked(launch.provider, mode)
                        == Some(false)
        };
        let project = self
            .project_holding(&launch.recipe.working_directory)
            .filter(|_| !runtime.project_unchosen());
        NewChat {
            project: project.map(|project| project.name.clone()),
            folder: project.map(folder_name),
            provider: launch.provider,
            model: draft_choice::get(&runtime.session),
            permission_mode: match recipe_permission_mode(&launch.recipe, launch.provider) {
                PermissionPreview::Known(mode) => mode.filter(|mode| brings(mode)),
                PermissionPreview::ReadConfig => None,
            },
            text: runtime.composer.text(),
        }
    }

    /// The other window has the draft, or never took it.
    pub(super) fn settle_handover(
        &mut self,
        target: Target,
        device: String,
        sent: &NewChat,
        result: Result<Answer, String>,
    ) -> Task<Message> {
        let label = device_ui::device_label(&device).to_owned();
        // Anything about it may have changed meanwhile, its model as much as
        // its text or a file still loading, and the other window has only what
        // it was sent.
        let unchanged = self.chat_runtime(target).is_some_and(|runtime| {
            !runtime.holds_files_here() && self.portable_chat(runtime) == *sent
        });
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        let Some(placing) = runtime.placing.take() else {
            return Task::none();
        };
        let note = match result {
            // Asked back too late: that window has it as well.
            Ok(Answer::Taken) if placing.cancelled() => {
                format!("This chat had already opened on {label}, so it is there too.")
            }
            Ok(Answer::Taken) if unchanged => {
                runtime.replace_draft(text_editor::Content::new());
                return self.let_moved_chat_go(target.card);
            }
            Ok(Answer::Taken) => {
                format!("This chat is open on {label}. What you changed since stayed here.")
            }
            // It is here, as asked.
            Ok(Answer::Refused(_) | Answer::Unanswered) if placing.cancelled() => {
                return Task::none();
            }
            Ok(Answer::Refused(reason)) => {
                format!("{label} couldn't take this chat. {reason} Your message is kept.")
            }
            Ok(Answer::Unanswered) => format!(
                "The window for {label} didn't take this chat. Close any dialog open there, then choose the device again. Your message is kept."
            ),
            Err(error) => {
                tracing::warn!(%error, device, "could not hand a new chat to a device's window");
                format!(
                    "Couldn't confirm that this chat opened on {label}. Check its window before sending; your message is kept here."
                )
            }
        };
        runtime.note_attempt(note);
        Task::none()
    }

    /// Closes `card`, whose chat is now somewhere else, whether or not its
    /// channel is still the one on screen.
    pub(super) fn let_moved_chat_go(&mut self, card: CardId) -> Task<Message> {
        if self.workspace.order().any(|shown| shown == card) {
            self.close_card_unasked(card)
        } else {
            self.retire_offstrip_card(card)
        }
    }

    /// Opens the new chat another window left for this one, once this window
    /// can.
    pub(in crate::app) fn receive_new_chat(&mut self) -> Task<Message> {
        match crate::instance::runtime_directory() {
            Ok(directory) => {
                Task::batch(self.receive_new_chat_from(&directory, crate::instance::window_slot()))
            }
            Err(error) => {
                tracing::warn!(%error, "could not look for a new chat from another window");
                Task::none()
            }
        }
    }

    /// Takes the new chat left in `directory` for window `slot`. What opens
    /// it and what then answers its source are separate tasks.
    pub(super) fn receive_new_chat_from(
        &mut self,
        directory: &Path,
        slot: &str,
    ) -> [Task<Message>; 2] {
        let nothing = || [Task::none(), Task::none()];
        let waited = match new_chat::waits_for(directory, slot) {
            Ok(Some(waited)) => waited,
            Ok(None) => return nothing(),
            Err(error) => {
                tracing::warn!(%error, "could not look for a new chat from another window");
                return nothing();
            }
        };
        let reception = self.new_chat_reception(waited);
        if reception == Reception::Wait {
            // Its source withdraws it when this takes too long, which ends
            // the wait here too.
            let again = cosmic::task::future(async {
                tokio::time::sleep(RECEIVE_RETRY).await;
                Message::ChatUi(Action::ReceiveNewChat)
            });
            return [again, Task::none()];
        }
        let claimed = match new_chat::claim(directory, slot) {
            Ok(Some(claimed)) => claimed,
            Ok(None) => return nothing(),
            Err(error) => {
                tracing::warn!(%error, "could not take a new chat from another window");
                return nothing();
            }
        };
        let opened = match reception {
            Reception::Refuse(reason) => Err(reason),
            Reception::Wait | Reception::Open => self
                .open_received_chat(&claimed.chat)
                .ok_or("Its window couldn't open a chat."),
        };
        let (card, task) = match opened {
            Ok(opened) => opened,
            Err(reason) => {
                if let Err(error) = claimed.refuse(reason) {
                    tracing::warn!(%error, "could not refuse a new chat from another window");
                }
                return nothing();
            }
        };
        // Its source lets go of it on this answer, so it is saved first.
        // Without one, both windows keep it and the source says to look here.
        let saved = self
            .session
            .as_ref()
            .map(|writer| writer.request_pane_flush(card));
        let answer = iced::Task::future(async move {
            let answered = tokio::task::spawn_blocking(move || {
                saved
                    .ok_or("this window has nowhere to save")?
                    .map_err(|refusal| refusal.to_string())?
                    .recv_timeout(SAVE_WAIT)
                    .map_err(|error| error.to_string())?
                    .map_err(|refusal| refusal.to_string())?;
                claimed.taken().map_err(|error| error.to_string())
            })
            .await
            .unwrap_or_else(|error| Err::<(), String>(error.to_string()));
            if let Err(error) = answered {
                tracing::warn!(%error, "could not confirm a new chat from another window");
            }
        });
        [task, answer.discard()]
    }

    /// Whether a chat that has `waited` for this window can open here now.
    pub(super) fn new_chat_reception(&self, waited: Duration) -> Reception {
        self.new_chat_reception_in(waited, crate::device::is_remote())
    }

    /// [`Self::new_chat_reception`], in a window of another device where
    /// `on_device`.
    pub(super) fn new_chat_reception_in(&self, waited: Duration, on_device: bool) -> Reception {
        if self.workspace_write_held()
            || self.modal_is_open()
            // It is closing, or restarting for an update, and may yet stay.
            || self.window_exit.exit.is_some()
            || self.window_exit.window_close_save.is_some()
            || self.window_exit.update_prepared
        {
            return Reception::Wait;
        }
        // The project it is for may be one this window hasn't read yet.
        let connecting = self.shared_registry_connecting();
        let projects = &self.sidebar_model.projects;
        // A device lists its projects before it has read where their checkouts
        // are, which is where the chat works.
        let reading = if on_device {
            projects
                .iter()
                .any(|it| self.project_takes_chats(it) && it.awaits_device_checkouts())
        } else {
            self.shared_project_recovery.is_loading()
        };
        if (connecting || reading) && waited < PROJECTS_WAIT {
            return Reception::Wait;
        }
        if connecting {
            Reception::Refuse("Its window isn't connected to it yet.")
        } else if projects.is_empty() {
            Reception::Refuse("No project is open there, so open one first.")
        } else if !projects.iter().any(|it| self.project_takes_chats(it)) {
            Reception::Refuse("No project there can be read right now.")
        } else if self.session.is_none() {
            Reception::Refuse("Its window can't save chats right now.")
        } else {
            Reception::Open
        }
    }

    /// Opens `chat` in its project here, or, when this device has none by
    /// that name or in a folder of its name, asks which project it is for
    /// before it can be sent.
    pub(super) fn open_received_chat(&mut self, chat: &NewChat) -> Option<(CardId, Task<Message>)> {
        let named = chat
            .project
            .as_deref()
            .map(|name| (name, self.project_named(name, chat.folder.as_deref())));
        let project = named.and_then(|(_, found)| found.ok());
        let unchosen = project.is_none();
        let project = project.or_else(|| {
            self.accounts_project()
                .map(|(id, ..)| id)
                .filter(|id| {
                    self.sidebar_model
                        .project(*id)
                        .is_some_and(|project| self.project_takes_chats(project))
                })
                .or_else(|| {
                    self.sidebar_model
                        .projects
                        .iter()
                        .find(|project| self.project_takes_chats(project))
                        .map(|project| project.id)
                })
        })?;
        let checkout = worktree_ui::project_main_checkout(self.sidebar_model.project(project)?);
        if let Some(reason) = self.missing_checkout_reason(&checkout) {
            tracing::warn!(reason, "could not draft a received chat");
            return None;
        }
        let provider = Some(chat.provider)
            .filter(|provider| self.chat_provider_available(*provider))
            .or_else(|| self.default_chat_provider())?;
        let mut session = self
            .new_draft_session(provider, checkout)
            .inspect_err(|error| tracing::warn!(%error, "could not draft a received chat"))
            .ok()?;
        let mut mode_chosen = false;
        // A model or mode is one provider's; the fallback keeps its own.
        if provider == chat.provider {
            if let Some(model) = &chat.model {
                draft_choice::set(&mut session, model);
            }
            if let Some(mode) = chat.permission_mode.as_deref() {
                mode_chosen = draft_permission_modes(provider)
                    .iter()
                    .any(|offered| offered == mode);
                if mode_chosen {
                    let recipe = &mut session.launch.recipe;
                    recipe.environment.remove(REMEMBERED_DRAFT_PERMISSION);
                    set_draft_permission_mode(recipe, provider, mode);
                } else {
                    // This device's own default could allow more than was
                    // chosen.
                    start_in_permission_mode(&mut session, Some(mode));
                }
            }
        }
        if unchosen {
            session
                .launch
                .recipe
                .environment
                .insert(PROJECT_UNCHOSEN.into(), "1".into());
        }
        let channel = self.create_channel(project, String::new(), Default::default(), None)?;
        let shown = self.show_channel(channel, DurableChange::Navigation);
        if self.durable.active_channel != Some(channel) {
            return None;
        }
        // Saved like any chat with work in it: its source is about to let go.
        let ephemeral = chat.text.is_empty() && chat.model.is_none();
        let (card, opened) =
            self.insert_chat_card_as(session, None, ephemeral, None, None, None, false);
        let mut tasks = vec![shown, opened];
        let target = if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) {
            let mut composer = text_editor::Content::with_text(&chat.text);
            composer.perform(text_editor::Action::Move(text_editor::Motion::DocumentEnd));
            runtime.replace_draft(composer);
            runtime.draft_mode_chosen = mode_chosen;
            Some(runtime.target)
        } else {
            None
        };
        if let Some(target) = target
            && unchosen
        {
            tasks.push(self.open_scope_picker(target, ScopeKind::Project, true));
        }
        let here = match current_device() {
            "local" => "this computer",
            name => name,
        };
        let mut notes = Vec::new();
        if let Some((name, Err(missing))) = named {
            notes.push(match missing {
                NoProject::Missing => {
                    format!("{name} isn't open on {here}. Choose a project for this chat.")
                }
                NoProject::Unreadable => format!(
                    "{name} can't be read on {here} right now. Choose a project for this chat."
                ),
                NoProject::Several => format!(
                    "More than one project on {here} is called {name}. Choose one for this chat."
                ),
            });
        }
        if provider != chat.provider {
            notes.push(format!(
                "{} isn't available on {here}, so this chat uses {}.",
                chat.provider.label(),
                provider.label()
            ));
        }
        if !notes.is_empty() {
            self.say_in_chat(card, notes.join(" "));
        }
        self.persist();
        Some((card, Task::batch(tasks)))
    }

    /// The one project here called `name`. Devices list their own projects,
    /// so a name is what the same project has in common between them. The
    /// person can have named it on only one of them, so without one by that
    /// name it is the one whose folder is called `folder`.
    fn project_named(&self, name: &str, folder: Option<&str>) -> Result<ProjectId, NoProject> {
        let projects = &self.sidebar_model.projects;
        let mut found: Vec<&SidebarProject> = projects
            .iter()
            .filter(|project| project.name.eq_ignore_ascii_case(name))
            .collect();
        if found.is_empty() {
            let folder = folder.unwrap_or(name);
            found = projects
                .iter()
                .filter(|project| folder_name(project).eq_ignore_ascii_case(folder))
                .collect();
        }
        let found = match found.as_slice() {
            [] => return Err(NoProject::Missing),
            [found] => *found,
            _ => return Err(NoProject::Several),
        };
        if !self.project_takes_chats(found)
            || (crate::device::is_remote() && checkout_unread(found))
        {
            return Err(NoProject::Unreadable);
        }
        Ok(found.id)
    }
}

/// What `project`'s folder is called, whatever the person named the project.
fn folder_name(project: &SidebarProject) -> String {
    crate::workspace_model::repository_display_name(&project.repository, project.primary.as_deref())
}

/// Whether a device has yet to say where `project` is checked out and its key
/// doesn't tell either, as a submodule's names a Git directory kept elsewhere.
pub(super) fn checkout_unread(project: &SidebarProject) -> bool {
    project.awaits_device_checkouts() && project.folder() == project.repository
}

/// Leaves `chat` for window `slot`, brings that window forward and waits for
/// its answer. An error means it may have opened the chat.
fn deliver(
    slot: &str,
    chat: &NewChat,
    token: Option<&str>,
    cancelled: &AtomicBool,
) -> io::Result<Answer> {
    let offered = new_chat::offer(&crate::instance::runtime_directory()?, slot, chat)?;
    let wait = match crate::instance::activate_window_with_token(slot, token) {
        Ok(true) => HANDOFF_WAIT,
        // Nothing there was told to look.
        activated => {
            tracing::warn!(?activated, slot, "could not activate a device's window");
            Duration::ZERO
        }
    };
    offered.answer(wait, cancelled)
}
