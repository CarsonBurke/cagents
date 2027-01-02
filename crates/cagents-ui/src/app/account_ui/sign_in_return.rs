//! The way back from a sign-in's terminal: once the sign-in worked, its tab
//! closes and the pane it was started from comes forward, with the keyboard
//! on what sends that conversation's message again.
use super::*;
use crate::app::chat_ui::AfterSignIn;

/// What became of a sign-in's terminal, for the tab that still shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum SignInEnd {
    /// It worked. `to_chat` is whether a conversation waits behind it.
    Worked { to_chat: bool },
    /// It failed or was called off, so the account is still signed out.
    Unfinished,
    /// It failed or was called off, and another sign-in to its account has
    /// worked since. `to_chat` is as for [`Self::Worked`].
    Settled { to_chat: bool },
}

/// A sign-in that didn't finish, whose account another one has signed in to.
#[derive(Debug, Clone, Copy)]
pub(super) struct Settled {
    /// The terminal it ran in: started over, its tab runs another.
    terminal: TerminalId,
    /// Whether its tab still has to be closed, once no other is closing.
    tidy: bool,
}

/// How long the keyboard waits in a conversation for what sends its message
/// again. Later than that, moving it would surprise whoever is there.
const SEND_AGAIN_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// The conversation a sign-in just led back to, until its message has been
/// offered again and the keyboard put there.
#[derive(Debug, Clone, Copy)]
pub(super) struct Returned {
    card: CardId,
    /// The turn it was at. A later one is the reader's own way on.
    turn: u64,
    at: Instant,
}

/// What signing in to `provider` is called on the tab it runs in: by whose
/// account it is, as Claude's own sign-in says it.
pub(in crate::app) fn sign_in_name(provider: Provider) -> &'static str {
    match provider {
        Provider::Claude => "Claude",
        _ => provider.label(),
    }
}

/// What `launch` signs in to, whether an agent's account or GitHub.
pub(in crate::app) fn sign_in_service(launch: &LaunchRecipe) -> Option<&'static str> {
    if crate::github_sign_in::signs_in(launch) {
        return Some("GitHub");
    }
    sign_in_provider(launch).map(sign_in_name)
}

impl Cagents {
    /// What the notice under `key` offers where a sign-in left something to
    /// do, while that is still to be done.
    pub(in crate::app) fn sign_in_notice_action(
        &self,
        key: &NoticeKey,
        id: String,
    ) -> Option<NoticeAction> {
        match key {
            NoticeKey::SignIn(login) => self
                .account_ui
                .logins
                .iter()
                .any(|pending| {
                    pending.key == *login
                        && matches!(
                            pending.phase,
                            LoginPhase::Unconfirmed | LoginPhase::SaveFailed
                        )
                })
                .then(|| {
                    NoticeAction::new(
                        CommonAction::TryAgain.label(),
                        "Check again which account signed in",
                        id,
                        Message::AccountUi(Action::CheckLogin(*login)),
                    )
                }),
            NoticeKey::AccountSignIn(account) => {
                let state = self.account_ui.account(account)?;
                (self.account_ui.sign_in_lapsed(state).is_some()
                    && !self.account_sign_in_running(&state.account))
                .then(|| {
                    NoticeAction::new(
                        "Sign in again",
                        format!("Sign in again to {}", self.account_ui.display_name(state)),
                        id,
                        Message::AccountUi(Action::SignIn(account.clone())),
                    )
                })
            }
            _ => None,
        }
    }

    /// Opens `id`'s sign-in, prepared as `launch`, in a terminal of its own
    /// that leads back to the pane it was asked for in.
    pub(super) fn open_account_sign_in(
        &mut self,
        id: &AccountId,
        launch: LaunchRecipe,
    ) -> Task<Message> {
        let Some(state) = self.account_ui.account_mut(id) else {
            return Task::none();
        };
        let title = format!("Sign in to {}", sign_in_name(state.account.provider));
        state.begin_sign_in(now_ms());
        self.resolve_notice(NoticeKey::AccountSignIn(id.clone()));
        let from = self
            .sign_ins
            .asked_in
            .take()
            .filter(|(asked, _)| asked == id)
            .map(|(_, card)| card)
            .or_else(|| self.remembered_focus());
        let (task, terminal) = self.open_login_terminal(launch, title);
        if let Some(from) = from
            && let Some(card) = self.workspace.focused().filter(|card| {
                sign_in_terminal(self.card_state(*card)) == Some(terminal) && *card != from
            })
        {
            self.sign_ins.returns.insert(card, from);
        }
        if let Some(state) = self.account_ui.account_mut(id) {
            state.sign_in_terminal = Some(terminal);
        }
        task
    }

    /// Asks for `id`'s sign-in from the conversation `card`, which is where
    /// it leads back to whatever has the focus once it has been prepared.
    pub(in crate::app) fn sign_in_from(&mut self, card: CardId, id: AccountId) -> Task<Message> {
        let task = self.sign_in(id.clone(), false);
        self.sign_ins.asked_in = Some((id, card));
        task
    }

    /// The open pane `card`'s sign-in was started from, in view or not.
    pub(in crate::app) fn sign_in_started_in(&self, card: CardId) -> Option<CardId> {
        let origin = *self.sign_ins.returns.get(&card)?;
        (!self.closes_out_of_sight(origin)
            && self
                .card_state(origin)
                .is_some_and(|state| state.existence.is_open()))
        .then_some(origin)
    }

    /// The pane `card`'s sign-in was started from, while it can be shown. In
    /// the workspace the sign-in may have taken its slot.
    fn sign_in_origin(&self, card: CardId) -> Option<CardId> {
        self.sign_in_started_in(card)
            .filter(|origin| self.slots_shown() || self.workspace.order().any(|id| id == *origin))
    }

    /// The conversation `card`'s sign-in was started from.
    pub(in crate::app) fn sign_in_origin_chat(&self, card: CardId) -> Option<CardId> {
        self.sign_in_origin(card)
            .filter(|origin| self.is_chat_card(*origin))
    }

    /// How the sign-in that ran as `session` in `card` ended, or `None` for
    /// a terminal that ran anything else or hasn't ended.
    pub(in crate::app) fn sign_in_end(
        &self,
        card: CardId,
        session: &TerminalSession,
    ) -> Option<SignInEnd> {
        (is_sign_in(&session.launch) && terminal_ended(session)).then(|| {
            let to_chat = || self.sign_in_origin_chat(card).is_some();
            if signed_in(session) {
                SignInEnd::Worked { to_chat: to_chat() }
            } else if self
                .sign_ins
                .settled
                .get(&card)
                .is_some_and(|settled| settled.terminal == session.id)
            {
                SignInEnd::Settled { to_chat: to_chat() }
            } else {
                SignInEnd::Unfinished
            }
        })
    }

    /// The provider whose sign-in `card` is a terminal for.
    pub(in crate::app) fn card_signs_in_to(&self, card: CardId) -> Option<Provider> {
        match &self.card_state(card)?.kind {
            CardKind::Terminal(session) => sign_in_provider(&session.launch),
            _ => None,
        }
    }

    /// What `card` is a terminal to sign in to, as [`sign_in_service`].
    pub(in crate::app) fn card_signs_in_service(&self, card: CardId) -> Option<&'static str> {
        match &self.card_state(card)?.kind {
            CardKind::Terminal(session) => sign_in_service(&session.launch),
            _ => None,
        }
    }

    /// Whether the sign-in `card` runs has ended with its login finished.
    pub(super) fn sign_in_finished(&self, card: CardId) -> bool {
        matches!(self.card_state(card).map(|state| &state.kind),
            Some(CardKind::Terminal(session)) if signed_in(session))
    }

    /// Takes up a sign-in that worked: its accounts are read at once, rather
    /// than when their next reading is due, and a reader still looking at
    /// its tab goes back to where they started it, which the start page is
    /// once the tab is gone. One who has gone elsewhere stays there, and the
    /// tab says it worked.
    pub(super) fn sign_in_worked(&mut self, card: CardId) -> Task<Message> {
        let Some(CardKind::Terminal(session)) = self.card_state(card).map(|state| &state.kind)
        else {
            return Task::none();
        };
        if !signed_in(session) {
            return Task::none();
        }
        let terminal = session.id;
        // Another window that shows this pane leaves both to the one the
        // sign-in was started in.
        if !self.sign_ins.returns.contains_key(&card)
            && !self
                .account_ui
                .accounts
                .iter()
                .any(|state| state.sign_in_terminal == Some(terminal))
        {
            return Task::none();
        }
        let accounts: Vec<_> = self
            .account_ui
            .accounts
            .iter()
            .filter(|state| signs_in(&state.account, &session.launch))
            .map(|state| state.id.clone())
            .collect();
        // Adding an account registers what it signed in as first, and closes
        // its own tab once it has (see `close_settled_sign_in`).
        if accounts.is_empty() {
            return Task::none();
        }
        self.settle_failed_sign_ins(card, &accounts);
        let now = now_ms();
        let mut tasks = Vec::new();
        for id in accounts {
            // A relaunched sign-in runs in another terminal than the one its
            // account was told of.
            if let Some(state) = self.account_ui.account_mut(&id) {
                state.sign_in_terminal = Some(terminal);
                state.reading_sign_in = Some(SignInReading::new(now));
                // Also where a reading made meanwhile was taken for its end.
                state.sign_in_unread = true;
                state.probe.sign_in_finished();
                // A reading under way may have looked before the sign-in
                // worked, so another follows it.
                if state.schedule().in_flight(now) {
                    state.queued = Some(Trigger::Manual);
                }
            }
            self.refresh_login_watch(&id, now);
            tasks.push(self.read_sign_in(&id, now));
        }
        if self.remembered_focus() == Some(card) && !self.workspace_inputs_blocked() {
            let origin = self.sign_in_origin(card);
            if let Some(origin) = origin {
                tasks.push(self.go_back_to(origin));
            }
            if origin.is_some() || self.start_ui.signs_in_through(terminal) {
                tasks.push(self.tidy_ended_terminal(card));
            }
        }
        Task::batch(tasks)
    }

    /// Reads the account `id`, which a sign-in that worked is waiting for.
    fn read_sign_in(&mut self, id: &AccountId, now: Millis) -> Task<Message> {
        if let Some(task) = self.probe_account(id, Trigger::Manual, now) {
            return task;
        }
        // Nothing is asking, or about to: there is no answer to wait for.
        if let Some(state) = self.account_ui.account_mut(id)
            && state.queued.is_none()
            && !state.schedule().in_flight(now)
            && let Some(reading) = &mut state.reading_sign_in
        {
            reading.unanswered = true;
        }
        Task::none()
    }

    /// Asks the account `id` once more what a sign-in signed it in as, unless
    /// it has said so meanwhile or is being asked.
    pub(super) fn read_sign_in_again(&mut self, id: &AccountId, owner: u64) -> Task<Message> {
        let now = now_ms();
        let Some(state) = self.account_ui.account_mut(id).filter(|state| {
            state.owner == owner
                && state.reading_sign_in.is_some()
                && !state.schedule().in_flight(now)
        }) else {
            return Task::none();
        };
        // The last reading counts as an explicit check and as a failure,
        // which would both hold this one back.
        state.probe.sign_in_finished();
        self.read_sign_in(id, now)
    }

    /// Marks the sign-ins to `accounts` that ended without working as settled
    /// by the one in `worked`: starting them over has nothing left to do.
    fn settle_failed_sign_ins(&mut self, worked: CardId, accounts: &[AccountId]) {
        let in_front = self.remembered_focus();
        let settled: Vec<_> = self
            .durable
            .cards
            .iter()
            .filter(|card| card.id != worked && card.existence.is_open())
            .filter_map(|card| match &card.kind {
                CardKind::Terminal(session)
                    if is_sign_in(&session.launch)
                        && terminal_ended(session)
                        && !signed_in(session)
                        && self.account_ui.accounts.iter().any(|state| {
                            accounts.contains(&state.id)
                                && signs_in(&state.account, &session.launch)
                        }) =>
                {
                    let settled = Settled {
                        terminal: session.id,
                        // One being looked at isn't taken away; it says that
                        // it is settled.
                        tidy: in_front != Some(card.id),
                    };
                    Some((card.id, settled))
                }
                _ => None,
            })
            .collect();
        for (card, settled) in settled {
            self.withdraw_sign_in_notice(card);
            self.sign_ins.settled.insert(card, settled);
        }
    }

    /// Closes the tabs of settled sign-ins, one at a time and each asked for
    /// once: one the daemon can't say is idle stays, and says it is settled.
    pub(in crate::app) fn tidy_settled_sign_ins(&mut self) -> Task<Message> {
        if self.sign_ins.settled.is_empty() {
            return Task::none();
        }
        let mut settled = std::mem::take(&mut self.sign_ins.settled);
        settled.retain(|card, settled| {
            self.ended_terminal(*card)
                .is_some_and(|session| session.id == settled.terminal)
        });
        let next = settled
            .iter_mut()
            .find(|(card, settled)| settled.tidy && !self.tidying_waits(**card))
            .map(|(card, settled)| {
                settled.tidy = false;
                *card
            });
        self.sign_ins.settled = settled;
        match next {
            // Its reader went to it since.
            Some(card) if self.remembered_focus() == Some(card) => Task::none(),
            Some(card) => self.tidy_ended_terminal(card),
            None => Task::none(),
        }
    }

    /// Closes a finished sign-in's tab at the reader's word, and goes back
    /// to where it was started from while that is there to go to.
    pub(in crate::app) fn leave_sign_in(&mut self, card: CardId) -> Task<Message> {
        if self.ended_terminal(card).is_none() {
            return Task::none();
        }
        match self.sign_in_origin(card) {
            Some(origin) => {
                let back = self.go_back_to(origin);
                // Asked for, so what keeps the tab open is said. Where the
                // conversation took its slot, there is no tab left to close.
                let close = if self.workspace.order().any(|id| id == card) {
                    self.begin_card_close(card)
                } else {
                    self.tidy_ended_terminal(card)
                };
                Task::batch([back, close])
            }
            None => self.begin_card_close(card),
        }
    }

    /// Brings `origin` forward for a reader whose sign-in started there.
    fn go_back_to(&mut self, origin: CardId) -> Task<Message> {
        let shown = Task::batch([
            // Its tab may have been closed while it carried on.
            self.bring_back(origin),
            self.open_in_slot(origin).unwrap_or_else(Task::none),
        ]);
        let focus = match self.workspace.focus(origin) {
            Ok(update) => {
                let focus = self.apply_viewport(update, true, DurableChange::None);
                // A control outside the panes, as a name being typed in the
                // sidebar, keeps the keyboard. A pane still travelling into
                // view is given it when it gets there.
                if self.card_holds_keyboard(origin) {
                    self.workspace.discard_widget_focus_request(origin);
                }
                focus
            }
            // It began to close since it was looked up.
            Err(_) => return shown,
        };
        let mut tasks = vec![
            shown,
            focus,
            self.note_chosen(origin),
            self.focus_pane_keyboard_unless_held_outside(origin),
        ];
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get(&origin) {
            let target = runtime.target;
            self.sign_ins.returned = Some(Returned {
                card: origin,
                turn: runtime.turn(),
                at: Instant::now(),
            });
            // The message to send again is the last thing there.
            tasks.push(self.handle_chat_ui(chat_ui::Action::Latest(target)));
        }
        Task::batch(tasks)
    }

    /// Puts the keyboard on what sends the message again, once the
    /// conversation a sign-in led back to offers that. A reader who has
    /// begun something else there, such as a search, or gone elsewhere,
    /// keeps the keyboard.
    pub(in crate::app) fn settle_sign_in_return(&mut self) -> Task<Message> {
        let Some(returned) = self.sign_ins.returned else {
            return Task::none();
        };
        let after = match self.cards.get(&returned.card) {
            Some(CardRuntime::Chat(runtime))
                if self.remembered_focus() == Some(returned.card)
                    && !self.workspace_inputs_blocked()
                    && runtime.turn() == returned.turn
                    && returned.at.elapsed() < SEND_AGAIN_WAIT =>
            {
                runtime.after_sign_in()
            }
            _ => AfterSignIn::Nothing,
        };
        match after {
            AfterSignIn::Waiting => Task::none(),
            AfterSignIn::Nothing => {
                self.sign_ins.returned = None;
                Task::none()
            }
            // The transcript may draw the control only after a later update,
            // so this stands until the control says it is there.
            AfterSignIn::Offers(control) => workspace_widget::offer_focus(
                [
                    self.card_header_widget_id(returned.card),
                    card_control_id(returned.card, "chat-composer"),
                ],
                control,
                Message::AccountUi(Action::SendAgainShown(Some(returned.card))),
                Message::AccountUi(Action::SendAgainShown(None)),
            )
            .map(cosmic::Action::App),
        }
    }

    /// Leaves the keyboard to a reader who pressed somewhere in a pane, as in
    /// the message box, rather than move it once there is a message to offer.
    pub(in crate::app) fn end_sign_in_return(&mut self) {
        self.sign_ins.returned = None;
    }

    /// Ends [`Self::settle_sign_in_return`]: focuses the control `card` was
    /// found to show, or leaves the keyboard where the reader has put it.
    pub(super) fn send_again_shown(&mut self, card: Option<CardId>) -> Task<Message> {
        let returned = self.sign_ins.returned.take();
        match (card, returned) {
            (Some(card), Some(returned))
                if returned.card == card
                    && self.remembered_focus() == Some(card)
                    && !self.workspace_inputs_blocked() =>
            {
                iced::widget::operation::focus(chat_ui::send_again_id(card))
                    .map(cosmic::Action::App)
            }
            _ => Task::none(),
        }
    }
}
