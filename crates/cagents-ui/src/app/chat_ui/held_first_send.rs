//! A new chat's first message waits for its channel or project to load into
//! the shared workspace (#2697).
//!
//! The daemon starts a shared pane's first message only once the registry
//! lists the pane, and a scope that is still seeding or held back has not
//! published it. Rather than asking the daemon to start a pane it cannot
//! find, the accepted message waits on the transcript where it will appear,
//! and the reconcile that admits its scope starts it. A scope the registry
//! refused returns the message to the composer with a Retry.
//!
//! Loading is normally over in a moment. When it isn't, the waiting line says
//! what holds the scope back, with a way to that where there is one (#3578).
use super::*;
use crate::app::shared_views::{PaneHold, SavedCheckoutWait, ScopeBlocker};
use crate::workspace_model::views::Scope;

/// How long a first message waits before its line says why.
const REASON_AFTER: std::time::Duration = std::time::Duration::from_secs(5);

/// The start a held first message makes once its scope is admitted.
pub(super) struct Hold {
    start: crate::terminal_ipc::PaneChatStart,
    /// The channel or project the message was sent in. It starts there or
    /// not at all.
    scope: Scope,
    held_at: Instant,
    /// Whether the wait has been looked into since it grew long. Some waits
    /// have nothing to add, so this says more than `reason` does.
    explained: bool,
    reason: Option<Reason>,
}

/// Why a first message still waits, as its line says it.
#[derive(Hash)]
pub(super) struct Reason {
    cause: Cause,
    /// Written once for each cause: a pane renamed meanwhile would otherwise
    /// have the line announced again.
    text: String,
}

/// What holds a first message back.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Cause {
    /// The window is still bringing its saved work back.
    Reopening,
    /// The daemon has yet to answer whether it has a registry.
    NoAnswer,
    /// The disk has no room to record what loads here.
    FullDisk,
    /// The project of this saved channel isn't loaded.
    Project,
    /// What this pane still has.
    Pane { pane: CardId, hold: PaneHold },
    /// What is kept for the shared pane that replaces this one, and which
    /// this window can't show before it does.
    Successor(CardId),
    /// A view sharing a pane couldn't load. `retry` is whether it can be
    /// offered again now, or none where that would not load it.
    Refused { view: Scope, retry: Option<bool> },
    /// A view sharing a pane is not one this window has open.
    NotOpen(Scope),
    /// A view sharing a pane is still loading.
    Loading(Scope),
    /// Nothing more than a slow load.
    Slow,
}

impl Reason {
    pub(super) fn text(&self) -> &str {
        &self.text
    }

    /// Whether the wait can end without the reader doing anything.
    pub(super) fn passes(&self) -> bool {
        match self.cause {
            Cause::Pane { hold, .. } => hold == PaneHold::UnderWay,
            Cause::Successor(_) | Cause::Refused { .. } | Cause::NotOpen(_) | Cause::FullDisk => {
                false
            }
            Cause::Reopening
            | Cause::NoAnswer
            | Cause::Project
            | Cause::Loading(_)
            | Cause::Slow => true,
        }
    }

    /// The button that goes to what holds the message, or tries it again.
    pub(super) fn control(&self) -> Option<Element<'static, Message>> {
        let (label, press) = match self.cause {
            Cause::Pane { pane, .. } => (
                "Show",
                Some(Message::Palette(crate::app::palette_ui::Action::FocusPane(
                    pane,
                ))),
            ),
            Cause::Refused { retry, .. } => (
                CommonAction::TryAgain.label(),
                retry?.then_some(Message::RetrySharedViewSeeds),
            ),
            Cause::Reopening
            | Cause::NoAnswer
            | Cause::FullDisk
            | Cause::Project
            | Cause::Successor(_)
            | Cause::NotOpen(_)
            | Cause::Loading(_)
            | Cause::Slow => return None,
        };
        Some(
            crate::ui_controls::button::quiet(label)
                .on_press_maybe(press)
                .into(),
        )
    }
}

/// What a line calls `scope`.
fn scope_kind(scope: &Scope) -> &'static str {
    match scope {
        Scope::Channel(_) => "channel",
        Scope::Worktree { .. } => "project",
    }
}

impl Hold {
    /// Why the message still waits, once it has waited long enough to say.
    pub(super) fn reason(&self) -> Option<&Reason> {
        self.reason.as_ref()
    }

    /// A hold in a channel, saying `reason` once one is given.
    #[cfg(test)]
    pub(super) fn for_test(source: chat::Session, reason: Option<&str>) -> Self {
        Self {
            start: crate::terminal_ipc::PaneChatStart {
                registry: crate::workspace_model::NO_REGISTRY,
                card: CardId::new(),
                source,
                allow_local: false,
            },
            scope: Scope::Channel(crate::model::ChannelId::new()),
            held_at: Instant::now(),
            explained: reason.is_some(),
            reason: reason.map(|text| Reason {
                cause: Cause::Slow,
                text: text.into(),
            }),
        }
    }

    pub(super) fn waiting(&self) -> &'static str {
        match self.scope {
            Scope::Channel(_) => "Waiting for this channel to load…",
            Scope::Worktree { .. } => "Waiting for this project to load…",
        }
    }

    /// What Enter and Send say about another message meanwhile.
    pub(super) fn refusal(&self) -> &'static str {
        match self.scope {
            Scope::Channel(_) => {
                "Your first message is waiting for this channel to load. Send this one after it."
            }
            Scope::Worktree { .. } => {
                "Your first message is waiting for this project to load. Send this one after it."
            }
        }
    }
}

fn refusal(scope: &Scope) -> &'static str {
    match scope {
        Scope::Channel(_) => {
            "This channel couldn't load, so your message wasn't sent. It's kept here. Press Try again to load the channel and send it."
        }
        Scope::Worktree { .. } => {
            "This project couldn't load, so your message wasn't sent. It's kept here. Press Try again to load the project and send it."
        }
    }
}

impl Cagents {
    /// Whether `card`'s first message waits for its scope's admission.
    pub(in crate::app) fn first_send_held(&self, card: CardId) -> bool {
        matches!(
            self.cards.get(&card),
            Some(CardRuntime::Chat(runtime))
                if runtime.queued.as_ref().is_some_and(|queued| queued.admission.is_some())
        )
    }

    /// Holds an accepted first message, already queued on its runtime, until
    /// its scope is admitted. Nothing is asked of the daemon meanwhile.
    pub(super) fn hold_first_send(
        &mut self,
        target: Target,
        start: crate::terminal_ipc::PaneChatStart,
        scope: Scope,
    ) -> Task<Message> {
        let Some(queued) = self
            .chat_card_runtime_mut(target)
            .and_then(|runtime| runtime.queued.as_mut())
        else {
            return Task::none();
        };
        queued.admission = Some(Hold {
            start,
            scope,
            held_at: Instant::now(),
            explained: false,
            reason: None,
        });
        self.chat_ui.admission_holds.insert(target.card);
        Task::none()
    }

    fn first_send_hold(&self, card: CardId) -> Option<&Hold> {
        match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) => runtime.queued.as_ref()?.admission.as_ref(),
            _ => None,
        }
    }

    /// When the next held first message has waited long enough to say why.
    /// Once looked into, a hold owes no further wake: whatever changes its
    /// cause is an update, which looks again.
    pub(in crate::app) fn first_send_reason_due(&self) -> Option<Instant> {
        self.chat_ui
            .admission_holds
            .iter()
            .filter_map(|card| self.first_send_hold(*card))
            .filter(|hold| !hold.explained)
            .map(|hold| hold.held_at + REASON_AFTER)
            .min()
    }

    /// Has each first message that has waited long enough say what holds it
    /// now. Runs after every update, so the line follows a changed cause.
    pub(in crate::app) fn explain_first_send_holds(&mut self) {
        if self.chat_ui.admission_holds.is_empty() {
            return;
        }
        let now = Instant::now();
        for card in self.chat_ui.admission_holds.clone() {
            let Some(hold) = self.first_send_hold(card) else {
                continue;
            };
            if now < hold.held_at + REASON_AFTER {
                continue;
            }
            let cause = self.first_send_hold_cause(card, &hold.scope);
            if hold.explained && hold.reason.as_ref().map(|reason| &reason.cause) == cause.as_ref()
            {
                continue;
            }
            // The pane that held the scope back has just let go of it, so the
            // wait ends with the next reconcile. Asked once: this cause is
            // then no longer a change.
            let freed = cause.is_none()
                && matches!(
                    self.shared_views.blockers.get(&hold.scope),
                    Some(ScopeBlocker::Pane { .. })
                );
            let reason = cause.map(|cause| Reason {
                text: self.first_send_hold_text(&hold.scope, &cause),
                cause,
            });
            if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card)
                && let Some(hold) = runtime
                    .queued
                    .as_mut()
                    .and_then(|queued| queued.admission.as_mut())
            {
                hold.explained = true;
                hold.reason = reason;
            }
            if freed {
                self.refresh_ui.hasten_reconciliation();
            }
        }
    }

    /// What holds `card`'s first message in `scope`. None where the plain
    /// waiting line already says as much as there is to say.
    fn first_send_hold_cause(&self, card: CardId, scope: &Scope) -> Option<Cause> {
        let shared = &self.shared_views;
        if self.workspace_write_held() {
            return Some(Cause::Reopening);
        }
        if self.shared_registry_connecting() {
            return Some(Cause::NoAnswer);
        }
        if self.deleting_card_reason(card).is_some()
            || matches!(scope, Scope::Channel(id) if self.channel_ui.was_deleted(*id) || self.channel_ui.is_deleting(*id))
        {
            return None;
        }
        let saved_checkout = shared.awaiting_saved_checkouts.get(scope);
        // Both the seed and the channel it may wait for are edits, which the
        // publisher keeps until the disk has room.
        let publishing = shared.is_seeding(scope)
            || matches!(saved_checkout, Some(SavedCheckoutWait::Publication { .. }));
        if shared.disk_full && publishing {
            return Some(Cause::FullDisk);
        }
        match saved_checkout {
            Some(SavedCheckoutWait::Project) => return Some(Cause::Project),
            Some(SavedCheckoutWait::Publication { .. }) => return Some(Cause::Slow),
            None => {}
        }
        Some(match shared.blockers.get(scope) {
            Some(&ScopeBlocker::Pane {
                alias,
                shared,
                taken,
            }) => {
                let (pane, hold) = self.pane_holding(alias, shared, taken)?;
                if self
                    .card_state(pane)
                    .is_some_and(|card| card.existence.is_open())
                {
                    Cause::Pane { pane, hold }
                } else {
                    Cause::Successor(alias)
                }
            }
            Some(ScopeBlocker::View(view)) => {
                if !self.view_scope_open_here(view) {
                    Cause::NotOpen(view.clone())
                } else if shared.refused_saved_checkouts.contains_key(view)
                    || (shared.seed_failures.contains_key(view) && !shared.is_seeding(view))
                {
                    Cause::Refused {
                        view: view.clone(),
                        // Retry offers no view that is itself held back.
                        retry: (!shared.blocked.contains(view))
                            .then(|| self.can_retry_view_seeds()),
                    }
                } else {
                    Cause::Loading(view.clone())
                }
            }
            None => Cause::Slow,
        })
    }

    fn first_send_hold_text(&self, scope: &Scope, cause: &Cause) -> String {
        let kind = scope_kind(scope);
        let shares = |view: &Scope| {
            let name = self
                .view_scope_name(view)
                .or_else(|| self.elsewhere_scope_name(view))
                .map_or_else(
                    || format!("another {}", scope_kind(view)),
                    |name| format!("\u{201c}{name}\u{201d}"),
                );
            format!("This {kind} shares a pane with {name}")
        };
        match cause {
            Cause::Reopening => {
                "Your projects are still loading. This sends once they have.".into()
            }
            Cause::FullDisk => format!("{} This sends once there is space.", Self::full_disk()),
            Cause::Project => {
                format!("This {kind}'s project hasn't loaded yet. This sends once it does.")
            }
            Cause::NoAnswer => match crate::device::selected() {
                Some(device) => {
                    format!(
                        "{} hasn't answered yet. This sends once it does.",
                        device.name
                    )
                }
                None => "cagents' background service hasn't answered yet. This sends once it does."
                    .into(),
            },
            Cause::Pane { pane, hold } => {
                let pane = self.alias_name(*pane);
                match hold {
                    PaneHold::Closed => format!(
                        "{pane} was closed in another window and is holding this {kind} back. Copy what you need from it, then close it."
                    ),
                    PaneHold::Unfinished => format!(
                        "{pane} has something unsent or unfinished and is holding this {kind} back. Finish or discard it there."
                    ),
                    PaneHold::Parked => format!(
                        "{pane} still has its chat open behind the terminal and is holding this {kind} back."
                    ),
                    PaneHold::UnderWay => {
                        format!("{pane} isn't finished yet and is holding this {kind} back.")
                    }
                }
            }
            Cause::Successor(alias) => format!(
                "{} has a newer copy with unsent work, which is holding this {kind} back.",
                self.alias_name(*alias)
            ),
            Cause::Refused { view, .. } => format!("{}, which couldn't load.", shares(view)),
            Cause::NotOpen(view) => {
                format!("{}, which isn't open in this window.", shares(view))
            }
            Cause::Loading(view) => format!("{}, which is still loading.", shares(view)),
            Cause::Slow => {
                format!("This {kind} is taking a while to load. This sends once it does.")
            }
        }
    }

    /// What the other windows call `scope`, which this one doesn't have open.
    fn elsewhere_scope_name(&self, scope: &Scope) -> Option<String> {
        let model = &self.workspace_model;
        let name = match scope {
            Scope::Channel(id) => {
                &model
                    .channels
                    .iter()
                    .find(|channel| channel.id == *id && !channel.internal)?
                    .title
            }
            Scope::Worktree { repository, .. } => {
                &model
                    .projects
                    .iter()
                    .find(|project| project.repository == *repository)?
                    .name
            }
        };
        let name = name.trim();
        (!name.is_empty()).then(|| name.to_owned())
    }

    /// Has `card`'s first message wait as long as it takes to say why.
    #[cfg(test)]
    pub(in crate::app) fn age_first_send_hold(&mut self, card: CardId) {
        let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) else {
            panic!("the held message's chat is open");
        };
        let hold = runtime
            .queued
            .as_mut()
            .and_then(|queued| queued.admission.as_mut())
            .expect("the first message is held");
        hold.held_at = hold
            .held_at
            .checked_sub(REASON_AFTER)
            .expect("the clock has run that long");
    }

    /// Returns a first message to its composer because the registry refused
    /// its scope. Nothing was started for it.
    pub(super) fn refuse_first_send(&mut self, target: Target, scope: &Scope) -> Task<Message> {
        if self
            .shared_views
            .refused_saved_checkouts
            .contains_key(scope)
        {
            return self.unhold_first_send(
                target,
                "Not sent: this channel isn't shared yet. The notice above says why.",
            );
        }
        self.chat_ui.admission_holds.remove(&target.card);
        let Some(runtime) = self.chat_card_runtime_mut(target) else {
            return Task::none();
        };
        let source = runtime
            .queued
            .as_ref()
            .and_then(|queued| queued.shared_source.clone());
        self.unqueue_draft(target.card);
        if let Some(runtime) = self.chat_card_runtime_mut(target) {
            runtime.view_refused = Some(scope.clone());
            runtime.error = Some(refusal(scope).into());
        }
        self.chat_ui.view_refusals.insert(target.card);
        self.restore_held_first_send(target, source)
    }

    /// An unavailable registry cannot reserve a new chat. Give back both
    /// saved messages waiting for admission and saves still awaiting receipts.
    /// The old receipt must remain harmless after the registry reconnects.
    pub(in crate::app) fn refuse_first_sends_without_registry(&mut self) -> Task<Message> {
        let saving = self
            .chat_ui
            .draft_checkpoints
            .values()
            .filter(|pending| {
                matches!(self.chat_ui.phases.get(&pending.target.card),
                Some(Phase::SavingDraft { target }) if *target == pending.target)
            })
            .map(|pending| (pending.target, pending.source.clone()))
            .collect::<Vec<_>>();
        let mut tasks = Vec::with_capacity(saving.len() + 1);
        for (target, source) in saving {
            self.chat_ui.phases.remove(&target.card);
            self.release_draft_start_capture(target.card);
            if let Some(runtime) = self.chat_card_runtime_mut(target) {
                runtime.error = Some(FIRST_SEND_WORKSPACE_UNAVAILABLE.into());
            }
            tasks.push(self.restore_failed_draft_start_focus(target, &source));
        }
        tasks.push(self.settle_first_send_holds(Some(FIRST_SEND_WORKSPACE_UNAVAILABLE)));
        Task::batch(tasks)
    }

    /// Starts each held first message whose scope this reconcile admitted,
    /// after the reconcile queued its pane's Insert; returns to the composer
    /// one whose scope was refused, or whose pane was closed or refused
    /// elsewhere. The daemon still retries a start that reaches it before the
    /// Insert does, so ordering between the two connections is not needed.
    pub(in crate::app) fn release_admitted_first_sends(&mut self) -> Task<Message> {
        self.settle_first_send_holds(
            self.shared_views
                .registry_unavailable
                .then_some(FIRST_SEND_WORKSPACE_UNAVAILABLE),
        )
    }

    fn settle_first_send_holds(&mut self, refusal: Option<&'static str>) -> Task<Message> {
        if self.shared_views.reopening.is_some() {
            if refusal.is_none() {
                return Task::none();
            }
        } else {
            self.withdraw_settled_view_refusals();
        }
        if self.chat_ui.admission_holds.is_empty() {
            return Task::none();
        }
        let mut tasks = Vec::new();
        for card in self.chat_ui.admission_holds.clone() {
            let held = match self.cards.get(&card) {
                Some(CardRuntime::Chat(runtime)) if runtime.is_draft() => runtime
                    .queued
                    .as_ref()
                    .and_then(|queued| queued.admission.as_ref())
                    .map(|hold| (runtime.target, hold.start.registry, hold.scope.clone())),
                _ => None,
            };
            // Taken back, closed or replaced since: nothing to start.
            let Some((target, registry, held_scope)) = held else {
                self.chat_ui.admission_holds.remove(&card);
                continue;
            };
            if let Some(refusal) = refusal {
                tasks.push(self.unhold_first_send(target, refusal));
                continue;
            }
            // A message sent while the registry was still connecting was
            // bound to none, and starts in whichever registry this window
            // then joined; one bound to a registry this window has since left
            // must not start in another. Nor does one whose pane has left the
            // channel or project it was sent in start in another.
            let identity = self.workspace_model.identity;
            let Some(scope) = self.draft_start_scope(card).filter(|scope| {
                *scope == held_scope
                    && (registry == identity || registry == crate::workspace_model::NO_REGISTRY)
            }) else {
                tasks.push(self.unhold_first_send(
                    target,
                    "Your projects changed before this message was sent. Nothing was started; your message is kept, so send it again when ready.",
                ));
                continue;
            };
            // No session starts in a project or worktree being removed, as
            // none starts for a first message sent there. Held, the message
            // goes with its pane, or starts once a removal that fails ends.
            if self.deleting_card_reason(card).is_some() {
                continue;
            }
            // The reconcile publishes a scope's new panes; this only covers a
            // pane whose scope was admitted without its projection changing.
            if !self.shared_views.attached.contains(&card) {
                self.publish_new_managed_pane(scope.clone(), card);
            }
            match self.first_send_admission(card, &scope) {
                super::super::shared_views::FirstSendAdmission::Waiting => continue,
                super::super::shared_views::FirstSendAdmission::Refused => {
                    tasks.push(self.refuse_first_send(target, &scope));
                    continue;
                }
                super::super::shared_views::FirstSendAdmission::Admitted => {}
            }
            if self.shared_chat_creation_revoked(card, Some(&scope)) {
                tasks.push(self.unhold_first_send(
                    target,
                    "This pane was closed or its creation was refused. Nothing was started. Your draft is kept; copy it before closing this pane.",
                ));
                continue;
            }
            if let Some((reason, note)) = self
                .chat_runtime(target)
                .and_then(|runtime| runtime.queued.as_ref())
                .and_then(|queued| {
                    self.attachments_elsewhere_refusal(card, &queued.prompt.attachments)
                })
            {
                reason.record(target.card, target.generation);
                tasks.push(self.unhold_first_send(target, &note));
                continue;
            }
            self.chat_ui.admission_holds.remove(&card);
            let Some((session, mut start)) =
                self.chat_card_runtime_mut(target).and_then(|runtime| {
                    let queued = runtime.queued.as_mut()?;
                    Some((queued.draft.clone(), queued.admission.take()?.start))
                })
            else {
                continue;
            };
            start.registry = identity;
            // A pane whose publication the registry refused while it waited
            // is this window's alone now, and starts here.
            start.allow_local |= self.durable.local_only_cards.contains(&card);
            tasks.push(self.start_chat_with_admission(
                card,
                session,
                chat::Intent::Start,
                None,
                false,
                None,
                Some(start),
                None,
                false,
            ));
        }
        Task::batch(tasks)
    }

    /// Returns a held first message to its composer with `error`.
    fn unhold_first_send(&mut self, target: Target, error: &str) -> Task<Message> {
        self.chat_ui.admission_holds.remove(&target.card);
        let Some(runtime) = self.chat_card_runtime_mut(target) else {
            return Task::none();
        };
        let source = runtime
            .queued
            .as_ref()
            .and_then(|queued| queued.shared_source.clone());
        self.unqueue_draft(target.card);
        if let Some(runtime) = self.chat_card_runtime_mut(target) {
            runtime.error = Some(error.into());
        }
        self.restore_held_first_send(target, source)
    }

    fn restore_held_first_send(
        &mut self,
        target: Target,
        source: Option<CardKind>,
    ) -> Task<Message> {
        let restored = match source {
            Some(source) => self.restore_unadmitted_first_send(target, source),
            None => self.adopt_stored_draft_session(target.card),
        };
        let focus = self
            .chat_card_runtime_mut(target)
            .map(|runtime| runtime.session.clone())
            .map_or_else(Task::none, |session| {
                self.restore_failed_draft_start_focus(target, &session)
            });
        Task::batch([restored, focus])
    }

    /// Offers the refused scope to the shared workspace again and sends the
    /// message that came back. Its start then waits for the scope as any
    /// first message does, so a second refusal returns it here again.
    pub(super) fn retry_refused_view_send(&mut self, target: Target) -> Task<Message> {
        let Some(runtime) = self.chat_card_runtime_mut(target) else {
            return Task::none();
        };
        let Some(scope) = runtime.view_refused.take() else {
            return Task::none();
        };
        runtime.error = None;
        self.chat_ui.view_refusals.remove(&target.card);
        // A pane moved elsewhere since sends where it is now; the channel it
        // left is not offered again for it.
        if self.draft_start_scope(target.card).as_ref() == Some(&scope) {
            self.retry_view_seed(&scope);
        }
        self.handle_chat_ui(Action::Submit(target, PromptMode::Send))
    }

    /// Takes the refusal notice and its Retry off each pane whose channel or
    /// project has loaded since, as by the workspace notice's Retry. The
    /// message stays in the composer for the user to send.
    fn withdraw_settled_view_refusals(&mut self) {
        if self.chat_ui.view_refusals.is_empty() {
            return;
        }
        for card in self.chat_ui.view_refusals.clone() {
            let scope = match self.cards.get(&card) {
                Some(CardRuntime::Chat(runtime)) => runtime.view_refused.clone(),
                _ => None,
            };
            let Some(scope) = scope else {
                self.chat_ui.view_refusals.remove(&card);
                continue;
            };
            // A pane moved to another channel since is no longer refused:
            // Retry would load the one it left.
            if self.draft_start_scope(card).as_ref() == Some(&scope)
                && !self.view_seed_loaded(&scope)
            {
                continue;
            }
            self.chat_ui.view_refusals.remove(&card);
            if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) {
                runtime.view_refused = None;
                if runtime.error.as_deref() == Some(refusal(&scope)) {
                    runtime.error = None;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{chat_runtime_mut, live_app_for, settle, submit, write};
    use super::*;

    fn live() -> (Cagents, CardId) {
        let (app, card, _) = live_app_for(Provider::Codex, Some("held-thread"));
        assert_eq!(app.chat_local_work(card), None);
        (app, card)
    }

    /// Only its reader ends these, whatever else the pane is doing.
    #[test]
    fn what_a_reader_left_in_a_pane_is_theirs_to_finish() {
        let leave: [fn(&mut Cagents, CardId); 6] = [
            |app, card| write(app, card, "unsent"),
            |app, card| {
                let files = vec![Attachment::file("/project/notes.txt")];
                chat_runtime_mut(app, card).replace_attachments(files);
            },
            |app, card| {
                write(app, card, "it may have arrived");
                submit(app, card);
                assert_eq!(app.chat_local_work(card), Some(PaneHold::UnderWay));
                let lost = chat::failure::delivery::LOST_DELIVERY_OUTCOME;
                settle(app, card, Err(lost.into()));
                assert!(
                    !chat_runtime_mut(app, card)
                        .commands
                        .unconfirmed()
                        .is_empty()
                );
            },
            |app, card| {
                let held = crate::model::UpdateHeldPrompt {
                    text: "after the update".into(),
                    ..Default::default()
                };
                app.chat_ui.held_for_update.insert(card, vec![held]);
            },
            |app, card| {
                let runtime = chat_runtime_mut(app, card);
                Arc::make_mut(&mut runtime.snapshot).requests = vec![chat::Request {
                    kind: chat::RequestKind::Question,
                    id: "request".into(),
                    title: "Questions".into(),
                    description: String::new(),
                    fields: vec![chat::Field {
                        id: "question".into(),
                        label: "Question".into(),
                        description: String::new(),
                        choices: Vec::new(),
                        multiple: false,
                        secret: false,
                        initial: String::new(),
                        choices_only: false,
                    }],
                    actions: Vec::new(),
                    subject: None,
                }];
                runtime.answers.insert(
                    ("request".into(), "question".into()),
                    FieldValue {
                        typed: "half an answer".into(),
                        ..FieldValue::default()
                    },
                );
            },
            |app, card| {
                let runtime = chat_runtime_mut(app, card);
                let waiting = Followup::new(1, "after the stop".into(), Vec::new(), None);
                runtime.followups.push(waiting);
                runtime.followups_stopped = true;
            },
        ];
        for (case, leave) in leave.into_iter().enumerate() {
            let (mut app, card) = live();
            leave(&mut app, card);
            assert_eq!(
                app.chat_local_work(card),
                Some(PaneHold::Unfinished),
                "case {case}"
            );
        }

        let (mut app, card) = live();
        with_attachment_chooser_open_for_test(&mut app, card, |app| {
            assert_eq!(app.chat_local_work(card), Some(PaneHold::Unfinished));
        });
        assert_eq!(app.chat_local_work(card), None);
    }

    #[test]
    fn a_queue_that_goes_by_itself_is_under_way() {
        let (mut app, card) = live();
        let waiting = Followup::new(1, "next".into(), Vec::new(), None);
        chat_runtime_mut(&mut app, card).followups.push(waiting);
        assert_eq!(app.chat_local_work(card), Some(PaneHold::UnderWay));
    }

    /// Discarding its draft leaves the pane open, so closing it is what its
    /// reader is told to do.
    #[test]
    fn a_chat_closed_elsewhere_holds_until_it_is_closed_here() {
        let (mut app, card) = live();
        write(&mut app, card, "unsent");
        chat_runtime_mut(&mut app, card).closed_elsewhere = true;
        assert_eq!(app.chat_local_work(card), Some(PaneHold::Closed));
    }

    #[test]
    fn a_terminal_with_its_chat_still_connected_says_so() {
        let (mut app, card) = live();
        let Some(CardRuntime::Chat(runtime)) = app.cards.remove(&card) else {
            unreachable!("the live chat has its runtime");
        };
        app.chat_ui.parked.insert(card, runtime);
        assert_eq!(
            app.shared_terminal_hold(card, CardId::new()),
            Some((card, PaneHold::Parked))
        );
    }

    /// The spinner is for a wait that ends by itself.
    #[test]
    fn a_line_says_what_to_do_unless_the_wait_ends_by_itself() {
        let (app, pane) = live();
        let name = app.alias_name(pane);
        let scope = Scope::Channel(crate::model::ChannelId::new());
        for (hold, passes, says) in [
            (
                PaneHold::Closed,
                false,
                "was closed in another window and is holding this channel back. Copy what you need from it, then close it.",
            ),
            (
                PaneHold::Unfinished,
                false,
                "has something unsent or unfinished and is holding this channel back. Finish or discard it there.",
            ),
            (
                PaneHold::Parked,
                false,
                "still has its chat open behind the terminal and is holding this channel back.",
            ),
            (
                PaneHold::UnderWay,
                true,
                "isn't finished yet and is holding this channel back.",
            ),
        ] {
            let cause = Cause::Pane { pane, hold };
            let text = app.first_send_hold_text(&scope, &cause);
            assert_eq!(text, format!("{name} {says}"));
            let reason = Reason { cause, text };
            assert_eq!(reason.passes(), passes, "{hold:?}");
            assert!(reason.control().is_some());
        }
    }
}
