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
use crate::app::device_ui::{self, OpenFailure};
use crate::app::sidebar::SidebarProject;
use crate::instance::new_chat::{self, NewChat, Progress};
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
    pub(super) detail: Option<String>,
    pub(super) selected: bool,
    /// A project that can't be read takes no new chat.
    pub(super) available: bool,
}

/// What the row above a new chat's composer shows.
#[derive(Debug, Clone)]
pub(super) struct NewChatScope {
    /// `None` until one is chosen, where the project it was for isn't here.
    pub(super) project: Option<String>,
    pub(super) device: String,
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
        if let Some(device) = &self.placing {
            return Some((
                SendRefusal::OpeningOnDevice,
                format!(
                    "This chat is opening on {}. Your message goes with it.",
                    device_ui::device_label(device)
                ),
            ));
        }
        self.project_unchosen.then(|| {
            (
                SendRefusal::ProjectUnchosen,
                "Choose a project for this chat, then send. Your message is kept.".into(),
            )
        })
    }
}

impl Cagents {
    /// What the row above `runtime`'s composer shows, while it is a new chat
    /// whose project and device can still change.
    pub(super) fn new_chat_scope(&self, runtime: &Runtime) -> Option<NewChatScope> {
        if !runtime.is_draft()
            || runtime.queued.is_some()
            || runtime.closed_elsewhere
            || self.chat_start_pending(runtime.target.card)
            // This window's devices and projects aren't that pane's.
            || self.card_elsewhere_device(runtime.target.card).is_some()
        {
            return None;
        }
        let directory = &runtime.session.launch.recipe.working_directory;
        let project = (!runtime.project_unchosen).then(|| {
            self.project_for_directory(directory).map_or_else(
                || {
                    directory.file_name().map_or_else(
                        || directory.display().to_string(),
                        |name| name.to_string_lossy().into_owned(),
                    )
                },
                |(_, name, _)| name.to_owned(),
            )
        });
        let device = current_device();
        Some(NewChatScope {
            project,
            device: device_ui::device_label(device).to_owned(),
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
                    .filter(|_| !runtime.project_unchosen)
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
                    detail: self.device_ui.host(name).map(str::to_owned),
                    selected: name == current_device(),
                    available: true,
                })
                .collect(),
        }
    }

    fn project_takes_chats(&self, project: &SidebarProject) -> bool {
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
            .chain(std::iter::once(card_control_id(card, SCOPE_ADD_CONTROL)))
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
                "This conversation has started, so {what} can't change. Start a new chat instead."
            ));
        }
        if runtime.attachment_inserts.count() != 0 {
            return Some(format!(
                "Wait for the attachments to finish loading before changing {what}."
            ));
        }
        runtime.draft_choice_refusal(what)
    }

    /// Closes the choice and returns the keyboard to the composer.
    fn finish_scope_choice(&mut self, target: Target) -> Task<Message> {
        if let Some(runtime) = self.chat_runtime_mut(target) {
            runtime.close_scope_picker();
            runtime.picker_keyboard = false;
            runtime.picker_opener = None;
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
            if let Some(runtime) = self.chat_runtime_mut(target) {
                runtime.project_unchosen = false;
                runtime.drop_attempt_note();
            }
            return focus;
        }
        if self.workspace_write_held() {
            self.say_in_chat(target.card, WAITING_FOR_WORKSPACE);
            return focus;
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

    /// The draft in `target` as a new one in `directory`. It keeps its
    /// provider, model, permissions and an account chosen for it; one that
    /// was on its folder's default account takes the new folder's.
    fn redraft_in(&self, target: Target, directory: PathBuf) -> Result<chat::Session, String> {
        let source = &self
            .chat_runtime(target)
            .ok_or("This draft changed. Choose the project again.")?
            .session;
        let provider = source.launch.provider;
        let automatic = |session: &chat::Session| {
            session
                .launch
                .recipe
                .environment
                .contains_key(account::routing::AUTOMATIC_MARKER)
        };
        let usual =
            self.new_draft_session(provider, source.launch.recipe.working_directory.clone());
        let follows_folder = usual.is_ok_and(|usual| {
            chat_account_home(&usual) == chat_account_home(source)
                && automatic(&usual) == automatic(source)
        });
        let mut session = source.clone();
        session.id = TerminalId::new();
        session.launch.recipe.working_directory = directory.clone();
        draft_choice::carry(source, &mut session);
        if follows_folder {
            let account = self.default_account_for_directory(provider, &directory);
            bind_chat_account(&mut session.launch.recipe, &account).map_err(|error| {
                format!("Couldn't use that project's account, so the chat wasn't moved. {error}")
            })?;
            let environment = &mut session.launch.recipe.environment;
            if self.automatic_accounts_for_directory(provider, &directory) {
                environment.insert(account::routing::AUTOMATIC_MARKER.into(), "1".into());
            } else {
                environment.remove(account::routing::AUTOMATIC_MARKER);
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
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&source) {
            runtime.replace_draft(text_editor::Content::new());
            runtime.replace_attachments(Vec::new());
        }
        let title = self.chrome_ui.user_titles.get(&source).cloned();
        let opened =
            self.insert_chat_card_with_lifetime(session, None, ephemeral, Some(source), title);
        let closed = if self.workspace.order().any(|card| card == source) {
            self.close_card_unasked(source)
        } else {
            self.retire_offstrip_card(source)
        };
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
        // An attached file is on this window's device.
        (!self.chat_runtime(target)?.attachments.is_empty()).then(|| {
            "Attached files stay on this device. Remove them, then choose the device again; your message is kept."
                .into()
        })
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
        runtime.placing = Some(device.clone());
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

    /// The device's window is up, so it gets the draft as it now reads.
    pub(super) fn hand_chat_to_window(
        &mut self,
        target: Target,
        device: String,
        window: DeviceWindow,
    ) -> Task<Message> {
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
            .filter(|runtime| runtime.placing.as_deref() == Some(device.as_str()))
            .map(|runtime| self.portable_chat(runtime))
        else {
            return Task::none();
        };
        if let Some(note) = self
            .chat_runtime(target)
            .filter(|runtime| !runtime.attachments.is_empty())
            .map(|_| "Attached files stay on this device. Remove them, then choose the device again; your message is kept.")
        {
            if let Some(runtime) = self.chat_runtime_mut(target) {
                runtime.placing = None;
            }
            self.say_in_chat(target.card, note);
            return Task::none();
        }
        Self::switch_activation_token(self.core.main_window_id()).then(move |token| {
            let (slot, chat, device) = (slot.clone(), chat.clone(), device.clone());
            cosmic::task::future(async move {
                let text = chat.text.clone();
                let result =
                    tokio::task::spawn_blocking(move || deliver(&slot, &chat, token.as_deref()))
                        .await
                        .unwrap_or_else(|error| Err(io::Error::other(error)))
                        .map_err(|error| error.to_string());
                Message::ChatUi(Action::ChatHandedOver(target, device, text, result))
            })
        })
    }

    fn portable_chat(&self, runtime: &Runtime) -> NewChat {
        let launch = &runtime.session.launch;
        NewChat {
            project: self
                .project_for_directory(&launch.recipe.working_directory)
                .filter(|_| !runtime.project_unchosen)
                .map(|(_, name, _)| name.to_owned()),
            provider: launch.provider,
            model: draft_choice::get(&runtime.session),
            permission_mode: match recipe_permission_mode(&launch.recipe, launch.provider) {
                PermissionPreview::Known(mode) => mode,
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
        sent: String,
        result: Result<bool, String>,
    ) -> Task<Message> {
        let label = device_ui::device_label(&device).to_owned();
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        if runtime.placing.take().is_none() {
            return Task::none();
        }
        match result {
            Ok(true) if runtime.composer.text() == sent && runtime.attachments.is_empty() => {
                runtime.replace_draft(text_editor::Content::new());
                self.close_card_unasked(target.card)
            }
            Ok(true) => {
                runtime.note_attempt(format!(
                    "This chat is open on {label}. What you changed since stayed here."
                ));
                Task::none()
            }
            Ok(false) => {
                runtime.note_attempt(format!(
                    "The window for {label} couldn't open this chat. Open a project there and close any dialog, then choose the device again. Your message is kept."
                ));
                Task::none()
            }
            Err(error) => {
                tracing::warn!(%error, device, "could not hand a new chat to a device's window");
                runtime.note_attempt(format!(
                    "Couldn't confirm that this chat opened on {label}. Check its window before sending; your message is kept here."
                ));
                Task::none()
            }
        }
    }

    /// Opens the new chat another window left for this one, once this window
    /// can: its workspace is loaded, and no dialog covers it.
    pub(in crate::app) fn receive_new_chat(&mut self) -> Task<Message> {
        let slot = crate::instance::window_slot();
        match new_chat::waits_for(slot) {
            Ok(true) => {}
            Ok(false) => return Task::none(),
            Err(error) => {
                tracing::warn!(%error, "could not look for a new chat from another window");
                return Task::none();
            }
        }
        if self.workspace_write_held()
            || self.modal_is_open()
            || !self
                .sidebar_model
                .projects
                .iter()
                .any(|project| self.project_takes_chats(project))
        {
            // Its source withdraws it when this takes too long, which ends
            // the wait here too.
            return cosmic::task::future(async {
                tokio::time::sleep(RECEIVE_RETRY).await;
                Message::ChatUi(Action::ReceiveNewChat)
            });
        }
        let claimed = match new_chat::claim(slot) {
            Ok(Some(claimed)) => claimed,
            Ok(None) => return Task::none(),
            Err(error) => {
                tracing::warn!(%error, "could not take a new chat from another window");
                return Task::none();
            }
        };
        let answer = |answered: io::Result<()>| {
            if let Err(error) = answered {
                tracing::warn!(%error, "could not answer for a new chat from another window");
            }
        };
        match self.open_received_chat(&claimed.chat) {
            Some(task) => {
                answer(claimed.taken());
                task
            }
            None => {
                answer(claimed.decline());
                Task::none()
            }
        }
    }

    /// Opens `chat` in its project here, or, when this device has none by
    /// that name, asks which project it is for before it can be sent.
    pub(super) fn open_received_chat(&mut self, chat: &NewChat) -> Option<Task<Message>> {
        let project = chat
            .project
            .as_deref()
            .and_then(|name| self.project_named(name));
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
        let provider = Some(chat.provider)
            .filter(|provider| self.chat_provider_available(*provider))
            .or_else(|| self.default_chat_provider())?;
        let mut session = self
            .new_draft_session(provider, checkout)
            .inspect_err(|error| tracing::warn!(%error, "could not draft a received chat"))
            .ok()?;
        // A model or mode is one provider's; the fallback keeps its own.
        if provider == chat.provider {
            if let Some(model) = &chat.model {
                draft_choice::set(&mut session, model);
            }
            if let Some(mode) = chat.permission_mode.as_deref()
                && draft_permission_modes(provider)
                    .iter()
                    .any(|offered| offered == mode)
            {
                let recipe = &mut session.launch.recipe;
                recipe.environment.remove(REMEMBERED_DRAFT_PERMISSION);
                set_draft_permission_mode(recipe, provider, mode);
            }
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
            runtime.project_unchosen = unchosen;
            Some(runtime.target)
        } else {
            None
        };
        if let Some(target) = target
            && unchosen
        {
            tasks.push(self.open_scope_picker(target, ScopeKind::Project, true));
            if let Some(name) = &chat.project {
                self.say_in_chat(
                    card,
                    format!(
                        "{name} isn't open on {}. Choose a project for this chat.",
                        match current_device() {
                            "local" => "this device",
                            name => name,
                        }
                    ),
                );
            }
        }
        self.persist();
        Some(Task::batch(tasks))
    }

    /// The one project here called `name`. Devices list their own projects,
    /// so a name is what the same project has in common between them.
    fn project_named(&self, name: &str) -> Option<ProjectId> {
        let mut named = self.sidebar_model.projects.iter().filter(|project| {
            project.name.eq_ignore_ascii_case(name) && self.project_takes_chats(project)
        });
        let found = named.next()?.id;
        named.next().is_none().then_some(found)
    }
}

/// Leaves `chat` for window `slot` and brings that window forward. Whether
/// it opened the chat; an error means it may have.
fn deliver(slot: &str, chat: &NewChat, token: Option<&str>) -> io::Result<bool> {
    let offered = new_chat::offer(slot, chat)?;
    let active = crate::instance::activate_window_with_token(slot, token);
    if !matches!(active, Ok(true)) {
        if let Err(error) = active {
            tracing::warn!(%error, slot, "could not activate a device's window");
        }
        if offered.withdraw()? {
            return Ok(false);
        }
    }
    let deadline = Instant::now() + HANDOFF_WAIT;
    loop {
        match offered.progress()? {
            Progress::Taken => return Ok(true),
            Progress::Waiting | Progress::Claimed if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Progress::Waiting if offered.withdraw()? => return Ok(false),
            // Claimed as the offer was withdrawn: it opens at once or not
            // at all.
            Progress::Waiting | Progress::Claimed => {
                std::thread::sleep(Duration::from_secs(1));
                return match offered.progress()? {
                    Progress::Taken => Ok(true),
                    Progress::Waiting => offered.withdraw().map(|withdrawn| !withdrawn),
                    Progress::Claimed => Err(io::Error::other("the window stopped answering")),
                };
            }
        }
    }
}
