//! A stopped conversation can learn its confirmed identity before publication.
use cosmic::app::Task;

use crate::{
    model::{CardId, CardKind},
    terminal_ipc::PaneResumeOrigin,
    workspace_model::views::{Change, Scope, View, same_source_kind},
};

use super::{Cagents, CardRuntime, Message, Target, background_close, chat};

pub(super) struct DeferredResume {
    target: Target,
    registry: uuid::Uuid,
    scope: Scope,
    operation: uuid::Uuid,
    previous: CardKind,
    expected: CardKind,
    session: chat::Session,
    intent: chat::Intent,
}

/// Only the authoritative view can acknowledge the requested source.
fn saved_kind(views: &[View], card: CardId) -> Option<(&Scope, &CardKind)> {
    let mut owners = views.iter().flat_map(|view| {
        view.panes
            .iter()
            .filter(move |pane| pane.id == card)
            .map(|pane| (&view.scope, &pane.kind))
    });
    let saved = owners.next()?;
    owners.next().is_none().then_some(saved)
}

impl Cagents {
    pub(super) fn defer_pane_resume(
        &mut self,
        origin: &PaneResumeOrigin,
        session: &chat::Session,
        intent: chat::Intent,
    ) -> bool {
        let card = origin.card;
        let Some((scope, previous @ CardKind::Chat(saved))) =
            saved_kind(&self.workspace_model.views, card)
        else {
            return false;
        };
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) else {
            return false;
        };
        let expected = CardKind::Chat(origin.source.clone());
        if same_source_kind(previous, &expected)
            || runtime.session != origin.source
            || !(background_close::only_confirms(saved, &origin.source)
                || chat::is_confirmed_identity_update(saved, &origin.source))
        {
            return false;
        }
        let Some(operation) =
            self.shared_views
                .pending
                .iter()
                .find_map(|(operation, owner, change)| {
                    (*owner == *scope
                        && matches!(change, Change::Update { before, pane }
                            if pane.id == card
                                && same_source_kind(&before.kind, previous)
                                && same_source_kind(&pane.kind, &expected))
                        && self.queued_view_update(*operation))
                    .then_some(*operation)
                })
        else {
            return false;
        };
        self.chat_ui.deferred_pane_resumes.insert(
            card,
            DeferredResume {
                target: runtime.target,
                registry: origin.registry,
                scope: scope.clone(),
                operation,
                previous: previous.clone(),
                expected,
                session: session.clone(),
                intent,
            },
        );
        true
    }

    /// An intervening replacement cancels the request even if another model
    /// edge in the same batch restores the original descriptor.
    pub(in crate::app) fn validate_deferred_pane_resumes(&mut self) {
        let model = &self.workspace_model;
        self.chat_ui.deferred_pane_resumes.retain(|&card, resume| {
            model.identity == resume.registry
                && saved_kind(&model.views, card).is_some_and(|(scope, kind)| {
                    *scope == resume.scope
                        && (same_source_kind(kind, &resume.previous)
                            || same_source_kind(kind, &resume.expected))
                })
        });
    }

    pub(in crate::app) fn settle_pane_resumes(&mut self) -> Task<Message> {
        if self.window_exit.exit.is_some() {
            self.chat_ui.deferred_pane_resumes.clear();
            return Task::none();
        }
        if self.chat_ui.deferred_pane_resumes.is_empty() || self.workspace_write_held() {
            return Task::none();
        }
        self.validate_deferred_pane_resumes();
        let mut tasks = Vec::new();
        for (card, resume) in std::mem::take(&mut self.chat_ui.deferred_pane_resumes) {
            if self.pane_close_owned(card)
                || self.pane_transfer_pending(card)
                || self.chat_start_pending(card)
                || self.shared_views.quarantined.contains(&card)
                || !self.card_state(card).is_some_and(|state| {
                    state.existence.is_open() && same_source_kind(&state.kind, &resume.expected)
                })
                || !matches!(self.cards.get(&card), Some(CardRuntime::Chat(runtime))
                    if runtime.target == resume.target
                        && same_source_kind(&CardKind::Chat(runtime.session.clone()), &resume.expected))
            {
                continue;
            }
            let published = saved_kind(&self.workspace_model.views, card);
            if published.is_some_and(|(_, kind)| same_source_kind(kind, &resume.expected)) {
                if self.chat_retry_blocked(card) || self.antigravity_account_recovery_required(card)
                {
                    continue;
                }
                let fresh_available = self.chat_offers_fresh_conversation(card);
                let Some(runtime) = self.chat_runtime_mut(resume.target) else {
                    continue;
                };
                // The user can start file input while publication is pending.
                // Preserve that input on the same runtime until they finish.
                if let Some(refusal) = runtime.reconnect_attachment_refusal() {
                    runtime.note_attempt(refusal);
                    continue;
                }
                // Resume can bring back an actor with commands put off until
                // it returns. It must still wait for a live request that
                // reached the actor while we published its identity.
                let live_only = resume.intent == chat::Intent::Resume;
                if runtime.command_holds_reopen(fresh_available, live_only) {
                    continue;
                }
                tasks.push(self.start_chat(card, resume.session, resume.intent, None, false));
            } else if self.queued_view_update(resume.operation) {
                self.chat_ui.deferred_pane_resumes.insert(card, resume);
            }
        }
        Task::batch(tasks)
    }
}
