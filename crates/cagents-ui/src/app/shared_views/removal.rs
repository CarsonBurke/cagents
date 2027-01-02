//! Close retains its original shared source through asynchronous cleanup.
use super::*;
use crate::chat;
use crate::workspace_model::{
    removal::{TerminalCleanupAuthority, TerminalRemovalReceipt},
    views::{CapturedTerminalSource, TerminalRemovalBasis},
};

#[derive(Clone, Debug)]
pub(in crate::app) struct RemovalSource {
    scope: Scope,
    change: Change,
}

impl RemovalSource {
    /// The conversation it takes out of its view, for a chat's pane.
    pub(in crate::app) fn chat(&self) -> Option<&chat::Session> {
        match &self.change {
            Change::RemoveSource { before, .. } => match &before.kind {
                CardKind::Chat(session) => Some(session),
                _ => None,
            },
            _ => None,
        }
    }
}

impl Cagents {
    /// The registry's pane for `card` once this window's own unanswered edits
    /// to it land, which is what the window shows. The publisher sends them in
    /// order ahead of any Close, so a Close started meanwhile refers to their
    /// result; one based on a source the registry no longer holds will be
    /// refused, so it is not assumed. `Err` when the card has more than one
    /// owner, or an edit is one this projection does not follow.
    ///
    /// A terminal's source is bound to a host worker at the view revision that
    /// published it, so a terminal Close keeps to the source the registry holds.
    fn expected_shared_pane(&self, card: CardId) -> Result<Option<(Scope, Pane)>, ()> {
        let mut owners = self.workspace_model.views.iter().filter_map(|view| {
            view.panes
                .iter()
                .find(|pane| pane.id == card)
                .map(|pane| (view, pane))
        });
        let registered = owners.next();
        if owners.next().is_some() {
            return Err(());
        }
        let mut edits = self
            .shared_views
            .pending
            .iter()
            .filter(|(_, _, change)| change.pane_id() == card)
            .peekable();
        let terminal = |pane: &Pane| matches!(pane.kind, CardKind::Terminal(_));
        let registered_pane = || registered.map(|(view, pane)| (view.scope.clone(), pane.clone()));
        let Some((_, first_scope, _)) = edits.peek() else {
            return Ok(registered_pane());
        };
        let base = match registered {
            Some((_, pane)) if terminal(pane) => return Ok(registered_pane()),
            Some((view, _)) => view,
            None => match self
                .workspace_model
                .views
                .iter()
                .find(|view| &view.scope == first_scope)
            {
                Some(view) => view,
                None => return Ok(None),
            },
        };
        // Only this card's pane and the view's retired list decide its edits.
        let mut view = View {
            scope: base.scope.clone(),
            revision: base.revision,
            panes: registered
                .map(|(_, pane)| pane.clone())
                .into_iter()
                .collect(),
            retired: base.retired.clone(),
            chat_pane_successions: Vec::new(),
        };
        for (_, scope, change) in edits {
            if *scope != view.scope {
                return Err(());
            }
            match change {
                Change::Insert { pane, .. } if !terminal(pane) => {}
                // The registry will refuse an update based on a source it no
                // longer holds; the window's pane is then compared with its own.
                Change::Update { before, pane } if !terminal(before) && !terminal(pane) => {
                    if view.source_update_conflicts(before, pane) {
                        continue;
                    }
                }
                Change::Move { .. } => continue,
                _ => return Err(()),
            }
            view.apply(change).map_err(drop)?;
        }
        Ok(view.panes.pop().map(|pane| (view.scope, pane)))
    }

    /// Whether the registry has yet to take in `card`'s new terminal, which
    /// starts once it has and can't be removed before. Not while the daemon's
    /// disk is full, as nothing says when that ends.
    pub(in crate::app) fn terminal_insert_unanswered(&self, card: CardId) -> bool {
        self.shared_views.pending.iter().any(|(_, _, change)| {
            matches!(change, Change::Insert { pane, .. }
                if pane.id == card && matches!(pane.kind, CardKind::Terminal(_)))
        }) && !self.waits_for_disk_space(card)
            && self.expected_shared_pane(card).is_err()
    }

    pub(in crate::app) fn capture_shared_removal(&mut self, card: CardId) -> bool {
        let captured = (|| {
            let expected = self.expected_shared_pane(card)?;
            let Some((scope, before)) = expected.as_ref().map(|(scope, pane)| (scope, pane)) else {
                // An unadmitted saved draft is local text, despite cached
                // shared membership. Closing it grants no shared authority.
                return if self.chat_awaiting_admission(card) || self.chat_in_no_view(card) {
                    Ok(None)
                } else if self.shared_views.attached.contains(&card)
                    || self
                        .shared_views
                        .baseline
                        .values()
                        .flatten()
                        .any(|pane| pane.id == card)
                {
                    Err(())
                } else {
                    Ok(None)
                };
            };
            if before.pending_terminal_start {
                return Err(());
            }
            let local = self
                .card_state(card)
                .and_then(|state| {
                    Pane::from_card(state, self.durable.card_scopes.get(&card).cloned())
                })
                .ok_or(())?;
            if !views::same_removal_source(before, &local) {
                return Err(());
            }
            let terminal = match self.cards.get(&card) {
                Some(CardRuntime::Terminal(handle)) => handle
                    .execution_instance()
                    .zip(handle.host_proof())
                    .map(|(instance, owner)| TerminalRemovalBasis::Worker { owner, instance }),
                _ => None,
            };
            self.removal_source(scope, before, terminal).map(Some)
        })();
        match captured {
            Ok(source) => {
                self.shared_views.removals.insert(card, source);
                true
            }
            Err(()) => {
                self.shared_removal_refused(card);
                false
            }
        }
    }

    /// Whether `card`, which the registry lists nowhere, is a chat of this
    /// window alone, so closing it takes it out of no view. A window started
    /// again counts every chat as shared until the registry says otherwise,
    /// and it never says so of one kept here alone, as those in a bot's place
    /// are, or of one a bot took out of its channel while the person was in it.
    /// One that left a view may be on its way to another, which then lists it.
    fn chat_in_no_view(&self, card: CardId) -> bool {
        self.card_state(card)
            .is_some_and(|state| matches!(state.kind, CardKind::Chat(_)))
            && !self.registry_may_list(card)
            && !self.pane_transfer_pending(card)
            && (self.durable.local_only_cards.contains(&card)
                || (!self.awaits_new_placement(card) && !self.shared_views_unanswered()))
    }

    /// The removal of `before`, which the registry holds in `scope`, as
    /// this window expects it to once its own unanswered edits land.
    fn removal_source(
        &self,
        scope: &Scope,
        before: &Pane,
        terminal: Option<TerminalRemovalBasis>,
    ) -> Result<RemovalSource, ()> {
        let repository = match scope {
            Scope::Channel(channel) => self
                .workspace_model
                .channel(*channel)
                .map(|channel| channel.repository.clone())
                .ok_or(())?,
            Scope::Worktree { repository, .. } => repository.clone(),
        };
        let change = Change::RemoveSource {
            registry: self.workspace_model.identity,
            repository: repository.clone(),
            before: before.clone(),
            terminal,
            capture: matches!(before.kind, CardKind::Terminal(_)).then(|| {
                let revision = self
                    .workspace_model
                    .views
                    .iter()
                    .find(|view| &view.scope == scope)
                    .unwrap()
                    .revision;
                self.capture_terminal_pane(scope, before, revision, repository)
            }),
        };
        if !self.removal_source_expected(scope, &change) {
            return Err(());
        }
        Ok(RemovalSource {
            scope: scope.clone(),
            change,
        })
    }

    /// Where the registry stands on `card`, which this window holds as
    /// `local`, once the views have answered.
    pub(in crate::app) fn removal_standing(&self, card: CardId, local: &Pane) -> RemovalStanding {
        // A daemon without a shared registry: no view shows the pane, and
        // nothing sent about it will land in one.
        if self.shared_views.registry_unavailable {
            return RemovalStanding::Unlisted;
        }
        let expected = match self.expected_shared_pane(card) {
            Ok(expected) => expected,
            // Listed in more than one view: none of them can be removed as
            // the one it closed from, and each stays where it shows.
            Err(())
                if self
                    .workspace_model
                    .views
                    .iter()
                    .filter(|view| view.panes.iter().any(|pane| pane.id == card))
                    .count()
                    > 1 =>
            {
                return RemovalStanding::Changed;
            }
            Err(()) => return RemovalStanding::Wait,
        };
        let Some((scope, before)) = expected else {
            // A creation of it may still land in a view.
            return if self.creation_may_land(card) || self.listed_in_registry(card) {
                RemovalStanding::Wait
            } else {
                RemovalStanding::Unlisted
            };
        };
        if before.pending_terminal_start {
            return RemovalStanding::Wait;
        }
        if !views::same_removal_source(&before, local) {
            return RemovalStanding::Changed;
        }
        RemovalStanding::Listed(scope, Box::new(before))
    }

    /// Captures the removal of `card`, which closed as `local` before its
    /// views answered, now that they have.
    pub(in crate::app) fn capture_deferred_removal(
        &mut self,
        card: CardId,
        local: &Pane,
    ) -> DeferredCapture {
        match self.removal_standing(card, local) {
            RemovalStanding::Wait => DeferredCapture::Wait,
            RemovalStanding::Unlisted => DeferredCapture::Unlisted,
            RemovalStanding::Changed => DeferredCapture::Changed,
            RemovalStanding::Listed(scope, before) => {
                match self.removal_source(&scope, &before, None) {
                    Ok(source) => {
                        self.shared_views.removals.insert(card, Some(source));
                        DeferredCapture::Captured
                    }
                    Err(()) => DeferredCapture::Wait,
                }
            }
        }
    }

    /// Whether the outbox holds `card`'s removal back for the release of its
    /// terminal: a captured terminal removal still without the daemon's
    /// receipt, its release owed under that same capture. Any other close in
    /// the outbox, as a fenced one, goes as it is.
    pub(in crate::app) fn close_awaits_release(
        &self,
        card: CardId,
        close: &PendingPaneClose,
    ) -> bool {
        let Change::RemoveSource {
            terminal: None,
            capture,
            before,
            ..
        } = &close.change
        else {
            return false;
        };
        matches!(before.kind, CardKind::Terminal(_))
            && self.durable.releasing_terminals.iter().any(|release| {
                release.card == card
                    && matches!(&release.authority, Some(TerminalCleanupAuthority::Shared {
                        capture: held, ..
                    }) if held == capture)
            })
    }

    /// Whether the captured source is still what the registry holds for the
    /// card, once this window's own unanswered edits to it land.
    fn removal_source_expected(&self, scope: &Scope, change: &Change) -> bool {
        let Change::RemoveSource { before, .. } = change else {
            return false;
        };
        self.expected_shared_pane(before.id).is_ok_and(|expected| {
            views::removal_source_holds(
                &self.workspace_model,
                scope,
                change,
                expected.as_ref().map(|(scope, pane)| (scope, pane)),
            )
        })
    }

    pub(in crate::app) fn capture_shared_terminal_retry(
        &self,
        card: CardId,
        predecessor: TerminalId,
    ) -> Option<CapturedTerminalSource> {
        if self.workspace_model.identity == crate::workspace_model::NO_REGISTRY {
            return None;
        }
        let mut owners = self.workspace_model.views.iter().filter_map(|view| {
            view.panes
                .iter()
                .find(|pane| pane.id == card)
                .map(|pane| (view, pane))
        });
        let (view, pane) = owners.next()?;
        if owners.next().is_some()
            || pane.pending_terminal_start
            || !matches!(&pane.kind, CardKind::Terminal(source) if source.id == predecessor)
        {
            return None;
        }
        let repository = match &view.scope {
            Scope::Channel(id) => &self.workspace_model.channel(*id)?.repository,
            Scope::Worktree { repository, .. } => repository,
        };
        Some(self.capture_terminal_pane(&view.scope, pane, view.revision, repository.clone()))
    }

    fn capture_terminal_pane(
        &self,
        scope: &Scope,
        pane: &Pane,
        revision: u64,
        repository: std::path::PathBuf,
    ) -> CapturedTerminalSource {
        CapturedTerminalSource {
            registry: self.workspace_model.identity,
            repository,
            scope: scope.clone(),
            view_revision: revision,
            model_sequence: self.shared_views.snapshot_sequence.max(
                self.shared_views
                    .view_sequences
                    .get(scope)
                    .copied()
                    .unwrap_or(0),
            ),
            before: Box::new(pane.clone()),
        }
    }

    /// Take the pane out locally, and carry the canonical source we checked
    /// through the publisher. The close does not stop a provider or worker.
    fn capture_detached_close(&mut self, card: CardId, fenced: bool) -> bool {
        if self.shared_views.detached_closes.contains_key(&card) {
            return true;
        }
        if !fenced && !self.terminal_creation_failed(card) {
            return false;
        }
        let mut panes = self.workspace_model.views.iter().flat_map(|view| {
            view.panes
                .iter()
                .filter(move |pane| pane.id == card)
                .map(move |pane| (view, pane))
        });
        let Some((view, pane)) = panes.next() else {
            return fenced;
        };
        if panes.next().is_some() || (!fenced && !pane.pending_terminal_start) {
            return fenced;
        }
        if !fenced
            && !self.card_state(card).is_some_and(|local| {
                matches!((&local.kind, &pane.kind),
                (CardKind::Terminal(local), CardKind::Terminal(held))
                    if local.id == held.id && local.launch == held.launch)
            })
        {
            return false;
        }
        if !self.fenced_close_matches_return(card, &pane.kind) {
            return fenced;
        }
        let repository = match &view.scope {
            Scope::Channel(channel) => {
                let Some(channel) = self.workspace_model.channel(*channel) else {
                    return fenced;
                };
                channel.repository.clone()
            }
            Scope::Worktree { repository, .. } => repository.clone(),
        };
        let registry = self.workspace_model.identity;
        // A fenced terminal with no verified worker only authorizes closing
        // the placement that holds the captured canonical descriptor.
        let placement = (matches!(pane.kind, CardKind::Terminal(_))
            && !pane.pending_terminal_start)
            .then(|| Box::new(pane.clone()));
        let change = if placement.is_some() {
            Change::Remove { id: card }
        } else {
            Change::RemoveSource {
                registry,
                repository: repository.clone(),
                before: pane.clone(),
                terminal: None,
                capture: pane.pending_terminal_start.then(|| {
                    self.capture_terminal_pane(&view.scope, pane, view.revision, repository)
                }),
            }
        };
        self.shared_views.detached_closes.insert(
            card,
            PendingPaneClose {
                operation: crate::model::OperationId::new(),
                registry,
                scope: view.scope.clone(),
                change,
                placement,
                revision: view.revision,
            },
        );
        true
    }

    fn record_worktree_close_source(&mut self, card: CardId) {
        let Some(Some(source)) = self.shared_views.removals.get(&card) else {
            return;
        };
        let (Scope::Worktree { .. }, Change::RemoveSource { registry, .. }) =
            (&source.scope, &source.change)
        else {
            return;
        };
        if self.shared_views.detached_closes.contains_key(&card) {
            return;
        }
        let revision = self
            .workspace_model
            .views
            .iter()
            .find(|view| view.scope == source.scope)
            .map_or(0, |view| view.revision);
        let close = PendingPaneClose {
            registry: *registry,
            scope: source.scope.clone(),
            revision,
            operation: crate::model::OperationId::new(),
            change: source.change.clone(),
            placement: None,
        };
        // Publish this close only through its source-bound outbox. A view
        // seed in a new registry must not forward the generic tombstone.
        self.shared_views.removals.remove(&card);
        self.shared_views.detached_closes.insert(card, close);
    }

    /// Save the outbox entry with the local tombstone. The publisher may
    /// still be waiting for a seed or a connection when the window exits.
    pub(in crate::app) fn record_detached_close(
        &mut self,
        card: CardId,
    ) -> Option<crate::model::OperationId> {
        self.clear_retained_editor_change(card);
        self.record_worktree_close_source(card);
        // A pane closed before its views answered has its removal captured
        // once they have, under the operation its tombstone names now.
        if let Some(operation) = self.deferred_removal_operation(card) {
            return Some(operation);
        }
        if let Some(close) = self.shared_views.detached_closes.get(&card) {
            Arc::make_mut(&mut self.durable)
                .pending_pane_closes
                .insert(card, close.clone());
            Some(close.operation)
        } else {
            // Only a close no operation names goes out with a view's seed. A
            // fenced pane's isn't this window's to send, and a pane closed
            // here only stays where it shows.
            (self.shared_views.quarantined.contains(&card) || self.closes_here_only(card))
                .then(crate::model::OperationId::new)
        }
    }

    pub(super) fn settle_detached_close(&mut self, scope: &Scope, operation: uuid::Uuid) {
        if let Some(card) = self
            .durable
            .pending_pane_closes
            .iter()
            .find_map(|(card, close)| {
                (&close.scope == scope && close.operation.as_uuid() == operation).then_some(*card)
            })
        {
            Arc::make_mut(&mut self.durable)
                .pending_pane_closes
                .remove(&card);
        }
    }

    pub(super) fn detached_close_waiting_for(&self, pane: &Pane) -> bool {
        self.shared_views
            .detached_closes
            .get(&pane.id)
            .is_some_and(|close| match &close.change {
                Change::Remove { .. } => close
                    .placement
                    .as_deref()
                    .is_some_and(|before| views::same_removal_source(before, pane)),
                Change::RemoveSource { before, .. } => views::same_removal_source(before, pane),
                _ => false,
            })
    }

    pub(super) fn publish_detached_closes(&mut self) {
        let mut closes = std::mem::take(&mut self.shared_views.detached_closes);
        closes.retain(|card, close| {
            let valid = match (&close.change, &close.placement) {
                (
                    Change::RemoveSource {
                        registry, before, ..
                    },
                    None,
                ) => *registry == close.registry && before.id == *card,
                (Change::Remove { id }, Some(before)) => *id == *card && before.id == *card,
                _ => false,
            };
            if !valid {
                self.settle_detached_close(&close.scope, close.operation.as_uuid());
                return false;
            }
            // Its terminal is still being released: the removal goes once
            // the daemon's receipt for it has come.
            if self.close_awaits_release(*card, close) {
                return true;
            }
            let closed_at = match self.card_state(*card).map(|state| &state.existence) {
                Some(Existence::Open | Existence::Closing { .. })
                    if !self.durable.pending_pane_closes.contains_key(card) =>
                {
                    return true;
                }
                Some(Existence::Closed { tombstone })
                    if tombstone.operation_id == Some(close.operation) =>
                {
                    tombstone.closed_at_unix_ms
                }
                _ => {
                    self.settle_detached_close(&close.scope, close.operation.as_uuid());
                    return false;
                }
            };
            if self.workspace_model.identity == crate::workspace_model::NO_REGISTRY {
                return true;
            }
            let operation = close.operation.as_uuid();
            if close.registry != self.workspace_model.identity
                || self.shared_views.closed.contains(card)
            {
                self.settle_detached_close(&close.scope, operation);
                return false;
            }
            let still_at_source = self.workspace_model.views.iter().any(|view| {
                view.scope == close.scope && view.panes.iter().any(|pane| pane.id == *card)
            });
            let refusal = if !still_at_source {
                if !self.listed_in_registry(*card) {
                    // The local pane can have been closed while its insertion
                    // was still pending. An older view cannot settle that
                    // close as absent before the insertion has an answer.
                    if self.shared_views.pending.iter().any(|(_, scope, change)| {
                        scope == &close.scope
                            && matches!(change, Change::Insert { pane, .. } if pane.id == *card)
                    }) {
                        return true;
                    }
                    // A scoped read can lose the source before the watcher
                    // delivers its replacement. Until the registry proves a
                    // close or shows a new placement, only a whole snapshot
                    // can establish absence. Both maps retain only view
                    // evidence newer than that snapshot.
                    if !self.shared_views.view_sequences.is_empty()
                        || !self.shared_views.scope_absences.is_empty()
                    {
                        return true;
                    }
                    self.settle_detached_close(&close.scope, operation);
                    return false;
                }
                Some(views::REMOVAL_SOURCE_CONFLICT.to_owned())
            } else if self.shared_views.seeding.contains(&close.scope) {
                // An explicit retry can retain the last refusal's reason
                // while a new attempt is still in flight.
                return true;
            } else {
                self.shared_views.seed_failures.get(&close.scope).cloned()
            };
            if let Some(error) = refusal {
                let retry = matches!(&close.scope, Scope::Worktree { .. }).then(|| close.clone());
                self.settle_detached_close(&close.scope, operation);
                self.report_refused_close(&close.scope, operation, *card, retry, &error);
                return false;
            }
            if !self.shared_views.initialized.contains(&close.scope) {
                return true;
            }
            if !self.publish_pending_pane_close(close, closed_at) {
                return true;
            }
            self.shared_views
                .pending
                .push((operation, close.scope.clone(), close.change.clone()));
            // Only the publisher retries this operation while the window is
            // open. A restart can resume the original ID from the snapshot.
            false
        });
        self.shared_views.detached_closes = closes;
    }

    pub(in crate::app) fn capture_worktree_close_retry(
        &self,
        scope: &Scope,
        operation: uuid::Uuid,
        change: &Change,
    ) -> Option<PendingPaneClose> {
        if !matches!(scope, Scope::Worktree { .. }) {
            return None;
        }
        match change {
            Change::RemoveSource { registry, .. } => Some(PendingPaneClose {
                registry: *registry,
                scope: scope.clone(),
                revision: 0,
                operation: operation.into(),
                change: change.clone(),
                placement: None,
            }),
            Change::Remove { id } => self
                .durable
                .pending_pane_closes
                .get(id)
                .or_else(|| self.shared_views.worktree_close_retries.get(id))
                .filter(|close| {
                    close.operation.as_uuid() == operation
                        && &close.scope == scope
                        && &close.change == change
                })
                .cloned(),
            _ => None,
        }
    }

    pub(super) fn worktree_close_retry_revision(&self, close: &PendingPaneClose) -> Option<u64> {
        let card = close.change.pane_id();
        if close.registry != self.workspace_model.identity
            || !self.closed_here(card)
            || self.shared_views.closed.contains(&card)
        {
            return None;
        }
        let mut owners = self.workspace_model.views.iter().filter_map(|view| {
            view.panes
                .iter()
                .find(|pane| pane.id == card)
                .map(|pane| (view, pane))
        });
        let (view, pane) = owners.next()?;
        if view.scope != close.scope || view.retired.contains(&card) || owners.next().is_some() {
            return None;
        }
        let current = if let Some(placement) = close.placement.as_deref() {
            views::same_removal_source(placement, pane)
        } else {
            views::removal_source_holds(
                &self.workspace_model,
                &close.scope,
                &close.change,
                Some((&view.scope, pane)),
            )
        };
        current.then_some(view.revision)
    }

    pub(super) fn report_worktree_close_retry(
        &mut self,
        card: CardId,
        close: PendingPaneClose,
        title: Option<&str>,
        error: &str,
    ) {
        let subject = title.map_or_else(|| "This pane".to_owned(), |title| format!("“{title}”"));
        self.shared_views.worktree_close_retries.insert(card, close);
        self.notices.record(
            TransientNotice::warning(
                Raised::Asked,
                format!("{subject} closed here, but cagents couldn't close it in other windows."),
            )
            .with_key(NoticeKey::SharedWorktreeClose(card))
            .with_details(error),
        );
    }

    pub(in crate::app) fn retry_worktree_close(&mut self, notice: u64) -> Task<Message> {
        let Some((card, mut close)) = self.notices.recent().find_map(|entry| {
            if entry.id != notice {
                return None;
            }
            let card = entry.worktree_close_retry()?;
            self.shared_views
                .worktree_close_retries
                .get(&card)
                .cloned()
                .map(|close| (card, close))
        }) else {
            return Task::none();
        };
        let Some(revision) = self.worktree_close_retry_revision(&close) else {
            self.notices.dismiss(notice);
            self.shared_views.worktree_close_retries.remove(&card);
            return self.reconcile_notice_popup();
        };
        if self.refuse_workspace_write() || !self.publish_worktree_close_again(&mut close, revision)
        {
            return Task::none();
        }
        self.shared_views.worktree_close_retries.insert(card, close);
        self.notices.record(TransientNotice::progress(
            Raised::Asked,
            NoticeKey::SharedWorktreeClose(card),
            "Closing the pane in other windows…",
        ));
        self.refocus_notices()
    }

    /// Publishes a refused worktree close as a new operation on the view as it
    /// is now. Whether it went out.
    fn publish_worktree_close_again(
        &mut self,
        close: &mut PendingPaneClose,
        revision: u64,
    ) -> bool {
        close.operation = crate::model::OperationId::new();
        close.revision = revision;
        if !self.publish_pending_pane_close(close, unix_millis()) {
            return false;
        }
        self.shared_views.pending.push((
            close.operation.as_uuid(),
            close.scope.clone(),
            close.change.clone(),
        ));
        true
    }

    /// The chat closed in `card` has stopped. A worktree close the registry
    /// refused until then goes out once more, or is offered to the person
    /// when it can't.
    pub(in crate::app) fn finish_worktree_close_after_stop(&mut self, card: CardId) {
        let Some((mut close, error)) = self.shared_views.worktree_closes_after_stop.remove(&card)
        else {
            return;
        };
        // The pane may have gone or changed hands meanwhile.
        let Some(revision) = self.worktree_close_retry_revision(&close) else {
            return;
        };
        if !self.publish_worktree_close_again(&mut close, revision) {
            let title = self.closed_pane_notice_title(card, &close.scope);
            self.report_worktree_close_retry(card, close, title.as_deref(), &error);
        }
    }

    pub(in crate::app) fn clear_worktree_close_notices(&mut self) {
        for card in std::mem::take(&mut self.shared_views.worktree_close_retries).into_keys() {
            self.resolve_notice(NoticeKey::SharedWorktreeClose(card));
        }
    }

    pub(in crate::app) fn resolve_worktree_close_notices(&mut self) {
        let obsolete: Vec<_> = self
            .shared_views
            .worktree_close_retries
            .iter()
            .filter_map(|(&card, close)| {
                let pending = self
                    .shared_views
                    .pending
                    .iter()
                    .any(|(operation, scope, _)| {
                        *operation == close.operation.as_uuid() && *scope == close.scope
                    });
                (!pending
                    && (self.worktree_close_retry_revision(close).is_none()
                        || !self
                            .notices
                            .recent()
                            .any(|entry| entry.worktree_close_retry() == Some(card))))
                .then_some(card)
            })
            .collect();
        for card in obsolete {
            self.resolve_notice(NoticeKey::SharedWorktreeClose(card));
            self.shared_views.worktree_close_retries.remove(&card);
        }
    }

    pub(in crate::app) fn shared_removal_refused(&mut self, card: CardId) {
        let message = pane_kept(self.notice_pane_name(card).as_deref());
        self.report_close_kept(card, TransientNotice::warning(Raised::Asked, message));
    }

    pub(in crate::app) fn prepare_shared_removal(&mut self, card: CardId) -> bool {
        if self.closes_here_only(card) {
            return true;
        }
        if self.capture_detached_close(card, self.shared_views.quarantined.contains(&card)) {
            return true;
        }
        if !self.shared_views.removals.contains_key(&card) && !self.capture_shared_removal(card) {
            return false;
        }
        self.require_captured_shared_removal(card)
    }

    /// Captures a shared removal for `card` without emitting a user-facing
    /// close refusal if unavailable, and clears any partial removal state on
    /// failure.
    pub(in crate::app) fn try_prepare_shared_removal_quietly(&mut self, card: CardId) -> bool {
        if self.pane_close_owned(card) {
            return false;
        }
        self.reset_shared_removal_for_new_close(card);
        let earlier = self.status.take();
        let captured = self.prepare_shared_removal(card);
        self.status = earlier;
        if !captured {
            self.reset_shared_removal_for_new_close(card);
        }
        captured
    }

    pub(in crate::app) fn require_captured_shared_removal(&mut self, card: CardId) -> bool {
        if self.shared_views.quarantined.contains(&card)
            || self.shared_views.detached_closes.contains_key(&card)
        {
            self.shared_removal_refused(card);
            return false;
        }
        let valid = self.shared_views.removals.get(&card).is_some_and(|source| {
            let Some(source) = source else {
                return !self
                    .workspace_model
                    .views
                    .iter()
                    .any(|view| view.panes.iter().any(|pane| pane.id == card));
            };
            let Change::RemoveSource { before, .. } = &source.change else {
                unreachable!()
            };
            (self.removal_source_expected(&source.scope, &source.change)
                || views::removal_source_retired(
                    &self.workspace_model,
                    &source.scope,
                    &source.change,
                ))
                && self
                    .card_state(card)
                    .and_then(|state| {
                        Pane::from_card(state, self.durable.card_scopes.get(&card).cloned())
                    })
                    .is_some_and(|current| views::same_removal_source(before, &current))
        });
        if !valid {
            self.shared_removal_refused(card);
        }
        valid
    }

    /// Records the daemon's receipt for the terminal of a shared pane being
    /// removed, if it is for the source the removal captured. Says nothing
    /// either way.
    pub(in crate::app) fn accept_shared_removal_receipt(
        &mut self,
        card: CardId,
        receipt: TerminalRemovalReceipt,
    ) -> bool {
        let Some(Some(source)) = self.shared_views.removals.get_mut(&card) else {
            return true;
        };
        fill_terminal_receipt(&mut source.change, receipt)
    }

    /// Holds the shared removal of a pane whose terminal the daemon has not
    /// released yet. The pane closes now; its removal waits in the
    /// window's saved outbox, which publishes it once the release brings
    /// its receipt (see `terminal_release`).
    pub(in crate::app) fn hold_shared_removal_for_release(&mut self, card: CardId) {
        let Some(Some(source)) = self.shared_views.removals.remove(&card) else {
            return;
        };
        let Change::RemoveSource { registry, .. } = &source.change else {
            unreachable!()
        };
        let revision = self
            .workspace_model
            .views
            .iter()
            .find(|view| view.scope == source.scope)
            .map_or(0, |view| view.revision);
        self.shared_views.detached_closes.insert(
            card,
            PendingPaneClose {
                operation: crate::model::OperationId::new(),
                registry: *registry,
                scope: source.scope,
                change: source.change,
                placement: None,
                revision,
            },
        );
    }

    /// The release a held removal waited for has come: it carries the
    /// daemon's receipt from now on. `false` when the receipt is not for the
    /// source the removal captured, which then has nothing to publish.
    pub(in crate::app) fn complete_held_removal(
        &mut self,
        card: CardId,
        receipt: Option<TerminalRemovalReceipt>,
    ) -> bool {
        let Some(close) = self.durable.pending_pane_closes.get(&card) else {
            return true;
        };
        // A close the outbox doesn't hold for this release, as a fenced one,
        // goes as it is.
        if !self.close_awaits_release(card, close) {
            return true;
        }
        // Whatever it comes to, the held removal changes what publishing has
        // to do.
        self.shared_views.settled_publication = None;
        let mut change = close.change.clone();
        let complete = match receipt {
            Some(receipt) => fill_terminal_receipt(&mut change, receipt),
            None => matches!(
                &change,
                Change::RemoveSource {
                    terminal: Some(_),
                    ..
                }
            ),
        };
        if !complete {
            self.settle_held_removal(card);
            return false;
        }
        Arc::make_mut(&mut self.durable)
            .pending_pane_closes
            .get_mut(&card)
            .expect("checked above")
            .change = change.clone();
        if let Some(close) = self.shared_views.detached_closes.get_mut(&card) {
            close.change = change;
        }
        true
    }

    /// Drops a held removal: the pane stays closed here, and wherever the
    /// registry still shows it, it stays.
    /// A removal that goes on its own, as one naming the worker its close
    /// found, isn't held, and is left to the outbox and the registry.
    pub(in crate::app) fn settle_held_removal(&mut self, card: CardId) {
        if !self
            .durable
            .pending_pane_closes
            .get(&card)
            .is_some_and(|close| self.close_awaits_release(card, close))
        {
            return;
        }
        self.shared_views.settled_publication = None;
        self.shared_views.detached_closes.remove(&card);
        Arc::make_mut(&mut self.durable)
            .pending_pane_closes
            .remove(&card);
    }

    /// Positive absence may fill missing authority. A current inventory read
    /// never grants an unknown worker to the original Close.
    #[cfg(test)]
    pub(in crate::app) fn shared_removal_terminal_basis(
        &mut self,
        card: CardId,
        basis: TerminalRemovalBasis,
    ) -> bool {
        let Some(Some(source)) = self.shared_views.removals.get_mut(&card) else {
            return true;
        };
        let Change::RemoveSource { terminal, .. } = &mut source.change else {
            unreachable!()
        };
        let valid = basis.follows_captured(terminal.as_ref());
        if valid {
            *terminal = Some(basis);
        } else {
            self.shared_removal_refused(card);
        }
        valid
    }

    pub(super) fn shared_removal_change(&mut self, card: CardId, scope: &Scope) -> Option<Change> {
        self.shared_views
            .removals
            .remove(&card)
            .flatten()
            .filter(|source| &source.scope == scope)
            .filter(|source| {
                !views::removal_source_retired(&self.workspace_model, scope, &source.change)
            })
            .map(|source| source.change)
    }

    pub(in crate::app) fn shared_terminal_removal_needs_receipt(&self, card: CardId) -> bool {
        matches!(
            self.shared_views.removals.get(&card),
            Some(Some(RemovalSource {
                change: Change::RemoveSource {
                    before: Pane {
                        kind: CardKind::Terminal(_),
                        ..
                    },
                    terminal: None,
                    ..
                },
                ..
            }))
        )
    }

    pub(in crate::app) fn terminal_cleanup_authority(
        &self,
        card: CardId,
    ) -> TerminalCleanupAuthority {
        match self.shared_views.removals.get(&card) {
            Some(None) => TerminalCleanupAuthority::Local,
            Some(Some(RemovalSource {
                change:
                    Change::RemoveSource {
                        terminal, capture, ..
                    },
                ..
            })) => TerminalCleanupAuthority::Shared {
                basis: terminal.clone(),
                capture: capture.clone(),
            },
            _ => TerminalCleanupAuthority::Shared {
                basis: None,
                capture: None,
            },
        }
    }

    /// Reattach an obsolete surface without granting its original Close any
    /// authority over the successor. A newer surface is never replaced here.
    pub(in crate::app) fn readmit_shared_terminal_after_source_refusal(
        &mut self,
        card: CardId,
    ) -> Task<Message> {
        let Some(Some(RemovalSource {
            scope,
            change:
                Change::RemoveSource {
                    registry,
                    repository,
                    before,
                    terminal: Some(basis @ TerminalRemovalBasis::Worker { owner, instance }),
                    ..
                },
        })) = self.shared_views.removals.get(&card)
        else {
            return Task::none();
        };
        let CardKind::Terminal(original) = &before.kind else {
            return Task::none();
        };
        if self.pane_transfer_pending(card) || self.terminal_start_in_flight(card) {
            return Task::none();
        }
        match self.cards.get(&card) {
            Some(CardRuntime::Terminal(surface))
                if surface.execution_instance() == Some(*instance)
                    && surface.host_proof().as_ref() == Some(owner) => {}
            Some(CardRuntime::Completed | CardRuntime::Failed(_)) => {}
            _ => return Task::none(),
        }
        let mut owners = self.workspace_model.views.iter().filter_map(|view| {
            view.panes
                .iter()
                .find(|pane| pane.id == card)
                .map(|pane| (&view.scope, pane))
        });
        let Some((current_scope, canonical)) = owners.next() else {
            return Task::none();
        };
        if owners.next().is_some() || current_scope != scope || canonical.pending_terminal_start {
            return Task::none();
        }
        let CardKind::Terminal(current) = &canonical.kind else {
            return Task::none();
        };
        if current.id != original.id
            || !self.card_state(card).is_some_and(|card| {
                card.existence.is_open()
                    && matches!(&card.kind, CardKind::Terminal(local) if local.id == current.id)
            })
        {
            return Task::none();
        }
        let current_basis = Change::RemoveSource {
            registry: *registry,
            repository: repository.clone(),
            before: canonical.clone(),
            terminal: Some(basis.clone()),
            capture: None,
        };
        if !views::removal_source_current(&self.workspace_model, current_scope, &current_basis) {
            return Task::none();
        }
        let terminal = original.id;
        let kind = canonical.kind.clone();
        self.card_state_mut(card).unwrap().kind = kind;
        self.saved_terminals.entries.remove(&card);
        self.terminal_recovery.retained_outputs.remove(&terminal);
        self.shared_views.terminal_source_workers.remove(&card);
        self.shared_views.attached.insert(card);
        self.terminal_recovery.recovery_attempts.remove(&terminal);
        if matches!(self.card_state(card).map(|s| &s.kind), Some(CardKind::Terminal(s)) if terminal_ended(s))
        {
            self.cards.insert(card, CardRuntime::Completed);
            self.lifecycle.remove(card);
            self.set_residency(card, Residency::Hibernated);
            return self.attach_retained_outputs([card]);
        }
        let exposure = self.exposure(card);
        self.readmit_held_terminal(card, exposure);
        self.lifecycle_sweep()
    }

    pub(in crate::app) fn shared_removal_ready(&mut self, card: CardId) -> bool {
        let ready = !self.shared_terminal_removal_needs_receipt(card)
            || matches!(self.shared_views.removals.get(&card), Some(Some(source))
                if views::removal_source_retired(&self.workspace_model, &source.scope, &source.change));
        if !ready {
            self.shared_removal_refused(card);
        }
        ready
    }
}

/// Gives a captured terminal removal the daemon's receipt, if it is for the
/// source the removal captured.
fn fill_terminal_receipt(change: &mut Change, receipt: TerminalRemovalReceipt) -> bool {
    let Change::RemoveSource {
        terminal, capture, ..
    } = change
    else {
        return false;
    };
    let valid = capture.as_ref() == receipt.capture.as_ref()
        && ((terminal.is_none() && capture.is_some())
            || receipt.basis.follows_captured(terminal.as_ref()));
    if valid {
        *terminal = Some(receipt.basis);
    }
    valid
}
