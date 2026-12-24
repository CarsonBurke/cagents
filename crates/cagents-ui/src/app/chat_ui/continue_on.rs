//! Continuing a chat its account stopped on another account, as the person
//! chooses: which accounts there are, the controls, and the daemon's move.
//!
//! A usage limit's line above the composer draws these, and so can any card
//! for a chat its account keeps from going on.

use super::*;
use crate::terminal_ipc::named::{ChatContinueOn, ChatContinueOnReply};

/// The accounts a chat can continue on, where there is one, and how far the
/// person's choice among them is.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct ContinueOn {
    /// What each is called and how its usage stands, beside its identity.
    accounts: Vec<(AccountId, String, String)>,
    /// The one being moved to, by name.
    going: Option<String>,
    /// Whether the list of several is open.
    open: bool,
}

impl ContinueOn {
    /// The control: the account's name where there is one, or what opens the
    /// [`Self::list`] of several.
    pub(super) fn button(&self, target: Target) -> Element<'static, Message> {
        let (label, press) = match (&self.going, self.accounts.as_slice()) {
            (Some(going), _) => (format!("Continuing on {going}…"), None),
            (None, [(account, label, _)]) => (
                format!("Continue on {label}"),
                Some(Action::ContinueOn(target, account.clone())),
            ),
            (None, _) => (
                if self.open {
                    "Hide accounts"
                } else {
                    "Choose another account"
                }
                .to_owned(),
                Some(Action::ToggleContinueOn(target)),
            ),
        };
        crate::ui_controls::button::secondary(label)
            .compact()
            .on_press_maybe(press.map(action))
            .into()
    }

    /// The accounts to choose from, once the person opened them.
    pub(super) fn list(&self, target: Target) -> Option<Element<'static, Message>> {
        if !self.open || self.going.is_some() || self.accounts.len() < 2 {
            return None;
        }
        let rows = self.accounts.iter().map(|(account, label, detail)| {
            let words = if detail.is_empty() {
                format!("Continue on {label}")
            } else {
                format!("Continue on {label} · {detail}")
            };
            crate::ui_controls::button::quiet(words)
                .compact()
                .on_press(action(Action::ContinueOn(target, account.clone())))
                .into()
        });
        Some(
            widget::column::with_children(rows.collect::<Vec<_>>())
                .spacing(space::XXS)
                .into(),
        )
    }

    /// What to press to continue elsewhere, as the control is labelled.
    pub(super) fn label(&self) -> String {
        match self.accounts.as_slice() {
            [(_, label, _)] => format!("Continue on {label}"),
            _ => "Choose another account".to_owned(),
        }
    }
}

impl Cagents {
    /// The other accounts with room for `runtime`'s chat, where it keeps the
    /// account that stopped it. Any other goes on elsewhere by itself.
    pub(super) fn accounts_to_continue_on(&self, runtime: &Runtime) -> Option<ContinueOn> {
        if runtime.disconnected || !self.chat_holds_account(runtime) {
            return None;
        }
        self.accounts_to_choose(runtime)
    }

    /// The other accounts with room for `runtime`'s chat, which this
    /// computer's daemon can continue it on.
    pub(super) fn accounts_to_choose(&self, runtime: &Runtime) -> Option<ContinueOn> {
        let card = runtime.target.card;
        let launch = &runtime.session.launch;
        let provider = launch.provider;
        if runtime.is_draft()
            || runtime.snapshot.busy
            || runtime.closed_elsewhere
            || !matches!(provider, Provider::Claude | Provider::Codex)
            || self.card_device(card) != crate::device::DeviceKey::Primary
            || self
                .card_endpoint(card)
                .is_ok_and(|endpoint| endpoint.is_remote())
        {
            return None;
        }
        // The chat may be on the account by now, which leaves it no choice.
        if let Some(account) = self.chat_ui.continuing_on.get(&card) {
            return Some(ContinueOn {
                accounts: Vec::new(),
                going: Some(
                    self.account_label(account)
                        .unwrap_or_else(|| "the other account".into()),
                ),
                open: false,
            });
        }
        if self.chat_account_move_pending(card) {
            return None;
        }
        let current = self.known_account(&self.chat_account(provider, &launch.recipe)?)?;
        let model = runtime.chosen_model().id;
        let accounts: Vec<_> = self
            .chat_accounts(provider, &launch.recipe)?
            .choices
            .into_iter()
            .filter(|choice| {
                !choice.selected
                    && self
                        .available_routing_account(&current, Some(choice.id), model)
                        .is_some()
            })
            .map(|choice| {
                (
                    choice.id.clone(),
                    choice.label.to_owned(),
                    choice.detail.to_owned(),
                )
            })
            .collect();
        (!accounts.is_empty()).then(|| ContinueOn {
            accounts,
            going: None,
            open: self.chat_ui.choosing_continue.contains(&card),
        })
    }

    /// Has the daemon continue `target`'s chat on `account`. The pane then
    /// follows the chat as it does when cagents moves one.
    pub(super) fn continue_chat_on(&mut self, target: Target, account: AccountId) -> Task<Message> {
        use crate::app::{request_failure::Activity, work_ui::transport};

        let card = target.card;
        // What was offered may have changed since the press.
        let Some(runtime) = self.chat_runtime(target).filter(|runtime| {
            self.accounts_to_choose(runtime)
                .is_some_and(|offer| offer.accounts.iter().any(|(id, ..)| *id == account))
        }) else {
            return Task::none();
        };
        let request = ChatContinueOn {
            chat: runtime.session.id,
            account: account.clone(),
        };
        self.chat_ui.choosing_continue.remove(&card);
        self.chat_ui.continuing_on.insert(card, account);
        let context = transport::Context::capture();
        cosmic::task::future(async move {
            let activity = Activity::MoveChat;
            let result = tokio::task::spawn_blocking(move || {
                let mut client =
                    context.connect_for(false, transport::Purpose::Mutation, activity)?;
                client
                    .chat_continue_on(request)
                    .map_err(|error| {
                        crate::app::request_failure::message(error, activity, context.is_scoped())
                    })?
                    .ok_or_else(|| {
                        "cagents was updated but still runs its older version in the background. \
                         Restart cagents, then try again."
                            .into()
                    })
            })
            .await
            .unwrap_or_else(|error| {
                Err(crate::app::request_failure::Failure::of(activity, error).into_text())
            });
            Message::ChatUi(Action::ContinuedOn(card, result))
        })
    }

    pub(super) fn toggle_continue_on(&mut self, target: Target) {
        let open = &mut self.chat_ui.choosing_continue;
        if !open.remove(&target.card) {
            open.insert(target.card);
        }
    }

    /// Says how the person's move of `card`'s chat ended, where the chat
    /// itself doesn't.
    pub(super) fn chat_continued_on(
        &mut self,
        card: CardId,
        result: Result<ChatContinueOnReply, String>,
    ) {
        let account = self.chat_ui.continuing_on.remove(&card);
        let note = match result {
            // Its transcript says it moved, or does what the person asked for
            // instead.
            Ok(ChatContinueOnReply::Continued | ChatContinueOnReply::Withdrawn) => return,
            Ok(ChatContinueOnReply::Moved) => {
                let label = account
                    .and_then(|account| self.account_label(&account))
                    .unwrap_or_else(|| "the other account".into());
                format!("This chat is on {label} now. Send your message again to go on.")
            }
            Err(failure) => failure,
        };
        self.say_in_chat(card, note);
    }
}

#[cfg(test)]
mod tests;
