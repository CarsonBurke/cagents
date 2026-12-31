//! The new-chat composer over whatever the window shows.
//!
//! One shortcut opens it anywhere. It is the ordinary composer of an ordinary
//! draft, which only has no channel yet: its card is this module's until the
//! message is sent, and then goes in a new channel of the chosen project,
//! where the chat starts as any other does. What the window shows, and which
//! control has the keyboard, is afterwards as it was.
//!
//! The box opens at once. The clipboard's picture and what the draft can
//! choose from arrive in the open box, and what is typed before the keyboard
//! has reached the composer is written into it by [`Cagents::quick_chat_keys`].

use super::*;
use crate::model::{ChannelId, UnsentChat, UnsentText};
use cosmic::iced::keyboard;
use std::cell::Cell;
use workspace_widget::{FocusedPane, GlobalShortcut};

/// How long a message already sent waits for the clipboard's picture. Reading
/// one takes a moment, but the application that holds it may never answer.
const PICTURE_WAIT: Duration = Duration::from_secs(2);

/// Room left around the box in a narrow or low window.
const MARGIN: f32 = 2.0 * design::HEADER_HEIGHT;

/// Where the keyboard is while the box opens.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Keyboard {
    /// Wherever it was before.
    #[default]
    Elsewhere,
    /// Still there, while the window is asked which control has it.
    Asking,
    /// On its way to the composer.
    Moving,
    /// In the box.
    Here,
}

/// The clipboard being read for the open box.
struct Reading {
    id: u64,
    /// The message sent meanwhile, which goes once the picture is in it.
    send: Option<Action>,
}

#[derive(Default)]
pub(in crate::app) struct State {
    /// The chat being written. Its runtime is among the window's others, but
    /// no channel holds it.
    draft: Option<CardState>,
    /// The one an earlier window kept, until the box first opens.
    kept: Option<UnsentChat>,
    /// Attachments a device hasn't received of the box's draft, until the box
    /// opens a card for it.
    unsent_attachments: Option<attachment_inserts::Unsent>,
    /// An older quick-chat draft that gave way to a later save, offered in
    /// the box's composer history until edited, sent, or expired.
    aside: Option<UnsentChat>,
    shown: bool,
    keyboard: Keyboard,
    /// The control the box opened over, which has the keyboard back after.
    came_from: Option<widget::Id>,
    /// Presses of the shortcut answered before the window's own report of
    /// each arrives.
    answered: u32,
    reading: Option<Reading>,
    reads: u64,
    /// Clipboard pictures put in once, by content, the latest last.
    pictures: Vec<String>,
    /// The latest message's card, whose refused start the box takes back.
    sent: Option<CardId>,
}

/// The open box, as the window's next process opens it again.
#[derive(Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(in crate::app) struct KeptQuickChat {
    /// The chat an empty message in it is for.
    empty: Option<chat::Session>,
}

impl State {
    pub(in crate::app) fn is_shown(&self) -> bool {
        self.shown
    }

    /// Whether the box has taken the keyboard from the window behind it.
    /// False while [`Keyboard::Asking`] is still reading which control behind
    /// the box had focus so closing can return there.
    pub(in crate::app) fn holds_keyboard(&self) -> bool {
        self.shown_card().is_some() && matches!(self.keyboard, Keyboard::Moving | Keyboard::Here)
    }

    /// The card the box shows.
    pub(in crate::app) fn shown_card(&self) -> Option<CardId> {
        self.draft
            .as_ref()
            .filter(|_| self.shown)
            .map(|card| card.id)
    }

    /// The box's own card `id`, which no channel holds.
    pub(in crate::app) fn card(&self, id: CardId) -> Option<&CardState> {
        self.draft.as_ref().filter(|card| card.id == id)
    }

    pub(in crate::app) fn card_mut(&mut self, id: CardId) -> Option<&mut CardState> {
        self.draft.as_mut().filter(|card| card.id == id)
    }

    pub(in crate::app) fn has_unsent_attachments(&self) -> bool {
        self.unsent_attachments.is_some()
    }

    pub(in crate::app) fn unsent_attachments_owed(&self) -> Option<attachment_inserts::Owed<'_>> {
        self.unsent_attachments
            .as_ref()
            .map(attachment_inserts::Unsent::owed)
    }

    pub(in crate::app) fn draft_card(&self) -> Option<CardId> {
        self.draft.as_ref().map(|card| card.id)
    }

    pub(in crate::app) fn sent_card(&self) -> Option<CardId> {
        self.sent
    }

    pub(in crate::app) fn restore_aside(&mut self, chat: Option<UnsentChat>) {
        self.aside = chat.filter(|chat| quick_chat_aside_prompt(chat).is_some());
    }

    pub(in crate::app) fn clear_aside(&mut self) {
        self.aside = None;
    }
    /// Whether keys go on to the control the box opened over.
    fn arriving(&self) -> bool {
        self.shown && self.keyboard != Keyboard::Here
    }
}

/// A key pressed before the keyboard has reached the composer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EarlyKey {
    Text(String),
    Backspace,
    NewLine,
    Send,
    Close,
}

impl EarlyKey {
    fn of(event: &keyboard::Event, enter_sends: bool) -> Option<Self> {
        use keyboard::key::Named;
        let keyboard::Event::KeyPressed {
            key,
            text,
            modifiers,
            ..
        } = event
        else {
            return None;
        };
        let chord = modifiers.control() || modifiers.alt() || modifiers.logo();
        match key {
            keyboard::Key::Named(Named::Escape) if modifiers.is_empty() => Some(Self::Close),
            keyboard::Key::Named(Named::Enter) if modifiers.alt() => None,
            keyboard::Key::Named(Named::Enter) => Some(
                if !modifiers.shift() && (modifiers.command() || (enter_sends && !chord)) {
                    Self::Send
                } else {
                    Self::NewLine
                },
            ),
            keyboard::Key::Named(Named::Backspace) if !chord => Some(Self::Backspace),
            _ if crate::interaction::is_chord(*modifiers) => None,
            _ => text
                .as_ref()
                .filter(|text| !text.is_empty() && !text.chars().any(char::is_control))
                .map(|text| Self::Text(text.to_string())),
        }
    }
}

/// A picture from the clipboard, before anything has looked at it.
struct Picture {
    bytes: Vec<u8>,
    mime: String,
}

impl iced::clipboard::mime::AllowedMimeTypes for Picture {
    fn allowed() -> Cow<'static, [String]> {
        <clipboard_image::Image as iced::clipboard::mime::AllowedMimeTypes>::allowed()
    }
}

impl From<(Vec<u8>, String)> for Picture {
    fn from((bytes, mime): (Vec<u8>, String)) -> Self {
        Self { bytes, mime }
    }
}

/// A clipboard picture ready to put in, with its content's hash.
#[derive(Debug, Clone)]
pub struct Ready {
    content: String,
    image: clipboard_image::Image,
}

impl Ready {
    fn new(picture: Picture) -> Option<Self> {
        let content = blake3::hash(&picture.bytes).to_hex().to_string();
        let image = clipboard_image::Image::try_from((picture.bytes, picture.mime)).ok()?;
        Some(Self { content, image })
    }
}

#[derive(Debug, Clone)]
pub enum BoxAction {
    /// The shortcut, before any control saw it.
    Pressed,
    Early(EarlyKey),
    /// Which control had the keyboard when the box opened.
    CameFrom(Option<widget::Id>),
    /// The keyboard has been given to the composer.
    Focused,
    /// Whether a control took the keyboard back.
    Returned(bool),
    /// The clipboard has been read: its picture, if it holds one.
    Clipboard(u64, Option<Ready>),
    /// A sent message has waited long enough for the picture.
    WaitedForPicture(u64),
    /// A press beside the box.
    Dismiss,
}

impl BoxAction {
    /// Whether the person did it, rather than the window reporting back.
    pub(in crate::app) fn is_from_reader(&self) -> bool {
        matches!(self, Self::Pressed | Self::Early(_) | Self::Dismiss)
    }

    /// Whether it changes only the box, which no projection reads.
    pub(in crate::app) fn stays_in_box(&self) -> bool {
        !matches!(
            self,
            Self::Early(EarlyKey::Send) | Self::Clipboard(..) | Self::WaitedForPicture(_)
        )
    }
}

/// What a quick chat kept aside offers in composer history, with inline image
/// tokens stripped to match how quick chat displays its pictures.
pub(in crate::app) fn quick_chat_aside_prompt(
    chat: &UnsentChat,
) -> Option<cagents_ui_composer::history::Prompt> {
    let text = attachment_inserts::without_references(&chat.text, &chat.attachments);
    (!text.trim().is_empty() || !chat.attachments.is_empty()).then(|| {
        cagents_ui_composer::history::Prompt {
            text,
            attachments: chat.attachments.clone(),
        }
    })
}

fn message(action: BoxAction) -> cosmic::Action<Message> {
    cosmic::Action::App(Message::QuickChat(action))
}

fn composer(card: CardId) -> widget::Id {
    card_control_id(card, "chat-composer")
}

impl Cagents {
    pub(in crate::app) fn update_quick_chat(&mut self, action: BoxAction) -> Task<Message> {
        match action {
            BoxAction::Pressed => {
                self.quick_chat.answered += 1;
                self.open_quick_chat()
            }
            BoxAction::Early(key) => self.quick_chat_early_key(key),
            BoxAction::CameFrom(control) => {
                let Some(card) = self
                    .quick_chat
                    .shown_card()
                    .filter(|_| self.quick_chat.keyboard == Keyboard::Asking)
                else {
                    return Task::none();
                };
                self.quick_chat.came_from = control;
                self.quick_chat.keyboard = Keyboard::Moving;
                iced::widget::operation::focus(composer(card))
                    .map(cosmic::Action::App)
                    .chain(Task::done(message(BoxAction::Focused)))
            }
            BoxAction::Focused => {
                if self.quick_chat.keyboard != Keyboard::Moving {
                    return Task::none();
                }
                if self.quick_chat.shown {
                    self.quick_chat.keyboard = Keyboard::Here;
                    Task::none()
                } else {
                    // Closed while the keyboard was on its way.
                    self.leave_quick_chat()
                }
            }
            // The control has gone meanwhile, such as with a closed pane.
            BoxAction::Returned(false) if !self.quick_chat.shown => self.focus_after_dialog(),
            BoxAction::Returned(_) => Task::none(),
            BoxAction::Clipboard(id, picture) => {
                if self
                    .quick_chat
                    .reading
                    .as_ref()
                    .is_none_or(|reading| reading.id != id)
                {
                    return Task::none();
                }
                let reading = self
                    .quick_chat
                    .reading
                    .take()
                    .expect("the read just matched");
                let target = match &reading.send {
                    Some(send) => send.submission_target(),
                    None => self.quick_chat_target(),
                };
                let put = match (target, picture) {
                    (Some(target), Some(picture)) => self.put_in_picture(target, picture),
                    _ => Task::none(),
                };
                // With the picture on its way in, sending waits for it.
                let sent = reading
                    .send
                    .map_or_else(Task::none, |send| self.handle_chat_ui(send));
                Task::batch([put, sent])
            }
            BoxAction::WaitedForPicture(id) => {
                let waits = self
                    .quick_chat
                    .reading
                    .as_ref()
                    .is_some_and(|reading| reading.id == id && reading.send.is_some());
                if waits {
                    self.update_quick_chat(BoxAction::Clipboard(id, None))
                } else {
                    Task::none()
                }
            }
            BoxAction::Dismiss => self.close_quick_chat(),
        }
    }

    /// Opens the box over the window, with what was left in it, or an empty
    /// message in the project the person is in. Open already, it only has the
    /// keyboard again.
    pub(in crate::app) fn open_quick_chat(&mut self) -> Task<Message> {
        if let Some(card) = self.quick_chat.shown_card() {
            // On its way there by itself while the box opens.
            return if self.quick_chat.keyboard == Keyboard::Here {
                self.dismiss_chat_picker();
                iced::widget::operation::focus(composer(card)).map(cosmic::Action::App)
            } else {
                Task::none()
            };
        }
        if self.inputs_blocked_over_quick_chat() {
            return Task::none();
        }
        let (target, opened) = match self.quick_chat_draft() {
            Ok(draft) => draft,
            Err(answered) => return answered,
        };
        let shown = self.show_quick_chat(target, opened);
        Task::batch([shown, self.read_clipboard_picture()])
    }

    /// Shows the box over the window, on the draft it has.
    fn show_quick_chat(&mut self, target: Target, opened: Task<Message>) -> Task<Message> {
        self.quick_chat.shown = true;
        if let Some(runtime) = self.cards.get_mut(&target.card) {
            let _ = runtime.set_visible(true);
        }
        // Closed a moment ago, with the keyboard not yet back: the control
        // it came from is still the one to return to.
        let ask = if self.quick_chat.keyboard == Keyboard::Moving {
            Task::none()
        } else {
            self.quick_chat.keyboard = Keyboard::Asking;
            crate::ui_controls::focused_control()
                .map(|control| message(BoxAction::CameFrom(control)))
        };
        // The keyboard first: the rest arrives in the open box.
        Task::batch([ask, opened])
    }

    /// Closes the box. What is in it stays for the next time.
    pub(in crate::app) fn close_quick_chat(&mut self) -> Task<Message> {
        self.leave_quick_chat_for(|_| Task::none())
    }

    /// Closes the box for what `open` shows. The keyboard goes back to where
    /// it was unless `open` brings another pane in front, which has it then.
    pub(in crate::app) fn leave_quick_chat_for(
        &mut self,
        open: impl FnOnce(&mut Self) -> Task<Message>,
    ) -> Task<Message> {
        let Some(target) = self.quick_chat.shown_card().and(self.quick_chat_target()) else {
            return open(self);
        };
        self.dismiss_chat_picker();
        // Nobody sees any more that it listens.
        if let Some(session) = self.dictation_listening(target) {
            self.dictation_stop(session, None);
        }
        self.quick_chat.shown = false;
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&target.card) {
            // A picture opened to look at closes with the box, so neither
            // the next opening nor the chat it starts is covered by it.
            runtime.dismiss_image_viewer();
        }
        if let Some(runtime) = self.cards.get_mut(&target.card) {
            let _ = runtime.set_visible(false);
        }
        let pane = self.workspace.focused();
        let opened = open(self);
        let moved = self.workspace.focused() != pane;
        if moved {
            self.quick_chat.came_from = None;
        }
        let focus = match self.quick_chat.keyboard {
            Keyboard::Here if !moved => self.leave_quick_chat(),
            // It answers once the composer has had it.
            Keyboard::Moving => Task::none(),
            // It never left the control the person was in, or the pane
            // opened has it.
            Keyboard::Here | Keyboard::Elsewhere | Keyboard::Asking => {
                self.quick_chat.keyboard = Keyboard::Elsewhere;
                Task::none()
            }
        };
        Task::batch([opened, focus, self.save_unsent_text_soon()])
    }

    /// Gives the keyboard back to the control the box opened over.
    fn leave_quick_chat(&mut self) -> Task<Message> {
        self.quick_chat.keyboard = Keyboard::Elsewhere;
        if let Some(card) = self.workspace.focused() {
            self.rest_pane_keys(card);
        }
        match self.quick_chat.came_from.take() {
            Some(control) => iced::widget::operation::focus(control)
                .map(cosmic::Action::App)
                .chain(
                    crate::ui_controls::focused_control()
                        .map(|control| message(BoxAction::Returned(control.is_some()))),
                ),
            None => self.focus_after_dialog(),
        }
    }

    /// The box's draft, whether or not the box is open.
    pub(in crate::app) fn quick_chat_target(&self) -> Option<Target> {
        let card = self.quick_chat.draft.as_ref()?.id;
        match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) => Some(runtime.target),
            _ => None,
        }
    }

    /// Puts back what an earlier process left of attachments the quick chat's
    /// device hadn't received.
    pub(in crate::app) fn restore_quick_chat_owed(&mut self, unsent: attachment_inserts::Unsent) {
        if let Some(target) = self.quick_chat_target()
            && let Some(runtime) = self.chat_runtime_mut(target)
        {
            match &mut runtime.attachment_inserts.unsent {
                Some(existing) => existing.append(unsent),
                slot @ None => *slot = Some(unsent),
            }
        } else {
            match &mut self.quick_chat.unsent_attachments {
                Some(existing) => existing.append(unsent),
                slot @ None => *slot = Some(unsent),
            }
        }
    }

    /// The draft the box opens on: the one with something in it, a sent one
    /// whose start was refused, or a new one where the person is. `Err` is
    /// what happened instead.
    fn quick_chat_draft(&mut self) -> Result<(Target, Task<Message>), Task<Message>> {
        if let Some(kept) = self.quick_chat.kept.take() {
            let card = CardId::new();
            self.chat_ui.drafts.insert(card, kept.text);
            if !kept.attachments.is_empty() {
                self.chat_ui
                    .draft_attachments
                    .insert(card, kept.attachments);
            }
            let opened = self.open_quick_chat_draft(card, kept.session);
            if let Some(target) = self.quick_chat_target() {
                return Ok((target, opened));
            }
        }
        if let Some(target) = self.quick_chat_target()
            && !self.chat_draft_is_empty(target.card)
        {
            return Ok((target, Task::none()));
        }
        if let Some(returned) = self.take_back_refused_chat() {
            return Ok(returned);
        }
        let Some(directory) = self.quick_chat_directory() else {
            // With no project yet, a new chat begins by choosing one.
            self.owe_projection(OwedProjection::full());
            return Err(self.update_chrome(chrome_ui::Action::Launch(chrome_ui::NewTab::Thread)));
        };
        if self.refuse_without_main_checkout(&directory) {
            return Err(Task::none());
        }
        let provider = self.preferred_chat_provider();
        let session = match self.new_draft_session(provider, directory) {
            Ok(session) => session,
            Err(error) => {
                self.status = Some(lifecycle::account_binding_failed(provider, error));
                return Err(Task::none());
            }
        };
        self.drop_quick_chat_draft();
        let opened = self.open_quick_chat_draft(CardId::new(), session);
        let target = self.quick_chat_target().ok_or_else(Task::none)?;
        Ok((target, opened))
    }

    fn open_quick_chat_draft(&mut self, card: CardId, session: chat::Session) -> Task<Message> {
        self.quick_chat.draft = Some(CardState {
            id: card,
            generation: self.durable.generation,
            title: session.launch.provider.chat_title().into(),
            width_fraction: self.new_pane_fraction(self.settings.default_column_fraction),
            existence: Existence::Open,
            kind: CardKind::Chat(session.clone()),
        });
        // Its pictures stand above the message, which names none of them.
        if let (Some(text), Some(images)) = (
            self.chat_ui.drafts.get_mut(&card),
            self.chat_ui.draft_attachments.get(&card),
        ) {
            *text = attachment_inserts::without_references(text, images);
        }
        if let Some(unsent) = self.quick_chat.unsent_attachments.take() {
            match self.chat_ui.unsent_attachments.entry(card) {
                std::collections::hash_map::Entry::Occupied(mut existing) => {
                    existing.get_mut().append(unsent);
                }
                std::collections::hash_map::Entry::Vacant(slot) => {
                    slot.insert(unsent);
                }
            }
        }
        let opened = self.open_chat_draft(card, session);
        let aside = self
            .quick_chat
            .aside
            .as_ref()
            .and_then(quick_chat_aside_prompt);
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) {
            runtime.show_pictures_above(true);
            runtime
                .composer
                .perform(text_editor::Action::Move(text_editor::Motion::DocumentEnd));
            if let Some(prompt) = aside {
                let current_text = runtime.composer.text();
                if prompt.text.trim_end_matches('\n') != current_text.trim_end_matches('\n')
                    || prompt.attachments != runtime.attachments
                {
                    runtime
                        .history
                        .remember_aside(prompt.text, prompt.attachments);
                }
            }
        }
        opened
    }

    /// Lets go of an empty draft, so that the box opens where the person now
    /// is rather than where they last were.
    fn drop_quick_chat_draft(&mut self) {
        if let Some(card) = self.quick_chat.draft.take() {
            self.cards.remove(&card.id);
            self.chat_discard(card.id);
        }
    }

    /// The message the box sent last, back in it, when its chat never
    /// started: out of the channel made for it, with what stopped it.
    fn take_back_refused_chat(&mut self) -> Option<(Target, Task<Message>)> {
        let source = self.quick_chat.sent?;
        // Opened since, it is a pane like any other.
        if self.workspace.order().any(|card| card == source)
            || !self
                .card_state(source)
                .is_some_and(|card| card.existence.is_open())
        {
            return None;
        }
        let reason = self.refused_start_reason(source)?;
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&source) else {
            return None;
        };
        let target = runtime.target;
        let mode = runtime.picked_mode();
        let directory = runtime.session.launch.recipe.working_directory.clone();
        let session = self.redraft_in(target, directory).ok()?;
        // The sidebar loses its row.
        self.owe_projection(OwedProjection::full());
        self.quick_chat.sent = None;
        self.drop_quick_chat_draft();
        self.stash_unsent_chat(source);
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&source) {
            runtime.replace_draft(text_editor::Content::new());
            runtime.replace_attachments(Vec::new());
            runtime.attachment_inserts.unsent = None;
        }
        self.carried.move_unread_attachments_to_quick_chat(source);
        let card = CardId::new();
        self.move_chat_draft(source, card);
        let opened = self.open_quick_chat_draft(card, session);
        if let Some(CardRuntime::Chat(moved)) = self.cards.get_mut(&card) {
            moved.carry_picked_mode(mode);
        }
        let closed = self.let_moved_chat_go(source);
        self.persist();
        self.say_in_chat(card, reason);
        Some((self.quick_chat_target()?, Task::batch([opened, closed])))
    }

    /// Why the chat of `card` could not start, while the message that was to
    /// start it is still in its composer.
    pub(in crate::app) fn refused_start_reason(&self, card: CardId) -> Option<String> {
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) else {
            return None;
        };
        if !runtime.is_draft()
            || (!runtime.composer_has_draft() && runtime.attachment_inserts.unsent.is_none())
            || runtime.send_under_way()
            || self.chat_start_pending(card)
        {
            return None;
        }
        runtime
            .error
            .as_deref()
            .or_else(|| runtime.declined_send_note())
            .map(str::to_owned)
            .or_else(|| runtime.attachment_inserts.kept_send_caption())
    }

    /// Why the message last sent from `card` is still in its composer, and
    /// whether that kept its chat from starting.
    pub(in crate::app) fn refused_send_reason(&self, card: CardId) -> Option<(bool, String)> {
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) else {
            return None;
        };
        let starts = runtime.is_draft();
        let reason = if let Some(caption) = runtime.attachment_inserts.kept_send_caption() {
            caption
        } else if starts {
            return Some((starts, self.refused_start_reason(card)?));
        } else {
            runtime.declined_send_note()?.to_owned()
        };
        (!runtime.send_under_way() && !self.chat_start_pending(card)).then_some((starts, reason))
    }

    /// The folder a chat about where the person is starts in: the main
    /// checkout of the project of the focused pane, else of the channel on
    /// screen, else of the newest pane open in one that takes chats.
    fn quick_chat_directory(&self) -> Option<PathBuf> {
        let project_of = |card: &CardState| {
            worktree_ui::card_directory(card)
                .and_then(|directory| self.project_for_directory(directory))
                .map(|(project, ..)| project)
        };
        let project_at = |directory: PathBuf| {
            self.project_for_directory(&directory)
                .map(|(project, ..)| project)
        };
        let focused = self.workspace.focused();
        focused
            // Where its shell is now, rather than where it began.
            .and_then(|card| self.terminal_ui.working_directories.get(&card).cloned())
            .and_then(project_at)
            .into_iter()
            .chain(
                focused
                    .and_then(|card| self.card_state(card))
                    .and_then(project_of),
            )
            .chain(self.scoped_directory().and_then(project_at))
            .chain(self.durable.active_channel.and_then(|active| {
                self.durable
                    .channels
                    .iter()
                    .find(|channel| channel.id == active)
                    .map(|channel| channel.project_id)
            }))
            .chain(
                self.durable
                    .cards
                    .iter()
                    .rev()
                    .filter(|card| card.existence.is_open())
                    .filter_map(project_of),
            )
            .chain(self.sidebar_model.projects.iter().map(|project| project.id))
            .find_map(|project| self.quick_chat_checkout(project))
    }

    /// Where a new chat of `project` works, when it takes one from here.
    pub(super) fn quick_chat_checkout(&self, project: ProjectId) -> Option<PathBuf> {
        self.sidebar_model
            .project(project)
            .filter(|project| self.project_takes_chats(project))
            .filter(|_| !self.project_elsewhere(project))
            .map(worktree_ui::project_main_checkout)
    }

    /// Moves the box's draft to `project`, whose channel is made when it is
    /// sent. `None` for a draft in a pane.
    pub(super) fn move_quick_chat(
        &mut self,
        target: Target,
        project: ProjectId,
    ) -> Option<Task<Message>> {
        self.quick_chat.card(target.card)?;
        let Some(checkout) = self.quick_chat_checkout(project) else {
            self.say_in_chat(target.card, "That project can't be read right now.");
            return Some(Task::none());
        };
        let session = match self.redraft_in(target, checkout) {
            Ok(session) => session,
            Err(note) => {
                self.say_in_chat(target.card, note);
                return Some(Task::none());
            }
        };
        if let Some(runtime) = self.chat_runtime_mut(target) {
            runtime.drop_attempt_note();
            runtime.session = session.clone();
        }
        self.replace_chat_conversation(target.card, session);
        Some(self.load_draft_details(target))
    }

    fn read_clipboard_picture(&mut self) -> Task<Message> {
        self.quick_chat.reads += 1;
        let id = self.quick_chat.reads;
        // A message still waiting for its picture keeps that read.
        if self
            .quick_chat
            .reading
            .as_ref()
            .is_some_and(|reading| reading.send.is_some())
        {
            return Task::none();
        }
        self.quick_chat.reading = Some(Reading { id, send: None });
        iced::runtime::clipboard::read_data_result::<Picture>().then(move |read| {
            let Ok(Some(picture)) = read else {
                return Task::done(message(BoxAction::Clipboard(id, None)));
            };
            Task::future(async move {
                let ready = tokio::task::spawn_blocking(move || Ready::new(picture))
                    .await
                    .unwrap_or_default();
                message(BoxAction::Clipboard(id, ready))
            })
        })
    }

    /// Puts the clipboard's picture in the message, as pasting it would,
    /// unless it was put in before. It stands above the message, whose caret
    /// stays where the person is writing.
    fn put_in_picture(&mut self, target: Target, picture: Ready) -> Task<Message> {
        if self.quick_chat.pictures.contains(&picture.content) {
            return Task::none();
        }
        let Some(runtime) = self
            .chat_runtime_mut(target)
            .filter(|runtime| runtime.is_draft() && runtime.accepts_draft_attachments())
        else {
            return Task::none();
        };
        // Held at the start of the message, which nothing written meanwhile
        // replaces.
        let caret = runtime.composer.cursor();
        runtime.composer.perform(text_editor::Action::Move(
            text_editor::Motion::DocumentStart,
        ));
        let started = runtime.begin_clipboard_input();
        attachment_draft::move_to(&mut runtime.composer, caret);
        let Some(job) = started else {
            return Task::none();
        };
        self.quick_chat.pictures.push(picture.content);
        self.handle_chat_ui(Action::PastedImage(job, Ok(Some(picture.image))))
    }

    /// Brings the end of the pictures above the message into view, where the
    /// newest is, in case the person had scrolled back from it.
    pub(super) fn show_newest_picture(&self, target: Target) -> Task<Message> {
        if self.quick_chat.shown_card() != Some(target.card) {
            return Task::none();
        }
        iced::widget::scrollable::scroll_to(
            view::pictures_id(target.card),
            iced::widget::scrollable::AbsoluteOffset {
                x: None,
                // Counted from the end, which the pictures are anchored to.
                y: Some(0.0),
            },
        )
        .map(cosmic::Action::App)
    }

    fn quick_chat_early_key(&mut self, key: EarlyKey) -> Task<Message> {
        let Some(target) = self.quick_chat.shown_card().and(self.quick_chat_target()) else {
            return Task::none();
        };
        let edit = |edit| Action::Composer(target, text_editor::Action::Edit(edit));
        match key {
            EarlyKey::Text(text) => {
                let written: Vec<_> = text
                    .chars()
                    .map(|character| {
                        self.handle_chat_ui(edit(text_editor::Edit::Insert(character)))
                    })
                    .collect();
                Task::batch(written)
            }
            EarlyKey::Backspace => self.handle_chat_ui(edit(text_editor::Edit::Backspace)),
            EarlyKey::NewLine => self.handle_chat_ui(edit(text_editor::Edit::Enter)),
            EarlyKey::Send => {
                let send = self
                    .chat_runtime(target)
                    .map(|runtime| runtime.submit_action(PromptMode::Send, false));
                send.map_or_else(Task::none, |send| self.handle_chat_ui(send))
            }
            EarlyKey::Close => {
                self.input_focus.escape_answered = true;
                self.close_quick_chat()
            }
        }
    }

    /// Whether the composer answers a Send of the box's draft itself: there is
    /// nothing to send, or something in it to put right first.
    pub(super) fn composer_answers_send(&self, target: Target, mode: PromptMode) -> bool {
        let Some(runtime) = self.chat_runtime(target) else {
            return true;
        };
        let text = runtime.composer.text();
        runtime
            .dictation
            .as_ref()
            .is_some_and(dictation::Pane::is_session)
            || (!runtime.composer_has_draft()
                && runtime.attachment_inserts.count() == 0
                && runtime.attachment_inserts.unsent.is_none())
            || runtime.command_leaves_quotes(mode)
            || side_question::invocation(&text).is_some()
            || matches!(
                slash_invocation(&text, &runtime.snapshot),
                Some(
                    SlashInvocation::Permissions
                        | SlashInvocation::PermissionsArguments
                        | SlashInvocation::Compact
                )
            )
            || self.composer_send_refusal(target).is_some()
    }

    /// Sends the box's message: the box closes, and the chat starts in a new
    /// channel of its project as if sent from there. `None` when there is
    /// nothing to send, or something in the composer to put right first,
    /// which the composer answers itself.
    pub(super) fn send_quick_chat(&mut self, action: &Action) -> Option<Task<Message>> {
        let (target, mode) = action.submission()?;
        if self.quick_chat.shown_card() != Some(target.card)
            || self.composer_answers_send(target, mode)
        {
            return None;
        }
        // It opens another chat in place of this one, which has no pane.
        if resume_invocation(&self.chat_runtime(target)?.composer.text()).is_some() {
            self.say_in_chat(target.card, "Use /resume in a chat that is open.");
            return Some(Task::none());
        }
        let placed = match self.place_quick_chat(target) {
            Ok(placed) => placed,
            Err(note) => {
                self.say_in_chat(target.card, note);
                return Some(Task::none());
            }
        };
        // Nobody watches this composer, so nothing is to take the keyboard
        // back to it.
        let action = match action.clone() {
            Action::SubmitControl(target, mode) => Action::Submit(target, mode),
            Action::SubmitDraftWithPermission(target, mode, shown, _) => {
                Action::SubmitDraftWithPermission(target, mode, shown, false)
            }
            action => action,
        };
        let sent = match &mut self.quick_chat.reading {
            // One that an earlier message waits for is that message's: the
            // clipboard wasn't read again for this one.
            Some(reading) if reading.send.is_none() => {
                reading.send = Some(action);
                let id = reading.id;
                cosmic::task::future(async move {
                    tokio::time::sleep(PICTURE_WAIT).await;
                    Message::QuickChat(BoxAction::WaitedForPicture(id))
                })
            }
            _ => self.handle_chat_ui(action),
        };
        Some(Task::batch([placed, sent]))
    }

    /// Closes the box and gives its draft a channel of its own in its
    /// project, leaving what the window shows as it is.
    fn place_quick_chat(&mut self, target: Target) -> Result<Task<Message>, String> {
        let unread = "That project can't be read right now. Choose another, then send again.";
        let directory = &self
            .chat_runtime(target)
            .ok_or(unread)?
            .session
            .launch
            .recipe
            .working_directory;
        let project = self
            .project_for_directory(directory)
            .map(|(project, ..)| project)
            .filter(|project| self.quick_chat_checkout(*project).is_some())
            .ok_or(unread)?;
        let channel = self
            .create_channel(project, String::new(), Default::default(), None)
            .ok_or("That project can't take a new chat now. Choose another, then send again.")?;
        let closed = self.close_quick_chat();
        let mut card = self.quick_chat.draft.take().ok_or(unread)?;
        card.generation = self.durable.generation;
        let id = card.id;
        self.carried.move_quick_chat_unread_attachments(id);
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&id) {
            runtime.name_pictures();
        }
        self.quick_chat.sent = Some(id);
        let filed = self.file_chat_aside(card, channel);
        Ok(Task::batch([closed, filed]))
    }

    /// Files a chat's new `card` in `channel`, which the window doesn't show.
    pub(super) fn file_chat_aside(&mut self, card: CardState, channel: ChannelId) -> Task<Message> {
        let id = card.id;
        let durable = Arc::make_mut(&mut self.durable);
        durable.cards.push(card);
        if let Some(channel) = durable
            .channels
            .iter_mut()
            .find(|candidate| candidate.id == channel)
        {
            channel.cards.push(id);
            channel.focused = Some(id);
        }
        self.index_cards();
        self.register_presence(id, Exposure::Offscreen, Residency::Hot);
        self.persist();
        let chrome = self.sync_chrome();
        self.refresh_sidebar_channels();
        chrome
    }

    /// Asked about every key before the control that has the keyboard: the
    /// shortcut opens the box from any control, and what is typed until the
    /// composer has the keyboard is the message's.
    pub(in crate::app) fn quick_chat_keys(
        &self,
    ) -> impl Fn(&keyboard::Event) -> Option<Message> + '_ {
        let takes = !self.inputs_blocked_over_quick_chat();
        let shown = self.quick_chat.shown;
        // Several keys can come before the window is drawn again.
        let arriving = Cell::new(self.quick_chat.arriving());
        let focused = self.focused_pane();
        move |event| {
            if !takes {
                return None;
            }
            if workspace_widget::pressed_shortcut(event, &self.settings.keyboard_shortcuts, focused)
                == Some(GlobalShortcut::QuickChat)
            {
                if !shown {
                    arriving.set(true);
                }
                return Some(Message::QuickChat(BoxAction::Pressed));
            }
            if !arriving.get() {
                return None;
            }
            let key = EarlyKey::of(event, self.settings.chat_enter_sends)?;
            if matches!(key, EarlyKey::Send | EarlyKey::Close) {
                arriving.set(false);
            }
            Some(Message::QuickChat(BoxAction::Early(key)))
        }
    }

    /// Whether `event` reports a press of the shortcut the box has answered.
    pub(in crate::app) fn quick_chat_answered(&mut self, event: &keyboard::Event) -> bool {
        if self.quick_chat.answered == 0
            || workspace_widget::pressed_shortcut(
                event,
                &self.settings.keyboard_shortcuts,
                self.focused_pane(),
            ) != Some(GlobalShortcut::QuickChat)
        {
            return false;
        }
        self.quick_chat.answered -= 1;
        true
    }

    /// Answers a key while the box is open: Escape closes it, and a chat's
    /// own shortcuts and typing are the composer's. Nothing goes on to the
    /// pane beneath.
    pub(in crate::app) fn quick_chat_key(
        &mut self,
        event: &keyboard::Event,
        captured: bool,
    ) -> Option<(Task<Message>, Projection)> {
        self.quick_chat.shown_card()?;
        if self.inputs_blocked_over_quick_chat() {
            return None;
        }
        if is_escape_press(event) {
            let task = if captured {
                Task::none()
            } else {
                self.close_quick_chat()
            };
            return Some((task, self.palette_projection()));
        }
        if let Some(GlobalShortcut::QuickChat) = workspace_widget::global_shortcut(
            event,
            &self.settings.keyboard_shortcuts,
            FocusedPane::Chat,
        ) {
            return Some((self.open_quick_chat(), self.palette_projection()));
        }
        Some(
            self.boxed_chat_key(event, captured)
                .unwrap_or_else(|| (Task::none(), Projection::Unchanged)),
        )
    }

    /// What a box's composer does with a key as one in a pane does: a chat's
    /// own shortcuts, its menus and typing.
    pub(super) fn boxed_chat_key(
        &mut self,
        event: &keyboard::Event,
        captured: bool,
    ) -> Option<(Task<Message>, Projection)> {
        match workspace_widget::global_shortcut(
            event,
            &self.settings.keyboard_shortcuts,
            FocusedPane::Chat,
        ) {
            Some(GlobalShortcut::Dictate) => {
                let held = match event {
                    keyboard::Event::KeyPressed { physical_key, .. } => Some(*physical_key),
                    _ => None,
                };
                return Some((self.dictate_focused(held), Projection::Full));
            }
            Some(
                control @ (GlobalShortcut::ChatAccount
                | GlobalShortcut::ChatModel
                | GlobalShortcut::ChatPermissions),
            ) => return Some((self.open_chat_control(control), Projection::Full)),
            _ => {}
        }
        if let Some(task) = self.chat_menu_key(event, captured) {
            return Some((task, Projection::Full));
        }
        if let Some(answer) = self.pane_image_key(event, captured) {
            return Some(answer);
        }
        (!captured)
            .then(|| self.type_into_chat_input(event))
            .flatten()
            .map(|typed| (typed, Projection::Full))
    }

    /// The box, as it stands over the window.
    pub(in crate::app) fn quick_chat_surface(&self) -> Option<Element<'_, Message>> {
        let card = self.quick_chat.shown_card()?;
        Some(
            widget::container(self.chat_view(card))
                .padding(iced::Padding::ZERO.top(space::S))
                .width(self.quick_chat_width())
                .max_height(self.quick_chat_height())
                .class(palette_ui::overlay_card())
                .into(),
        )
    }

    pub(super) fn quick_chat_width(&self) -> f32 {
        (self.window_geometry.width - 2.0 * space::M).clamp(0.0, super::layout::READING_COLUMN)
    }

    pub(super) fn quick_chat_height(&self) -> f32 {
        (self.window_geometry.height - 2.0 * MARGIN).max(0.0)
    }

    fn quick_chat_kept_empty(&self, card: CardId, runtime: &chat_ui::Runtime) -> bool {
        let (text, attachments) = runtime.persistent_draft();
        self.chat_draft_is_empty(card) || (text.is_empty() && attachments.is_empty())
    }

    /// The open box, for the window's next process. A message with something
    /// in it is kept by [`Self::unsent_quick_chat`].
    pub(in crate::app) fn kept_quick_chat(&self) -> Option<KeptQuickChat> {
        let card = self.quick_chat.shown_card()?;
        let runtime = self.chat_runtime(self.quick_chat_target()?)?;
        let empty = self.quick_chat_kept_empty(card, runtime);
        Some(KeptQuickChat {
            empty: empty.then(|| runtime.session.clone()),
        })
    }

    pub(in crate::app) fn hash_kept_quick_chat(&self, state: &mut impl std::hash::Hasher) {
        use std::hash::Hash;

        struct HashWriter<'a, H>(&'a mut H);

        impl<H: std::hash::Hasher> std::io::Write for HashWriter<'_, H> {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.write(buf);
                Ok(buf.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let Some(card) = self.quick_chat.shown_card() else {
            false.hash(state);
            return;
        };
        let Some(runtime) = self
            .quick_chat_target()
            .and_then(|target| self.chat_runtime(target))
        else {
            false.hash(state);
            return;
        };
        true.hash(state);
        let empty = self.quick_chat_kept_empty(card, runtime);
        empty.hash(state);
        if empty {
            let ok = serde_json::to_writer(HashWriter(state), &runtime.session).is_ok();
            ok.hash(state);
        }
    }

    /// Opens the box as the window's last process left it. It has what it is
    /// to have of the clipboard.
    pub(in crate::app) fn reopen_quick_chat(&mut self, kept: KeptQuickChat) -> Task<Message> {
        if self.quick_chat.shown || self.inputs_blocked_over_quick_chat() {
            return Task::none();
        }
        if self.quick_chat.kept.is_none() {
            self.quick_chat.kept = kept.empty.map(|session| UnsentChat {
                session,
                text: String::new(),
                attachments: Vec::new(),
            });
        }
        if self.quick_chat.kept.is_none() && self.quick_chat.unsent_attachments.is_none() {
            return Task::none();
        }
        match self.quick_chat_draft() {
            Ok((target, opened)) => self.show_quick_chat(target, opened),
            Err(answered) => answered,
        }
    }

    /// What the box keeps for the next window.
    pub(in crate::app) fn unsent_quick_chat(&self) -> (Option<UnsentChat>, Option<String>) {
        let chat = self.quick_chat.kept.clone().or_else(|| {
            let target = self.quick_chat_target()?;
            let runtime = self.chat_runtime(target)?;
            let (text, attachments) = runtime.persistent_draft();
            (!text.is_empty()
                || !attachments.is_empty()
                || runtime.attachment_inserts.owes_device())
            .then(|| UnsentChat {
                session: runtime.session.clone(),
                text,
                attachments,
            })
        });
        (chat, self.quick_chat.pictures.last().cloned())
    }

    pub(in crate::app) fn restore_quick_chat(&mut self, unsent: &mut UnsentText) {
        self.quick_chat = State {
            kept: unsent.chat.take(),
            pictures: unsent.chat_picture.take().into_iter().collect(),
            unsent_attachments: self.quick_chat.unsent_attachments.take(),
            ..State::default()
        };
    }
}

#[cfg(test)]
mod tests;
