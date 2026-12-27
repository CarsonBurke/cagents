//! Continuing a chat its account stopped on another account, as the person
//! chooses: which accounts there are, the controls, and the daemon's move.
//!
//! A usage limit's line above the composer draws these, and so can any card
//! for a chat its account keeps from going on.

use super::*;
use crate::{
    control::ControlError,
    terminal_ipc::named::{
        ChatContinueOn, ChatContinueOnReply, LastMessage, LimitWaitChange, Unsaved,
    },
};
use cagents_ui_composer::history::Prompt;
use cagents_ui_transcript::chat_ui::continue_on_kept as kept;
use kept::{Said, still_there};

/// The person's choice of another account for a stopped chat, until the daemon
/// answers.
pub(super) struct Continuing {
    pub(super) account: AccountId,
    /// What its account refused, for a chat that turns out not to have it.
    pub(super) refused: Refused,
    /// Whether they took it back, which the daemon has yet to answer.
    pub(super) cancelling: bool,
}

/// The messages a chat's account refused since the last one it answered, as
/// the chat showed them when the person chose another.
#[derive(Debug, Clone, Default)]
pub(super) struct Refused {
    /// The oldest first.
    messages: Vec<RefusedMessage>,
    /// Every message of the reader's the chat showed.
    shown: Vec<Said>,
}

#[derive(Debug, Clone)]
struct RefusedMessage {
    /// As [`ResumePoint::message_id`] names it.
    id: Option<String>,
    /// None where the chat no longer has all of it, so it can't be sent as it
    /// was.
    prompt: Option<Prompt>,
    /// Whether the agent had begun on it.
    begun: bool,
    /// Which of [`Refused::shown`] it is.
    at: usize,
}

/// The messages of the reader's in `items`, each as the parts it has.
fn messages(provider: Provider, items: &[Arc<chat::Item>]) -> Vec<Vec<&Arc<chat::Item>>> {
    let mut messages: Vec<Vec<&Arc<chat::Item>>> = Vec::new();
    let mut before: Option<&Arc<chat::Item>> = None;
    for item in items {
        if !item.reader_message() {
            before = None;
            continue;
        }
        let continues = before.is_some_and(|before| {
            cagents_ui_composer::history::one_message(provider, before, item)
        });
        match messages.last_mut() {
            Some(message) if continues => message.push(item),
            _ => messages.push(vec![item]),
        }
        before = Some(item);
    }
    messages
}

fn said(messages: &[Vec<&Arc<chat::Item>>]) -> Vec<Said> {
    messages
        .iter()
        .map(|parts| Said::of(parts.iter().map(|item| &***item)))
        .collect()
}

impl Refused {
    fn of(provider: Provider, snapshot: &Snapshot) -> Self {
        let all = messages(provider, &snapshot.items);
        let mut refused = Vec::new();
        for asked in chat::unanswered::unanswered(provider, &snapshot.items) {
            for (at, parts) in all.iter().enumerate() {
                if !asked.items.iter().any(|item| Arc::ptr_eq(item, parts[0])) {
                    continue;
                }
                let parts: Vec<_> = parts.iter().copied().cloned().collect();
                refused.push(RefusedMessage {
                    id: ResumePoint::message_id(provider, &parts[0]).map(str::to_owned),
                    prompt: cagents_ui_composer::history::last_sent(provider, &parts),
                    begun: asked.worked,
                    at,
                });
            }
        }
        Self {
            messages: refused,
            shown: said(&all),
        }
    }

    /// Those the daemon says the chat may not have.
    fn only(mut self, unsaved: &Unsaved) -> Self {
        self.messages.retain(|message| match &message.id {
            Some(id) => unsaved.messages.contains(id),
            None => unsaved.known == LastMessage::Unknown,
        });
        self
    }

    /// How many of them the composer can have back.
    fn returning(&self) -> usize {
        let whole = |message: &&RefusedMessage| message.prompt.is_some();
        self.messages.iter().filter(whole).count()
    }

    /// That `chat` may not have these, which are back in the composer.
    fn lost_words(&self, chat: &str, known: LastMessage) -> String {
        let returning = self.returning();
        let one = returning == 1;
        let what = if one {
            "your last message, which is back here"
        } else {
            "your last messages, which are back here"
        };
        let it = if one { "it" } else { "them" };
        let words = if self.messages.iter().any(|message| message.begun) {
            format!(
                "{chat} may not have {what}. The agent had begun on {it}, so check what it did before you send {it} again."
            )
        } else if known == LastMessage::Unknown {
            format!("{chat} may not have {what}. Check before you send {it} again.")
        } else {
            format!("{chat} doesn't have {what} to send.")
        };
        match self.messages.len() - returning {
            0 => words,
            1 => format!("{words} Another has to be written again."),
            more => format!("{words} {more} others have to be written again."),
        }
    }
}

/// Why the daemon didn't say how the person's choice went.
#[derive(Debug, Clone)]
pub struct NoAnswer {
    pub(super) why: String,
    /// Whether the chat may have moved all the same: the daemon was asked, and
    /// its answer never came.
    pub(super) may_have_moved: bool,
}

const STAYS: &str = "This chat stays on the account it had.";

/// How a move the person chose ended, which outlasts the process that was
/// shown it.
pub(super) struct MoveNote {
    pub(super) text: String,
    said: Instant,
}

impl MoveNote {
    /// How long a chat may take to come back from a move.
    const LASTS: Duration = Duration::from_secs(120);

    fn new(text: String) -> Self {
        Self {
            text,
            said: Instant::now(),
        }
    }

    /// Whether a new pane of the chat still answers that move.
    pub(super) fn is_recent(&self) -> bool {
        self.said.elapsed() < Self::LASTS
    }
}

/// What its account refused, which the chat may not have where it is now. It
/// is kept until it is in the composer again, or known not to be needed there.
pub(super) struct Kept {
    refused: Refused,
    /// What the chat says once they are back.
    note: String,
    /// Whether it goes back at once. Otherwise only the chat's transcript
    /// tells whether it is needed.
    lost: bool,
    /// The process the chat was in, where it starts again on the same account.
    /// What its next one shows is settled, as nothing can yet move the chat.
    restarts: Option<Target>,
}

/// What becomes of what is [`Kept`] now.
#[derive(Debug, PartialEq, Eq)]
enum Fate {
    Returns,
    /// The transcript still ends with them, or can't be read yet.
    Waits,
    /// The chat has them, and went on from there.
    Settled,
}

impl Kept {
    /// Leaves only what the chat turns out not to have, where that returns.
    fn fate(&mut self, runtime: &Runtime) -> Fate {
        if self.lost {
            return Fate::Returns;
        }
        if self.restarts == Some(runtime.target) {
            return Fate::Waits;
        }
        let snapshot = &runtime.snapshot;
        let shows_all = !runtime.disconnected
            && !runtime.presentation_evicted
            && runtime.presents()
            && !runtime.retains_source_body()
            && !snapshot.history_loading
            && !snapshot.has_later
            && (snapshot.ready || runtime.is_saved_history_snapshot(snapshot));
        if !shows_all {
            return Fate::Waits;
        }
        let after = said(&messages(runtime.session.launch.provider, &snapshot.items));
        let Refused { messages, shown } = &mut self.refused;
        let shown = &*shown;
        let last = messages.last().map(|message| &shown[message.at]);
        // A move that is still under way can yet take them away.
        let ends_with_them = self.restarts.is_none() && last.is_some() && after.last() == last;
        let complete = !snapshot.has_earlier;
        let there = |message: &RefusedMessage| still_there(shown, message.at, &after, complete);
        if messages.iter().all(there) {
            return if ends_with_them {
                Fate::Waits
            } else {
                Fate::Settled
            };
        }
        messages.retain(|message| !there(message));
        Fate::Returns
    }
}

/// The accounts a chat can continue on, where there is one, and how far the
/// person's choice among them is.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct ContinueOn {
    /// What each is called and how its usage stands, beside its identity.
    accounts: Vec<(AccountId, String, String)>,
    /// The one being moved to, by name.
    going: Option<String>,
    /// Whether they took that back.
    cancelling: bool,
    /// Whether the list of several is open.
    open: bool,
}

impl ContinueOn {
    /// The control: the account's name where there is one, or what opens the
    /// [`Self::list`] of several. Uses primary weight on rate-limit cards where
    /// continuing on another account is the main recovery action, and respects
    /// `enabled` while a transition is already under way.
    pub(super) fn button(
        &self,
        target: Target,
        primary: bool,
        enabled: bool,
    ) -> Element<'static, Message> {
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
        let button = if primary && self.going.is_none() && !(self.open && self.accounts.len() >= 2)
        {
            crate::ui_controls::button::primary(label)
        } else {
            crate::ui_controls::button::secondary(label)
        };
        button
            .compact()
            .on_press_maybe(enabled.then(|| press.map(action)).flatten())
            .into()
    }

    /// What takes the choice back while the chat is on its way.
    pub(super) fn cancel(&self, target: Target) -> Option<Element<'static, Message>> {
        self.is_going().then(|| {
            crate::ui_controls::button::quiet("Cancel")
                .instead("Cancelling…", self.cancelling)
                .compact()
                .description("Don't continue on the other account")
                .on_press_maybe(
                    (!self.cancelling)
                        .then(|| action(Action::ChangeLimitWait(target, LimitWaitChange::Stop))),
                )
                .into()
        })
    }

    /// The accounts to choose from, once the person opened them.
    pub(super) fn list(&self, target: Target, enabled: bool) -> Option<Element<'static, Message>> {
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
                .on_press_maybe(
                    enabled.then(|| action(Action::ContinueOn(target, account.clone()))),
                )
                .into()
        });
        Some(
            widget::column::with_children(rows.collect::<Vec<_>>())
                .spacing(space::XXS)
                .into(),
        )
    }

    /// Whether the chat is on its way to the account the person chose.
    pub(super) fn is_going(&self) -> bool {
        self.going.is_some()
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
        if let Some(Continuing {
            account,
            cancelling,
            ..
        }) = self.chat_ui.continuing_on.get(&card)
        {
            return Some(ContinueOn {
                accounts: Vec::new(),
                going: Some(
                    self.account_label(account)
                        .unwrap_or_else(|| "the other account".into()),
                ),
                cancelling: *cancelling,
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
                let detail = match choice.shorter.filter(|shorter| shorter.warns) {
                    Some(shorter) if !choice.detail.is_empty() => {
                        format!("{} · {}", choice.detail, shorter.text)
                    }
                    Some(shorter) => shorter.text.clone(),
                    None => choice.detail.to_owned(),
                };
                (choice.id.clone(), choice.label.to_owned(), detail)
            })
            .collect();
        (!accounts.is_empty()).then(|| ContinueOn {
            accounts,
            going: None,
            cancelling: false,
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
        let refused = Refused::of(runtime.session.launch.provider, &runtime.snapshot);
        self.chat_ui.choosing_continue.remove(&card);
        self.chat_ui.kept_messages.remove(&card);
        self.chat_ui.move_notes.remove(&card);
        self.chat_ui.continuing_on.insert(
            card,
            Continuing {
                account,
                refused,
                cancelling: false,
            },
        );
        self.start_goes_first(card);
        let context = transport::Context::capture();
        cosmic::task::future(async move {
            let activity = Activity::MoveChat;
            let refused = |why| NoAnswer {
                why,
                may_have_moved: false,
            };
            let result = tokio::task::spawn_blocking(move || {
                let mut client = context
                    .connect_for(false, transport::Purpose::Mutation, activity)
                    .map_err(refused)?;
                client
                    .chat_continue_on(request)
                    .map_err(|error| NoAnswer {
                        may_have_moved: !matches!(
                            error,
                            ControlError::Remote { .. }
                                | ControlError::ConnectionRejected { .. }
                                | ControlError::NotSent(_)
                        ),
                        why: crate::app::request_failure::message(
                            error,
                            activity,
                            context.is_scoped(),
                        ),
                    })?
                    .ok_or_else(|| {
                        refused(crate::device_service::selected_outdated(
                            "can't move this chat to another account",
                        ))
                    })
            })
            .await
            .unwrap_or_else(|error| {
                Err(NoAnswer {
                    why: crate::app::request_failure::Failure::of(activity, error).into_text(),
                    may_have_moved: true,
                })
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
    /// itself doesn't, and gives them back what it lost on the way.
    pub(super) fn chat_continued_on(
        &mut self,
        card: CardId,
        result: Result<ChatContinueOnReply, NoAnswer>,
    ) {
        let (account, refused, cancelled) =
            self.chat_ui
                .continuing_on
                .remove(&card)
                .map_or_else(Default::default, |continuing| {
                    (
                        Some(continuing.account),
                        continuing.refused,
                        continuing.cancelling,
                    )
                });
        let there = || {
            let label = account
                .as_ref()
                .and_then(|account| self.account_label(account))
                .unwrap_or_else(|| "the other account".into());
            format!("This chat is on {label} now.")
        };
        let (now, unsaved) = match result {
            // Its transcript says it moved.
            Ok(ChatContinueOnReply::Continued) => return,
            // They took it back, and it is where it was.
            Ok(ChatContinueOnReply::Withdrawn { moved: false }) if cancelled => return,
            // Something else came first, which the chat may not show.
            Ok(ChatContinueOnReply::Withdrawn { moved: false }) => {
                self.say_of_move(card, STAYS.to_owned());
                return;
            }
            Ok(ChatContinueOnReply::Withdrawn { moved: true }) => {
                let note = format!("{} It wasn't asked to go on.", there());
                self.say_of_move(card, note);
                return;
            }
            Ok(ChatContinueOnReply::Moved(unsaved)) => (there(), unsaved),
            Ok(ChatContinueOnReply::Stayed { unsaved, why }) => {
                (why.unwrap_or_else(|| STAYS.into()), unsaved)
            }
            Err(unanswered) => {
                self.say_of_move(card, unanswered.why);
                if unanswered.may_have_moved {
                    self.keep_refused(card, refused, String::new(), false);
                }
                return;
            }
        };
        let refused = refused.only(&unsaved);
        if refused.returning() == 0 {
            self.say_of_move(card, format!("{now} Send your message again to go on."));
            return;
        }
        let note = format!("{now} {}", refused.lost_words("It", unsaved.known));
        self.keep_refused(card, refused, note, true);
    }

    /// Says how the move of `card`'s chat ended, in that chat only. The
    /// process it went to, or came back in, may open its pane only later, or
    /// another may replace it again, so the note is kept for that pane too.
    fn say_of_move(&mut self, card: CardId, note: String) {
        if !self
            .card_state(card)
            .is_some_and(|state| state.existence.is_open())
        {
            return;
        }
        let runtime = match self.cards.get_mut(&card) {
            Some(CardRuntime::Chat(runtime)) => Some(runtime.as_mut()),
            _ => self.chat_ui.parked.get_mut(&card).map(Box::as_mut),
        };
        if let Some(runtime) = runtime {
            runtime.note_attempt(note.clone());
        }
        self.chat_ui.move_notes.insert(card, MoveNote::new(note));
    }

    /// Forgets each note the pane's reader has since put away, or answered by
    /// changing the draft.
    pub(super) fn forget_answered_move_notes(&mut self) {
        let cards = &self.cards;
        self.chat_ui
            .move_notes
            .retain(|card, note| match cards.get(card) {
                Some(CardRuntime::Chat(runtime)) => {
                    runtime.composer_note() == Some(note.text.as_str())
                }
                _ => note.is_recent(),
            });
    }

    /// Keeps what a refused sign-in left unanswered in `card`'s chat, which is
    /// about to start again. An agent can refuse a message before it saves it,
    /// and the conversation it then loads doesn't have it.
    pub(super) fn keep_unanswered_over_restart(&mut self, card: CardId) {
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) else {
            return;
        };
        // Scrolled up, the pane doesn't hold what was asked last, and an older
        // message was answered.
        if runtime.auth_error().is_none() || runtime.snapshot.has_later {
            return;
        }
        // Kept over an earlier try that didn't get as far as the transcript,
        // which this one may no longer show.
        let kept = self.chat_ui.kept_messages.get(&card);
        if kept.is_some_and(|kept| kept.restarts.is_some()) {
            return;
        }
        let refused = Refused::of(runtime.session.launch.provider, &runtime.snapshot);
        let kept = Kept {
            restarts: Some(runtime.target),
            refused,
            note: String::new(),
            lost: false,
        };
        self.keep(card, kept);
    }

    /// Keeps what `card`'s chat may have lost until it is back in the
    /// composer.
    fn keep_refused(&mut self, card: CardId, refused: Refused, note: String, lost: bool) {
        let kept = Kept {
            refused,
            note,
            lost,
            restarts: None,
        };
        self.keep(card, kept);
    }

    fn keep(&mut self, card: CardId, kept: Kept) {
        if kept.refused.returning() > 0
            && self
                .card_state(card)
                .is_some_and(|state| state.existence.is_open())
        {
            self.chat_ui.kept_messages.insert(card, kept);
            self.return_kept_messages();
        }
    }

    /// Puts what each chat turned out not to have back in its composer, ahead
    /// of what was typed there since.
    pub(super) fn return_kept_messages(&mut self) {
        if self.chat_ui.kept_messages.is_empty() {
            return;
        }
        for (card, mut kept) in std::mem::take(&mut self.chat_ui.kept_messages) {
            let runtime = match self.cards.get_mut(&card) {
                Some(CardRuntime::Chat(runtime)) => Some(runtime.as_mut()),
                _ => self.chat_ui.parked.get_mut(&card).map(Box::as_mut),
            };
            // A pane between two processes has none for a moment.
            let fate = runtime
                .as_deref()
                .map_or(Fate::Waits, |runtime| kept.fate(runtime));
            match (fate, runtime) {
                // The one it lost is one that can't be sent again as it was.
                (Fate::Returns, Some(runtime)) if kept.refused.returning() == 0 => {
                    let note = "This chat may not have your last message. Check before you write it again.";
                    runtime.note_attempt(note);
                    self.chat_ui
                        .move_notes
                        .insert(card, MoveNote::new(note.into()));
                }
                (Fate::Returns, Some(runtime)) => {
                    let note = if kept.lost {
                        kept.note
                    } else {
                        kept.refused.lost_words("This chat", LastMessage::Unknown)
                    };
                    let messages = kept.refused.messages.into_iter().rev();
                    for prompt in messages.filter_map(|message| message.prompt) {
                        runtime.prepend_to_draft(&prompt.text, prompt.attachments);
                    }
                    runtime.note_attempt(note.clone());
                    self.chat_ui.move_notes.insert(card, MoveNote::new(note));
                }
                (Fate::Settled, _) => {}
                (Fate::Waits | Fate::Returns, _) => {
                    self.chat_ui.kept_messages.insert(card, kept);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
