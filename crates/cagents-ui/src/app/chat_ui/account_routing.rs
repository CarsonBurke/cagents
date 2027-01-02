use super::*;
use crate::account::routing::Reach;
use crate::chat::compose::{names_skill, same_skills};
use crate::device_service::shared_read::SharedReads;
use std::collections::BTreeMap;

/// A draft that names skills, and the launch each account it could start on
/// would give it.
pub(super) struct SkilledDraft {
    pub(super) text: String,
    pub(super) skills: Vec<chat::Skill>,
    /// The launch the draft shows, whose skills those are.
    pub(super) shown: chat::Launch,
    pub(super) launches: BTreeMap<AccountId, chat::Launch>,
}

impl SkilledDraft {
    /// Whether `account` has every skill the draft names, invoked the same
    /// way. Codex invokes one by its real path, so a copy in the account's
    /// own home is another skill; elsewhere one of the same name counts as
    /// the same, whatever it says. Reads the account's skills, so it blocks.
    pub(super) fn keeps_its_skills_on(mut self, account: &AccountId) -> bool {
        let Some(launch) = self.launches.remove(account) else {
            return false;
        };
        let offered = discover_draft_commands(&launch, true).unwrap_or_default();
        let Some(found) = discover_draft_skills(launch, true) else {
            return false;
        };
        let shown = discover_draft_commands(&self.shown, false).unwrap_or_default();
        self.keeps_its_skills_among(&shown, offered, found)
    }

    /// As [`Self::keeps_its_skills_on`] an account that is offered `offered`
    /// and has `found` on disk, where the one shown is offered `shown`.
    ///
    /// Only the provider can tell whether an account has a skill that isn't
    /// on disk, such as a plugin's. Until it has listed the account's in this
    /// folder nobody knows, and the message goes there as words would.
    pub(super) fn keeps_its_skills_among(
        &self,
        shown: &chat::draft_commands::Offered,
        offered: chat::draft_commands::Offered,
        found: Vec<chat::Skill>,
    ) -> bool {
        let listed = offered.here;
        let mut there = offered.skills_with(found);
        let presumed = self
            .skills
            .iter()
            .filter(|skill| there.iter().all(|there| there.name != skill.name))
            .filter(|skill| {
                chat::draft_commands::on_every_account(self.shown.provider, &skill.name)
                    || !listed
                        && shown.skills.iter().any(|shown| {
                            shown.name == skill.name && shown.invocation == skill.invocation
                        })
            })
            .cloned()
            .collect::<Vec<_>>();
        there.extend(presumed);
        same_skills(&self.text, &self.skills, &there)
    }
}

/// Every skill a conversation launched as `launch` could name: those on disk,
/// and those its provider listed there that are found nowhere on disk, such
/// as a plugin's. As [`discover_draft_skills`] otherwise.
fn draft_skills(launch: chat::Launch, refresh: bool) -> Option<Vec<chat::Skill>> {
    let offered = discover_draft_commands(&launch, refresh).unwrap_or_default();
    Some(offered.skills_with(discover_draft_skills(launch, refresh)?))
}

/// The skills a conversation launched as `launch` could name, or `None`
/// where its device gave no answer, which says nothing of the skills there.
/// To `refresh` is to ask even while the same is being asked. It blocks.
fn discover_draft_skills(launch: chat::Launch, refresh: bool) -> Option<Vec<chat::Skill>> {
    if !crate::device::is_remote() {
        return Some(chat::skills::discover(&launch));
    }
    // Every draft asks as the window opens, most of them the same.
    static ASKED: SharedReads<chat::Launch, Option<Vec<chat::Skill>>> = SharedReads::new();
    let question = launch.clone();
    let read = || match crate::device_service::request(crate::device_service::Operation::Skills {
        launch,
    }) {
        Ok(crate::device_service::Reply::Skills(skills)) => Some(skills),
        Ok(_) => {
            tracing::warn!("a device answered a skills request with something else");
            None
        }
        Err(error) => {
            tracing::warn!(%error, "the device's skills could not be read");
            None
        }
    };
    if refresh {
        ASKED.ask_afresh(question, read)
    } else {
        ASKED.ask(question, read)
    }
}

/// What a conversation launched as `launch` could begin with besides the
/// skills on disk, or `None` where its device gave no answer. To `refresh` is
/// as in [`discover_draft_skills`]. It blocks.
fn discover_draft_commands(
    launch: &chat::Launch,
    refresh: bool,
) -> Option<chat::draft_commands::Offered> {
    use chat::draft_commands::{Offered, Place, Store};
    let Some(place) = Place::of(launch) else {
        return Some(Offered::default());
    };
    if !crate::device::is_remote() {
        return Some(Store::installation()?.offered(&place));
    }
    // Every draft asks as the window opens, most of them the same.
    static ASKED: SharedReads<Place, Option<Offered>> = SharedReads::new();
    let question = place.clone();
    let read = || {
        crate::device_service::draft_commands(place).unwrap_or_else(|error| {
            tracing::warn!(%error, "the device's chat commands could not be read");
            None
        })
    };
    if refresh {
        ASKED.ask_afresh(question, read)
    } else {
        ASKED.ask(question, read)
    }
}

/// The model and effort `defaults` start `provider` on, unless a launch in
/// this window has refused that model since.
fn remembered_model<'a>(
    defaults: &'a crate::new_agents::Defaults,
    rejected: &HashMap<Provider, String>,
    provider: Provider,
) -> Option<(&'a str, Option<&'a str>)> {
    let choice = defaults.choice(provider)?;
    let model = choice.model.as_deref()?;
    rejected
        .get(&provider)
        .is_none_or(|refused| refused != model)
        .then_some((model, choice.reasoning.as_deref()))
}

/// A Codex draft whose permissions its shown account's configuration chose,
/// and the launch each account it could start on would give it.
pub(super) struct PermissionsElsewhere {
    shown: String,
    launches: HashMap<AccountId, chat::Launch>,
}

impl PermissionsElsewhere {
    /// Whether the draft can start on `account` with the permissions it
    /// shows. Reads that account's configuration, so it blocks.
    pub(super) fn kept_on(mut self, account: &AccountId) -> bool {
        self.launches.remove(account).is_some_and(|launch| {
            codex_keeps_shown_mode(&self.shown, launch_permission_mode(launch, true).as_deref())
        })
    }
}

/// A key that is for the list or menu open over the composer rather than for
/// the draft: it moves through the list, or would send the message from under
/// it. Letters go on into the draft.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MenuKey {
    Up,
    Down,
    Home,
    End,
    Enter,
}

impl MenuKey {
    /// Shift+Enter breaks a line and sends nothing, so it stays the draft's.
    pub(super) fn of(key: &keyboard::Key, modifiers: keyboard::Modifiers) -> Option<Self> {
        use keyboard::key::Named;
        let keyboard::Key::Named(key) = key else {
            return None;
        };
        match key {
            Named::Enter if !modifiers.alt() && (modifiers.command() || !modifiers.shift()) => {
                Some(Self::Enter)
            }
            _ if !modifiers.is_empty() => None,
            Named::ArrowUp => Some(Self::Up),
            Named::ArrowDown => Some(Self::Down),
            Named::Home => Some(Self::Home),
            Named::End => Some(Self::End),
            _ => None,
        }
    }
}

impl Runtime {
    /// Answers `key` for an open menu whose rows are not a picker's ring: the
    /// `+` menu, its fork chooser, the models, and the permission forms.
    fn other_menu_key(&self, key: MenuKey) -> Option<Task<Message>> {
        use crate::ui_controls::FocusStep;
        let card = self.target.card;
        if self.composer_actions || self.branch_picker {
            let step = match key {
                MenuKey::Enter | MenuKey::Home => FocusStep::First,
                MenuKey::Down => FocusStep::Next,
                MenuKey::Up => FocusStep::Previous,
                MenuKey::End => FocusStep::Last,
            };
            return Some(
                crate::ui_controls::focus_within(card_control_id(card, COMPOSER_MENU), step)
                    .map(cosmic::Action::App),
            );
        }
        if key != MenuKey::Enter {
            return None;
        }
        if self.model_picker.is_some() {
            // Its search takes the keyboard as it opens.
            let search = card_control_id(card, SearchPicker::Model.search_control());
            return Some(iced::widget::operation::focus(search).map(cosmic::Action::App));
        }
        None
    }

    /// Why what waits here can't go through the composer.
    pub(super) fn queue_submit_refusal(&self) -> Option<&'static str> {
        let text = self.combined_followups().0;
        if !self.composer_is_untouched()
            || self
                .dictation
                .as_ref()
                .is_some_and(dictation::Pane::is_session)
        {
            Some("Queue or clear your draft first. Send now would send it too.")
        } else if slash_invocation(&text, &self.snapshot).is_some()
            || resume_invocation(&text).is_some()
            || side_question::invocation(&text).is_some()
        {
            // Queued, it is a message. From the composer it would be a command.
            Some("The first queued message is a command. Take it back to send it by itself.")
        } else if self.holds_command_among_others() {
            Some("One of the queued messages is a command. Take it back to send it by itself.")
        } else {
            None
        }
    }

    /// Whether this draft starts on the account it shows even while that one
    /// is out: it opens with what cagents itself answers. One that opens with
    /// a command the provider listed goes where words would, as it was
    /// written. The provider's own are on every account; an MCP server's
    /// prompt may not be, and the account it goes to then says so. One that
    /// names a skill may go where the skill is the same; see [`SkilledDraft`].
    fn starts_where_shown(&self) -> bool {
        let text = self.composer.text();
        resume_invocation(&text).is_some()
            || slash_invocation(&text, &self.snapshot)
                .is_some_and(|invocation| !matches!(invocation, SlashInvocation::Command(_)))
    }

    /// Whether this draft stays on the account it shows while that one has
    /// usage left, because the permissions it starts with aren't known and
    /// another account's default may allow more. A local draft that names no
    /// skill is routed all the same.
    fn stays_with_unknown_permissions(&self) -> bool {
        matches!(
            self.session.launch.provider,
            Provider::Claude | Provider::Codex
        ) && self.chosen_permission_mode().is_none()
            && self.prefers_shown_account()
    }

    /// Whether this draft goes to another account only where that one starts
    /// it with the same permissions: it is in a device window or names a skill.
    fn prefers_shown_account(&self) -> bool {
        crate::device::is_remote() || names_skill(&self.composer.text(), &self.snapshot.skills)
    }

    /// Why Send starts this draft on another account than the reader's
    /// default, where it does.
    pub(super) fn rerouted(&self, accounts: &ChatAccounts<'_>) -> Option<&'static str> {
        accounts
            .rerouted
            .filter(|_| self.is_draft() && !self.starts_where_shown())
    }
}

impl Cagents {
    /// Whether the focused chat has a menu or picker open; see
    /// [`Runtime::has_open_menu`]. Only the focused pane counts: a menu is
    /// opened from the pane that has focus, and one left flagged open in a
    /// pane no longer shown, a hidden channel's for example, is not drawn
    /// and must not hold the pointer's focus everywhere.
    pub(in crate::app) fn chat_menu_open(&self) -> bool {
        self.composing_card()
            .and_then(|card| self.cards.get(&card))
            .is_some_and(
                |runtime| matches!(runtime, CardRuntime::Chat(runtime) if runtime.has_open_menu() || runtime.shows_other_answers()),
            )
    }

    /// Whether `card` is a chat whose message input, or the picker search
    /// standing in for it, is in the widget tree: it has a runtime that is
    /// neither starting, changing session nor waiting for admission, or that
    /// takes a draft while its agent connects.
    pub(in crate::app) fn chat_input_drawn(&self, card: CardId) -> bool {
        matches!(
            self.cards.get(&card),
            Some(CardRuntime::Chat(runtime)) if !runtime.awaiting_admission()
        ) && (!self.chat_ui.phases.contains_key(&card)
            || ((self.chat_opens_to_page(card) || self.start_keeps_draft(card))
                && !self.chat_composer_read_only(card)))
    }

    pub(super) fn chat_settings_unavailable(&self, card: CardId) -> Option<&'static str> {
        if self.chat_closed_elsewhere(card) {
            return Some(
                "This chat was closed in another window, so its settings can't change here.",
            );
        }
        match self.chat_ui.phases.get(&card) {
            Some(Phase::Returning { .. }) => {
                Some("This chat is opening in a terminal, so its settings can't change here.")
            }
            Some(Phase::Closing { .. }) => {
                Some("This chat is closing, so its settings can't change.")
            }
            _ if self.chat_start_pending(card) => {
                Some("This chat's settings can change once it is ready. Try again then.")
            }
            _ => None,
        }
    }

    /// Whether `command` would open its picker in `card`'s composer now.
    pub(in crate::app) fn chat_control_opens(
        &self,
        card: CardId,
        command: crate::workspace_widget::GlobalShortcut,
    ) -> bool {
        use crate::workspace_widget::GlobalShortcut;
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) else {
            return false;
        };
        if runtime.awaiting_admission() || self.chat_settings_unavailable(card).is_some() {
            return false;
        }
        let capabilities = &runtime.snapshot.capabilities;
        match command {
            GlobalShortcut::ChatAccount => {
                let launch = &runtime.session.launch;
                (runtime.choosing() || self.can_pick_next_account(runtime))
                    && self
                        .chat_accounts(launch.provider, &launch.recipe)
                        .is_some_and(|accounts| accounts.choosable)
            }
            GlobalShortcut::ChatModel => {
                runtime.is_draft()
                    || (capabilities.model_selection && !runtime.snapshot.models.is_empty())
            }
            GlobalShortcut::ChatPermissions => !capabilities.permission_modes.is_empty(),
            _ => false,
        }
    }

    /// Whether the chat a command would act on offers the mode Claude Code
    /// calls Don't ask.
    pub(in crate::app) fn composing_chat_offers_allowed_only(&self) -> bool {
        self.composing_card()
            .and_then(|card| self.cards.get(&card))
            .is_some_and(|card| {
                matches!(card, CardRuntime::Chat(runtime)
                    if super::completion::offers_allowed_only(&runtime.snapshot))
            })
    }

    /// Keyboard and palette commands use the same pickers as the composer.
    /// Respect the control's availability before capturing a selection gesture.
    pub(in crate::app) fn open_chat_control(
        &mut self,
        command: crate::workspace_widget::GlobalShortcut,
    ) -> Task<Message> {
        use crate::workspace_widget::GlobalShortcut;
        let Some(card) = self.composing_card() else {
            return Task::none();
        };
        if self.pane_content_inputs_blocked(card) {
            return Task::none();
        }
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) else {
            return Task::none();
        };
        let target = runtime.target;
        if runtime.awaiting_admission() {
            self.say_chat_takes_nothing(card, &Action::ModelPicker(target, true));
            return Task::none();
        }
        // A shortcut for a picker the pane can't open says why there, as a
        // press on it would.
        if let Some(note) = self.chat_settings_unavailable(card) {
            self.say_in_chat(card, note);
            return Task::none();
        }
        let provider = runtime.session.launch.provider.label();
        let opens = self.chat_control_opens(card, command);
        let action = match command {
            GlobalShortcut::ChatAccount if opens => {
                Action::AccountPicker(target, !runtime.account_picker)
            }
            GlobalShortcut::ChatModel if opens => {
                Action::ModelPicker(target, runtime.model_picker.is_none())
            }
            GlobalShortcut::ChatPermissions if opens => {
                Action::PermissionPicker(target, !runtime.permission_picker)
            }
            GlobalShortcut::ChatAccount => {
                let note = match runtime.draft_choice_refusal("the account") {
                    Some(refusal) => refusal,
                    // One account leaves nothing to choose and nothing
                    // wrong: the bar shows it, with what it has left.
                    None if runtime.is_draft() => {
                        if let Some(shown) = self.show_account_of(card) {
                            return shown;
                        }
                        format!("This is your only {provider} account. Accounts adds another.")
                    }
                    None => match self.accounts_to_continue_on(runtime) {
                        Some(offer) if runtime.limit_wait_shown() => {
                            format!("To move this chat, press “{}” above.", offer.label())
                        }
                        _ => refused::ACCOUNT_STAYS.into(),
                    },
                };
                self.say_in_chat(card, note);
                return Task::none();
            }
            GlobalShortcut::ChatModel => {
                let note = if !runtime.snapshot.ready && runtime.connected() {
                    // What it can choose from comes with its start.
                    format!("{provider} was still starting. Choose the model once it's ready.")
                } else if runtime.snapshot.capabilities.model_selection {
                    format!("{provider} hasn't listed its models yet. Try again in a moment.")
                } else {
                    format!("{provider} can't change this chat's model.")
                };
                self.say_in_chat(card, note);
                return Task::none();
            }
            GlobalShortcut::ChatPermissions => {
                self.say_in_chat(card, format!("{provider} offers no permissions here."));
                return Task::none();
            }
            _ => return Task::none(),
        };
        // The shortcut that opened a picker closes it as Escape does.
        if matches!(
            action,
            Action::AccountPicker(_, false)
                | Action::ModelPicker(_, false)
                | Action::PermissionPicker(_, false)
        ) && let Some(opener) = runtime.open_picker_opener()
        {
            return self.handle_chat_ui(Action::DismissPicker(target, opener));
        }
        // The picker takes the place of a status bar popover.
        self.chrome_ui.close_popup(chrome_ui::Popup::Device);
        self.chrome_ui.close_popup(chrome_ui::Popup::Phone);
        let keyboard = self.card_keyboard_focus(card);
        let task = self.handle_chat_ui(action);
        if let Some(runtime) = self.chat_runtime_mut(target) {
            // A shortcut opens the picker from wherever the keyboard is in
            // the pane, usually its composer: Escape returns there.
            runtime.picker_opener = Some(keyboard);
        }
        // Whatever ran the command, such as a click in the palette, it is
        // for the keyboard to go on from.
        Task::batch([task, self.enter_chat_picker(target)])
    }

    /// Puts the keyboard in the account or permission picker just opened: on
    /// the account search, or the first account, or the active permission mode
    /// (falling back to the first enabled permission option rather than Close).
    /// The model picker's search takes it by itself.
    pub(in crate::app) fn enter_chat_picker(&mut self, target: Target) -> Task<Message> {
        let card = target.card;
        let Some(runtime) = self.chat_runtime(target) else {
            return Task::none();
        };
        let (index, control) = if runtime.account_picker {
            // Focusing a control that is not drawn would blur the pane.
            let first = if runtime.account_query.is_some() {
                ACCOUNT_SEARCH_CONTROL
            } else {
                "chat-account-choice-0"
            };
            (0, card_control_id(card, first))
        } else if runtime.permission_picker {
            let controls = self.permission_picker_controls(runtime);
            let current = self
                .chat_picker_choice(runtime, &controls)
                .or_else(|| runtime.first_permission_choice(&controls))
                .unwrap_or(0);
            let Some(control) = controls.into_iter().nth(current) else {
                return Task::none();
            };
            (current, control)
        } else {
            return Task::none();
        };
        if let Some(runtime) = self.chat_runtime_mut(target) {
            runtime.picker_keyboard = true;
        }
        self.focus_chat_picker(target, index, control)
            .unwrap_or_else(Task::none)
    }

    /// What the keyboard walks through in `runtime`'s permission picker, as
    /// it is drawn now.
    pub(super) fn permission_picker_controls(&self, runtime: &Runtime) -> Vec<widget::Id> {
        let card = runtime.target.card;
        let mut controls = runtime.permission_controls(
            !self.chat_start_pending(card)
                && (!(runtime.disconnected || runtime.snapshot.exited) || runtime.holds_choices())
                && runtime.queued.is_none(),
        );
        // The default stands below the modes, and is new chats' rather than
        // this one's: it can be made whatever this chat is doing.
        if !runtime.snapshot.capabilities.permission_modes.is_empty() {
            controls.extend(
                self.default_footer(runtime)
                    .and_then(|footer| footer.control(card)),
            );
        }
        controls
    }

    pub(in crate::app) fn chat_picker_owns_keyboard(&self) -> bool {
        self.composing_card()
            .filter(|card| !self.pane_content_inputs_blocked(*card))
            .and_then(|card| self.cards.get(&card))
            .is_some_and(|card| {
                matches!(card, CardRuntime::Chat(runtime)
                if runtime.picker_keyboard
                    && (runtime.account_picker || runtime.scope_picker.is_some() || (runtime.permission_picker
                        && runtime.permissions_form.page == permissions::Page::Blocked)))
            })
    }

    pub(in crate::app) fn chat_picker_key(
        &mut self,
        event: &keyboard::Event,
    ) -> Option<Task<Message>> {
        if !self.chat_picker_owns_keyboard() {
            return None;
        }
        let card = self.composing_card()?;
        if self.pane_content_inputs_blocked(card) {
            return None;
        }
        let CardRuntime::Chat(runtime) = self.cards.get(&card)? else {
            return None;
        };
        let backwards = super::super::is_tab_press(event).or_else(|| match event {
            keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(key),
                modifiers,
                ..
            } if modifiers.is_empty() => match key {
                keyboard::key::Named::ArrowUp => Some(true),
                keyboard::key::Named::ArrowDown => Some(false),
                _ => None,
            },
            _ => None,
        })?;
        let ring = self.chat_picker_ring(runtime);
        if ring.is_empty() {
            return None;
        }
        let target = runtime.target;
        let current = runtime.picker_focus.min(ring.len() - 1);
        let next = if backwards {
            (current + ring.len() - 1) % ring.len()
        } else {
            (current + 1) % ring.len()
        };
        self.focus_chat_picker(target, next, ring[next].clone())
    }

    /// The controls the arrows walk in `runtime`'s open account, permission,
    /// project or device choice, as drawn. Empty where there is none.
    fn chat_picker_ring(&self, runtime: &Runtime) -> Vec<widget::Id> {
        let card = runtime.target.card;
        if runtime.scope_picker.is_some() {
            return self.scope_ring(runtime);
        }
        if runtime.account_picker {
            let Some(accounts) = self
                .chat_accounts(
                    runtime.session.launch.provider,
                    &runtime.session.launch.recipe,
                )
                .filter(|accounts| accounts.choosable)
            else {
                return Vec::new();
            };
            // The search leads, as it does on screen, then the accounts it
            // finds.
            let query = runtime.account_query.as_deref();
            return query
                .map(|_| card_control_id(card, ACCOUNT_SEARCH_CONTROL))
                .into_iter()
                .chain(
                    matching_accounts(accounts.choices, query.unwrap_or_default())
                        .into_iter()
                        .map(|(index, _)| {
                            card_control_id(card, &format!("chat-account-choice-{index}"))
                        }),
                )
                .chain(std::iter::once(card_control_id(
                    card,
                    "chat-manage-accounts",
                )))
                .collect();
        }
        if runtime.permission_picker && runtime.permissions_form.page == permissions::Page::Blocked
        {
            return self.permission_picker_controls(runtime);
        }
        Vec::new()
    }

    /// Where in `ring` the choice in use is.
    fn chat_picker_choice(&self, runtime: &Runtime, ring: &[widget::Id]) -> Option<usize> {
        let card = runtime.target.card;
        let control = if let Some(picker) = &runtime.scope_picker {
            let index = self
                .scope_rows(runtime, picker.kind)
                .iter()
                .position(|row| row.selected)?;
            new_chat_scope::scope_row_control(card, index)
        } else if runtime.account_picker {
            let accounts =
                self.chat_accounts(runtime.session.launch.provider, runtime.next_recipe())?;
            let index = accounts.choices.iter().position(|choice| choice.selected)?;
            card_control_id(card, &format!("chat-account-choice-{index}"))
        } else {
            let mode = runtime.chosen_permission_mode()?;
            permissions::mode_control_id(card, mode)
        };
        ring.iter().position(|id| *id == control)
    }

    /// Puts the keyboard on `control`, at `place` in the open choice's ring,
    /// and brings it into view.
    fn focus_chat_picker(
        &mut self,
        target: Target,
        place: usize,
        control: widget::Id,
    ) -> Option<Task<Message>> {
        let card = target.card;
        let runtime = self.chat_runtime_mut(target)?;
        runtime.picker_focus = place;
        let task = if runtime.permission_picker {
            // Blocks can leave the modes and the default below
            // the fold.
            crate::ui_controls::focus_and_reveal(
                control,
                card_control_id(card, "chat-permissions-scroll"),
            )
        } else if runtime.scope_picker.is_some() {
            crate::ui_controls::focus_and_reveal(
                control,
                card_control_id(card, new_chat_scope::SCOPE_LIST),
            )
        } else if runtime.account_query.is_some() {
            // A long list scrolls, and the keyboard's row comes into view.
            crate::ui_controls::focus_and_reveal(control, card_control_id(card, ACCOUNT_LIST))
        } else {
            iced::widget::operation::focus(control)
        };
        Some(task.map(cosmic::Action::App))
    }

    /// Answers `event` for the list or menu open over the composer, whichever
    /// way it was opened. A click opens one without giving it the keyboard,
    /// which would ring a row for someone on the pointer, so the composer
    /// leaves these keys alone while one is open ([`MenuKey`]): the first of
    /// them puts the keyboard in the list, and none of them sends the draft.
    ///
    /// The arrows go on from the choice in use, as they do in a list a key
    /// opened. Enter goes to it and chooses nothing, as nobody has seen yet
    /// which row it would take.
    pub(in crate::app) fn chat_menu_key(
        &mut self,
        event: &keyboard::Event,
        captured: bool,
    ) -> Option<Task<Message>> {
        if let Some(task) = self.chat_picker_key(event) {
            return Some(task);
        }
        let keyboard::Event::KeyPressed { key, modifiers, .. } = event else {
            return None;
        };
        // Whatever took the key has answered it.
        let key = MenuKey::of(key, *modifiers).filter(|_| !captured)?;
        let card = self.composing_card()?;
        if self.pane_content_inputs_blocked(card) {
            return None;
        }
        let CardRuntime::Chat(runtime) = self.cards.get(&card)? else {
            return None;
        };
        let target = runtime.target;
        let ring = self.chat_picker_ring(runtime);
        let Some(last) = ring.len().checked_sub(1) else {
            return runtime.other_menu_key(key);
        };
        let entered = runtime.picker_keyboard;
        // Beside a search, the list starts beneath it; in permissions, it
        // starts on the first actionable option rather than Close.
        let first = if runtime.permission_picker {
            runtime.first_permission_choice(&ring).unwrap_or(0)
        } else {
            let searches = runtime.account_query.is_some()
                || runtime
                    .scope_picker
                    .as_ref()
                    .is_some_and(|picker| picker.query.is_some());
            usize::from(searches).min(last)
        };
        let current = if entered {
            Some(runtime.picker_focus.min(last))
        } else {
            self.chat_picker_choice(runtime, &ring)
        };
        let next = match (key, current) {
            (MenuKey::Enter, current) => current.unwrap_or(first),
            (MenuKey::Down, Some(current)) => (current + 1) % ring.len(),
            (MenuKey::Up, Some(current)) => (current + last) % ring.len(),
            (MenuKey::Home, _) | (MenuKey::Down, None) => first,
            (MenuKey::End, _) | (MenuKey::Up, None) => last,
        };
        if !entered {
            // Escape goes back to the message being written.
            let opener = self.card_keyboard_focus(card);
            let runtime = self.chat_runtime_mut(target)?;
            runtime.picker_keyboard = true;
            runtime.picker_opener = Some(opener);
        }
        self.focus_chat_picker(target, next, ring[next].clone())
    }

    pub(in crate::app) fn open_chat_find(&mut self) -> Option<Task<Message>> {
        let card = self.workspace.focused()?;
        if self.chat_awaiting_admission(card) {
            // Nothing of the chat is shown yet, so there is nothing to find.
            self.say_chat_not_searched(card);
            return Some(Task::none());
        }
        let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) else {
            return None;
        };
        let target = runtime.target;
        // Find shows its matches in the transcript the viewer covers.
        runtime.dismiss_image_viewer();
        let field = card_control_id(card, "chat-find");
        Some(Task::batch([
            self.open_find(target),
            // What was searched for last is there to be searched for again,
            // or to be typed over.
            iced::widget::operation::focus(field.clone())
                .chain(iced::widget::operation::select_all(field))
                .map(cosmic::Action::App),
        ]))
    }

    pub(super) fn refresh_file_suggestions(
        &mut self,
        target: Target,
        previous_word: Option<(usize, usize)>,
    ) -> Task<Message> {
        // Another device's checkout is listed by that device's Git, which
        // this window doesn't ask yet; the primary's would be the wrong one.
        let elsewhere = self
            .card_elsewhere_device(target.card)
            .map(super::super::device_refusals::computer_name);
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        if !runtime.is_visible() {
            return Task::none();
        }
        let Some(word) = runtime.file_completion_word() else {
            return Task::none();
        };
        let checkout = &runtime.session.launch.recipe.working_directory;
        let opened = previous_word != Some(word);
        if let Some(on) = elsewhere {
            runtime.file_suggestions.refuse_elsewhere(checkout, on);
            return Task::none();
        }
        let Some(request) = runtime
            .file_suggestions
            .begin(checkout, Instant::now(), opened)
        else {
            return Task::none();
        };
        let previous = runtime.file_suggestions.paths(checkout);
        cosmic::task::future(async move {
            let result = request.read(previous).await;
            Message::ChatUi(Action::Files(target, request, result))
        })
    }
    /// Points a draft at `model` of `provider`, or at that provider's
    /// default where `model` is `None`.
    ///
    /// Nothing runs yet, so nothing is closed or started: a move to another
    /// provider only records, on that provider's default account, what the
    /// first message will start.
    pub(super) fn choose_draft_model(
        &mut self,
        target: Target,
        provider: Provider,
        model: Option<String>,
    ) -> Task<Message> {
        // A first Send is saving this draft's identity; its receipt decides
        // what storage holds, so the draft's source is fixed until it answers.
        if self.chat_start_pending(target.card) {
            return Task::none();
        }
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        runtime.model_picker = None;
        let refusal = if runtime.is_draft() {
            runtime.draft_choice_refusal("the model")
        } else {
            Some("This chat has started. Choose from the models it offers now.".into())
        };
        if let Some(refusal) = refusal {
            runtime.note_attempt(refusal);
            return Task::none();
        }
        let directory = runtime.session.launch.recipe.working_directory.clone();
        let current = (runtime.session.launch.provider == provider)
            .then(|| runtime.session.launch.recipe.clone());
        let account = self.default_account_for_directory(provider, &directory);
        // Another model of its own provider leaves a draft on its account.
        let chosen_on = current
            .and_then(|recipe| self.chat_account(provider, &recipe))
            .unwrap_or_else(|| account.id());
        let models = self
            .account_ui
            .catalog_for(provider, Some(&chosen_on))
            .map(|catalog| catalog.models.clone())
            .unwrap_or_default();
        let movable = self.project_leaves_account(provider, &directory);
        let remembered_mode = self
            .new_chat_defaults()
            .chosen_permission_mode(provider)
            .map(str::to_owned);
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        // Re-picking the current choice names the same refused launch.
        let changed =
            runtime.session.launch.provider != provider || runtime.snapshot.selected_model != model;
        let moved = if runtime.session.launch.provider == provider {
            None
        } else {
            match fresh_chat_session(
                provider,
                runtime.session.id,
                runtime.session.launch.recipe.working_directory.clone(),
                &account,
                movable,
            ) {
                // A draft moved to another provider starts as a new one of
                // that provider would.
                Ok(mut session) => {
                    start_in_permission_mode(&mut session, remembered_mode.as_deref());
                    carry_project_unchosen(&runtime.session, &mut session);
                    Some(session)
                }
                Err(error) => {
                    runtime.error = Some(error);
                    return Task::none();
                }
            }
        };
        // An effort carries over to a model that offers it, which is what a
        // reader moving between two models of one family expects.
        let reasoning = runtime.snapshot.reasoning.clone().filter(|reasoning| {
            models.iter().any(|candidate| {
                Some(&candidate.id) == model.as_ref() && candidate.reasoning.contains(reasoning)
            })
        });
        let mut snapshot = draft_snapshot(provider, models, model.clone(), reasoning.clone());
        if moved.is_none() {
            snapshot.skills.clone_from(&runtime.snapshot.skills);
            snapshot.commands.clone_from(&runtime.snapshot.commands);
            snapshot
                .permission_mode
                .clone_from(&runtime.snapshot.permission_mode);
        }
        runtime.draft_model_chosen = true;
        runtime.snapshot = Arc::new(snapshot);
        runtime.completion.restart(true);
        if let Some(session) = &moved {
            runtime.draft_mode_chosen = false;
            runtime.set_session(session.clone());
            runtime.error = None;
        }
        // The choice is the draft's, so every window showing it shows it.
        draft_choice::set(&mut runtime.session, &(model.clone(), reasoning.clone()));
        let session = runtime.session.clone();
        if changed {
            // The composer's note, such as an attachment refusal, answered
            // the previous model's rules.
            runtime.drop_attempt_note();
            // The refusal answered the previous launch; this one was never tried.
            runtime.release_start_block();
        }
        let remember = self.remember_chat_model(provider, model, reasoning);
        let remember_harness = if moved.is_some() {
            self.clear_chat_account_recovery(target.card);
            self.remember_chat_harness(provider)
        } else {
            Task::none()
        };
        self.replace_chat_conversation(target.card, session);
        let skills = if moved.is_some() {
            self.load_draft_details(target)
        } else {
            Task::none()
        };
        Task::batch([
            remember,
            remember_harness,
            skills,
            self.save_durable_snapshot_soon(),
            iced::widget::operation::focus(card_control_id(target.card, "chat-composer"))
                .map(cosmic::Action::App),
        ])
    }

    /// Starts the next conversation of `provider` on `model` at `reasoning`,
    /// or on the provider's default where no model is named, unless the
    /// person made a default.
    pub(super) fn remember_chat_model(
        &mut self,
        provider: Provider,
        model: Option<String>,
        reasoning: Option<String>,
    ) -> Task<Message> {
        self.chat_ui.rejected_draft_models.remove(&provider);
        if self.new_chat_defaults().sets_model(provider) {
            return Task::none();
        }
        self.settings
            .set_chat_model_preference(provider, model, reasoning);
        self.save_chat_preference(crate::settings::ChatPreference::Model(provider))
    }

    /// Starts new conversations of `provider` in `mode`, which the reader
    /// chose for one of its conversations, unless they made a default. Plan
    /// mode is a stance taken for one task, and leaving it returns to the
    /// mode it replaced, so a new conversation never starts in it. Nor does
    /// an approval and sandbox pair a Codex thread was already running in,
    /// which a draft doesn't offer, so the mode remembered before stays.
    pub(super) fn remember_chat_permission_mode(
        &mut self,
        provider: Provider,
        mode: &str,
    ) -> Task<Message> {
        if self.new_chat_defaults().sets_permission_mode(provider)
            || mode == PLAN_MODE
            || provider == Provider::Codex
                && !draft_permission_modes(provider)
                    .iter()
                    .any(|offered| offered == mode)
        {
            return Task::none();
        }
        self.settings.set_chat_permission_mode(provider, mode);
        self.save_chat_preference(crate::settings::ChatPreference::PermissionMode(provider))
    }

    /// Puts the new, unconfigured draft `session` in the permission mode new
    /// conversations of its provider start in; see
    /// [`start_in_permission_mode`].
    pub(super) fn start_in_remembered_permission_mode(&self, session: &mut chat::Session) {
        let defaults = self.new_chat_defaults();
        let mode = defaults.chosen_permission_mode(session.launch.provider);
        start_in_permission_mode(session, mode);
    }

    /// What a new draft of `provider` launched as `recipe` shows: the models
    /// its account can choose from, and the one new ones start on among them.
    pub(super) fn chat_draft_snapshot(
        &self,
        provider: Provider,
        recipe: &crate::model::LaunchRecipe,
    ) -> Snapshot {
        let account = self.chat_account(provider, recipe);
        let catalog = self.account_ui.catalog_for(provider, account.as_ref());
        let models = catalog
            .map(|catalog| catalog.models.clone())
            .unwrap_or_default();
        let defaults = self.new_chat_defaults();
        let (model, reasoning) =
            remembered_model(&defaults, &self.chat_ui.rejected_draft_models, provider).map_or(
                (None, None),
                |(model, reasoning)| {
                    supported_draft_preference(provider, catalog, model, reasoning)
                },
            );
        draft_snapshot(
            provider,
            models,
            model.map(str::to_owned),
            reasoning.map(str::to_owned),
        )
    }

    /// The remembered model and effort that a new draft shown as `snapshot`
    /// left out because its account doesn't list the model.
    /// [`Self::refresh_chat_drafts`] brings them back once it does.
    pub(super) fn unlisted_preference(
        &self,
        provider: Provider,
        snapshot: &Snapshot,
    ) -> Option<(Provider, String, Option<String>)> {
        if snapshot.selected_model.is_some() {
            return None;
        }
        remembered_model(
            &self.new_chat_defaults(),
            &self.chat_ui.rejected_draft_models,
            provider,
        )
        .map(|(model, reasoning)| (provider, model.to_owned(), reasoning.map(str::to_owned)))
    }

    /// A specific launch can refuse a model its provider offers elsewhere.
    /// Suppress it here without clearing the person's shared preference.
    pub(super) fn reject_draft_model(&mut self, provider: Provider, model: &str) {
        if self
            .new_chat_defaults()
            .choice(provider)
            .and_then(|choice| choice.model.as_deref())
            .is_some_and(|remembered| remembered == model)
        {
            self.chat_ui
                .rejected_draft_models
                .insert(provider, model.to_owned());
        }
    }

    /// Points a draft at account `id` of its own provider.
    pub(super) fn choose_chat_account(&mut self, target: Target, id: AccountId) -> Task<Message> {
        let account = self.known_account(&id);
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        if !runtime.is_draft() {
            return self.choose_next_account(target, id);
        }
        let refusal = if account
            .as_ref()
            .is_none_or(|account| account.provider != runtime.session.launch.provider)
        {
            Some("That account is no longer available for this chat.".into())
        } else {
            runtime.draft_choice_refusal("the account")
        };
        if let Some(refusal) = refusal {
            runtime.close_account_picker();
            runtime.note_attempt(refusal);
            return Task::none();
        }
        let Some(account) = account else {
            return Task::none();
        };
        let shown = runtime.snapshot.selected_model.clone();
        let from = self.chat_runtime(target).and_then(|runtime| {
            let launch = &runtime.session.launch;
            self.chat_account(launch.provider, &launch.recipe)
        });
        match self.select_chat_draft_account(target, &account, false) {
            Ok(task) => {
                if from.as_ref() != Some(&id)
                    && let Some(runtime) = self.chat_runtime_mut(target)
                {
                    // A model its last account replaced is still missed here.
                    let replaced = from
                        .and_then(|from| runtime.moved_with_model.take_if(|(to, _)| *to == from))
                        .map(|(_, model)| model);
                    runtime.moved_with_model = shown.or(replaced).map(|model| (id, model));
                    self.refresh_chat_drafts();
                }
                task
            }
            Err((reason, note)) => {
                let note = match reason {
                    SendRefusal::Starting => {
                        "This chat is already starting, so its account can't be changed now. Your draft is kept.".into()
                    }
                    SendRefusal::StaleComposer => {
                        "This draft changed before the account could be changed. Check it and choose the account again.".into()
                    }
                    _ => note,
                };
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.note_attempt(note);
                }
                Task::none()
            }
        }
    }

    /// Rebind an unstarted draft while keeping its permission mode and other
    /// launch options. A failed rebind leaves the draft in place.
    pub(super) fn select_chat_draft_account(
        &mut self,
        target: Target,
        account: &Account,
        automatic: bool,
    ) -> Result<Task<Message>, (SendRefusal, String)> {
        if self.chat_start_pending(target.card) {
            return Err((SendRefusal::Starting, STARTING_REFUSAL.into()));
        }
        let recovering = self.chat_ui.removed_accounts.contains(&target.card)
            || self.chat_ui.restorable_accounts.contains_key(&target.card);
        let runtime = self
            .chat_runtime_mut(target)
            .ok_or_else(|| (SendRefusal::StaleComposer, STALE_COMPOSER.into()))?;
        runtime.close_account_picker();
        let session = Self::prepare_chat_draft_account(runtime, account, automatic)?;
        let changed_home = chat_account_home(&session) != chat_account_home(&runtime.session);
        if session == runtime.session {
            return Ok(Task::none());
        }
        if account.provider == Provider::Antigravity
            || runtime.inherits_remembered_draft_permission()
        {
            runtime.cancel_deferred_send();
        }
        runtime.set_session(session.clone());
        runtime.release_start_block();
        runtime.drop_attempt_note();
        Arc::make_mut(&mut runtime.snapshot).skills.clear();
        runtime.completion.restart(true);
        if changed_home && recovering {
            runtime.error = None;
            self.clear_chat_account_recovery(target.card);
        }
        self.replace_chat_conversation(target.card, session);
        if changed_home {
            self.refresh_chat_drafts();
        }
        Ok(self.load_draft_details(target))
    }

    pub(super) fn prepare_chat_draft_account(
        runtime: &Runtime,
        account: &Account,
        automatic: bool,
    ) -> Result<chat::Session, (SendRefusal, String)> {
        if let Some((reason, note)) = runtime.draft_start_refusal() {
            return Err((reason, note.into()));
        }
        if !runtime.session.is_unstarted() {
            return Err((SendRefusal::DraftAlreadyStarted, ALREADY_STARTED.into()));
        }
        if account.provider != runtime.session.launch.provider {
            return Err((
                SendRefusal::AccountProviderMismatch,
                "That account is for another agent. Choose one of this chat’s accounts and try again.".into(),
            ));
        }
        let mut session = runtime.session.clone();
        let recipe = &mut session.launch.recipe;
        if let Err(error) = bind_chat_account(recipe, account) {
            return Err((
                SendRefusal::AccountLaunchSettings,
                format!(
                    "Couldn’t change accounts while keeping this draft’s launch settings.{} {error}",
                    if automatic {
                        " Your message wasn’t sent."
                    } else {
                        ""
                    }
                ),
            ));
        }
        // The picker is a pin even when it names the account already in use.
        if automatic {
            account::routing::Hold::Preferred
        } else {
            account::routing::Hold::Pinned
        }
        .record(recipe);
        let changed_home = chat_account_home(&session) != chat_account_home(&runtime.session);
        if automatic && !changed_home {
            return Err((
                SendRefusal::AccountUnchanged,
                "Couldn’t switch to another account. Review the draft’s account and try again."
                    .into(),
            ));
        }
        if automatic && account.provider == Provider::Antigravity {
            // Routing is part of this Send. Carry its existing mode to the
            // new account rather than re-deriving it from that account's settings.
            let mode = runtime.chosen_permission_mode().unwrap_or(ANTIGRAVITY_ASK);
            if !chat::apply_native_permission_mode(
                &mut session.launch.recipe,
                account.provider,
                mode,
            ) {
                return Err((
                    SendRefusal::PermissionModeChanged,
                    "Review the draft’s permissions, then try again.".into(),
                ));
            }
        }
        if changed_home
            && let Some(mode) = session
                .launch
                .recipe
                .environment
                .get(REMEMBERED_DRAFT_PERMISSION)
                .cloned()
        {
            // Keep the remembered preference marker and clear any previous
            // account's override. Both local and remote drafts resolve the
            // new account's policy off the UI thread.
            clear_draft_permission_override(&mut session.launch.recipe, account.provider);
            session
                .launch
                .recipe
                .environment
                .insert(REMEMBERED_DRAFT_PERMISSION.into(), mode);
        }
        Ok(session)
    }

    pub(super) fn clear_chat_account_recovery(&mut self, card: CardId) {
        self.chat_ui.removed_accounts.remove(&card);
        self.chat_ui.failed_moves.remove(&card);
        self.chat_ui.restorable_accounts.remove(&card);
    }

    /// Match the daemon's restore offer to the home the refused launch used.
    pub(super) fn restorable_chat_account(
        session: &chat::Session,
        removed: Option<RemovedAccount>,
    ) -> Option<RemovedAccount> {
        let removed = removed?;
        if !removed.restorable_home || removed.provider != session.launch.provider {
            return None;
        }
        let path = Path::new(chat_account_home(session)?);
        let root = path.parent()?.parent()?;
        (account::managed_home_identity(root, path) == Some((removed.provider, removed.key)))
            .then_some(removed)
    }

    /// Offers to restore `own`'s account after the daemon refused `card`
    /// because its account list does not name it, and asks for that at once.
    ///
    /// The refused start requests restoration of the conversation's account.
    /// Unless `again`, a later refusal for the same account keeps its reason
    /// on screen and leaves retrying, or another account, to the reader. A
    /// draft's message is sent once the account is restored.
    pub(super) fn offer_chat_account_restore(
        &mut self,
        card: CardId,
        own: &chat::Session,
        removed: Option<RemovedAccount>,
        again: bool,
    ) -> Task<Message> {
        let Some(RemovedAccount { provider, key, .. }) =
            Self::restorable_chat_account(own, removed)
        else {
            self.chat_ui.restorable_accounts.remove(&card);
            return Task::none();
        };
        let resend = match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) => Resend::of(runtime),
            _ => None,
        };
        let offered = self
            .chat_ui
            .restorable_accounts
            .get(&card)
            .filter(|offered| (offered.provider, offered.key) == (provider, key));
        if offered.is_some() && !again {
            return Task::none();
        }
        let request = offered.and_then(|offered| offered.request);
        self.chat_ui.restorable_accounts.insert(
            card,
            RestorableAccount {
                provider,
                key,
                request,
                failure: None,
                resend,
            },
        );
        self.restore_chat_account(card)
    }

    /// Lists the conversation's own account again, on the device that keeps
    /// its home, so the conversation continues where its history is.
    pub(super) fn restore_chat_account(&mut self, card: CardId) -> Task<Message> {
        if self.chat_retry_blocked(card) || self.chat_start_pending(card) {
            return Task::none();
        }
        let Some(restorable) = self.chat_ui.restorable_accounts.get_mut(&card) else {
            return Task::none();
        };
        if restorable.request.is_some() {
            return Task::none();
        }
        let request = uuid::Uuid::new_v4();
        restorable.request = Some(request);
        restorable.failure = None;
        let operation = account::remote::Operation::Restore {
            provider: restorable.provider,
            key: restorable.key,
        };
        // A draft has no recovery controls; its refusal says what is under way.
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card)
            && runtime.is_draft()
        {
            runtime.error = Some(
                "This account isn't in the account list, but its files were kept. Checking its sign-in to restore it…"
                    .into(),
            );
        }
        cosmic::task::future(async move {
            let result =
                tokio::task::spawn_blocking(
                    move || match crate::device_service::request_for_reader(
                        crate::device_service::Operation::AccountLifecycle { operation },
                    )? {
                        crate::device_service::Reply::AccountLifecycle(value) => {
                            serde_json::from_value(value).map_err(|error| error.to_string())
                        }
                        _ => Err("The device did not restore the account".into()),
                    },
                )
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result);
            Message::ChatUi(Action::AccountRestored(card, request, result.map(Box::new)))
        })
    }

    pub(super) fn chat_account_restored(
        &mut self,
        card: CardId,
        request: uuid::Uuid,
        result: Result<account::remote::RestoredHome, String>,
    ) -> Task<Message> {
        let can_resume = !self.chat_retry_blocked(card) && !self.chat_start_pending(card);
        let mut restorable = self
            .chat_ui
            .restorable_accounts
            .get_mut(&card)
            .filter(|offer| offer.request == Some(request));
        if let Some(offer) = &mut restorable {
            offer.request = None;
        }
        let Some(restorable) = restorable.filter(|_| can_resume) else {
            // A late success can have changed the registry. Read its
            // current contents instead of adopting the earlier snapshot.
            return if result.is_ok() {
                self.reload_registry()
            } else {
                Task::none()
            };
        };
        let restored = match result {
            Ok(restored) => restored,
            Err(error) => {
                // The card shows why, in place of the promise that the account
                // could be restored: a draft in place of the conversation it
                // has not started, where sending again asks again.
                if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card)
                    && runtime.is_draft()
                {
                    runtime.error = Some(format!("{error} Choose another account, or send again."));
                }
                restorable.failure = Some(error);
                return Task::none();
            }
        };
        let restorable = self
            .chat_ui
            .restorable_accounts
            .remove(&card)
            .expect("checked above");
        self.chat_ui.removed_accounts.remove(&card);
        self.chat_ui.failed_moves.remove(&card);
        let email = restored
            .registry
            .find(restorable.key)
            .and_then(|account| account.email.as_deref())
            .map(|email| self.account_ui.display_address(email).into_owned());
        self.account_ui.set_registry(restored.registry);
        let Some(CardKind::Chat(source)) = self.card_state(card).map(|state| &state.kind) else {
            return Task::none();
        };
        let session = source.clone();
        let name =
            email.unwrap_or_else(|| format!("The {} account", session.launch.provider.label()));
        let notice = match restored.restored {
            account::registry::Restored::Archived { .. } => format!(
                "{name} was restored and archived, because another account uses the same login."
            ),
            _ => format!("{name} was restored."),
        };
        self.status = Some(
            TransientNotice::success(Raised::Asked, notice).with_key(NoticeKey::ChatAttach(card)),
        );
        if self.window_exit.update_prepared || self.workspace_holds_chat_start(card) {
            // Restoring account files is independent. A new provider needs a
            // separate explicit Send or Retry once the writer returns, or the
            // update doesn't go ahead.
            if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card)
                && runtime.is_draft()
            {
                runtime.error = None;
            }
            return Task::none();
        }
        // A draft has no conversation to reopen: the refusal answered its
        // first send, whose message is back in the composer. Sending it again
        // finishes what the reader asked for - if it is still what they
        // asked, on the account that was restored.
        if session.launch.session_id.is_none() {
            let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) else {
                return Task::none();
            };
            if !runtime.is_draft() {
                return Task::none();
            }
            runtime.error = None;
            if restorable.resend.is_none() || restorable.resend != Resend::of(runtime) {
                return Task::none();
            }
            let target = runtime.target;
            return self.handle_chat_ui(Action::Submit(target, PromptMode::Send));
        }
        let intent = self.chat_retry_intent(card, &session);
        self.start_chat(card, session, intent, None, false)
    }

    pub(super) fn recover_chat_account(&mut self, card: CardId, id: AccountId) -> Task<Message> {
        self.change_chat_account(card, id, true, None)
    }

    // For an existing Antigravity chat this finds the account a new chat
    // could use. Antigravity cannot move the existing conversation there.
    pub(super) fn automatic_chat_source(
        &self,
        target: Target,
        mode: PromptMode,
    ) -> Option<(Account, &Runtime)> {
        if mode != PromptMode::Send || self.chat_start_pending(target.card) {
            return None;
        }
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&target.card) else {
            return None;
        };
        if runtime.target != target
            || runtime.is_draft() && !runtime.choosing()
            || runtime.choosing_attachments()
            || runtime.attachment_inserts.count() > 0
            || runtime.composer.text().trim().is_empty() && runtime.attachments.is_empty()
            || self.chat_holds_account(runtime)
            || runtime.starts_where_shown()
            || !runtime.is_draft()
                && slash_invocation(&runtime.composer.text(), &runtime.snapshot).is_some()
            || runtime.is_draft()
                && (self.draft_routes_through_daemon(target)
                    || names_skill(&runtime.composer.text(), &runtime.snapshot.skills))
        {
            return None;
        }
        if !runtime.is_draft() && (!runtime.rests_between_turns() || !runtime.followups.is_empty())
        {
            return None;
        }
        let id = self.chat_account(
            runtime.session.launch.provider,
            &runtime.session.launch.recipe,
        )?;
        let current = self.known_account(&id)?;
        // With nowhere to go the message is the provider's to answer.
        if !self.another_account(&current) {
            return None;
        }
        self.account_is_out(runtime, &current)
            .then_some((current, runtime))
    }

    /// Whether `current`, which `runtime`'s conversation is on, has no usage
    /// left as far as is known now, so that a message sent there leaves it.
    fn account_is_out(&self, runtime: &Runtime, current: &Account) -> bool {
        // A chat that can't move leaves with its provider whether the model
        // chosen now has quota: Antigravity counts some models' apart.
        let moves = runtime.is_draft() || runtime.session.launch.provider != Provider::Antigravity;
        moves && runtime.reported_account_limit()
            || self.routing_account_blocked_since(current, runtime.signed_in_at)
    }

    /// Where `runtime`'s conversation can go on while its account is out.
    pub(super) fn limit_ways(&self, runtime: &Runtime) -> limit_wait::Ways {
        if !runtime.failure_ui.active_account_limit() && !runtime.limit_wait_shown() {
            return limit_wait::Ways::default();
        }
        limit_wait::Ways {
            next_message_moves: !runtime.is_draft()
                && self
                    .account_taken_over(runtime)
                    // Its limit may have lifted, or be one model's.
                    .is_some_and(|current| self.account_is_out(runtime, &current)),
            another_account: self
                .chat_account(
                    runtime.session.launch.provider,
                    &runtime.session.launch.recipe,
                )
                .and_then(|id| self.known_account(&id))
                .is_some_and(|current| self.another_account(&current)),
            offer: self.accounts_to_continue_on(runtime),
        }
    }

    /// The account `runtime`'s conversation is on, where another one has room
    /// and takes the next message once this one is out.
    fn account_taken_over(&self, runtime: &Runtime) -> Option<Account> {
        if self.card_device(runtime.target.card) != crate::device::DeviceKey::Primary {
            return None;
        }
        self.account_to_leave(runtime).filter(|current| {
            self.available_routing_account(
                current,
                self.chat_account_limited_to(runtime).as_ref(),
                runtime.chosen_model().id,
            )
            .is_some()
        })
    }

    /// Whether work in the pane goes on by itself on another account once its
    /// own takes no more. An agent in a terminal stays on the account it was
    /// started on.
    pub(in crate::app) fn another_account_takes_over(&self, card: CardId) -> bool {
        matches!(
            self.cards.get(&card),
            Some(CardRuntime::Chat(runtime)) if self.account_taken_over(runtime).is_some()
        )
    }

    /// The account `runtime`'s conversation leaves with its next message once
    /// that one is out. `None` where it stays, or has nowhere to go.
    pub(super) fn account_to_leave(&self, runtime: &Runtime) -> Option<Account> {
        if self.chat_holds_account(runtime) {
            return None;
        }
        let launch = &runtime.session.launch;
        // An Antigravity chat can't change accounts.
        if launch.provider == Provider::Antigravity {
            return None;
        }
        self.chat_account(launch.provider, &launch.recipe)
            .and_then(|id| self.known_account(&id))
            .filter(|current| self.another_account(current))
    }

    /// Whether what waits here for usage goes on another account by itself:
    /// the daemon left the conversation where it is, as it does where the
    /// limit refused the person's own message before any work, and an account
    /// it may use has room.
    pub(super) fn queue_leaves_spent_account(&self, target: Target) -> bool {
        /// The daemon takes no longer to begin a move of its own, which
        /// finishes the stopped turn first. It gives background commands
        /// three minutes.
        const DAEMON_MOVES_MS: u64 = 4 * 60 * 1000;
        let Some(runtime) = self.chat_runtime(target) else {
            return false;
        };
        let now = runtime.source_now_ms().unwrap_or_default();
        // An Antigravity chat can't change accounts.
        runtime.session.launch.provider != Provider::Antigravity
            && runtime.can_send_now()
            && runtime.commands.is_idle()
            && runtime.send_now_skips_usage()
            && runtime.limit_wait.left_alone()
            && runtime
                .snapshot
                .finished_at
                .is_some_and(|at| now.saturating_sub(at) >= DAEMON_MOVES_MS)
            && runtime.queue_submit_refusal().is_none()
            && account_switch_hold(&runtime.snapshot).is_none()
            && self.account_to_leave(runtime).is_some_and(|current| {
                self.available_routing_account(
                    &current,
                    self.chat_account_limited_to(runtime).as_ref(),
                    runtime.chosen_model().id,
                )
                .is_some()
            })
    }

    /// Send now on messages that wait here for usage. They go as one written
    /// in the composer would: on another account with room where the
    /// conversation may leave its own. While none has room they keep waiting.
    pub(super) fn send_queue_before_usage(&mut self, target: Target) -> Task<Message> {
        if self.chat_submit_blocked(&Action::Submit(target, PromptMode::Send)) {
            return Task::none();
        }
        let Some(runtime) = self.chat_runtime(target) else {
            return Task::none();
        };
        if !runtime.commands.is_idle() || self.chat_ui.routing_sends.contains_key(&target) {
            return Task::none();
        }
        // One picked for the next message needs no usage found for it.
        if runtime.next_account.is_some() {
            return self.dispatch_queued(target);
        }
        let current = self.account_to_leave(runtime);
        let mut refresh = Task::none();
        let refusal = if let Some(refusal) = runtime.queue_submit_refusal() {
            Some(refusal.to_owned())
        } else if let Some(current) = current {
            let only = self.chat_account_limited_to(runtime);
            let model = runtime.chosen_model().id.map(str::to_owned);
            if self
                .available_routing_account(&current, only.as_ref(), model.as_deref())
                .is_some()
            {
                account_switch_hold(&runtime.snapshot)
            } else {
                let note = self.no_alternate_note(&current, only.as_ref(), model.as_deref());
                let (checking, probes) = self.refresh_routing_accounts(&current, only.as_ref());
                refresh = probes;
                Some(if checking.is_empty() {
                    note.to_owned()
                } else {
                    "Checking usage on other accounts. Press Send now again in a moment.".to_owned()
                })
            }
        } else {
            None
        };
        if let Some(refusal) = refusal {
            if let Some(runtime) = self.chat_runtime_mut(target) {
                runtime.note_attempt(refusal);
            }
            return refresh;
        }
        self.submit_queue(target)
    }

    /// Sends what waits here from the composer, which chooses the account and
    /// keeps the text should it be refused.
    pub(super) fn submit_queue(&mut self, target: Target) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        runtime.restore_followups();
        self.handle_chat_ui(Action::Submit(target, PromptMode::Send))
    }

    /// Reads the account of a conversation whose sign-in was just found to
    /// work again, where it still reads as signed out: the sign-in was made
    /// somewhere this window doesn't see.
    pub(super) fn reread_mended_account(&mut self, target: Target) -> Task<Message> {
        let Some(id) = self.chat_runtime(target).and_then(|runtime| {
            let launch = &runtime.session.launch;
            self.chat_account(launch.provider, &launch.recipe)
        }) else {
            return Task::none();
        };
        self.reread_signed_out_account(&id)
    }

    /// Reads the other accounts again where none is known to have room, for
    /// what the conversation does next or what the person can choose for it.
    pub(super) fn refresh_alternates(&mut self, target: Target) -> Task<Message> {
        let Some(runtime) = self.chat_runtime(target) else {
            return Task::none();
        };
        let signed_out = runtime.auth_error().is_some();
        if !runtime.reported_account_limit() && !signed_out {
            return Task::none();
        }
        let launch = &runtime.session.launch;
        let Some(current) = self
            .chat_account(launch.provider, &launch.recipe)
            .and_then(|id| self.known_account(&id))
        else {
            return Task::none();
        };
        // The person can leave an account that is signed out for any other,
        // whichever one its project has chosen.
        let only = self
            .chat_account_limited_to(runtime)
            .filter(|_| !signed_out);
        if self
            .available_routing_account(&current, only.as_ref(), runtime.chosen_model().id)
            .is_some()
        {
            return Task::none();
        }
        self.refresh_routing_accounts(&current, only.as_ref()).1
    }

    pub(super) fn automatic_chat_account(
        &self,
        target: Target,
        mode: PromptMode,
    ) -> Option<(Account, u64)> {
        let (current, runtime) = self.automatic_chat_source(target, mode)?;
        let only = self.chat_account_limited_to(runtime);
        let alternate =
            self.available_routing_account(&current, only.as_ref(), runtime.chosen_model().id)?;
        Some((alternate, runtime.revision))
    }

    pub(super) fn wait_for_routing_usage(
        &mut self,
        target: Target,
        mode: PromptMode,
    ) -> Option<Task<Message>> {
        if self.chat_ui.routing_sends.contains_key(&target) {
            return Some(Task::none());
        }
        let (current, runtime) = self.automatic_chat_source(target, mode)?;
        let only = self.chat_account_limited_to(runtime);
        if self
            .available_routing_account(&current, only.as_ref(), runtime.chosen_model().id)
            .is_some()
        {
            return None;
        }
        let mut waiting = RoutingSend {
            receipt: Arc::new(()),
            remaining: BTreeSet::new(),
            confirmed: BTreeSet::new(),
            deadline: Instant::now() + account::probe::ROUTING_TIMEOUT,
            priority_deadline: None,
            source: current.clone(),
            revision: runtime.revision,
            turn_generation: runtime.snapshot.turn_generation,
            launch: runtime.session.launch.clone(),
            settings: SendSettings::shown(runtime),
        };
        let (remaining, refresh) = self.refresh_routing_accounts(&current, only.as_ref());
        if remaining.is_empty() {
            return None;
        }
        waiting.remaining = remaining;
        let receipt = waiting.receipt.clone();
        let deadline = waiting.deadline;
        self.chat_ui.routing_sends.insert(target, waiting);
        self.note_send_waits(target.card, true);
        Some(Task::batch([
            refresh,
            cosmic::task::future(async move {
                tokio::time::sleep_until(deadline.into()).await;
                Message::ChatUi(Action::RoutingUsageTimedOut(target, receipt))
            }),
        ]))
    }

    pub(in crate::app) fn routing_probe_finished(&mut self, account: &AccountId) -> Task<Message> {
        if self.chat_ui.routing_sends.is_empty() {
            return Task::none();
        }
        // Account state has been updated, but the timeout can run before
        // RoutingUsageReady. Record which answers made the deadline here.
        let now = Instant::now();
        let available = self
            .known_account(account)
            .is_some_and(|candidate| self.routing_account_available(&candidate));
        Task::batch(
            self.chat_ui
                .routing_sends
                .iter_mut()
                .filter_map(|(target, send)| {
                    send.remaining.remove(account).then(|| {
                        if now < send.deadline && available {
                            send.confirmed.insert(account.clone());
                        }
                        cosmic::task::message(Message::ChatUi(Action::RoutingUsageReady(
                            *target,
                            send.receipt.clone(),
                        )))
                    })
                }),
        )
    }

    pub(super) fn finish_routing_usage(
        &mut self,
        target: Target,
        receipt: Arc<()>,
        timed_out: bool,
    ) -> Task<Message> {
        let Some(send) = self.chat_ui.routing_sends.get(&target) else {
            return Task::none();
        };
        if !Arc::ptr_eq(&receipt, &send.receipt) {
            return Task::none();
        }
        let now = Instant::now();
        let expired = timed_out || now >= send.deadline;
        let only = self
            .chat_runtime(target)
            .and_then(|runtime| self.chat_account_limited_to(runtime));
        let alternate = self.routing_alternate_in_order(
            &send.source,
            only.as_ref(),
            send.settings.model.as_deref(),
            &send.remaining,
            expired.then_some(&send.confirmed),
        );
        let source_refilled = self.routing_account_available(&send.source)
            && self
                .chat_runtime(target)
                .is_some_and(|runtime| !runtime.reported_account_limit());
        if !expired && !send.remaining.is_empty() && !source_refilled {
            let Some((_, earlier_pending)) = &alternate else {
                return Task::none();
            };
            if *earlier_pending {
                // The grace is shared across replies. A second healthy
                // reply cannot give an earlier, stalled probe more time.
                if let Some(deadline) = send.priority_deadline {
                    if now < deadline {
                        return Task::none();
                    }
                } else {
                    let deadline = (now + ROUTING_PRIORITY_GRACE).min(send.deadline);
                    self.chat_ui
                        .routing_sends
                        .get_mut(&target)
                        .expect("matching send")
                        .priority_deadline = Some(deadline);
                    return cosmic::task::future(async move {
                        tokio::time::sleep_until(deadline.into()).await;
                        Message::ChatUi(Action::RoutingUsageReady(target, receipt))
                    });
                }
            }
        }
        let timed_out = expired && alternate.is_none() && !source_refilled;
        let send = self
            .chat_ui
            .routing_sends
            .remove(&target)
            .expect("matching send");
        self.note_send_waits(target.card, false);
        // Only this generation of the visible chat surface can send. A
        // device switch opens another window process with its own target.
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&target.card) else {
            return Task::none();
        };
        if runtime.target != target
            || runtime.revision != send.revision
            || runtime.snapshot.turn_generation != send.turn_generation
        {
            // Such as one the daemon moved to another account meanwhile.
            let target = runtime.target;
            if !runtime.composer_has_draft() {
                return Task::none();
            }
            return self.decline_send(
                target,
                SendRefusal::StaleComposer,
                "The chat changed while checking usage. Your message is kept. Press Send again.",
            );
        }
        if runtime.chosen_permission_mode() != send.settings.permission_mode.as_deref() {
            return self.decline_send(
                target,
                SendRefusal::PermissionModeChanged,
                "The permissions changed while checking usage. Review them and send again.",
            );
        }
        let model = runtime.chosen_model();
        if runtime.session.launch != send.launch
            || model.id != send.settings.model.as_deref()
            || model.reasoning != send.settings.reasoning.as_deref()
        {
            return self.decline_send(
                target,
                SendRefusal::StaleComposer,
                "The launch settings changed while checking usage. Review them and send again.",
            );
        }
        if timed_out {
            return self.decline_send(
                target,
                SendRefusal::AccountUnavailable,
                "The usage check timed out. Your message is kept.",
            );
        }
        if self.window_exit.update_prepared {
            return self.decline_send(
                target,
                SendRefusal::UpdatePrepared,
                "An update is being prepared. Your message is kept; send it again afterwards.",
            );
        }
        if self.modal_holds_sends() {
            return self.decline_send(target, SendRefusal::DialogOpen, DIALOG_OPEN_REFUSAL);
        }
        let mode = PromptMode::Send;
        if self.chat_submit_blocked(&Action::Submit(target, mode)) || self.refuse_send(target) {
            return Task::none();
        }
        if self.shared_views.reopening.is_some() || self.chat_has_reopening_attachment(target.card)
        {
            return self.decline_send(target, SendRefusal::WorkspaceReopening, WORKSPACE_REFUSAL);
        }
        let Some((_, runtime)) = self
            .automatic_chat_source(target, mode)
            .filter(|(current, _)| *current == send.source)
        else {
            return self.decline_send(
                target,
                SendRefusal::AccountUnavailable,
                if source_refilled {
                    "The original account has usage available again. Your message is kept. Press Send to use that account."
                } else {
                    "The chat can no longer switch accounts. Your message is kept. Review the account and press Send again."
                },
            );
        };
        let Some((account, _)) = alternate else {
            let note =
                self.no_alternate_note(&send.source, only.as_ref(), send.settings.model.as_deref());
            return self.decline_send(target, SendRefusal::AccountUnavailable, note);
        };
        self.send_on_automatic_account(target, account, runtime.revision, mode)
    }

    pub(super) fn send_on_automatic_account(
        &mut self,
        target: Target,
        account: Account,
        revision: u64,
        mode: PromptMode,
    ) -> Task<Message> {
        self.send_on_account(target, account, revision, mode, false)
    }

    /// As [`Self::send_on_automatic_account`], where `chosen` says the person
    /// picked the account.
    pub(super) fn send_on_account(
        &mut self,
        target: Target,
        account: Account,
        revision: u64,
        mode: PromptMode,
        chosen: bool,
    ) -> Task<Message> {
        if self.chat_runtime(target).is_some_and(Runtime::is_draft) {
            let held_for_update = self.chat_held_for_update(target);
            if let Some(runtime) = self.chat_card_runtime_mut(target) {
                runtime.update_holds = held_for_update;
                runtime.clear_stop_on_return();
            }
            return self.start_chat_draft_for_account(target, Some(account));
        }
        if account.provider == Provider::Antigravity {
            return self.decline_send(
                target,
                SendRefusal::AccountUnavailable,
                ANTIGRAVITY_NEW_CHAT_NOTE,
            );
        }
        // The daemon closes the source before switching. A finished turn can
        // still own a subagent that would make that close unsafe.
        let Some(runtime) = self.chat_card_runtime_mut(target) else {
            return Task::none();
        };
        if let Some(refusal) = account_switch_hold(&runtime.snapshot) {
            return self.decline_send(target, SendRefusal::AccountUnavailable, refusal);
        }
        runtime.clear_stop_on_return();
        let send = AutomaticSend {
            revision,
            mode,
            queue: false,
            settings: SendSettings::shown(runtime),
            cancel: SwitchCancel::default(),
            cancelled: None,
        };
        self.change_chat_account(target.card, account.id(), chosen, Some(send))
    }

    /// Starts a draft's conversation on the account the daemon chooses for
    /// it: the reader's default unless it is out, or else by capacity, given
    /// every conversation it hosts and the launches reserved on each
    /// account. The daemon reserves that account for the conversation until
    /// it is hosted, so drafts sent together spread out instead of all
    /// starting on the account that looked emptiest. One that names a skill
    /// goes only where that skill is the same. One whose permissions aren't
    /// known may stay on the account it shows; see
    /// [`Runtime::stays_with_unknown_permissions`]. Drafts pinned to an account,
    /// in a pane on another device than the window's or with only one account
    /// to choose from start as they are.
    pub(super) fn route_chat_draft(&mut self, target: Target) -> Task<Message> {
        if self.chat_ui.capacity_routes.contains_key(&target) {
            return Task::none();
        }
        let Some(runtime) = self.chat_card_runtime_mut(target) else {
            // A draft that isn't shown, such as a parked one, says why it
            // can't start where a Send would.
            return self.start_chat_draft_as(target, None, false, TerminalId::new());
        };
        let chat = *runtime.routed_chat.get_or_insert_with(TerminalId::new);
        let Some(request) = self.capacity_route_request(target, chat) else {
            return self.start_routed_draft(target, None, false, chat);
        };
        let Some(runtime) = self.chat_runtime(target) else {
            return Task::none();
        };
        let receipt = Arc::new(());
        let cancel = RouteCancel::default();
        let route = CapacityRoute {
            receipt: receipt.clone(),
            chat,
            revision: runtime.revision,
            launch: runtime.session.launch.clone(),
            settings: SendSettings::shown(runtime),
            skills: runtime.snapshot.skills.clone(),
            cancel: cancel.clone(),
        };
        let elsewhere = self.permissions_elsewhere(runtime);
        let skilled = self.skilled_draft(runtime);
        let shown = request.preferred.clone();
        self.chat_ui.capacity_routes.insert(target, route);
        let own = shown.clone();
        self.note_send_waits(target.card, true);
        cosmic::task::future(async move {
            let outcome = tokio::task::spawn_blocking(move || {
                use crate::control::ControlError;
                use crate::terminal_ipc::ProtocolErrorCode;

                if cancel.is_cancelled() {
                    return CapacityRouteOutcome::Fallback;
                }
                // Never start a daemon merely to route, here or on the
                // window's device; starting the draft starts one, on the
                // account it would have used anyway.
                let socket = match crate::terminal::existing_daemon_socket_path() {
                    Ok(socket) => socket,
                    Err(error) => {
                        tracing::warn!(%error, "couldn't route a new chat's account; starting on its own");
                        return CapacityRouteOutcome::Fallback;
                    }
                };
                let stream = match std::os::unix::net::UnixStream::connect(&socket) {
                    Ok(stream) => stream,
                    Err(error) => {
                        tracing::warn!(%error, "couldn't route a new chat's account; starting on its own");
                        return CapacityRouteOutcome::Fallback;
                    }
                };
                let Ok(clone) = stream.try_clone() else {
                    return CapacityRouteOutcome::Fallback;
                };
                if !cancel.attach(clone) {
                    return CapacityRouteOutcome::Fallback;
                }
                let result = crate::control::ControlClient::from_stream(stream)
                    .and_then(|mut client| client.chat_account_route(request));
                match result {
                    Ok(Some(reply)) => {
                        let moved =
                            skilled.filter(|_| reply.account != shown && !cancel.is_cancelled());
                        if moved.is_some_and(|draft| !draft.keeps_its_skills_on(&reply.account)) {
                            CapacityRouteOutcome::LacksSkill
                        } else {
                            CapacityRouteOutcome::Routed(reply)
                        }
                    }
                    Ok(None) => CapacityRouteOutcome::Unsupported,
                    Err(ControlError::Remote {
                        code: ProtocolErrorCode::NotAdmitted,
                        message,
                        ..
                    }) => CapacityRouteOutcome::Refused {
                        refusal: SendRefusal::AccountUnavailable,
                        note: message,
                    },
                    Err(ControlError::Remote {
                        code: ProtocolErrorCode::DaemonShutdownCommitted,
                        message,
                        ..
                    }) => CapacityRouteOutcome::Refused {
                        refusal: SendRefusal::ConversationUnavailable,
                        note: message,
                    },
                    Err(error) => {
                        if !cancel.is_cancelled() {
                            tracing::warn!(%error, "couldn't route a new chat's account; starting on its own");
                        }
                        CapacityRouteOutcome::Fallback
                    }
                }
            })
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "couldn't route a new chat's account; starting on its own");
                CapacityRouteOutcome::Fallback
            });
            let outcome = match (outcome, elsewhere) {
                (CapacityRouteOutcome::Routed(reply), Some(draft)) if reply.account != own => {
                    tokio::task::spawn_blocking(move || {
                        if draft.kept_on(&reply.account) {
                            CapacityRouteOutcome::Routed(reply)
                        } else {
                            CapacityRouteOutcome::OtherPermissions
                        }
                    })
                    .await
                    .unwrap_or(CapacityRouteOutcome::OtherPermissions)
                }
                (outcome, _) => outcome,
            };
            Message::ChatUi(Action::CapacityRouted(target, receipt, outcome))
        })
    }

    /// What tells whether another account can start `runtime`'s draft with the
    /// permissions it shows, or `None` where it shows none or they were chosen
    /// for it, and so go with it.
    pub(super) fn permissions_elsewhere(&self, runtime: &Runtime) -> Option<PermissionsElsewhere> {
        let launch = &runtime.session.launch;
        let recipe = &launch.recipe;
        let shown = runtime.chosen_permission_mode()?;
        if launch.provider != Provider::Codex
            || recipe.environment.contains_key(REMEMBERED_DRAFT_PERMISSION)
            || recipe_permission_mode(recipe, launch.provider) != PermissionPreview::ReadConfig
        {
            return None;
        }
        Some(PermissionsElsewhere {
            shown: shown.to_owned(),
            launches: self
                .listed_accounts(launch.provider)
                .filter_map(|account| {
                    let mut launch = launch.clone();
                    bind_chat_account(&mut launch.recipe, account).ok()?;
                    Some((account.id(), launch))
                })
                .collect(),
        })
    }

    /// What tells whether an account has the skills `runtime`'s draft names,
    /// or `None` where it names none.
    fn skilled_draft(&self, runtime: &Runtime) -> Option<SkilledDraft> {
        let text = runtime.composer.text();
        let skills = &runtime.snapshot.skills;
        if !names_skill(&text, skills) {
            return None;
        }
        let launch = &runtime.session.launch;
        Some(SkilledDraft {
            text,
            skills: skills.clone(),
            shown: launch.clone(),
            launches: self
                .listed_accounts(launch.provider)
                .filter_map(|account| {
                    let mut launch = launch.clone();
                    bind_chat_account(&mut launch.recipe, account).ok()?;
                    Some((account.id(), launch))
                })
                .collect(),
        })
    }

    /// Whether `target` is a draft whose account choice and reservation belong
    /// to the window's daemon, its device's in a device window
    /// (`chat.account_route.v1`), rather than window-side routing.
    pub(super) fn draft_routes_through_daemon(&self, target: Target) -> bool {
        let Some(runtime) = self.chat_runtime(target) else {
            return false;
        };
        if !runtime.is_draft() {
            return false;
        }
        let launch = &runtime.session.launch;
        let provider = launch.provider;
        if runtime.starts_where_shown()
            || !self.routes_new_chat(provider, &launch.recipe)
            || self.card_device(target.card) != crate::device::DeviceKey::Primary
        {
            return false;
        }
        // Where a project has an account of its own, only that one is left to
        // go to, which the window finds by itself.
        self.account_held_by(provider, &launch.recipe).is_none()
    }

    /// Whether `runtime`'s conversation stays on its account while that
    /// account is out.
    pub(super) fn chat_holds_account(&self, runtime: &Runtime) -> bool {
        let launch = &runtime.session.launch;
        self.account_reach(launch.provider, &launch.recipe) == Reach::Stays
    }

    /// The one account `runtime`'s conversation can go to once its own is
    /// out, where someone chose it for the project.
    pub(super) fn chat_account_limited_to(&self, runtime: &Runtime) -> Option<AccountId> {
        let launch = &runtime.session.launch;
        match self.account_reach(launch.provider, &launch.recipe) {
            Reach::Only(account) => Some(account.id()),
            Reach::Stays | Reach::Anywhere => None,
        }
    }

    /// Whether `target`'s draft may still start on `account` after off-thread
    /// permission checks settle. Daemon-routed drafts trust the daemon's
    /// routing choice (which may have refreshed a stale alternate the window
    /// hasn't re-read yet) while nothing holds them to the account they show
    /// and `account` is still the same listed alternate (including home path)
    /// for the same provider.
    pub(super) fn can_start_routed_draft_on(&self, target: Target, account: &Account) -> bool {
        if self.draft_routes_through_daemon(target) {
            let Some(runtime) = self.chat_runtime(target) else {
                return false;
            };
            let launch = &runtime.session.launch;
            let current = self.chat_account(launch.provider, &launch.recipe);
            return runtime.choosing()
                && !runtime.choosing_attachments()
                && current.as_ref() != Some(&account.id())
                && account.provider == launch.provider
                && self.routing_account_listed(account);
        }
        self.automatic_chat_source(target, PromptMode::Send)
            .is_some_and(|(source, runtime)| source.id() != account.id() && runtime.is_draft())
            && self.routing_account_available(account)
    }

    /// Whether `target`'s draft starts on the account it shows when the one
    /// chosen for it can't keep its permissions. Once its own account is out,
    /// its message is kept instead.
    pub(super) fn draft_can_stay(&self, target: Target) -> bool {
        self.chat_runtime(target).is_some_and(|runtime| {
            let launch = &runtime.session.launch;
            runtime.prefers_shown_account()
                && !self
                    .chat_account(launch.provider, &launch.recipe)
                    .and_then(|shown| self.known_account(&shown))
                    .is_some_and(|shown| self.routing_account_blocked(&shown))
        })
    }

    /// What to ask the daemon to route `target`'s draft by, or `None` when
    /// the draft starts on the account it shows.
    fn capacity_route_request(
        &self,
        target: Target,
        chat: TerminalId,
    ) -> Option<crate::terminal_ipc::named::ChatAccountRoute> {
        if !self.draft_routes_through_daemon(target) {
            return None;
        }
        let runtime = self.chat_runtime(target)?;
        let launch = &runtime.session.launch;
        let provider = launch.provider;
        let directory = &launch.recipe.working_directory;
        let preferred = self.chat_account(provider, &launch.recipe)?;
        if runtime.stays_with_unknown_permissions()
            && !self
                .known_account(&preferred)
                .is_some_and(|account| self.routing_account_blocked(&account))
        {
            return None;
        }
        let model = runtime.chosen_model();
        Some(crate::terminal_ipc::named::ChatAccountRoute {
            chat,
            provider,
            repository: self
                .project_for_directory(directory)
                .map(|(_, _, repository)| repository.to_path_buf()),
            preferred,
            model: model.id.map(str::to_owned),
            reasoning_effort: model.reasoning.map(str::to_owned),
        })
    }

    /// Starts the draft whose account the daemon routed, on that account,
    /// unless what is sent changed while it chose.
    pub(super) fn finish_capacity_route(
        &mut self,
        target: Target,
        receipt: Arc<()>,
        outcome: CapacityRouteOutcome,
    ) -> Task<Message> {
        if !self
            .chat_ui
            .capacity_routes
            .get(&target)
            .is_some_and(|route| Arc::ptr_eq(&route.receipt, &receipt))
        {
            return Task::none();
        }
        let route = self
            .chat_ui
            .capacity_routes
            .remove(&target)
            .expect("matching route");
        self.note_send_waits(target.card, false);
        let Some(runtime) = self.chat_runtime(target) else {
            return Task::none();
        };
        if !runtime.is_draft() {
            return Task::none();
        }
        if runtime.chosen_permission_mode() != route.settings.permission_mode.as_deref() {
            return self.decline_send(
                target,
                SendRefusal::PermissionModeChanged,
                "The permissions changed while choosing its account. Review them and send again.",
            );
        }
        let model = runtime.chosen_model();
        if runtime.session.launch != route.launch
            || model.id != route.settings.model.as_deref()
            || model.reasoning != route.settings.reasoning.as_deref()
        {
            return self.decline_send(
                target,
                SendRefusal::StaleComposer,
                "The launch settings changed while choosing its account. Review them and send again.",
            );
        }
        if runtime.revision != route.revision {
            return self.decline_send(
                target,
                SendRefusal::StaleComposer,
                "The draft changed while choosing its account. Review it and send again.",
            );
        }
        // What a Send checks before it starts, which may have changed
        // while the daemon chose.
        if self.window_exit.update_prepared {
            return self.decline_send(
                target,
                SendRefusal::UpdatePrepared,
                "An update is being prepared. Your message is kept; send it again afterwards.",
            );
        }
        if self.modal_holds_sends() {
            return self.decline_send(target, SendRefusal::DialogOpen, DIALOG_OPEN_REFUSAL);
        }
        if self.chat_submit_blocked(&Action::Submit(target, PromptMode::Send))
            || self.refuse_send(target)
        {
            return Task::none();
        }
        if self.shared_views.reopening.is_some() || self.chat_has_reopening_attachment(target.card)
        {
            return self.decline_send(target, SendRefusal::WorkspaceReopening, WORKSPACE_REFUSAL);
        }
        let current = self.chat_account(route.launch.provider, &route.launch.recipe);
        let shown_out = current
            .as_ref()
            .and_then(|id| self.known_account(id))
            .filter(|account| self.routing_account_blocked(account));
        let permissions_read = matches!(outcome, CapacityRouteOutcome::Routed(_));
        let account = match outcome {
            CapacityRouteOutcome::Refused { refusal, note } => {
                return self.decline_send(target, refusal, note);
            }
            CapacityRouteOutcome::LacksSkill => {
                if shown_out.is_some() {
                    return self.decline_send(
                        target,
                        SendRefusal::AccountUnavailable,
                        "The account with usage left doesn't have the same skill. Choose an account, or remove the skill, and send again.",
                    );
                }
                None
            }
            CapacityRouteOutcome::Fallback => {
                if let Some(account) = shown_out {
                    return self.decline_blocked_draft(target, &account);
                }
                None
            }
            CapacityRouteOutcome::Unsupported => match shown_out {
                Some(shown) => {
                    // The window reads no other account's skills, so a draft
                    // that names one stays where they were read.
                    let alternate = self
                        .chat_runtime(target)
                        .filter(|runtime| {
                            crate::device::is_remote()
                                && !names_skill(&runtime.composer.text(), &runtime.snapshot.skills)
                        })
                        .and_then(|runtime| {
                            self.available_routing_account(&shown, None, runtime.chosen_model().id)
                        });
                    if alternate.is_none() {
                        // Another account may only lack a recent reading, so
                        // read them for the next Send.
                        let (_, refresh) = self.refresh_routing_accounts(&shown, None);
                        let kept = self.decline_blocked_draft(target, &shown);
                        return Task::batch([refresh, kept]);
                    }
                    alternate
                }
                None => None,
            },
            CapacityRouteOutcome::Routed(routed) => {
                // The account shown may have usage again since it was asked.
                let stays = shown_out.is_none()
                    && self
                        .chat_runtime(target)
                        .is_some_and(Runtime::stays_with_unknown_permissions);
                if current.as_ref() == Some(&routed.account) {
                    None
                } else if !self.draft_routes_through_daemon(target) {
                    return self.decline_send(
                        target,
                        SendRefusal::AccountUnavailable,
                        "The account settings changed while choosing its account. Review them and send again.",
                    );
                } else if stays {
                    None
                } else {
                    let Some(account) =
                        self.listed_provider_account(route.launch.provider, &routed.account)
                    else {
                        return self.decline_send(
                            target,
                            SendRefusal::AccountUnavailable,
                            "The chosen account is no longer available. Review it and send again.",
                        );
                    };
                    // The account was checked for the skills listed when the
                    // draft was sent; its own may have loaded since.
                    if self.chat_runtime(target).is_some_and(|runtime| {
                        !same_skills(
                            &runtime.composer.text(),
                            &route.skills,
                            &runtime.snapshot.skills,
                        )
                    }) {
                        return self.decline_send(
                            target,
                            SendRefusal::StaleComposer,
                            "The skills this message names changed while choosing its account. Send it again.",
                        );
                    }
                    Some(account)
                }
            }
            CapacityRouteOutcome::OtherPermissions => {
                if shown_out.is_some() {
                    return self.decline_send(
                        target,
                        SendRefusal::PermissionModeChanged,
                        "The account with usage left may start with other permissions. Choose this chat's permissions and send again.",
                    );
                }
                None
            }
        };
        let held_for_update = self.chat_held_for_update(target);
        if let Some(runtime) = self.chat_card_runtime_mut(target) {
            runtime.update_holds = held_for_update;
        }
        self.start_routed_draft(target, account, permissions_read, route.chat)
    }

    /// Keeps `target`'s message where the account it shows is out and no other
    /// was found.
    fn decline_blocked_draft(&mut self, target: Target, shown: &Account) -> Task<Message> {
        let model = self
            .chat_runtime(target)
            .and_then(|runtime| runtime.chosen_model().id);
        let note = self.no_alternate_note(shown, None, model);
        self.decline_send(target, SendRefusal::AccountUnavailable, note)
    }

    /// Starts `target`'s draft as `chat`. Once a start has begun under that
    /// identity, the next Send needs one of its own, so it routes afresh.
    pub(super) fn start_routed_draft(
        &mut self,
        target: Target,
        account: Option<Account>,
        permissions_read: bool,
        chat: TerminalId,
    ) -> Task<Message> {
        let task = self.start_chat_draft_as(target, account, permissions_read, chat);
        let began = self.chat_ui.phases.contains_key(&target.card)
            || self.chat_ui.draft_checkpoints.contains_key(&target.card);
        if let Some(runtime) = self.chat_card_runtime_mut(target)
            && began
        {
            runtime.routed_chat = None;
        }
        task
    }

    pub(super) fn new_chat_on_available_account(&mut self, target: Target) -> Task<Message> {
        if (self.pane_is_shared(target.card) || self.draft_start_scope(target.card).is_some())
            && self.workspace_write_held()
        {
            self.say_in_chat(
                target.card,
                "A new chat can start once your projects have loaded. Try again then.",
            );
            return Task::none();
        }
        if !self.chat_provider_available(Provider::Antigravity) {
            return Task::none();
        }
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&target.card) else {
            return Task::none();
        };
        if runtime.target != target || runtime.composer_note() != Some(ANTIGRAVITY_NEW_CHAT_NOTE) {
            return Task::none();
        }
        let Some((account, _)) = self
            .automatic_chat_account(target, PromptMode::Send)
            .filter(|_| !runtime.is_draft())
        else {
            if let Some(runtime) = self.chat_card_runtime_mut(target) {
                runtime.note_attempt(
                    "Another Antigravity account isn’t available for this draft right now. Your message is still here.",
                );
            }
            return Task::none();
        };
        if account.provider != Provider::Antigravity {
            return Task::none();
        }
        let directory = runtime.session.launch.recipe.working_directory.clone();
        let draft = runtime.composer.text();
        let attachments = runtime.attachments.clone();
        let model = (
            runtime.snapshot.selected_model.clone(),
            runtime.snapshot.reasoning.clone(),
        );
        let permission_mode = runtime
            .chosen_permission_mode()
            .map(str::to_owned)
            .or_else(|| {
                match recipe_permission_mode(&runtime.session.launch.recipe, account.provider) {
                    PermissionPreview::Known(mode) => mode,
                    PermissionPreview::ReadConfig => None,
                }
            })
            .unwrap_or_else(|| ANTIGRAVITY_ASK.into());
        if let Some(reason) = self.deleting_worktree_reason(&directory) {
            self.say_in_chat(
                target.card,
                format!("{reason} A new chat can't start there."),
            );
            return Task::none();
        }
        let mut session = match fresh_chat_session(
            account.provider,
            TerminalId::new(),
            directory,
            &account,
            true,
        ) {
            Ok(session) => session,
            Err(error) => {
                self.say_in_chat(target.card, error);
                return Task::none();
            }
        };
        if !chat::apply_native_permission_mode(
            &mut session.launch.recipe,
            account.provider,
            &permission_mode,
        ) {
            if let Some(runtime) = self.chat_card_runtime_mut(target) {
                runtime.note_attempt(
                    "The permissions can’t be kept on the other account. Your draft is still here.",
                );
            }
            return Task::none();
        }
        draft_choice::set(&mut session, &model);
        carry_project_unchosen(&runtime.session, &mut session);
        let (card, task) =
            self.insert_chat_card_as(session, Some(target.card), false, None, None, None, false);
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) {
            runtime.replace_draft(text_editor::Content::with_text(&draft));
            runtime.replace_attachments(attachments);
        }
        self.persist();
        task
    }

    /// Moves `card`'s conversation to the account `id`: with the message that
    /// `submit` is about, or as one whose own account was removed. `chosen`
    /// says the person picked the account, so the chat keeps it.
    pub(super) fn change_chat_account(
        &mut self,
        card: CardId,
        id: AccountId,
        chosen: bool,
        submit: Option<AutomaticSend>,
    ) -> Task<Message> {
        if self.chat_retry_blocked(card)
            || (submit.is_none() && !self.chat_ui.removed_accounts.contains(&card))
            || self.chat_start_pending(card)
            || self
                .chat_ui
                .restorable_accounts
                .get(&card)
                .is_some_and(|restorable| restorable.request.is_some())
        {
            return Task::none();
        }
        let Some(CardKind::Chat(source)) = self.card_state(card).map(|state| &state.kind) else {
            return Task::none();
        };
        if source.launch.provider == Provider::Antigravity {
            return Task::none();
        }
        let Some(account) = self
            .known_account(&id)
            .filter(|account| account.provider == source.launch.provider)
        else {
            return Task::none();
        };
        let source = source.clone();
        // A send moves the conversation it was typed in, as it showed there.
        let automatic = match (&submit, self.cards.get(&card)) {
            (None, _) => None,
            (Some(send), Some(CardRuntime::Chat(runtime))) => {
                let Some(original) = runtime.handle().cloned() else {
                    return Task::none();
                };
                Some((original, runtime.snapshot.clone(), send.cancel.clone()))
            }
            (Some(_), _) => return Task::none(),
        };
        let mut replacement = source.account_successor();
        if let Err(error) = bind_chat_account(&mut replacement.launch.recipe, &account) {
            self.say_in_chat(
                card,
                format!("Couldn’t move this chat to that account. {error}"),
            );
            return Task::none();
        }
        use account::routing::Hold;
        if chosen {
            Hold::Pinned.record(&mut replacement.launch.recipe);
        } else if Hold::recorded(&replacement.launch.recipe).is_none() {
            // A conversation from before cagents kept how firmly it holds to
            // its account was free to move because it was on the default. It
            // is no longer, so from here on it says so itself.
            Hold::Preferred.record(&mut replacement.launch.recipe);
        }
        if !chat::is_account_recovery(&source, &replacement) {
            self.say_in_chat(
                card,
                "This chat can’t move to that account while keeping its launch settings.",
            );
            return Task::none();
        }
        // What answered an earlier send, such as a refused switch, no longer
        // describes this attempt, which may take as long to answer.
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) {
            runtime.withdraw_send_answer();
        }
        let target = self.chat_ui.next_target(card);
        self.chat_ui.phases.insert(
            card,
            Phase::Starting(Box::new(Attempt {
                target,
                intent: chat::Intent::Restore,
                session: replacement.clone(),
                disconnect: None,
                upgrade_committed: false,
                upgrade_unsaved: false,
                resume_committed: false,
                shared_attachment: None,
                reopening_admission: None,
                behind: None,
                recovery: Some(AccountRecovery {
                    source: source.clone(),
                    committed: false,
                    submit,
                }),
            })),
        );
        let sender = self.chat_ui.sender.clone();
        let endpoint = self.card_endpoint(card);
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                Self::started_chat(std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                    || {
                        let wake = move |wake| {
                            let _ = sender.try_send((target, wake));
                        };
                        match automatic {
                            Some((original, shown, cancel)) => original.switch_account(
                                endpoint?,
                                source,
                                replacement,
                                &shown,
                                cancel,
                                wake,
                            ),
                            None => {
                                ClientHandle::recover_account(endpoint?, source, replacement, wake)
                            }
                        }
                        .map(Arc::new)
                    },
                )))
            })
            .await
            .map_err(|error| chat::StartFailure::retry(error.to_string()))
            .and_then(|result| result);
            Message::ChatUi(Action::Ready(
                target,
                Ready(Arc::new(Mutex::new(Some(result)))),
            ))
        })
    }

    pub(super) fn automatic_send_after_switch(
        &mut self,
        target: Target,
        send: AutomaticSend,
    ) -> Option<PromptMode> {
        let runtime = self.chat_card_runtime_mut(target)?;
        if !send.queue && runtime.revision != send.revision {
            return None;
        }
        let snapshot = runtime.handle()?.snapshot();
        // The backup can report different effective settings even when
        // account recovery preserved the launch recipe.
        let changed = |shown: Option<String>, current: Option<&str>| {
            shown.is_some_and(|shown| Some(shown.as_str()) != current)
        };
        let review = if changed(
            send.settings.permission_mode,
            snapshot.permission_mode.as_deref(),
        ) {
            "permissions"
        } else if changed(send.settings.model, snapshot.selected_model.as_deref())
            || changed(send.settings.reasoning, snapshot.reasoning.as_deref())
        {
            "model and reasoning effort"
        } else {
            // What waits here goes by itself, now that the chat has moved.
            return (!send.queue).then_some(send.mode);
        };
        if send.queue {
            runtime.hold_queue_from_move(format!(
                "Review the {review} on the new account, then press Send now."
            ));
        } else {
            runtime.note_attempt(format!(
                "Review the {review} on the new account, then press Send again."
            ));
        }
        None
    }

    /// Leaves a conversation whose automatic account switch was never
    /// admitted exactly as it was: still on its own account, with the
    /// message that asked for the switch in its composer. The candidate
    /// never started, so there is nothing to retire and no account to
    /// restore. While still connected, its composer says why the send did
    /// nothing, for as long as the message stays as it is, when the daemon
    /// `refused` it; one that lost its connection during the wait keeps that
    /// reason and its own reconnect instead of advice to send again.
    ///
    /// Where the move was for messages that wait here, they wait on for the
    /// person: asked for again by itself, it would be refused as often.
    pub(super) fn keep_unswitched_conversation(
        &mut self,
        card: CardId,
        queue: bool,
        refused: Option<&chat::StartFailure>,
    ) {
        let card_activity = self.sidebar_state.card_activity(card);
        let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) else {
            return;
        };
        // Wakes for the original connection go unread while a switch is
        // pending, so what happened to it during the wait is read from the
        // connection itself.
        let mut pending_before_disconnect = None;
        if let Some(handle) = runtime.handle().cloned() {
            runtime.refresh();
            if !handle.is_connected() {
                pending_before_disconnect =
                    super::super::decision_inbox::pending_activity_before_disconnect(
                        runtime,
                        card_activity,
                    );
                runtime.set_disconnected(true);
            }
        }
        let disconnected = runtime.disconnected;
        if let Some(failure) = refused
            && !runtime.disconnected
            && !runtime.snapshot.exited
        {
            let picked = runtime
                .next_account
                .as_ref()
                .map(|next| next.label().to_owned());
            let note = match failure.recovery {
                chat::Recovery::Busy => chat::failure::delivery::ACCOUNT_SWITCH_BUSY.to_owned(),
                chat::Recovery::Unresponsive => {
                    chat::failure::delivery::ACCOUNT_SWITCH_UNANSWERED.to_owned()
                }
                chat::Recovery::NotAdmitted => {
                    let reason = if failure.message
                        == crate::workspace_model::WORKSPACE_WRITER_UNAVAILABLE
                    {
                        SWITCH_WAITED_FOR_WORKSPACE
                    } else {
                        &failure.message
                    };
                    match picked {
                        Some(account) => chat::failure::account_move_refused(&account, reason),
                        None => chat::failure::account_switch_refused(reason),
                    }
                }
                _ => chat::failure::delivery::ACCOUNT_SWITCH_UNREACHED.to_owned(),
            };
            if queue {
                runtime.hold_queue_from_move(note);
            } else {
                runtime.note_attempt(note);
                runtime.composer_notes.declined = true;
                runtime.keep_refused_send();
            }
        } else if queue {
            runtime.followups_stopped = true;
        }
        // As a wake read now would have left it.
        let session = runtime.session.clone();
        let target = runtime.target;
        if disconnected {
            self.decision_inbox
                .note_disconnected(session.id, pending_before_disconnect);
        }
        self.commit_chat_session(card, session);
        if disconnected {
            drop(self.give_up_put_off(target));
            self.observe_agent_activity_for_card(card, None);
        } else {
            self.reread_chat_activity(target);
        }
        self.sync_decision_inbox_summary();
    }

    /// Whether `card`'s conversation is moving to another account.
    pub(in crate::app) fn chat_account_move_pending(&self, card: CardId) -> bool {
        matches!(self.chat_ui.phases.get(&card),
            Some(Phase::Starting(attempt)) if attempt.recovery.is_some())
    }

    /// The person takes back the message whose send is waiting for an
    /// automatic account switch. A switch not yet asked of the daemon ends
    /// here, with the conversation and its draft as they were; one the
    /// daemon was asked for ends with its answer, which either withdraws it
    /// or, if it had already gone ahead, keeps the conversation where it
    /// moved without sending.
    pub(super) fn cancel_automatic_send(&mut self, card: CardId) -> Task<Message> {
        self.forget_routing_send(card);
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) {
            runtime.draft_permission.checking_start = None;
        }
        if self.chat_opens_to_page(card) {
            // Only the message is taken back. The chat goes on connecting.
            if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card)
                && let Some(&(Some(attempted), _)) = runtime.idle_resume.as_ref()
            {
                runtime.take_idle_resume(attempted);
            }
            return Task::none();
        }
        if self
            .chat_ui
            .draft_checkpoints
            .get(&card)
            .is_some_and(|pending| pending.automatic_account)
            && matches!(
                self.chat_ui.phases.get(&card),
                Some(Phase::SavingDraft { .. })
            )
        {
            self.chat_ui.phases.remove(&card);
            self.release_draft_start_capture(card);
            return Task::none();
        }
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card)
            && runtime
                .queued
                .as_ref()
                .is_some_and(|queued| queued.automatic_account)
        {
            return self.cancel_queued(runtime.target);
        }
        let Some(Phase::Starting(attempt)) = self.chat_ui.phases.get_mut(&card) else {
            return Task::none();
        };
        let target = attempt.target;
        let Some(send) = attempt
            .recovery
            .as_mut()
            .and_then(|recovery| recovery.submit.as_mut())
            .filter(|send| send.cancelled.is_none())
        else {
            return Task::none();
        };
        let cancelled = send.cancel.cancel();
        send.cancelled = Some(cancelled);
        let queue = send.queue;
        tracing::info!(%card, ?cancelled, "the person cancelled a send waiting for an account switch");
        if cancelled != Cancelled::BeforeAsking {
            return Task::none();
        }
        // Nothing was asked, so nothing will answer that matters: the
        // switch's thread finds the cancel before writing its request.
        self.materialize_replica_snapshot();
        self.chat_ui
            .finish(target, |phase| matches!(phase, Phase::Starting(_)));
        self.keep_unswitched_conversation(card, queue, None);
        Task::none()
    }

    /// Notes whether `card`'s message waits for an account, and tells the
    /// daemon, so it asks the conversation nothing ahead of it.
    fn note_send_waits(&mut self, card: CardId, waits: bool) {
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card)
            && runtime.send_waits != waits
        {
            runtime.send_waits = waits;
            if waits {
                runtime.note_written();
            }
            let _ = runtime.present();
        }
    }

    pub(super) fn forget_routing_send(&mut self, card: CardId) {
        self.note_send_waits(card, false);
        self.chat_ui
            .routing_sends
            .retain(|target, _| target.card != card);
        self.chat_ui.capacity_routes.retain(|target, route| {
            if target.card == card {
                route.cancel.cancel();
                false
            } else {
                true
            }
        });
    }

    /// Why Enter or Send can't send what this composer holds now, or `None`
    /// when it can go.
    pub(in crate::app) fn chat_send_refusal(
        &self,
        target: Target,
    ) -> Option<(SendRefusal, String)> {
        let runtime = self.chat_runtime(target)?;
        if self.chat_closed_elsewhere(target.card) {
            return Some((
                SendRefusal::PaneClosed,
                stopped::CLOSED_ELSEWHERE_REFUSAL.into(),
            ));
        }
        let provider = runtime.session.launch.provider.label();
        let opening = || {
            if self.chat_awaiting_admission(target.card) {
                Some(SendRefusal::AwaitingAdmission)
            } else if self.chat_start_refuses_sending(target.card)
                && !self.chat_opens_to_page(target.card)
            {
                Some(SendRefusal::Starting)
            } else {
                None
            }
        };
        if let Some(refusal) = self.chat_transition_refusal(target.card, runtime) {
            return Some(refusal);
        }
        if let Some(note) = self.account_home_refusal(target.card) {
            return Some((SendRefusal::AccountRecoveryRequired, note));
        }
        if runtime.workspace_holds_submission(self.workspace_holds_chat_start(target.card)) {
            let reason = if self.shared_views.reopening.is_some() {
                SendRefusal::WorkspaceReopening
            } else {
                SendRefusal::WaitingForWorkspace
            };
            return Some((reason, WORKSPACE_REFUSAL.into()));
        }
        runtime
            .send_refusal(self.chat_offers_fresh_conversation(target.card))
            .or_else(|| {
                opening().map(|reason| {
                    (
                        reason,
                        format!(
                            "{provider} is still starting. Try sending in a moment; your message is kept."
                        ),
                    )
                })
            })
            .or_else(|| self.attachments_elsewhere_refusal(target.card, &runtime.attachments))
    }

    /// Refuses sending `attachments` when `card` is on another device than
    /// this window's primary: their paths belong to the primary's filesystem
    /// and image store, where that device's daemon can't safely read them.
    pub(super) fn attachments_elsewhere_refusal(
        &self,
        card: CardId,
        attachments: &[Attachment],
    ) -> Option<(SendRefusal, String)> {
        if attachments.is_empty() {
            return None;
        }
        let device = self.card_elsewhere_device(card)?;
        Some((
            SendRefusal::AttachmentsElsewhere,
            super::super::device_refusals::send_attachments_elsewhere_notice(device),
        ))
    }

    /// What Enter or Send says while a removed Antigravity account holds a
    /// conversation back, naming what its pane shows for it (see
    /// `account_recovery_controls`). A blocked start says its own reason.
    pub(super) fn account_home_refusal(&self, card: CardId) -> Option<String> {
        if !self.antigravity_account_recovery_required(card) || self.chat_retry_blocked(card) {
            return None;
        }
        Some(self.account_home_recovery_note(card))
    }

    pub(super) fn account_home_recovery_note(&self, card: CardId) -> String {
        let home = self.antigravity_recovery_home(card);
        let restorable = self
            .chat_ui
            .restorable_accounts
            .get(&card)
            .filter(|restorable| home.is_none() || restorable.failure.is_none());
        match restorable {
            Some(restorable) if restorable.request.is_some() => {
                "The account's sign-in is being checked. Try sending in a moment; your message is kept."
                    .into()
            }
            Some(_) => stopped::kept_until(RESTORE_ACCOUNT),
            None => stopped::kept_until(RELINK_HOME),
        }
    }

    /// The chat runtime `target` names, on screen or parked.
    pub(in crate::app) fn chat_runtime(&self, target: Target) -> Option<&Runtime> {
        match self.cards.get(&target.card) {
            Some(CardRuntime::Chat(runtime)) if runtime.target == target => Some(runtime),
            _ => self
                .chat_ui
                .parked
                .get(&target.card)
                .filter(|runtime| runtime.target == target)
                .map(Box::as_ref),
        }
    }

    /// What Enter or Send would say instead of sending the composer's draft
    /// now, in the order `handle_chat_action` asks: a `/btw` draft says why
    /// it can't be asked, once the conversation can take anything here.
    pub(in crate::app) fn composer_send_refusal(&self, target: Target) -> Option<String> {
        let runtime = self.chat_runtime(target)?;
        let opening = self.chat_closed_elsewhere(target.card)
            || self.chat_awaiting_admission(target.card)
            || self.chat_start_refuses_sending(target.card);
        if !opening && runtime.choosing_attachments() {
            return Some(CHOOSING_REFUSAL.into());
        }
        // Only a draft that starts with a command can be one; the rest is
        // left unread.
        let command = runtime
            .composer
            .lines()
            .find(|line| !line.text.trim().is_empty())
            .is_some_and(|line| {
                line.text
                    .trim_start()
                    .starts_with(completion::COMMAND_SIGIL)
            });
        if !opening && command {
            let draft = runtime.composer.text();
            if let Some(question) = side_question::invocation(&draft) {
                return runtime.side_question_refusal(
                    question,
                    self.chat_offers_fresh_conversation(target.card),
                );
            }
        }
        self.chat_send_refusal(target).map(|(_, note)| note)
    }

    /// Whether this composer's draft can't be sent now. Where it holds one,
    /// the composer says why, where Enter or Send was pressed; an empty one
    /// has nothing to explain, so the refusal is only recorded.
    pub(super) fn refuse_send(&mut self, target: Target) -> bool {
        let refusal = self.chat_send_refusal(target);
        if let Some(runtime) = self.chat_runtime_mut(target) {
            // One with something to keep is marked below.
            runtime.send_refused = false;
            let _ = runtime.present();
        }
        let Some((reason, note)) = refusal else {
            return false;
        };
        if self
            .chat_runtime(target)
            .is_some_and(Runtime::composer_has_draft)
        {
            let _ = self.decline_send(target, reason, note);
        } else {
            reason.record(target.card, target.generation);
        }
        true
    }

    /// The Antigravity home refused at start still needs to be linked before
    /// retrying this launch.
    pub(in crate::app) fn antigravity_recovery_home(&self, card: CardId) -> Option<&str> {
        if !self.chat_ui.removed_accounts.contains(&card) {
            return None;
        }
        let CardKind::Chat(source) = &self.card_state(card)?.kind else {
            return None;
        };
        if source.launch.provider != Provider::Antigravity
            || (source.launch.session_id.is_none() && !source.is_unstarted())
        {
            return None;
        }
        if self.chat_account_is_listed(Provider::Antigravity, &source.launch.recipe) {
            return None;
        }
        chat_account_home(source)
    }

    pub(super) fn antigravity_account_recovery_required(&self, card: CardId) -> bool {
        self.antigravity_recovery_home(card).is_some()
            || self
                .chat_ui
                .restorable_accounts
                .get(&card)
                .is_some_and(|offer| {
                    offer.provider == Provider::Antigravity && offer.request.is_some()
                })
    }

    pub(in crate::app) fn account_recovery_controls(
        &self,
        card: CardId,
    ) -> Option<Element<'_, Message>> {
        if self.chat_retry_blocked(card) || !self.chat_ui.removed_accounts.contains(&card) {
            return None;
        }
        let Some(CardKind::Chat(source)) = self.card_state(card).map(|state| &state.kind) else {
            return None;
        };
        if self.goes_on_after_removal(card) {
            return None;
        }
        let pending = self.chat_start_pending(card);
        let restorable = self.chat_ui.restorable_accounts.get(&card);
        let antigravity = source.launch.provider == Provider::Antigravity;
        let home = self.antigravity_recovery_home(card);
        let draft = source.is_unstarted();
        if source.launch.session_id.is_none()
            && !(draft && antigravity && (home.is_some() || restorable.is_some()))
        {
            return None;
        }
        if antigravity && home.is_none() && restorable.is_none() {
            // The account is listed again. Retry starts this same chat.
            return None;
        }
        let restoring = restorable.map(|restorable| restorable.request.is_some());
        // Choosing another account while the conversation's own is being
        // restored would start it twice.
        let busy = pending || restoring == Some(true);
        let mut content: Vec<Element<'_, Message>> = Vec::new();
        if let Some(restorable) =
            restorable.filter(|restorable| home.is_none() || restorable.failure.is_none())
        {
            // The conversation's own account is the one that holds its
            // history, so getting it back comes before moving elsewhere.
            content.push(
                design::caption(match (&restorable.failure, restorable.request.is_some()) {
                    (_, true) => "Checking the account's sign-in…".into(),
                    (Some(failure), false) => failure.clone(),
                    (None, false) => {
                        "Restore the account to continue this chat where its history is.".to_owned()
                    }
                })
                .into(),
            );
            // Once a restore has failed, asking again is one way forward
            // among the other accounts, not the obvious next step.
            let restore = Message::ChatUi(Action::RestoreAccount(card));
            content.push(if restorable.failure.is_some() {
                crate::ui_controls::button::secondary(CommonAction::TryAgain.label())
                    .on_press_maybe((!busy).then_some(restore))
                    .into()
            } else {
                crate::ui_controls::button::primary(RESTORE_ACCOUNT)
                    .on_press_maybe((!busy).then_some(restore))
                    .into()
            });
        }
        if antigravity {
            if content.is_empty() {
                let home = home?;
                content.extend([
                    design::caption(if draft {
                        RELINK_DRAFT_NOTE
                    } else {
                        "Relink the original account home, then retry this chat."
                    })
                    .into(),
                    widget::selectable_text(self.account_ui.display_home_path(home))
                        .focus_stop(true)
                        .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                        .into(),
                    crate::ui_controls::button::primary(RELINK_HOME)
                        .on_press_maybe((!pending).then(|| {
                            Message::AccountUi(account_ui::Action::RelinkAntigravityHome(
                                home.to_owned(),
                            ))
                        }))
                        .into(),
                ]);
            }
        } else {
            let choices = self
                .chat_accounts(source.launch.provider, &source.launch.recipe)
                .into_iter()
                .flat_map(|accounts| accounts.choices)
                .filter(|choice| !choice.selected)
                .collect::<Vec<_>>();
            let waiting_for_workspace = self.workspace_holds_chat_start(card);
            content.push(
                design::caption(if pending {
                    "Checking the saved chat on the selected account…"
                } else if waiting_for_workspace && !choices.is_empty() {
                    WAITING_FOR_WORKSPACE
                } else if restoring.is_some() {
                    "Or continue on another account. The chat stays on this account until the agent confirms the switch."
                } else {
                    "Continue this saved chat on another account. It stays on this account until the agent confirms the switch."
                })
                .into(),
            );
            if choices.is_empty() && !pending && restoring.is_none() {
                content.push(
                    design::caption("Add or sign in to another account in Accounts to continue.")
                        .into(),
                );
            }
            for choice in choices.into_iter().filter(|_| !waiting_for_workspace) {
                let mut parts = vec![choice.label];
                if !choice.detail.is_empty() {
                    parts.push(choice.detail);
                }
                if let Some(shorter) = choice.shorter.filter(|shorter| shorter.warns) {
                    parts.push(shorter.text.as_str());
                }
                content.push(
                    crate::ui_controls::button::secondary(parts.join(" · "))
                        .on_press_maybe((!busy).then_some(Message::ChatUi(Action::RecoverAccount(
                            card,
                            choice.id.clone(),
                        ))))
                        .into(),
                );
            }
            content.push(
                crate::ui_controls::button::secondary("Open Accounts")
                    .on_press(Message::AccountUi(account_ui::Action::OpenPane))
                    .into(),
            );
        }
        Some(
            widget::container(crate::interaction::overflow_fade_y(
                widget::scrollable(
                    widget::column::with_children(content)
                        .spacing(6)
                        .padding(space::S),
                )
                .height(Length::Shrink),
                design::base,
            ))
            .max_height(180)
            .into(),
        )
    }

    pub(super) fn load_draft_details(&mut self, target: Target) -> Task<Message> {
        Task::batch([
            self.load_draft_permission(target),
            self.load_configured_model(target),
            self.load_draft_skills(target),
            self.load_draft_commands(target),
            self.load_draft_models(target, false),
        ])
    }

    /// [`Self::load_draft_models`] for the drafts in the open channel, which
    /// may have waited there since before a provider changed its models.
    pub(in crate::app) fn load_shown_draft_models(&mut self) -> Task<Message> {
        let drafts: Vec<_> = self
            .workspace
            .order()
            .filter_map(|card| match self.cards.get(&card) {
                Some(CardRuntime::Chat(runtime)) if runtime.is_draft() => Some(runtime.target),
                _ => None,
            })
            .collect();
        Task::batch(
            drafts
                .into_iter()
                .map(|target| self.load_draft_models(target, false))
                .collect::<Vec<_>>(),
        )
    }

    /// Brings what draft `target` can choose from up to date: its own
    /// account's models, and with `every_provider`, those of the account it
    /// would start on for each other provider it could move to. The same for a
    /// chat whose agent has yet to list its own, which stays with its provider.
    pub(super) fn load_draft_models(
        &mut self,
        target: Target,
        every_provider: bool,
    ) -> Task<Message> {
        let Some((launch, draft)) = self
            .chat_card_runtime_mut(target)
            .filter(|runtime| runtime.is_draft() || runtime.settings_unheard())
            .map(|runtime| (runtime.session.launch.clone(), runtime.is_draft()))
        else {
            return Task::none();
        };
        let directory = &launch.recipe.working_directory;
        let accounts: Vec<Account> = self
            .chat_account(launch.provider, &launch.recipe)
            .and_then(|id| self.known_account(&id))
            .or_else(|| {
                // A provider without added accounts runs on its only sign-in.
                (!Account::PROVIDERS.contains(&launch.provider))
                    .then(|| Account::system(launch.provider))
            })
            .into_iter()
            .chain(
                Provider::ALL
                    .into_iter()
                    .filter(|provider| {
                        every_provider
                            && draft
                            && *provider != launch.provider
                            && provider.has_native_chat()
                            && self.account_ui.offers(*provider)
                    })
                    .map(|provider| self.default_account_for_directory(provider, directory)),
            )
            .collect();
        Task::batch(
            accounts
                .into_iter()
                .map(|account| self.read_account_models(account))
                .collect::<Vec<_>>(),
        )
    }

    pub(super) fn load_draft_permission(&mut self, target: Target) -> Task<Message> {
        let read = self.read_draft_permission(target, false);
        self.note_draft_stand_ins(Some(target.card));
        read
    }

    pub(super) fn read_draft_permission(&mut self, target: Target, refresh: bool) -> Task<Message> {
        let Some(runtime) = self
            .chat_card_runtime_mut(target)
            .filter(|runtime| runtime.is_draft())
        else {
            return Task::none();
        };
        let provider = runtime.session.launch.provider;
        let recipe = &runtime.session.launch.recipe;
        let device = crate::device::is_remote();
        let inherited = recipe.environment.get(REMEMBERED_DRAFT_PERMISSION).cloned();
        let preview = &mut runtime.draft_permission;
        if inherited
            .as_deref()
            .is_some_and(|mode| must_choose_draft_permission(provider, mode))
        {
            Arc::make_mut(&mut runtime.snapshot).permission_mode = None;
            preview.select(provider, recipe, None);
            return Task::none();
        }
        let same_recipe = preview.matches(provider, recipe);
        if same_recipe && (!refresh || preview.pending.is_some() && preview.refreshing) {
            // A model choice can replace the draft snapshot without changing its recipe.
            Arc::make_mut(&mut runtime.snapshot)
                .permission_mode
                .clone_from(&preview.mode);
            return Task::none();
        }
        match recipe_permission_mode(recipe, provider) {
            PermissionPreview::Known(mode) if inherited.is_none() => {
                Arc::make_mut(&mut runtime.snapshot)
                    .permission_mode
                    .clone_from(&mode);
                preview.select(provider, recipe, mode);
                return Task::none();
            }
            _ if !same_recipe => {
                let mode = unresolved_draft_permission(provider);
                Arc::make_mut(&mut runtime.snapshot)
                    .permission_mode
                    .clone_from(&mode);
                preview.select(provider, recipe, mode);
            }
            _ => {}
        }
        static NEXT_READ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let read = NEXT_READ.fetch_add(1, Ordering::Relaxed);
        preview.pending = Some(read);
        preview.refreshing = refresh;
        let mut launch = runtime.session.launch.clone();
        if inherited.is_some() {
            clear_draft_permission_override(&mut launch.recipe, provider);
        }
        let recipe = launch.recipe.clone();
        let remote = provider == Provider::Antigravity && device;
        let account = if remote {
            self.chat_account(provider, &recipe)
        } else {
            None
        };
        cosmic::task::future(async move {
            let mode = tokio::task::spawn_blocking(move || {
                if let Some(inherited) = inherited {
                    if device {
                        return match cagents_conversation_history::remote::remembered_draft_permission(
                            launch,
                            inherited,
                            refresh,
                        ) {
                            Ok(resolution) => DraftPermissionReading::Device(resolution),
                            Err(error) => {
                                tracing::warn!(%error, "the device's remembered draft permission could not be checked");
                                DraftPermissionReading::Preview(None)
                            }
                        };
                    }
                    let resolved =
                        resolve_local_draft_permission(&launch.recipe, provider, &inherited);
                    return DraftPermissionReading::Device(
                        cagents_conversation_history::wire::DraftPermissionResolution {
                            mode: resolved.mode,
                            apply_remembered: resolved.apply_remembered,
                        },
                    );
                }
                if device && matches!(provider, Provider::Claude | Provider::Codex) {
                    // The provider's configuration is the device's, which its
                    // daemon reads. A device that can't say shows no mode
                    // rather than one it may not start in.
                    return launch_permission_mode(launch, refresh).into();
                }
                if remote {
                    use crate::device_service::{Operation, request};
                    let mode = account
                        .and_then(|account| {
                            request(Operation::AccountsRead)
                                .ok()
                                .map(|reply| device_antigravity_draft_mode(&account, reply))
                        })
                        .unwrap_or(ANTIGRAVITY_ASK);
                    return Some(mode.into()).into();
                }
                draft_permission_mode(&recipe, provider).into()
            })
            .await
            .unwrap_or_else(|_| unresolved_draft_permission(provider).into());
            action(Action::DraftPermissionResolved(target, read, mode))
        })
    }

    /// Reads the model draft `target` runs on while nobody has chosen one,
    /// from its provider's settings on the machine that will run it, once for
    /// each launch it takes.
    pub(super) fn load_configured_model(&mut self, target: Target) -> Task<Message> {
        let Some(runtime) = self
            .chat_card_runtime_mut(target)
            .filter(|runtime| runtime.is_draft())
        else {
            return Task::none();
        };
        let launch = runtime.session.launch.clone();
        // Every other provider's list names its configured model.
        if launch.provider != Provider::Claude || !runtime.configured_model.ask(&launch) {
            return Task::none();
        }
        let device = crate::device::is_remote();
        cosmic::task::future(async move {
            let source = launch.clone();
            let model = tokio::task::spawn_blocking(move || {
                if !device {
                    return Ok(crate::project_trust::draft_model_configured(
                        &source.recipe,
                        source.provider,
                    ));
                }
                cagents_conversation_history::remote::draft_model(source)
            })
            .await
            .unwrap_or_else(|error| Err(error.to_string()));
            action(Action::DraftModelConfigured(target, launch, model))
        })
    }

    pub(super) fn refresh_draft_permissions(&mut self) -> Task<Message> {
        let targets: Vec<_> = self
            .cards
            .values()
            .filter_map(|card| match card {
                CardRuntime::Chat(runtime)
                    if runtime.visible.load(Ordering::Relaxed)
                        && runtime.inherits_antigravity_permissions()
                        && !self.chat_start_pending(runtime.target.card) =>
                {
                    Some(runtime.target)
                }
                _ => None,
            })
            .collect();
        Task::batch(
            targets
                .into_iter()
                .map(|target| self.read_draft_permission(target, true)),
        )
    }

    /// Read authored skills on the blocking pool. No daemon or provider is
    /// involved, and a late result cannot replace a different account's list
    /// or the authoritative catalog of a conversation that has started.
    pub(super) fn load_draft_skills(&mut self, target: Target) -> Task<Message> {
        let Some(runtime) = self.chat_card_runtime_mut(target) else {
            return Task::none();
        };
        if !runtime.is_draft() {
            return Task::none();
        }
        let launch = runtime.session.launch.clone();
        cosmic::task::future(async move {
            let source = launch.clone();
            // Without an answer the list keeps the skills it has, and the
            // next change to the draft asks again.
            let skills = tokio::task::spawn_blocking(move || draft_skills(source, false))
                .await
                .ok()
                .flatten();
            Message::ChatUi(Action::DraftSkills(target, launch, skills))
        })
    }

    /// Reads what the draft's provider last listed as its commands, as
    /// [`Self::load_draft_skills`] reads its skills.
    fn load_draft_commands(&mut self, target: Target) -> Task<Message> {
        let Some(runtime) = self.chat_card_runtime_mut(target) else {
            return Task::none();
        };
        if !runtime.is_draft() {
            return Task::none();
        }
        let launch = runtime.session.launch.clone();
        cosmic::task::future(async move {
            let source = launch.clone();
            let commands =
                tokio::task::spawn_blocking(move || discover_draft_commands(&source, false))
                    .await
                    .ok()
                    .flatten()
                    .map(|offered| offered.commands);
            Message::ChatUi(Action::DraftCommands(target, launch, commands))
        })
    }

    /// Brings the models every draft offers up to date with its account's, and
    /// those of every chat whose agent has yet to list its own.
    pub(in crate::app) fn refresh_chat_drafts(&mut self) {
        let accounts: HashMap<_, _> = self
            .cards
            .iter()
            .filter_map(|(card, runtime)| match runtime {
                CardRuntime::Chat(runtime) if runtime.is_draft() || runtime.settings_unheard() => {
                    let launch = &runtime.session.launch;
                    Some((*card, self.chat_account(launch.provider, &launch.recipe)?))
                }
                _ => None,
            })
            .collect();
        let defaults = self.new_chat_defaults();
        let catalogs = &self.account_ui;
        let checkpoints = &self.chat_ui.draft_checkpoints;
        let rejected = &self.chat_ui.rejected_draft_models;
        for (card, runtime) in &mut self.cards {
            let CardRuntime::Chat(runtime) = runtime else {
                continue;
            };
            let unheard = runtime.settings_unheard();
            if !runtime.is_draft() && !unheard {
                continue;
            }
            let provider = runtime.session.launch.provider;
            let Some(catalog) = catalogs.catalog_for(provider, accounts.get(card)) else {
                continue;
            };
            if unheard {
                runtime.offer_unheard_settings(Some(&catalog.models));
                continue;
            }
            let current = (
                runtime.snapshot.selected_model.clone(),
                runtime.snapshot.reasoning.clone(),
            );
            // A submitted draft already captured what it will send. New
            // catalog metadata can arrive while its identity saves.
            let follows = !runtime.draft_model_chosen
                && runtime.queued.is_none()
                && !checkpoints.contains_key(&runtime.target.card);
            // One refused or replaced since the draft left it out is no
            // longer what the reader wants here, even if listed again.
            if follows
                && runtime
                    .unlisted_preference
                    .as_ref()
                    .is_some_and(|(wanted_by, model, _)| {
                        *wanted_by != provider
                            || remembered_model(&defaults, rejected, provider)
                                .is_none_or(|(remembered, _)| remembered != model)
                    })
            {
                runtime.unlisted_preference = None;
            }
            let wanted = match &current {
                (Some(model), reasoning) => Some((model.clone(), reasoning.clone())),
                (None, _) => runtime
                    .unlisted_preference
                    .clone()
                    .map(|(_, model, reasoning)| (model, reasoning)),
            };
            let available = match wanted {
                Some((model, reasoning)) if follows => {
                    let (listed, effort) = supported_draft_preference(
                        provider,
                        Some(catalog),
                        &model,
                        reasoning.as_deref(),
                    );
                    let available = (listed.map(str::to_owned), effort.map(str::to_owned));
                    runtime.unlisted_preference = available
                        .0
                        .is_none()
                        .then_some((provider, model, reasoning));
                    available
                }
                _ => current.clone(),
            };
            if available != current {
                let (model, reasoning) = available;
                let snapshot = Arc::make_mut(&mut runtime.snapshot);
                snapshot.selected_model = model;
                snapshot.reasoning = reasoning;
            }
            if runtime.snapshot.models != catalog.models {
                Arc::make_mut(&mut runtime.snapshot)
                    .models
                    .clone_from(&catalog.models);
            }
        }
        self.note_draft_stand_ins(None);
    }

    /// Says at each draft, or only at `card`'s, that the account it would
    /// start on doesn't list the model chosen for it, or that the account it
    /// was moved to puts its default in place of a model it only remembered.
    /// Either is taken back once it no longer holds. It depends on what each
    /// account lists and has left, the reader's default, and the draft.
    pub(super) fn note_unlisted_models(&mut self, card: Option<CardId>) {
        let now = crate::chat::now_ms().unwrap_or_default();
        let note = |runtime: &Runtime| {
            let launch = &runtime.session.launch;
            let provider = launch.provider;
            let shown = self.chat_account(provider, &launch.recipe)?;
            let (account, model, kept) = match &runtime.snapshot.selected_model {
                Some(model) => {
                    let routes = self.draft_routes_through_daemon(runtime.target);
                    let account = self
                        .account_ui
                        .starts_without_model(&shown, provider, model, routes, now)?;
                    (account, model, true)
                }
                None => {
                    let model = runtime.replaced_model(&shown)?;
                    (shown, model, false)
                }
            };
            let label = self
                .account_label(&account)
                .unwrap_or_else(|| "This account".into());
            let named = self.account_ui.model_label(provider, model);
            let note = if kept {
                format!("{label} doesn't list {named}. Choose another model.")
            } else {
                format!("{label} doesn't list {named}, so this chat uses its default model.")
            };
            let model = model.clone();
            Some((
                composer_note::Standing::Unlisted {
                    account,
                    model,
                    kept,
                },
                note,
            ))
        };
        let notes: Vec<_> = self
            .cards
            .iter()
            .filter(|(id, _)| card.is_none_or(|card| card == **id))
            .filter_map(|(card, runtime)| match runtime {
                CardRuntime::Chat(runtime) if runtime.is_draft() => Some((*card, note(runtime))),
                _ => None,
            })
            .collect();
        for (card, note) in notes {
            if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) {
                runtime.note_unlisted_model(note);
            }
        }
    }

    /// Shows and launches in draft `card` the launch options another window
    /// chose for it, which the shared view brought here.
    ///
    /// The shared pane keeps the draft's conversation, so its runtime stays
    /// attached, but the runtime still holds the options this window had: it
    /// would show them, start the conversation on them, and build any later
    /// choice of its own from them, dropping the other window's. A draft
    /// already sending its first message keeps the launch it is sending.
    pub(in crate::app) fn adopt_shared_draft_session(
        &mut self,
        card: CardId,
        session: &chat::Session,
    ) -> Task<Message> {
        // A conversation another window started is not a launch option; it
        // is attached, or recovered, as the conversation it is. An operation
        // already under way on the card keeps the launch it began with.
        if !session.is_unstarted() || self.chat_start_pending(card) {
            return Task::none();
        }
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) else {
            return Task::none();
        };
        if !runtime.choosing() || runtime.session.id != session.id || runtime.session == *session {
            return Task::none();
        }
        let provider = session.launch.provider;
        let moved = runtime.session.launch.provider != provider;
        let fresh = moved.then(|| {
            let snapshot = self.chat_draft_snapshot(provider, &session.launch.recipe);
            let unlisted = self.unlisted_preference(provider, &snapshot);
            (snapshot, unlisted)
        });
        let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) else {
            return Task::none();
        };
        let previous = std::mem::replace(&mut runtime.session, session.clone());
        let account_changed = moved || chat_account_home(&previous) != chat_account_home(session);
        if (provider == Provider::Antigravity
            || previous.launch.provider == Provider::Antigravity
            || runtime.inherits_remembered_draft_permission()
            || previous
                .launch
                .recipe
                .environment
                .contains_key(REMEMBERED_DRAFT_PERMISSION))
            && previous.launch.recipe != session.launch.recipe
        {
            runtime.cancel_deferred_send();
        }
        // Which skills exist depends on the provider's home and directory, so
        // a list found for others is wrong until discovery answers again.
        let rehomed = moved
            || previous.launch.recipe.environment != session.launch.recipe.environment
            || previous.launch.recipe.working_directory != session.launch.recipe.working_directory;
        if let Some((fresh, unlisted)) = fresh {
            runtime.unlisted_preference = unlisted;
            // Pickers listed the earlier provider's choices, and this window
            // picked none of the new provider's.
            runtime.draft_model_chosen = false;
            runtime.draft_mode_chosen = false;
            runtime.model_picker = None;
            runtime.close_account_picker();
            runtime.permission_picker = false;
            runtime.snapshot = Arc::new(fresh);
        } else if rehomed {
            Arc::make_mut(&mut runtime.snapshot).skills.clear();
        }
        // The model and effort another window chose for the draft. A draft
        // no window chose them for keeps following this window's preference.
        if let Some((model, reasoning)) = draft_choice::get(session) {
            if runtime.snapshot.selected_model != model || runtime.snapshot.reasoning != reasoning {
                runtime.model_picker = None;
                // The note and refusal answered the previous choice.
                runtime.drop_attempt_note();
                runtime.release_start_block();
                let snapshot = Arc::make_mut(&mut runtime.snapshot);
                snapshot.selected_model = model;
                snapshot.reasoning = reasoning;
            }
            runtime.draft_model_chosen = true;
        }
        if rehomed {
            // A failed start's reason belongs to the account it failed on,
            // and the composer's note to the launch that refused it.
            runtime.error = None;
            runtime.drop_attempt_note();
            runtime.completion.restart(true);
        }
        let target = runtime.target;
        if account_changed {
            self.clear_chat_account_recovery(card);
            self.refresh_chat_drafts();
        }
        if rehomed {
            self.load_draft_details(target)
        } else {
            // The skills still match this provider's home and directory.
            Task::batch([
                self.load_draft_permission(target),
                self.load_configured_model(target),
            ])
        }
    }

    /// Takes the draft out of `card` when another window has started the
    /// conversation it shows, under the draft's identity or the new one a
    /// first send saves, so the card can attach to it.
    ///
    /// The draft runtime cannot attach in place: its start attempt would be
    /// taken for this window's own first send, and a failure would retire the
    /// other window's running conversation. A window with a start of its own
    /// under way keeps it, whatever the shared view says. So does a file choice
    /// or paste under way, whose result the draft runtime has to receive;
    /// `adopt_stored_draft_session` catches the card up once each has ended.
    pub(in crate::app) fn release_draft_started_elsewhere(
        &mut self,
        card: CardId,
        session: &chat::Session,
    ) -> bool {
        if session.is_unstarted() || self.chat_start_pending(card) {
            return false;
        }
        let draft_of_session = matches!(
            self.cards.get(&card),
            Some(CardRuntime::Chat(runtime))
                if runtime.is_draft()
                    && runtime.session.is_unstarted()
                    && !runtime.choosing_attachments()
                    && runtime.attachment_inserts.count() == 0
        );
        if !draft_of_session {
            return false;
        }
        // A first message whose start was given up is unsent writing again.
        let mut declined = false;
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) {
            runtime.unqueue();
            declined = runtime.declined_started;
        }
        // Attaching replaces the composer a turned away Send's reason is
        // beside, and lets its message be sent after all.
        if declined {
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                "Another window already started this chat. Your message is kept in its composer and was not sent.",
            ));
        }
        self.carry_unsent_chat_to_shared(card, session);
        self.clear_chat_account_recovery(card);
        self.cards.remove(&card);
        self.lifecycle.remove(card);
        self.shared_views.attached.insert(card);
        self.chat_ui.peer_started.insert(card, session.id);
        true
    }

    /// Takes down what `card` attached to when the window that started its
    /// conversation has given the start up, so the card can show the draft
    /// that window is back on. The attachment is dropped, not retired: the
    /// conversation is the other window's to end.
    pub(in crate::app) fn release_chat_returned_to_draft(
        &mut self,
        card: CardId,
        session: &chat::Session,
    ) -> bool {
        if !session.is_unstarted()
            || self.chat_ui.peer_started.get(&card) != Some(&session.id)
            || self.chat_is_draft(card)
        {
            return false;
        }
        self.chat_ui.phases.remove(&card);
        self.carry_unsent_chat(card, false);
        self.chat_ui.peer_started.remove(&card);
        self.reattach_forget(card);
        self.cards.remove(&card);
        self.lifecycle.remove(card);
        self.resolve_notice(NoticeKey::ChatAttach(card));
        self.observe_agent_activity_for_card(card, None);
        true
    }

    pub(in crate::app) fn forget_peer_started(&mut self, card: CardId) {
        self.chat_ui.peer_started.remove(&card);
    }

    /// Whether draft `card` is choosing or loading files, whose result its
    /// draft runtime has to receive before the card can follow a
    /// conversation another window started from it.
    pub(in crate::app) fn chat_draft_inserting(&self, card: CardId) -> bool {
        !self.chat_start_pending(card)
            && matches!(self.cards.get(&card), Some(CardRuntime::Chat(runtime))
                if runtime.is_draft()
                    && runtime.session.is_unstarted()
                    && (runtime.choosing_attachments() || runtime.attachment_inserts.count() != 0))
    }
}
