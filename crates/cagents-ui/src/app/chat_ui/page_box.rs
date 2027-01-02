//! A message box that a page hosts for a chat about what it shows.
//!
//! It is the ordinary composer of an ordinary draft, which no channel holds:
//! its card is this module's, as the new-chat box's is `composer_box`'s. It
//! knows nothing about the page it is in. A [`Page`] says when it has a box
//! and in which pane, draws what the message is about, offers commands of its
//! own, and says what a sent message starts. The draft outlives what it is
//! about, so what was typed is there for the next thing.
//!
//! The box keeps what it sent until those chats have it, and takes back what
//! one refuses, unless its chat was written in since: that one keeps it all.

use super::*;
use crate::model::UnsentChat;
use cosmic::iced::keyboard;
use std::collections::BTreeMap;

/// Room around what the message is about where none can be written.
const ABOUT_PADDING: f32 = space::S;

/// A command a page offers in its box. Choosing it writes its words, which the
/// person can change before sending.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::app) struct Command {
    /// The name it is found under.
    pub(super) name: &'static str,
    /// What its row says.
    pub(super) description: &'static str,
    pub(super) words: &'static str,
}

/// What became of a chat a box started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum Outcome {
    /// Its agent, in this session, took the message.
    Started(TerminalId),
    /// It couldn't start: the message goes back in the box.
    Refused,
    /// It was closed before it started, or started with something else.
    Closed,
}

/// A page with a message box.
pub(in crate::app) trait Page: Sync {
    /// Names the page, also for the window's next process.
    fn key(&self) -> &'static str;

    /// The pane it is in, while that is open.
    fn pane(&self, app: &Cagents) -> Option<CardId>;

    /// Whether the page shows its box now.
    fn offers_box(&self, app: &Cagents) -> bool;

    /// What the message is about, drawn first in the box, or by itself where
    /// no message can be written.
    fn about<'a>(&self, app: &'a Cagents) -> Option<Element<'a, Message>>;

    /// Where the chat works, when what it is about doesn't say.
    fn works_in(&self, _app: &Cagents) -> Option<String> {
        None
    }

    fn commands(&self) -> &'static [Command] {
        &[]
    }

    /// What has the keyboard once Escape leaves the box.
    fn keyboard_focus(&self, _app: &Cagents) -> Option<widget::Id> {
        None
    }

    /// Sends what the box of `target` holds, which can go as it is. The page
    /// adds what the message is about and starts it with
    /// [`Cagents::start_from_page_box`].
    fn send(&self, app: &mut Cagents, target: Target, mode: PromptMode) -> Task<Message>;

    /// Hears what became of the chat of `card`. For a refused one it brings
    /// back what the message was about.
    fn settled(&self, _app: &mut Cagents, _card: CardId, _outcome: Outcome) -> Task<Message> {
        Task::none()
    }
}

/// The boxes of the window's pages.
#[derive(Default)]
pub(in crate::app) struct State {
    boxes: Vec<Held>,
    /// What an earlier window kept for each page, by its key, until it has its
    /// box.
    kept: BTreeMap<String, UnsentChat>,
    /// What went to chats whose agents have yet to take it.
    sent: Vec<Sent>,
}

struct Held {
    page: &'static dyn Page,
    /// The message being written. Its runtime is among the window's others,
    /// but no channel holds it.
    draft: CardState,
    /// Whether the keyboard is in the box rather than elsewhere on the page,
    /// while their pane has it.
    writing: bool,
}

/// A message on its way, to be put back if its chat can't start.
struct Sent {
    page: &'static dyn Page,
    card: CardId,
    /// As it was written in the box.
    text: String,
    attachments: Vec<Attachment>,
    /// As its chat was given it.
    message: String,
    /// Whether its chat was refused with something else written there, which
    /// makes the message that chat's to keep.
    left: bool,
    /// Whether what its chat last sent has the message, which someone may have
    /// written over there.
    carried: bool,
}

impl Sent {
    /// Whether `runtime`, its chat, holds something else than what it was
    /// given.
    fn written_in(&self, runtime: &Runtime) -> bool {
        let given = &self.attachments;
        runtime.composer.text().trim() != self.message.trim()
            || runtime.attachments.len() != given.len()
            || !(runtime.attachments.iter())
                .all(|held| given.iter().any(|sent| held.is_same_file(sent)))
            || runtime.attachment_inserts.count() != 0
            || runtime.attachment_inserts.unsent.is_some()
    }
}

/// A chat for a box to start.
pub(super) struct NewChat {
    pub(super) session: chat::Session,
    /// All its agent is told.
    pub(super) message: String,
    /// The project whose sidebar it goes in, in a channel of its own, rather
    /// than beside the page.
    pub(super) aside: Option<ProjectId>,
}

impl State {
    /// A box's own card `id`, which no channel holds.
    pub(in crate::app) fn card(&self, id: CardId) -> Option<&CardState> {
        self.holding(id).map(|held| &held.draft)
    }

    pub(in crate::app) fn card_mut(&mut self, id: CardId) -> Option<&mut CardState> {
        (self.boxes.iter_mut())
            .map(|held| &mut held.draft)
            .find(|card| card.id == id)
    }

    fn holding(&self, id: CardId) -> Option<&Held> {
        self.boxes.iter().find(|held| held.draft.id == id)
    }

    fn of(&self, page: &dyn Page) -> Option<&Held> {
        self.boxes.iter().find(|held| held.page.key() == page.key())
    }

    fn of_mut(&mut self, page: &dyn Page) -> Option<&mut Held> {
        (self.boxes.iter_mut()).find(|held| held.page.key() == page.key())
    }

    /// The commands of the page whose box `card` is.
    pub(super) fn commands(&self, card: CardId) -> &'static [Command] {
        self.holding(card).map_or(&[], |held| held.page.commands())
    }

    /// Whether a message a box sent may still come back.
    pub(super) fn awaits_starts(&self) -> bool {
        !self.sent.is_empty()
    }
}

/// Those of `commands` that `query` finds, as completion lists them.
pub(super) fn completions<'a>(
    commands: &'static [Command],
    query: &str,
) -> impl Iterator<Item = completion::Candidate<'a>> + use<'a> {
    let query = query.to_lowercase();
    commands
        .iter()
        .filter(move |command| command.name.contains(&query))
        .map(|command| completion::Candidate {
            kind: completion::Kind::Command,
            name: command.name,
            also: &[],
            insertion: Cow::Owned(format!("{}{}", completion::COMMAND_SIGIL, command.name)),
            description: command.description,
        })
}

/// What naming `insertion` writes in a message that has `commands`.
pub(super) fn written<'a>(commands: &'static [Command], insertion: &'a str) -> &'a str {
    insertion
        .strip_prefix(completion::COMMAND_SIGIL)
        .and_then(|name| commands.iter().find(|command| command.name == name))
        .map_or(insertion, |command| command.words)
}

/// `text` with one of `commands` typed out at its head written as its words.
pub(super) fn spelled_out(commands: &'static [Command], text: &str) -> String {
    let text = text.trim();
    let end = text.find(char::is_whitespace).unwrap_or(text.len());
    let (head, rest) = text.split_at(end);
    let words = written(commands, head);
    if words == head {
        text.to_owned()
    } else {
        format!("{words}{rest}")
    }
}

fn composer(card: CardId) -> widget::Id {
    card_control_id(card, "chat-composer")
}

impl Cagents {
    /// Whether `card` is a message box's, which no channel holds.
    pub(in crate::app) fn is_boxed_draft(&self, card: CardId) -> bool {
        self.quick_chat.card(card).is_some() || self.page_boxes.card(card).is_some()
    }

    /// The card of `page`'s box, while it is on screen.
    pub(super) fn page_box_card(&self, page: &dyn Page) -> Option<CardId> {
        self.page_boxes
            .of(page)
            .filter(|held| self.shows_page_box(held))
            .map(|held| held.draft.id)
    }

    fn shows_page_box(&self, held: &Held) -> bool {
        held.page.offers_box(self)
            && held.page.pane(self).is_some_and(|pane| {
                self.workspace.visibility(pane) == Some(VisibilityClass::Visible)
            })
    }

    /// Whether `card` is the box of a page and on screen.
    pub(in crate::app) fn page_box_on_screen(&self, card: CardId) -> bool {
        self.page_boxes
            .holding(card)
            .is_some_and(|held| self.shows_page_box(held))
    }

    /// The boxes on screen.
    pub(in crate::app) fn page_boxes_on_screen(&self) -> Vec<CardId> {
        (self.page_boxes.boxes.iter())
            .filter(|held| self.shows_page_box(held))
            .map(|held| held.draft.id)
            .collect()
    }

    /// The card of the box that has the keyboard.
    pub(in crate::app) fn page_box_written(&self) -> Option<CardId> {
        let focused = self.workspace.focused()?;
        (self.page_boxes.boxes.iter())
            .find(|held| {
                held.writing && held.page.pane(self) == Some(focused) && self.shows_page_box(held)
            })
            .map(|held| held.draft.id)
    }

    /// The pane `card` is in: that of its page for a box, else its own.
    pub(in crate::app) fn hosting_pane(&self, card: CardId) -> CardId {
        self.page_boxes
            .holding(card)
            .and_then(|held| held.page.pane(self))
            .unwrap_or(card)
    }

    pub(super) fn page_box_target(&self, page: &dyn Page) -> Option<Target> {
        match self.cards.get(&self.page_boxes.of(page)?.draft.id) {
            Some(CardRuntime::Chat(runtime)) => Some(runtime.target),
            _ => None,
        }
    }

    pub(super) fn say_in_page_box(&mut self, page: &dyn Page, note: impl Into<String>) {
        if let Some(target) = self.page_box_target(page) {
            self.say_in_chat(target.card, note);
        }
    }

    /// The keyboard is somewhere else on `page` now.
    pub(super) fn leave_page_box(&mut self, page: &dyn Page) {
        if let Some(held) = self.page_boxes.of_mut(page) {
            held.writing = false;
        }
    }

    /// The keyboard goes to the box the person does something in.
    pub(super) fn note_box_used(&mut self, action: &Action) {
        let target = match action {
            // The composer lets go of its selection as the keyboard leaves it,
            // and scrolls under a pointer without it.
            Action::Composer(
                _,
                text_editor::Action::ClearSelection | text_editor::Action::Scroll { .. },
            ) => None,
            Action::Composer(target, _) | Action::ComposerActions(target, true) => Some(*target),
            action if action.is_from_reader() => action
                .mutation_target()
                .or_else(|| action.submission_target()),
            _ => None,
        };
        let Some(target) = target else { return };
        if let Some(held) =
            (self.page_boxes.boxes.iter_mut()).find(|held| held.draft.id == target.card)
        {
            held.writing = true;
        }
    }

    /// Gives `page` its box, for a chat that works in `directory`. What is
    /// typed in it stays.
    pub(super) fn follow_page_box(
        &mut self,
        page: &'static dyn Page,
        directory: PathBuf,
    ) -> Task<Message> {
        let mut tasks = Vec::new();
        if self.page_boxes.of(page).is_none() {
            let (card, session) = match self.page_boxes.kept.remove(page.key()) {
                Some(kept) => (self.hold_draft(kept.text, &kept.attachments), kept.session),
                None => {
                    let provider = self.preferred_chat_provider();
                    match self.new_draft_session(provider, directory.clone()) {
                        Ok(session) => (CardId::new(), session),
                        Err(error) => {
                            self.status = Some(lifecycle::account_binding_failed(provider, error));
                            return Task::none();
                        }
                    }
                }
            };
            let draft = self.boxed_card(card, &session);
            self.page_boxes.boxes.push(Held {
                page,
                draft,
                writing: false,
            });
            tasks.push(self.open_chat_draft(card, session));
        }
        tasks.push(self.move_page_box(page, directory));
        if let Some(card) = self.page_box_card(page)
            && let Some(runtime) = self.cards.get_mut(&card)
        {
            let _ = runtime.set_visible(true);
        }
        Task::batch(tasks)
    }

    fn boxed_card(&self, card: CardId, session: &chat::Session) -> CardState {
        CardState {
            id: card,
            generation: self.durable.generation,
            title: session.launch.provider.chat_title().into(),
            width_fraction: self.new_pane_fraction(self.settings.default_column_fraction),
            existence: Existence::Open,
            kind: CardKind::Chat(session.clone()),
        }
    }

    /// `page` has nothing to write about. The draft waits for the next.
    pub(super) fn rest_page_box(&mut self, page: &dyn Page) {
        self.leave_page_box(page);
        let Some(target) = self.page_box_target(page) else {
            return;
        };
        // Nobody sees any more that it listens.
        if let Some(session) = self.dictation_listening(target) {
            self.dictation_stop(session, None);
        }
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&target.card) {
            runtime.dismiss_image_viewer();
            runtime.close_footer_menus();
        }
        if let Some(runtime) = self.cards.get_mut(&target.card) {
            let _ = runtime.set_visible(false);
        }
    }

    /// Moves the box's draft to `directory`, with what was chosen for it.
    fn move_page_box(&mut self, page: &dyn Page, directory: PathBuf) -> Task<Message> {
        let Some(target) = self.page_box_target(page) else {
            return Task::none();
        };
        let Some(runtime) = self.chat_runtime(target) else {
            return Task::none();
        };
        if runtime.session.launch.recipe.working_directory == directory {
            return Task::none();
        }
        let session = match self.redraft_in(target, directory) {
            Ok(session) => session,
            Err(note) => {
                self.say_in_chat(target.card, note);
                return Task::none();
            }
        };
        if let Some(runtime) = self.chat_runtime_mut(target) {
            runtime.drop_attempt_note();
            runtime.session = session.clone();
        }
        self.replace_chat_conversation(target.card, session);
        self.load_draft_details(target)
    }

    /// Puts the keyboard in `page`'s box, with `text` typed there, and says
    /// `arrived` once it is. `None` while it has no box.
    pub(super) fn write_in_page_box(
        &mut self,
        page: &dyn Page,
        text: &str,
        arrived: Message,
    ) -> Option<Task<Message>> {
        self.page_box_card(page)?;
        let target = self.page_box_target(page)?;
        if let Some(held) = self.page_boxes.of_mut(page) {
            held.writing = true;
        }
        let mut tasks: Vec<_> = text
            .chars()
            .map(|character| {
                self.handle_chat_ui(Action::Composer(
                    target,
                    text_editor::Action::Edit(text_editor::Edit::Insert(character)),
                ))
            })
            .collect();
        // Typing's own tasks can take a while, as its save does.
        tasks.push(
            iced::widget::operation::focus(composer(target.card))
                .map(cosmic::Action::App)
                .chain(cosmic::task::message(arrived)),
        );
        Some(Task::batch(tasks))
    }

    /// Answers a key while the keyboard is in a page's box: Escape goes back
    /// to the page, and a chat's own shortcuts and typing are the composer's.
    /// The window's other shortcuts go on.
    pub(in crate::app) fn page_box_key(
        &mut self,
        event: &keyboard::Event,
        captured: bool,
    ) -> Option<(Task<Message>, Projection)> {
        let card = self.page_box_written()?;
        if self.pane_content_inputs_blocked(card) {
            return None;
        }
        let page = self.page_boxes.holding(card)?.page;
        if is_escape_press(event) {
            if captured {
                return None;
            }
            self.leave_page_box(page);
            // With nowhere on the page to go, the composer still lets go: it
            // would take the page's next key.
            let back = match page.keyboard_focus(self) {
                Some(control) => iced::widget::operation::focus(control),
                None => iced::advanced::widget::operate(
                    iced::advanced::widget::operation::focusable::unfocus(),
                ),
            }
            .map(cosmic::Action::App);
            return Some((back, Projection::Full));
        }
        if let Some(answer) = self.boxed_chat_key(event, captured) {
            return Some(answer);
        }
        // An arrow the composer didn't take was pressed in the page, which Tab
        // leads to as well.
        if !captured
            && let keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(key),
                ..
            } = event
        {
            use keyboard::key::Named;
            if matches!(
                key,
                Named::ArrowUp
                    | Named::ArrowDown
                    | Named::Home
                    | Named::End
                    | Named::PageUp
                    | Named::PageDown
            ) {
                self.leave_page_box(page);
            }
        }
        None
    }

    /// Has the page send its box's message. `None` for any other message, and
    /// when there is nothing to send, or something in the composer to put
    /// right first, which the composer answers itself.
    pub(super) fn send_page_box(&mut self, action: &Action) -> Option<Task<Message>> {
        let (target, mode) = action.submission()?;
        let page = self.page_boxes.holding(target.card)?.page;
        if self.composer_answers_send(target, mode) {
            return None;
        }
        let runtime = self.chat_runtime(target)?;
        let refusal = if resume_invocation(&runtime.composer.text()).is_some() {
            Some("Use /resume in a chat that is open.")
        } else if runtime.session.launch.provider == Provider::Omp
            && chat::compose::opens_shell_command(runtime.composer.text().trim())
        {
            // What the page adds would be run with it.
            Some(
                "oh-my-pi would run this as a command. Start the message with something other than ! or $.",
            )
        } else if runtime.attachment_inserts.count() != 0 {
            Some("An attachment is still being added. Send again once it is there.")
        } else if runtime.attachment_inserts.unsent.is_some() {
            Some("An attachment couldn't be added. Try again or discard it, then send again.")
        } else {
            None
        };
        if let Some(refusal) = refusal {
            self.say_in_chat(target.card, refusal);
            return Some(Task::none());
        }
        Some(page.send(self, target, mode))
    }

    /// Starts `chats` with what was chosen in `page`'s box, until one can't be
    /// opened, and says which cards they have. The box is emptied once all are
    /// on their way.
    pub(super) fn start_from_page_box(
        &mut self,
        page: &'static dyn Page,
        mode: PromptMode,
        chats: Vec<NewChat>,
    ) -> (Vec<CardId>, Task<Message>) {
        let Some(runtime) = self
            .page_box_target(page)
            .and_then(|target| self.chat_runtime(target))
        else {
            return (Vec::new(), Task::none());
        };
        let text = runtime.composer.text();
        let attachments = runtime.attachments.clone();
        let picked = runtime.picked_mode();
        let asked = chats.len();
        let mut tasks = Vec::new();
        let mut opened = Vec::new();
        let mut sent = Vec::new();
        for chat in chats {
            let message = chat.message.clone();
            let Some((card, task)) = self.place_page_chat(page, chat, &attachments) else {
                break;
            };
            tasks.push(task);
            opened.push(card);
            sent.push(Sent {
                page,
                card,
                text: text.clone(),
                attachments: attachments.clone(),
                message,
                left: false,
                carried: true,
            });
            if let Some(CardRuntime::Chat(started)) = self.cards.get_mut(&card) {
                started.carry_picked_mode(picked.clone());
                let send = started.submit_action(mode, false);
                tasks.push(self.handle_chat_ui(send));
            }
        }
        if opened.len() == asked
            && let Some(target) = self.page_box_target(page)
            && let Some(runtime) = self.chat_runtime_mut(target)
        {
            runtime.replace_draft(text_editor::Content::new());
            runtime.replace_attachments(Vec::new());
            runtime.drop_attempt_note();
        }
        // Only now, so that a chat refused at once finds the box as it is
        // left; see `settle_page_boxes`.
        self.page_boxes.sent.extend(sent);
        tasks.push(self.save_unsent_text_soon());
        (opened, Task::batch(tasks))
    }

    /// Opens a draft of `chat`'s message beside the page, or in a channel of
    /// its own that the window doesn't turn to.
    fn place_page_chat(
        &mut self,
        page: &dyn Page,
        chat: NewChat,
        attachments: &[Attachment],
    ) -> Option<(CardId, Task<Message>)> {
        let NewChat {
            session,
            message,
            aside,
        } = chat;
        if let Some(project) = aside {
            let channel = self.create_channel(project, String::new(), Default::default(), None)?;
            let card = self.hold_draft(message, attachments);
            let state = self.boxed_card(card, &session);
            let filed = self.file_chat_aside(state, channel);
            let opened = self.open_chat_draft(card, session);
            return Some((card, Task::batch([filed, opened])));
        }
        let directory = session.launch.recipe.working_directory.clone();
        let beside = page.pane(self);
        let shown = beside.filter(|pane| self.workspace.card(*pane).is_some());
        let scope = self.new_pane_view_with_redirect(
            &directory,
            self.shared_views.creating_default.is_none(),
        )?;
        // The project's channel may have taken the place of the view the page
        // was in. The page comes along, as it does when asked for again from
        // there, so that the chat opens beside it. One the
        // person had left stays where it is.
        let along = shown
            .filter(|pane| self.workspace.card(*pane).is_none())
            .map_or_else(Task::none, |pane| self.rehome_utility_card(pane));
        let held = self.hold_draft(message, attachments);
        let (card, opened) =
            self.insert_chat_card_as(session, beside, false, Some(held), None, None, false);
        Some((card, Task::batch([scope, along, opened])))
    }

    /// A new card whose draft opens with `text`.
    fn hold_draft(&mut self, text: String, attachments: &[Attachment]) -> CardId {
        let card = CardId::new();
        self.chat_ui.drafts.insert(card, text);
        if !attachments.is_empty() {
            self.chat_ui
                .draft_attachments
                .insert(card, attachments.to_vec());
        }
        card
    }

    /// Lets go of the messages whose agents took them, and takes back those a
    /// chat refused to start with. A chat can still return to its draft until
    /// its agent has the message, so connecting settles nothing.
    pub(super) fn settle_page_boxes(&mut self) -> Task<Message> {
        let mut tasks = Vec::new();
        let mut settled = Vec::new();
        for mut sent in std::mem::take(&mut self.page_boxes.sent) {
            let open = self
                .card_state(sent.card)
                .is_some_and(|card| card.existence.is_open());
            match self.cards.get(&sent.card) {
                Some(CardRuntime::Chat(runtime)) if open => {
                    if let Some(queued) = &runtime.queued {
                        sent.carried = queued.prompt.text().contains(sent.message.trim());
                    }
                    let taken = !runtime.is_draft()
                        && (runtime.handle())
                            .is_some_and(|handle| handle.has_accepted_user_input());
                    if taken {
                        let outcome = if sent.carried {
                            Outcome::Started(runtime.session.id)
                        } else {
                            Outcome::Closed
                        };
                        settled.push((sent, outcome, String::new()));
                        continue;
                    }
                    if !sent.left
                        && let Some(reason) = self.refused_start_reason(sent.card)
                    {
                        if !sent.written_in(runtime) {
                            settled.push((sent, Outcome::Refused, reason));
                            continue;
                        }
                        sent.left = true;
                    }
                    self.page_boxes.sent.push(sent);
                }
                _ => settled.push((sent, Outcome::Closed, String::new())),
            }
        }
        for (sent, outcome, reason) in settled {
            tasks.push(sent.page.settled(self, sent.card, outcome));
            if outcome == Outcome::Refused {
                tasks.push(self.take_back_page_chat(sent, reason));
            }
        }
        Task::batch(tasks)
    }

    /// Puts a message whose chat never started back in the box, and lets the
    /// chat's pane go. Without a box, that pane keeps it.
    fn take_back_page_chat(&mut self, sent: Sent, reason: String) -> Task<Message> {
        let Some(target) = self.page_box_target(sent.page) else {
            return Task::none();
        };
        if let Some(runtime) = self.chat_runtime_mut(target) {
            let written = runtime.composer.text();
            if written.trim().is_empty() {
                runtime.replace_draft(text_editor::Content::with_text(&sent.text));
            } else {
                // Another chat of the same message may have brought it back.
                let back = sent.text.trim();
                let there = written
                    .trim()
                    .strip_prefix(back)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with("\n\n"));
                if !there {
                    runtime.replace_draft(text_editor::Content::with_text(&format!(
                        "{back}\n\n{written}"
                    )));
                }
            }
            runtime.merge_attachments(sent.attachments);
            runtime
                .composer
                .perform(text_editor::Action::Move(text_editor::Motion::DocumentEnd));
        }
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&sent.card) {
            runtime.replace_draft(text_editor::Content::new());
            runtime.replace_attachments(Vec::new());
            runtime.attachment_inserts.unsent = None;
        }
        // The sidebar loses its row.
        self.owe_projection(OwedProjection::full());
        let closed = self.let_moved_chat_go(sent.card);
        self.persist();
        self.say_in_chat(target.card, reason);
        Task::batch([closed, self.save_unsent_text_soon()])
    }

    /// `page`'s pane: its own `body`, and under it the box or what a message
    /// would be about. The body keeps its place in the tree, and so where it
    /// is scrolled to, as the box comes and goes.
    pub(in crate::app) fn page_with_box<'a>(
        &'a self,
        page: &dyn Page,
        body: Element<'a, Message>,
    ) -> Element<'a, Message> {
        let foot: Element<'_, Message> = match self.page_box_card(page) {
            Some(card) => widget::container(self.chat_view(card))
                .width(Length::Fill)
                .max_height(self.page_box_height())
                .into(),
            None => match page.about(self) {
                Some(about) => widget::container(about)
                    .padding(ABOUT_PADDING)
                    .width(Length::Fill)
                    .into(),
                None => widget::Space::new().into(),
            },
        };
        widget::column::with_children(vec![
            widget::container(body)
                .width(Length::Fill)
                .height(Length::Fill)
                .into(),
            foot,
        ])
        .into()
    }

    /// What the message written in `card` is about, when that is a page's box.
    pub(super) fn message_about(&self, card: CardId) -> Option<Element<'_, Message>> {
        self.page_boxes.holding(card)?.page.about(self)
    }

    pub(super) fn page_box_works_in(&self, card: CardId) -> Option<String> {
        self.page_boxes.holding(card)?.page.works_in(self)
    }

    /// The most a box takes of its pane's height, so that the page stays.
    pub(super) fn page_box_height(&self) -> f32 {
        0.5 * self.body_height()
    }

    /// What the boxes keep for the next window, by their page.
    pub(in crate::app) fn unsent_page_chats(&self) -> BTreeMap<String, UnsentChat> {
        let mut unsent = self.page_boxes.kept.clone();
        for held in &self.page_boxes.boxes {
            let Some(CardRuntime::Chat(runtime)) = self.cards.get(&held.draft.id) else {
                continue;
            };
            let (text, attachments) = runtime.persistent_draft();
            if !text.is_empty() || !attachments.is_empty() {
                unsent.insert(
                    held.page.key().to_owned(),
                    UnsentChat {
                        session: runtime.session.clone(),
                        text,
                        attachments,
                    },
                );
            }
        }
        unsent
    }

    pub(in crate::app) fn restore_page_chats(&mut self, kept: BTreeMap<String, UnsentChat>) {
        self.page_boxes = State {
            kept,
            ..State::default()
        };
    }
}
