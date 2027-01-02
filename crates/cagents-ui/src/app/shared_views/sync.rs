use super::*;

impl Cagents {
    pub(in crate::app) fn queue_shared_fresh_chat(
        &mut self,
        card: CardId,
        source: &crate::chat::Session,
        draft: crate::chat::Session,
    ) -> Option<uuid::Uuid> {
        let (view, before) = self.workspace_model.views.iter().find_map(|view| {
            view.panes
                .iter()
                .find(|pane| pane.id == card)
                .map(|pane| (view, pane))
        })?;
        if !views::same_source_kind(&before.kind, &CardKind::Chat(source.clone())) {
            return None;
        }
        let title = before
            .user_title
            .clone()
            .unwrap_or_else(|| draft.launch.provider.chat_title().to_owned());
        let change = Change::Update {
            before: before.clone(),
            pane: Pane {
                title,
                kind: CardKind::Chat(draft),
                ..before.clone()
            },
        };
        let operation = uuid::Uuid::new_v4();
        let scope = view.scope.clone();
        if !self.publish_model_edit(ModelEdit::ChangeView {
            scope: scope.clone(),
            expected_revision: view.revision,
            operation,
            change: change.clone(),
        }) {
            self.refuse_shared_operation(operation);
            return None;
        }
        self.shared_views.pending.push((operation, scope, change));
        Some(operation)
    }

    pub(in crate::app) fn capture_view_update_source(
        &mut self,
        edit: &ModelEdit,
    ) -> Option<uuid::Uuid> {
        let ModelEdit::ChangeView {
            scope,
            operation,
            change: Change::Update { .. } | Change::UpdateTerminalSource { .. },
            ..
        } = edit
        else {
            return None;
        };
        let repository = match scope {
            Scope::Channel(channel) => self
                .workspace_model
                .channel(*channel)
                .map(|channel| channel.repository.clone()),
            Scope::Worktree { repository, .. } => Some(repository.clone()),
        };
        let repository = repository?;
        let std::collections::hash_map::Entry::Vacant(entry) =
            self.shared_views.source_bases.entry(*operation)
        else {
            return None;
        };
        entry.insert((self.workspace_model.identity, repository));
        Some(*operation)
    }

    pub(in crate::app) fn forget_unqueued_view_update(&mut self, operation: uuid::Uuid) {
        self.shared_views.source_bases.remove(&operation);
    }

    pub(in crate::app) fn queued_view_update(&self, operation: uuid::Uuid) -> bool {
        self.shared_views
            .source_bases
            .get(&operation)
            .is_some_and(|(registry, _)| *registry == self.workspace_model.identity)
    }

    pub(in crate::app) fn refuse_conflicting_view_change(
        &mut self,
        scope: Scope,
        operation: uuid::Uuid,
        change: Change,
        error: String,
    ) -> Task<Message> {
        if matches!(change, Change::RemoveSource { .. } | Change::Remove { .. }) {
            if !self
                .shared_views
                .pending
                .iter()
                .any(|(id, owner, pending)| {
                    *id == operation && *owner == scope && *pending == change
                })
            {
                return self.reconcile_workspace_model();
            }
            let close_retry = self.capture_worktree_close_retry(&scope, operation, &change);
            self.refuse_shared_operation(operation);
            self.settle_detached_close(&scope, operation);
            let card = change.pane_id();
            let projected = self.reconcile_workspace_model();
            self.report_refused_close(&scope, operation, card, close_retry, &error);
            return projected;
        }
        if self.workspace_write_held()
            && matches!(
                change,
                Change::Update { .. } | Change::UpdateTerminalSource { .. }
            )
        {
            let card = change.pane_id();
            let mut owners = self
                .workspace_model
                .views
                .iter()
                .filter(|view| view.panes.iter().any(|pane| pane.id == card));
            let follows_transfer = (self.pane_transfer_pending(card)
                || self.shared_views.deferred_transfer_updates.contains(&card))
                && owners.next().is_some_and(|view| view.scope != scope)
                && owners.next().is_none();
            self.shared_views
                .deferred_view_conflicts
                .push(DeferredViewConflict {
                    scope,
                    operation,
                    change,
                    error,
                    follows_transfer,
                });
        } else {
            self.settle_conflicting_view_change(&scope, operation, &change, &error);
        }
        self.reconcile_workspace_model()
    }

    pub(super) fn settle_conflicting_view_change(
        &mut self,
        scope: &Scope,
        operation: uuid::Uuid,
        change: &Change,
        error: &str,
    ) {
        let repository = |model: &crate::workspace_model::WorkspaceModel, scope: &Scope| match scope
        {
            Scope::Channel(channel) => model
                .channel(*channel)
                .map(|channel| channel.repository.clone()),
            Scope::Worktree { repository, .. } => Some(repository.clone()),
        };
        let captured_repository = self
            .shared_views
            .source_bases
            .get(&operation)
            .filter(|(identity, _)| *identity == self.workspace_model.identity)
            .map(|(_, repository)| repository.clone());
        let Some(index) =
            self.shared_views
                .pending
                .iter()
                .position(|(id, pending_scope, pending)| {
                    *id == operation && pending_scope == scope && pending == change
                })
        else {
            // An old-scope receipt cannot retire an already retargeted retry.
            return;
        };
        // What a terminal reports of itself (how it ended, the conversation it
        // would resume, its transcript) is nothing a person did, so none of it
        // is theirs to lose. Another window can have reported the same end or
        // closed the pane, the daemon can know more already, and an agent's
        // pane shows its chat again once its console has ended.
        let terminal_report = matches!(change, Change::UpdateTerminalSource { before, pane, .. }
            if before.pending_terminal_start == pane.pending_terminal_start
                && before.scope == pane.scope
                && matches!((&before.kind, &pane.kind),
                    (CardKind::Terminal(a), CardKind::Terminal(b)) if a.same_terminal(b)));
        // Each window keeps its own page of a tab they share, so one that went
        // somewhere as another did has lost nothing. The tab is named for the
        // site it is on, so its name goes with the version the registry kept.
        let page_report = matches!(change, Change::Update { before, pane }
            if before.pending_terminal_start == pane.pending_terminal_start
                && before.scope == pane.scope
                && matches!((&before.kind, &pane.kind),
                    (CardKind::Browser(a), CardKind::Browser(b)) if a.id == b.id && a != b));
        // Another window can publish the same session update first, as when two
        // windows attached to one conversation both learn its provider session.
        // Only a session update qualifies: a refused name or width edit can be lost.
        let session_already_applied = matches!(change, Change::Update { before, pane } | Change::UpdateTerminalSource { before, pane, .. } if {
            let same_source = |a: &Pane, b: &Pane| {
                views::same_source_kind(&a.kind, &b.kind)
                    && a.pending_terminal_start == b.pending_terminal_start
                    && a.scope == b.scope
            };
            let mut owners = self
                .workspace_model
                .views
                .iter()
                .flat_map(|view| &view.panes)
                .filter(|current| current.id == pane.id);
            !same_source(before, pane)
                && owners.next().is_some_and(|current| same_source(current, pane))
                && owners.next().is_none()
        });
        let mut retry = None;
        if let Change::Update { before, pane } | Change::UpdateTerminalSource { before, pane, .. } =
            change
            && before.id == pane.id
            && self
                .card_state(pane.id)
                .is_some_and(|card| card.existence.is_open())
        {
            let mut owners = self
                .workspace_model
                .views
                .iter()
                .filter(|view| view.panes.iter().any(|current| current.id == pane.id));
            if let Some(owner) = owners.next()
                && owners.next().is_none()
                && !owner.retired.contains(&pane.id)
                && !self.shared_views.blocked.contains(&owner.scope)
                && !self.shared_views.quarantined.contains(&pane.id)
                && captured_repository.is_some()
                && captured_repository == repository(&self.workspace_model, scope)
                && captured_repository == repository(&self.workspace_model, &owner.scope)
            {
                let current = owner
                    .panes
                    .iter()
                    .find(|current| current.id == pane.id)
                    .unwrap();
                let mut presentation = current.clone();
                let later = &self.shared_views.pending[index + 1..];
                let superseded = |field: fn(&Pane, &Pane) -> bool| {
                    later.iter().any(|(_, _, change)| {
                        matches!(change, Change::Update { before, pane: after } | Change::UpdateTerminalSource { before, pane: after, .. }
                        if after.id == pane.id && field(before, after))
                    })
                };
                if !page_report
                    && before.title != pane.title
                    && !superseded(|a, b| a.title != b.title)
                {
                    presentation.title = pane.title.clone();
                }
                if before.user_title != pane.user_title
                    && !superseded(|a, b| a.user_title != b.user_title)
                {
                    presentation.user_title = pane.user_title.clone();
                }
                if before.width_fraction != pane.width_fraction
                    && !superseded(|a, b| a.width_fraction != b.width_fraction)
                {
                    presentation.width_fraction = pane.width_fraction;
                }
                if presentation != *current {
                    retry = Some((
                        uuid::Uuid::new_v4(),
                        owner.scope.clone(),
                        owner.revision,
                        Change::Update {
                            before: current.clone(),
                            pane: presentation,
                        },
                    ));
                }
            }
        }
        // Nothing was lost once any name or width it changed is on its way again
        // or already there, so there is nothing to tell anyone about. A field it
        // did not change may have moved on since, as a suggested title does.
        let nothing_lost = (session_already_applied || terminal_report || page_report)
            && (retry.is_some()
                || matches!(change, Change::Update { before, pane } | Change::UpdateTerminalSource { before, pane, .. }
                    if self
                        .workspace_model
                        .views
                        .iter()
                        .flat_map(|view| &view.panes)
                        .filter(|current| current.id == pane.id)
                        .all(|current| (page_report
                            || before.title == pane.title
                            || current.title == pane.title)
                            && (before.user_title == pane.user_title
                                || current.user_title == pane.user_title)
                            && (before.width_fraction == pane.width_fraction
                                || current.width_fraction == pane.width_fraction))));
        if nothing_lost {
            tracing::debug!(?scope, %operation, %error, "refused pane session update lost nothing");
        } else {
            tracing::warn!(?scope, %operation, %error, "refused source-sensitive pane intent; host applied no fields");
        }
        let retried_layout = retry.is_some();
        self.shared_views.pending.remove(index);
        self.shared_views.peer_presentation.remove(&operation);
        let source_basis = self.shared_views.source_bases.remove(&operation);
        if let Some((operation, scope, revision, change)) = retry {
            if let Some(source_basis) = source_basis {
                self.shared_views
                    .source_bases
                    .insert(operation, source_basis);
            }
            self.shared_views
                .pending
                .insert(index, (operation, scope.clone(), change.clone()));
            self.publish_model_edit(ModelEdit::ChangeView {
                scope,
                expected_revision: revision,
                operation,
                change,
            });
        }
        // A pane this window has closed, or is closing, shows nothing more,
        // so the version the registry kept is nothing to tell anyone about.
        let shown = matches!(change, Change::Update { pane, .. } | Change::UpdateTerminalSource { pane, .. }
            if self.card_state(pane.id).is_some_and(|card| card.existence.is_open())
                && self
                    .workspace
                    .pending_close()
                    .is_none_or(|close| close.unmounting != pane.id));
        if !nothing_lost && shown {
            let pane = self.notice_pane_subject(change.pane_id());
            self.notices.record(TransientNotice::warning(
                Raised::Background,
                pane_changed_elsewhere(&pane, retried_layout),
            ));
        }
    }

    /// Makes the name, width or place `operation` gave a pane again, on the
    /// pane as the registry holds it now, as what refused it may have been
    /// about what has changed since. Whether that settles it: it is asked for
    /// once more, or nothing is left to ask for. It isn't if it was refused
    /// before, or if the pane is gone, has gone elsewhere or has another name
    /// by now.
    pub(in crate::app) fn reapply_refused_edit(
        &mut self,
        scope: &Scope,
        operation: uuid::Uuid,
    ) -> bool {
        let pending = &self.shared_views.pending;
        let Some(index) = pending
            .iter()
            .position(|(id, owner, _)| *id == operation && owner == scope)
        else {
            return false;
        };
        let change = &pending[index].2;
        let card = change.pane_id();
        if self.shared_views.reapplied.contains(&operation)
            || self.shared_views.peer_presentation.contains_key(&operation)
            || self.shared_views.blocked.contains(scope)
            || self.shared_views.quarantined.contains(&card)
            || self.pane_transfer_pending(card)
            || self.is_pending_fresh_chat_edit(card, operation)
            || self.workspace_write_admission().is_none()
            || !self
                .card_state(card)
                .is_some_and(|card| card.existence.is_open())
        {
            return false;
        }
        let Some((view, current)) = self
            .workspace_model
            .views
            .iter()
            .find(|view| view.scope == *scope && !view.retired.contains(&card))
            .and_then(|view| Some((view, view.panes.iter().find(|pane| pane.id == card)?)))
        else {
            return false;
        };
        let again = match change {
            Change::Update { before, pane }
                if before.kind == pane.kind && !views::updates_source(before, pane) =>
            {
                // A later edit still waiting has the say on what it changes.
                let superseded = |field: fn(&Pane, &Pane) -> bool| {
                    pending[index + 1..].iter().any(|(_, _, later)| {
                        matches!(later, Change::Update { before, pane: after } | Change::UpdateTerminalSource { before, pane: after, .. }
                            if after.id == card && field(before, after))
                    })
                };
                let mut pane = pane.clone();
                if superseded(|a, b| a.user_title != b.user_title) {
                    pane.user_title.clone_from(&before.user_title);
                }
                if superseded(|a, b| a.title != b.title) {
                    pane.title.clone_from(&before.title);
                }
                if superseded(|a, b| a.width_fraction != b.width_fraction) {
                    pane.width_fraction = before.width_fraction;
                }
                let wanted = moved_presentation(before, &pane, current);
                let lost = (before.user_title != pane.user_title
                    && wanted.user_title != pane.user_title)
                    || (before.width_fraction != pane.width_fraction
                        && wanted.width_fraction != pane.width_fraction);
                if lost {
                    return false;
                }
                (wanted != *current).then(|| Change::Update {
                    before: current.clone(),
                    pane: wanted,
                })
            }
            Change::Move { before, .. } => {
                let moved_since = pending[index + 1..]
                    .iter()
                    .any(|(_, _, later)| matches!(later, Change::Move { id, .. } if *id == card));
                if !moved_since
                    && before.is_some_and(|next| !view.panes.iter().any(|pane| pane.id == next))
                {
                    return false;
                }
                (!moved_since).then(|| change.clone())
            }
            _ => return false,
        };
        let revision = view.revision;
        let Some(change) = again else {
            self.refuse_shared_operation(operation);
            return true;
        };
        let retry = uuid::Uuid::new_v4();
        let edit = ModelEdit::ChangeView {
            scope: scope.clone(),
            expected_revision: revision,
            operation: retry,
            change: change.clone(),
        };
        // Another window may name or resize the pane before this arrives, and
        // what it did then stands.
        let asked = if matches!(change, Change::Update { .. }) {
            self.publish_peer_presentation_retry(edit)
        } else {
            self.publish_model_edit(edit)
        };
        if !asked {
            return false;
        }
        self.shared_views.pending[index] = (retry, scope.clone(), change);
        self.shared_views.source_bases.remove(&operation);
        let waiting: HashSet<_> = self
            .shared_views
            .pending
            .iter()
            .map(|(id, _, _)| *id)
            .collect();
        self.shared_views
            .reapplied
            .retain(|operation| waiting.contains(operation));
        self.shared_views.reapplied.insert(retry);
        true
    }

    /// What the person is told when the registry won't make `change` to a pane
    /// of `scope`, which this window then shows as it is saved. Nothing for
    /// what they didn't ask for, as a page or a session a pane went on to, nor
    /// for a width, which they see, a pane they have closed or a chat that
    /// stays, which says so itself. Asked once `change` is refused, but before
    /// its pane goes.
    pub(in crate::app) fn refused_change_told(
        &self,
        scope: &Scope,
        change: &Change,
    ) -> Option<String> {
        if !self
            .card_state(change.pane_id())
            .is_some_and(|card| card.existence.is_open())
        {
            return None;
        }
        // What a later edit still waiting changes too isn't lost.
        let superseded = |field: fn(&Pane, &Pane) -> bool| {
            self.shared_views.pending.iter().any(|(_, _, later)| {
                matches!(later, Change::Update { before, pane } | Change::UpdateTerminalSource { before, pane, .. }
                    if pane.id == change.pane_id() && field(before, pane))
            })
        };
        let said = match change {
            Change::Insert { pane, .. } | Change::InsertIfEmpty { pane }
                if matches!(pane.kind, CardKind::Chat(_))
                    && (self.durable.local_only_cards.contains(&pane.id)
                        || self.listed_in_registry(pane.id)) =>
            {
                return None;
            }
            Change::Insert { pane, .. } | Change::InsertIfEmpty { pane } => format!(
                "{} couldn't be added to “{}”.",
                self.notice_pane_subject(pane.id),
                self.seed_scope_name(scope)
            ),
            Change::Update { before, pane } | Change::UpdateTerminalSource { before, pane, .. } => {
                if before.user_title == pane.user_title {
                    let settings = matches!(pane.kind, CardKind::Chat(_))
                        && before.kind != pane.kind
                        && !views::updates_source(before, pane)
                        && !superseded(|a, b| a.kind != b.kind);
                    return settings.then(|| {
                        format!(
                            "The settings chosen for {} couldn't be saved. Choose them again.",
                            self.notice_pane_name(pane.id)
                                .unwrap_or_else(|| "this chat".to_owned())
                        )
                    });
                }
                if superseded(|a, b| a.user_title != b.user_title) {
                    return None;
                }
                let named = match before.shown_title().trim() {
                    "" => "This pane".to_owned(),
                    title => format!("“{title}”"),
                };
                match pane.user_title.as_deref() {
                    Some(title) => format!("{named} couldn't be renamed to “{title}”."),
                    None => format!("{named} couldn't go back to the name it had by itself."),
                }
            }
            Change::Move { id, .. } => format!(
                "{} couldn't be moved to its new place.",
                self.notice_pane_subject(*id)
            ),
            Change::Transfer {
                id, destination, ..
            } => format!(
                "{} couldn't be moved to “{}”.",
                self.notice_pane_subject(*id),
                self.seed_scope_name(destination)
            ),
            // A refused close says what became of its pane.
            Change::Remove { .. } | Change::RemoveSource { .. } => return None,
        };
        Some(format!("{said} Try it again."))
    }

    /// Settle what the person is told about a Close the registry refused,
    /// once this window has projected what the registry holds. A pane the
    /// registry still holds is kept, and said to be. A pane it no longer
    /// holds is closed, as the person asked: its agent or another window may
    /// have closed it first, or its project or channel may be gone.
    pub(in crate::app) fn report_refused_close(
        &mut self,
        scope: &Scope,
        operation: uuid::Uuid,
        card: CardId,
        close_retry: Option<PendingPaneClose>,
        error: &str,
    ) {
        self.index_cards();
        let Some(kept) = self
            .workspace_model
            .views
            .iter()
            .flat_map(|view| &view.panes)
            .find(|pane| pane.id == card)
        else {
            tracing::debug!(?scope, %operation, %error, %card, "a refused close's pane is already gone");
            return;
        };
        // A worktree's close names its own operation, so its pane never comes
        // back to have its removal sent again as a channel's does.
        let own_close =
            close_retry.filter(|close| self.worktree_close_retry_revision(close).is_some());
        if let (Some(close), CardKind::Chat(session)) = (&own_close, &kept.kind)
            && self.chat_close_yet_to_stop(card, session)
        {
            tracing::debug!(?scope, %operation, %error, %card, "a worktree close is sent again once its chat has stopped");
            self.shared_views
                .worktree_closes_after_stop
                .insert(card, (close.clone(), error.to_owned()));
            return;
        }
        if self
            .shared_views
            .pending
            .iter()
            .any(|(_, _, change)| match change {
                Change::Remove { id } => *id == card,
                Change::RemoveSource { before, .. } => views::same_removal_source(before, kept),
                _ => false,
            })
            || self.detached_close_waiting_for(kept)
            || (own_close.is_none()
                && matches!(&kept.kind, CardKind::Chat(session)
                    if self.chat_close_can_retry_removal(card, session)))
        {
            // The close is still settling, or reconciliation has already
            // sent the removal of a pane whose conversation stopped.
            tracing::debug!(?scope, %operation, %error, %card, "the registry kept a pane whose close is still settling");
            return;
        }
        let kept_fallback_title = [
            kept.user_title.as_deref(),
            kept.agent_title.as_deref(),
            Some(kept.title.as_str()),
        ]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|title| !title.is_empty())
        .map(str::to_owned);
        if self.closed_here(card) {
            // The pane stays closed here whatever the registry kept: storage
            // holds its tombstone, and the view does not bring it back.
            tracing::warn!(?scope, %operation, %error, %card, "the registry kept a pane closed here");
            let title = self.closed_pane_notice_title(card, scope);
            if let Some(close) = own_close {
                self.report_worktree_close_retry(card, close, title.as_deref(), error);
            } else {
                let notice = pane_closed_here_kept_elsewhere(title.as_deref());
                self.notices
                    .record(TransientNotice::warning(Raised::Asked, notice));
            }
        } else {
            tracing::warn!(?scope, %operation, %error, %card, "the registry refused a close and kept its pane");
            let shown = self.workspace.order().any(|id| id == card);
            let pane = self.notice_pane_name(card).or_else(|| {
                self.closed_pane_notice_title(card, scope)
                    .or(kept_fallback_title)
                    .map(|title| format!("“{title}”"))
            });
            if shown {
                self.notices.record(
                    TransientNotice::warning(Raised::Asked, pane_kept(pane.as_deref()))
                        .with_key(NoticeKey::CloseKept(card)),
                );
            } else {
                // Not shown locally (so `card` may not be open in `durable.cards`);
                // leave unkeyed so `resolve_card_notices` does not immediately drop it.
                self.notices.record(TransientNotice::warning(
                    Raised::Asked,
                    pane_kept_elsewhere(pane.as_deref()),
                ));
            }
        }
    }

    /// Refusing publication does not retire an already accepted conversation.
    /// Capture the original scoped Insert before retiring its pending overlay;
    /// an unrelated callback cannot protect or republish a different pane.
    ///
    /// Returns whether the refused edit was a new terminal's Insert, whose
    /// pane now says why it didn't open.
    pub(in crate::app) fn refuse_shared_view_edit(
        &mut self,
        scope: &Scope,
        operation: uuid::Uuid,
        error: &str,
    ) -> bool {
        let Some((_, owner, change)) = self
            .shared_views
            .pending
            .iter()
            .find(|(id, _, _)| *id == operation)
        else {
            return false;
        };
        if owner != scope {
            return false;
        }
        let refused_creation = match change {
            Change::Insert { pane, .. }
                if matches!(pane.kind, CardKind::Terminal(_))
                    && self.durable.pending_terminal_creations.contains(&pane.id)
                    && self
                        .card_state(pane.id)
                        .is_some_and(|card| card.existence.is_open())
                    && !self.listed_in_registry(pane.id) =>
            {
                Some(pane.id)
            }
            _ => None,
        };
        if let Change::Insert { pane, .. } = change
            && matches!(pane.kind, CardKind::Chat(_))
        {
            let card = pane.id;
            // A newer canonical owner or retirement has its own authority.
            // An old Insert refusal must not reclassify that newer source.
            if !self.workspace_model.views.iter().any(|view| {
                view.panes.iter().any(|pane| pane.id == card) || view.retired.contains(&card)
            }) && (self.retain_chat_after_creation_refusal(card, scope)
                || self.retain_draft_after_creation_refusal(card, scope))
            {
                self.retain_local_pane(card);
            }
        }
        self.refuse_shared_operation(operation);
        self.settle_detached_close(scope, operation);
        if let Some(card) = refused_creation {
            self.refuse_terminal_creation(scope, card, error);
        }
        refused_creation.is_some()
    }

    /// A new terminal waits for its view to accept it before it starts, so one
    /// the registry refuses has started nothing and nothing else would say so.
    /// It keeps its pane, which gives the registry's reason and a Retry that
    /// asks again, rather than closing as a view that doesn't list it would
    /// close it (#4400).
    pub(super) fn refuse_terminal_creation(&mut self, scope: &Scope, card: CardId, reason: &str) {
        tracing::warn!(%card, %reason, "the registry refused a new terminal");
        self.shared_views.sent_creations.remove(&card);
        // The publication counted it as shared once its Insert went. The
        // registry holds no such pane, so closing it removes nothing there;
        // a later acceptance attaches it again.
        self.shared_views.attached.remove(&card);
        if let Some(baseline) = self.shared_views.baseline.get_mut(scope) {
            baseline.retain(|pane| pane.id != card);
        }
        self.shared_views
            .refused_creations
            .insert(card, reason.to_owned());
        self.fail_terminal_creation(card, reason, true);
    }

    /// Asks the registry again for a new terminal it refused. The pane waits
    /// for that answer as it waited for the first.
    pub(in crate::app) fn retry_refused_terminal_creation(
        &mut self,
        card: CardId,
    ) -> Task<Message> {
        if self.refuse_workspace_write() {
            return Task::none();
        }
        self.shared_views.refused_creations.remove(&card);
        self.shared_views.sent_creations.remove(&card);
        self.cards.insert(card, CardRuntime::Loading);
        let exposure = self.exposure(card);
        self.register_presence(
            card,
            exposure,
            Residency::Hydrating {
                epoch: unix_millis().max(1) as u64,
            },
        );
        self.reconcile_shared_views()
    }

    pub(in crate::app) fn retain_local_pane(&mut self, id: CardId) {
        if !self.shared_views.retained.contains(&id) {
            self.shared_views.retained.insert(id);
        }
        if !self.durable.local_only_cards.contains(&id) {
            Arc::make_mut(&mut self.durable).local_only_cards.insert(id);
        }
    }

    /// Keeps `id`, just filed in a strip beside `source`, in this window
    /// alone where `source` is too, such as a project's page. A strip takes
    /// no new shared pane, and beside one of these nothing needs to say so.
    /// One filed in a channel is shared with it instead.
    pub(in crate::app) fn retain_beside_local(&mut self, id: CardId, source: Option<CardId>) {
        let in_channel = self
            .durable
            .channels
            .iter()
            .any(|channel| channel.cards.contains(&id));
        let beside_local = source.is_some_and(|source| {
            self.durable.local_only_cards.contains(&source)
                || self
                    .card_state(source)
                    .is_some_and(|source| source.kind.is_utility())
        });
        if beside_local && !in_channel {
            self.retain_local_pane(id);
        }
    }

    pub(in crate::app) fn reserve_terminal_creation(&mut self, id: CardId) {
        // Reserve in the selected, registered view. A directory under a
        // folder project may belong to a shared child not yet loaded locally;
        // that is insufficient authority to pin it to the parent view.
        let scope = self.durable.active_channel.map(Scope::Channel).or_else(|| {
            self.active_workspace
                .as_deref()
                .and_then(|path| self.worktree_view_scope(path))
        });
        if scope.is_some() {
            // Preserve directory-derived ownership until the daemon accepts
            // the pane. A shared child may still be loading in the sidebar.
            Arc::make_mut(&mut self.durable)
                .pending_terminal_creations
                .insert(id);
        }
    }

    pub(super) fn accept_terminal_creation(&mut self, card: CardId) -> Option<TerminalStartIntent> {
        let default = if self.shared_views.defaults.contains_key(&card) {
            self.shared_views.defaults.remove(&card)
        } else {
            None
        };
        self.shared_views.default_requests.remove(&card);
        self.shared_views.sent_creations.remove(&card);
        if self.durable.pending_terminal_creations.contains(&card) {
            Arc::make_mut(&mut self.durable)
                .pending_terminal_creations
                .remove(&card);
            Some(TerminalStartIntent::Open)
        } else {
            default
        }
    }

    /// A terminal start that has to wait. An automatic or explicit creation
    /// waits for the registry to accept its pane, and a restored terminal this
    /// window may share waits for the registry to say whether it does.
    pub(in crate::app) fn terminal_start_held(&self, card: CardId, explicit_retry: bool) -> bool {
        // A fenced pane's saved session is not the one its agent runs, so
        // nothing attaches or relaunches it, a retry included.
        self.shared_views.quarantined.contains(&card)
            || self.shared_views.defaults.contains_key(&card)
            || self.durable.pending_terminal_creations.contains(&card)
            || (self.shared_views.attached.contains(&card)
                && self.workspace_model.identity == crate::workspace_model::NO_REGISTRY
                && !explicit_retry)
    }

    /// Whether `card` hasn't started because the daemon's disk has no room to
    /// record its pane.
    pub(in crate::app) fn waits_for_disk_space(&self, card: CardId) -> bool {
        self.shared_views.disk_full
            && !self.shared_views.quarantined.contains(&card)
            && self.terminal_start_held(card, false)
    }

    /// Says that the daemon's disk is full, naming the device it is on.
    pub(in crate::app) fn full_disk() -> String {
        match crate::device::selected() {
            Some(device) => format!("The disk on {} is full.", device.name),
            None => "The disk is full.".to_owned(),
        }
    }

    /// Whether a peer can see this pane, including an insert already queued
    /// for the registry and a view received before it has been projected.
    pub(in crate::app) fn pane_is_shared(&self, card: CardId) -> bool {
        self.shared_views.attached.contains(&card) || self.listed_in_registry(card)
    }

    /// Whether the registry shows this card in any view, so another window
    /// may host it.
    pub(in crate::app) fn listed_in_registry(&self, card: CardId) -> bool {
        self.workspace_model
            .views
            .iter()
            .any(|view| view.panes.iter().any(|pane| pane.id == card))
    }

    /// Every card the registry shows in some view.
    pub(super) fn registry_listed_panes(&self) -> HashSet<CardId> {
        self.workspace_model
            .views
            .iter()
            .flat_map(|view| view.panes.iter().map(|pane| pane.id))
            .collect()
    }

    /// Admits again the hydration of a restored terminal whose start was held
    /// for the registry. The lifecycle already counts it as hydrating, so it
    /// would otherwise never be asked to start and its pane would stay on
    /// "Starting terminal…" for as long as the window is open.
    pub(super) fn readmit_held_terminal(&mut self, card: CardId, exposure: Exposure) {
        self.cards.insert(card, CardRuntime::Loading);
        self.lifecycle
            .register(card, exposure, Residency::Cold, Instant::now());
        self.set_residency(card, Residency::Cold);
    }

    /// Whether the registry may yet list `card`, though it lists it in no
    /// view now: the window still holds an ended terminal as possibly shared
    /// until its views settle, or a creation of it is still on its way.
    pub(in crate::app) fn registry_may_list(&self, card: CardId) -> bool {
        self.shared_views.held_ended.contains(&card) || self.creation_may_land(card)
    }

    /// Whether a creation of `card` may still land in a view: one sent or
    /// queued, or one saved for an open pane, which the window publishes
    /// again. A closed pane's saved creation is never published again.
    pub(in crate::app) fn creation_may_land(&self, card: CardId) -> bool {
        (self.durable.pending_terminal_creations.contains(&card)
            && self
                .card_state(card)
                .is_some_and(|state| state.existence.is_open()))
            || self.shared_views.sent_creations.contains(&card)
            || self.shared_views.unqueued_creations.contains(&card)
            || self
                .shared_views
                .pending
                .iter()
                .any(|(_, _, change)| change.pane_id() == card)
    }

    /// Whether nothing this window sent the registry about an ended terminal
    /// is still on its way, so a view that doesn't list it never will.
    pub(super) fn ended_terminal_unshared(&self, card: CardId) -> bool {
        !self.pane_close_owned(card)
            && !self.durable.pending_terminal_creations.contains(&card)
            && !self.shared_views.sent_creations.contains(&card)
            && !self.shared_views.unqueued_creations.contains(&card)
            && !self
                .shared_views
                .pending
                .iter()
                .any(|(_, _, change)| change.pane_id() == card)
    }

    /// Whether a restored chat held as shared can be released: nothing this
    /// window sent the registry about it is still on its way, and nothing
    /// else, a close, a move, a stop still to settle or an update's reopening,
    /// decides what it attaches to.
    pub(super) fn held_chat_unshared(&self, card: CardId, session: &crate::chat::Session) -> bool {
        !self.shared_views.quarantined.contains(&card)
            && !self.shared_views.reopening_chats.contains(&card)
            && !self.pane_close_owned(card)
            && !self.pane_transfer_pending(card)
            && self.held_chat_stop_settled(card, session)
            && !self
                .shared_views
                .pending
                .iter()
                .any(|(_, _, change)| change.pane_id() == card)
    }

    /// The conversation of the restored chat `card`, if it still shows only
    /// its saved draft, waiting for a view to admit it, and is not retired:
    /// a chat attached or resuming already, or one a peer or this window
    /// closed, has nothing for a release to restore.
    pub(super) fn held_chat_source(&self, card: CardId) -> Option<crate::chat::Session> {
        let state = self.card_state(card)?;
        let CardKind::Chat(session) = &state.kind else {
            return None;
        };
        (state.existence.is_open()
            && self.shared_views.attached.contains(&card)
            && !self.durable.local_only_cards.contains(&card)
            && self.chat_awaiting_admission(card)
            && self.durable.pending_chat_admissions.get(&card) == Some(session)
            && !self.shared_views.closed.contains(&card)
            && !self
                .workspace_model
                .views
                .iter()
                .any(|view| view.retired.contains(&card)))
        .then(|| session.clone())
    }

    /// Restores a held chat that no view lists the way an unshared window
    /// restores it: it attaches to its conversation, or resumes it. Until
    /// now it showed only its saved draft, waiting for a view to admit it.
    pub(super) fn restore_released_chat(&mut self, card: CardId) -> Task<Message> {
        let Some(session) = self.held_chat_source(card) else {
            return Task::none();
        };
        self.shared_views.attached.remove(&card);
        // The draft it showed goes back to the composer of the pane it
        // becomes, as an admitted draft's does.
        self.stash_for_reopen(card, &session);
        Arc::make_mut(&mut self.durable)
            .pending_chat_admissions
            .remove(&card);
        self.restore_released_held_chat(card, session)
    }

    /// Which held chats a release pass restores as this window's own, and
    /// which settle, leaving the set. One no view lists restores; one a view
    /// lists, or one attached already, retired or kept here as local,
    /// settles.
    pub(super) fn held_chat_decisions(
        &self,
        scope_admitted: &mut dyn FnMut(CardId) -> bool,
        listed_in_registry: &dyn Fn(CardId) -> bool,
    ) -> (Vec<CardId>, Vec<CardId>) {
        let mut released = Vec::new();
        let mut settled = Vec::new();
        for &card in &self.shared_views.held_chats {
            // A chat attached already, or one retired, settles: what to do
            // with it is not this pass's to decide, and a retired chat must
            // never be revived as this window's own.
            match self.held_chat_source(card) {
                None => settled.push(card),
                Some(_) if scope_admitted(card) && listed_in_registry(card) => settled.push(card),
                // A daemon with no shared model to give has not answered
                // whether another window shows it. Attaching or resuming it
                // could run its conversation twice, so it stays as it is,
                // saying it reopens once cagents reconnects.
                Some(session)
                    if !self.shared_views.registry_unavailable
                        && scope_admitted(card)
                        && self.held_chat_unshared(card, &session) =>
                {
                    released.push(card);
                }
                Some(_) => {}
            }
        }
        (released, settled)
    }

    pub(super) fn apply_held_chat_decisions(
        &mut self,
        released: Vec<CardId>,
        settled: Vec<CardId>,
    ) -> Task<Message> {
        for card in settled {
            self.shared_views.held_chats.remove(&card);
        }
        Task::batch(
            released
                .into_iter()
                .map(|card| {
                    self.shared_views.held_chats.remove(&card);
                    self.restore_released_chat(card)
                })
                .collect::<Vec<_>>(),
        )
    }

    /// Runs only the held chats' part of [`Self::release_held_terminals`],
    /// for a change that can release a chat but no terminal, as a stop
    /// settling.
    pub(in crate::app) fn release_held_chats(&mut self) -> Task<Message> {
        if self.shared_views.held_chats.is_empty() || self.shared_registry_connecting() {
            return Task::none();
        }
        let mut all_views_admitted = None;
        let mut scope_admitted =
            |card: CardId| self.card_scope_admitted(card, &mut all_views_admitted);
        let listed = std::cell::OnceCell::new();
        let listed_in_registry = |card: CardId| {
            listed
                .get_or_init(|| self.registry_listed_panes())
                .contains(&card)
        };
        let (released, settled) =
            self.held_chat_decisions(&mut scope_admitted, &listed_in_registry);
        self.apply_held_chat_decisions(released, settled)
    }

    /// A restored window holds every saved terminal as possibly shared until
    /// the registry answers. Projecting a view releases that view's own held
    /// terminals, but some terminals have no projection to do it: the
    /// registry lists a window-local terminal in no view, and a listed one's
    /// view can stay unprojected while its scope loads. Once the registry has
    /// answered, or the daemon has said it has none to give, every terminal
    /// still held is released here, so none waits on a projection that never
    /// comes.
    ///
    /// A terminal no view lists belongs to this window alone. It stops
    /// counting as shared and restores the way an unshared window restores
    /// it, opened or not: a saved recipe is inspected without being run,
    /// attaching only to its exact existing terminal. One that cannot restore
    /// that way only attaches, unless the registry confirmed it is not shared
    /// and it is being opened. A listed terminal is admitted to hydrate again
    /// and only attaches, since another window may host it.
    ///
    /// Restored chats are held the same way and settle on the same pass: one
    /// a view lists waits for that view to admit it, and one none lists
    /// restores as this window's own (see `restore_released_chat`).
    pub(in crate::app) fn release_held_terminals(&mut self) -> Task<Message> {
        self.release_held_terminals_with_topology(None)
    }

    pub(super) fn release_held_terminals_with_topology(
        &mut self,
        topology: Option<&ViewScopeTopology<'_>>,
    ) -> Task<Message> {
        let held = self.release_held_panes(topology);
        // A pane closed before its views answered is removed where they show
        // it, and its terminal released, once they have.
        let owed = if self.terminal_releases_undecided()
            && !self.shared_registry_connecting()
            && (self.shared_views.registry_unavailable
                || self
                    .shared_views_startup_hold_with_topology(topology)
                    .is_none())
        {
            self.release_undecided_terminals()
        } else {
            Task::none()
        };
        Task::batch([held, owed])
    }

    pub(super) fn release_held_panes(
        &mut self,
        topology: Option<&ViewScopeTopology<'_>>,
    ) -> Task<Message> {
        if self.shared_registry_connecting() {
            return Task::none();
        }
        self.retire_startup_registry_waits();
        // Which panes the registry lists, read at most once rather than by a
        // walk of every view for each candidate. The release leaves the
        // model's views as they are.
        let listed = std::cell::OnceCell::new();
        let listed_in_registry = |card: CardId| {
            listed
                .get_or_init(|| self.registry_listed_panes())
                .contains(&card)
        };
        // Per-scope admission lets every healthy admitted scope release its
        // panes independently without stalling on an unrelated stuck scope.
        let mut all_views_admitted = None;
        let mut scope_admitted = |card: CardId| {
            self.card_scope_admitted_with_topology(card, topology, &mut all_views_admitted)
        };
        // An ended terminal still held waits for its view to settle, then
        // leaves the set: shared if a view lists it, released if none does
        // and nothing sent about it is still on its way.
        let mut ended_released = Vec::new();
        let mut ended_settled = Vec::new();
        for &card in &self.shared_views.held_ended {
            let held = self.shared_views.attached.contains(&card)
                && self.card_state(card).is_some_and(open_ended_terminal);
            if !held || (scope_admitted(card) && listed_in_registry(card)) {
                ended_settled.push(card);
            } else if scope_admitted(card) && self.ended_terminal_unshared(card) {
                ended_released.push(card);
            }
        }
        // A held chat settles the same way.
        let (chats_released, chats_settled) =
            self.held_chat_decisions(&mut scope_admitted, &listed_in_registry);
        let held = self
            .durable
            .cards
            .iter()
            .filter_map(|card| match &card.kind {
                CardKind::Terminal(session)
                    if !terminal_ended(session)
                        && card.existence.is_open()
                        && matches!(self.cards.get(&card.id), Some(CardRuntime::Loading))
                        && self.shared_views.attached.contains(&card.id)
                        && !self.shared_views.defaults.contains_key(&card.id)
                        && !self.durable.pending_terminal_creations.contains(&card.id)
                        && !self.terminal_start_in_flight(card.id)
                        && !self.terminal_retry_pending(card.id)
                        && !self.pane_close_owned(card.id) =>
                {
                    let opening = matches!(self.residency(card.id), Residency::Hydrating { .. });
                    let unlisted = !listed_in_registry(card.id);
                    if !opening && !unlisted {
                        return None;
                    }
                    // An unopened unlisted terminal waits only for its own
                    // scope's admission rather than every scope in the window.
                    if !opening && !scope_admitted(card.id) {
                        return None;
                    }
                    #[cfg(test)]
                    self.shared_views
                        .held_descriptor_clones
                        .set(self.shared_views.held_descriptor_clones.get() + 1);
                    Some((
                        card.id,
                        self.exposure(card.id),
                        opening,
                        unlisted,
                        session.clone(),
                    ))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        for card in ended_released {
            self.shared_views.attached.remove(&card);
            self.shared_views.held_ended.remove(&card);
        }
        for card in ended_settled {
            self.shared_views.held_ended.remove(&card);
        }
        let mut tasks = vec![self.apply_held_chat_decisions(chats_released, chats_settled)];
        if held.is_empty() {
            return Task::batch(tasks);
        }
        let confirmed = self.workspace_model.identity != crate::workspace_model::NO_REGISTRY;
        let mut hydrate = false;
        for (card, exposure, opening, unlisted, session) in held {
            if unlisted {
                self.shared_views.attached.remove(&card);
                if self.prepare_saved_terminal(card, &session) {
                    self.terminal_adoption
                        .restored_agent_attaches
                        .retain(|queued| *queued != card);
                    tasks.push(self.inspect_saved_terminal(card));
                    continue;
                }
                if !(confirmed && opening) {
                    self.shared_views.attached.insert(card);
                    if !confirmed
                        && !self
                            .terminal_adoption
                            .restored_agent_attaches
                            .contains(&card)
                    {
                        self.terminal_adoption
                            .restored_agent_attaches
                            .push_back(card);
                    }
                    continue;
                }
            }
            if opening {
                self.readmit_held_terminal(card, exposure);
                hydrate = true;
            }
        }
        if hydrate {
            tasks.push(cosmic::task::message(Message::LifecycleSweep));
        }
        Task::batch(tasks)
    }

    pub(in crate::app) fn worktree_view_scope(&self, path: &Path) -> Option<Scope> {
        let owner = self.first_worktree_at(path).map(|(project, _)| project.id);
        let project = self.sidebar_model.projects.iter().find(|project| {
            Some(project.id) == owner
                || project.repository == path
                || (project
                    .repository
                    .file_name()
                    .is_some_and(|name| name == ".git")
                    && project.repository.parent() == Some(path))
        })?;
        Some(Scope::Worktree {
            repository: project.repository.clone(),
            path: path.to_path_buf(),
        })
    }

    /// Whether a shared pane is still waiting to learn the registry: none is
    /// joined yet, and the daemon has not said it has none to give.
    pub(in crate::app) fn shared_registry_connecting(&self) -> bool {
        self.workspace_model.identity == crate::workspace_model::NO_REGISTRY
            && !self.shared_views.registry_unavailable
    }

    /// The accepted automatic start, including a save still awaiting Retry.
    pub(in crate::app) fn pending_terminal_reservation(&self, card: CardId) -> Option<&Pane> {
        self.workspace_model
            .views
            .iter()
            .flat_map(|view| &view.panes)
            .find(|pane| pane.id == card && pane.pending_terminal_start)
    }

    /// Whether `card` attaches as a pane of a joined registry rather than
    /// from this window's own saved descriptor.
    pub(in crate::app) fn attaches_as_shared(&self, card: CardId) -> bool {
        self.shared_views.attached.contains(&card)
            && self.workspace_model.identity != crate::workspace_model::NO_REGISTRY
    }

    /// The scope currently shown in this window's strip, if any.
    pub(in crate::app) fn active_view_scope(&self) -> Option<Scope> {
        if let Some(channel) = self.durable.active_channel
            && !self.channel_ui.was_deleted(channel)
            && !self.channel_ui.is_deleting(channel)
            && let Some(item) = self.durable.channels.iter().find(|item| item.id == channel)
            && !self.project_ui.channel_is_parked(item)
        {
            return Some(Scope::Channel(channel));
        }
        self.active_workspace
            .as_deref()
            .and_then(|path| self.worktree_view_scope(path))
    }

    /// Diagnostic description of a view hold naming the held scope and any
    /// recorded seed refusal error.
    pub(in crate::app) fn scope_hold_diagnostic(
        &self,
        scope: Option<&Scope>,
        reason: &'static str,
    ) -> String {
        let Some(scope) = scope else {
            return reason.to_owned();
        };
        let label = match scope {
            Scope::Channel(id) => self
                .durable
                .channels
                .iter()
                .find(|channel| channel.id == *id)
                .map(|channel| {
                    super::super::channel_ui::channel_display_title(
                        channel,
                        self.sidebar_model.project(channel.project_id),
                    )
                    .into_owned()
                })
                .unwrap_or_else(|| format!("channel {id}")),
            Scope::Worktree { path, .. } => path.display().to_string(),
        };
        match self.shared_views.seed_failures.get(scope) {
            Some(error) if !self.shared_views.seeding.contains(scope) => {
                format!("{reason} ({label}: {error})")
            }
            _ => format!("{reason} ({label})"),
        }
    }

    /// Why this window's active/visible scope is not admitted by the registry
    /// yet, ignoring background or historical scopes.
    pub(in crate::app) fn shared_views_active_scope_hold(&self) -> Option<&'static str> {
        self.shared_views_active_scope_hold_detail()
            .map(|(_, reason)| reason)
    }

    pub(in crate::app) fn shared_views_active_scope_hold_detail(
        &self,
    ) -> Option<(Option<Scope>, &'static str)> {
        if self.durable.workspace_model_identity.is_none() && self.shared_views.attached.is_empty()
        {
            return None;
        }
        if self.workspace_model.identity == crate::workspace_model::NO_REGISTRY {
            return Some((None, "the background service has not answered this window"));
        }
        let scope = self.active_view_scope()?;
        if self
            .shared_views
            .refused_saved_checkouts
            .contains_key(&scope)
            || self.shared_views.awaiting_saved_checkouts.get(&scope)
                == Some(&SavedCheckoutWait::Project)
        {
            return None;
        }
        view_scope_hold_detail(&self.shared_views, std::iter::once(&scope))
            .map(|(held, reason)| (Some(held.clone()), reason))
    }

    /// Whether the specific scope that owns `card` has been admitted by the
    /// registry, allowing `card` to release or attach independently of other
    /// scopes that may still be seeding or stuck.
    pub(in crate::app) fn card_scope_admitted(
        &self,
        card: CardId,
        all_views_admitted: &mut Option<bool>,
    ) -> bool {
        self.card_scope_admitted_with_topology(card, None, all_views_admitted)
    }

    pub(super) fn card_scope_admitted_with_topology(
        &self,
        card: CardId,
        topology: Option<&ViewScopeTopology<'_>>,
        all_views_admitted: &mut Option<bool>,
    ) -> bool {
        if self.shared_views.registry_unavailable {
            return true;
        }
        if self.workspace_model.identity == crate::workspace_model::NO_REGISTRY {
            return false;
        }
        if let Some(view) = self
            .workspace_model
            .views
            .iter()
            .find(|view| view.panes.iter().any(|pane| pane.id == card))
        {
            return view_scope_hold(&self.shared_views, std::iter::once(&view.scope)).is_none();
        }
        if let Some(channel) = self
            .durable
            .channels
            .iter()
            .find(|channel| channel.cards.contains(&card))
        {
            if self.project_ui.channel_is_parked(channel) {
                return true;
            }
            let scope = Scope::Channel(channel.id);
            return self
                .shared_views
                .refused_saved_checkouts
                .contains_key(&scope)
                || self.shared_views.awaiting_saved_checkouts.get(&scope)
                    == Some(&SavedCheckoutWait::Project)
                || view_scope_hold(&self.shared_views, std::iter::once(&scope)).is_none();
        }
        if let Some(state) = self.card_state(card) {
            let scope = if let Some(topology) = topology {
                self.unchanneled_card_worktree_indexed(state, &topology.roots)
                    .and_then(|path| {
                        topology.authorities.repository_for(path).map(|repository| {
                            Scope::Worktree {
                                repository: repository.to_owned(),
                                path: path.to_owned(),
                            }
                        })
                    })
            } else {
                self.card_worktree(state)
                    .and_then(|path| self.worktree_view_scope(path))
            };
            if let Some(scope) = scope {
                return view_scope_hold(&self.shared_views, std::iter::once(&scope)).is_none();
            }
        }
        *all_views_admitted.get_or_insert_with(|| {
            self.shared_views_startup_hold_with_topology(topology)
                .is_none()
        })
    }

    /// Whether every view this window shows has been admitted by the
    /// registry, so its panes' records are the shared ones.
    #[cfg(test)]
    pub(in crate::app) fn shared_views_ready_for_startup(&self) -> bool {
        self.shared_views_startup_hold().is_none()
    }

    /// Why a view this window shows is not admitted by the registry yet.
    pub(in crate::app) fn shared_views_startup_hold(&self) -> Option<&'static str> {
        self.shared_views_startup_hold_with_topology(None)
    }

    pub(super) fn shared_views_startup_hold_with_topology(
        &self,
        topology: Option<&ViewScopeTopology<'_>>,
    ) -> Option<&'static str> {
        if self.durable.workspace_model_identity.is_none() && self.shared_views.attached.is_empty()
        {
            return None;
        }
        if self.workspace_model.identity == crate::workspace_model::NO_REGISTRY {
            return Some("the background service has not answered this window");
        }
        let relevant = |scope: &&Scope| {
            // A missing project may never load. Its saved channel's own view
            // waits without holding unrelated startup work.
            !self
                .shared_views
                .refused_saved_checkouts
                .contains_key(*scope)
                && self.shared_views.awaiting_saved_checkouts.get(*scope)
                    != Some(&SavedCheckoutWait::Project)
        };
        if let Some(topology) = topology {
            let discovery = self.discover_view_scopes_with(topology);
            view_scope_hold(
                &self.shared_views,
                discovery
                    .scopes
                    .iter()
                    .map(|scope| &**scope)
                    .filter(relevant),
            )
        } else {
            let mut cache = self.shared_views.startup_scopes.borrow_mut();
            let scopes = discovery::StartupScopes::get(self, &mut cache);
            view_scope_hold(&self.shared_views, scopes.iter().filter(relevant))
        }
    }

    /// A queued row may attach only after its own canonical view is admitted.
    /// The daemon still resolves this exact terminal under its current proof;
    /// this check never compares that proof with a cached session's old proof.
    pub(in crate::app) fn shared_terminal_ready_for_restored_attach(
        &self,
        card: CardId,
        source: &TerminalSession,
        views_ready: &mut Option<bool>,
    ) -> bool {
        self.shared_terminal_attach_hold(card, source, views_ready)
            .is_none()
    }

    /// Why a queued row may not attach `source` yet. `views_ready` remembers
    /// whether every view is admitted, so a caller asking about each of many
    /// rows while nothing changes discovers the views only once.
    pub(in crate::app) fn shared_terminal_attach_hold(
        &self,
        card: CardId,
        source: &TerminalSession,
        views_ready: &mut Option<bool>,
    ) -> Option<&'static str> {
        if self.shared_views.defaults.contains_key(&card)
            || self.durable.pending_terminal_creations.contains(&card)
        {
            return Some("its pane is still being created");
        }
        if !self.shared_views.attached.contains(&card) {
            return None;
        }
        if self.workspace_model.identity == crate::workspace_model::NO_REGISTRY {
            // A daemon whose registry store is unavailable never admits the
            // view, so its rows attach from their own descriptors as before.
            return (!self.shared_views.registry_unavailable)
                .then_some("the background service has not answered this window");
        }
        let mut owners = self.workspace_model.views.iter().flat_map(|view| {
            view.panes
                .iter()
                .filter(move |pane| pane.id == card)
                .map(move |pane| (view, pane))
        });
        let Some((view, pane)) = owners.next() else {
            // Once this pane's own scope is admitted, no view will list it: it
            // is this window's own and attaches from its descriptor without
            // waiting on unrelated background scopes.
            return (!self.card_scope_admitted(card, views_ready))
                .then_some("the background service does not list its pane");
        };
        if owners.next().is_some() {
            return Some("the background service lists its pane in more than one channel");
        }
        if view.retired.contains(&card) {
            return Some("its pane was already closed");
        }
        if self.shared_views.quarantined.contains(&card) {
            return Some("its saved session is not the one its agent is running now");
        }
        if let Some(hold) = view_scope_hold(&self.shared_views, std::iter::once(&view.scope)) {
            return Some(hold);
        }
        if pane.pending_terminal_start {
            return Some("the background service is still starting its terminal");
        }
        if !matches!(&pane.kind, CardKind::Terminal(current) if current == source) {
            return Some("the background service names a different terminal for its pane");
        }
        None
    }

    pub(in crate::app) fn local_view_scopes(&self) -> Vec<Scope> {
        self.discover_view_scopes()
            .scopes
            .into_iter()
            .map(Cow::into_owned)
            .collect()
    }

    /// Preserve the first matching project's authority, just as
    /// worktree_view_scope does, including its common Git directory's parent.
    pub(super) fn view_repository_paths(&self) -> impl Iterator<Item = (&Path, &Path)> {
        self.sidebar_model.projects.iter().flat_map(|project| {
            let repository = project.repository.as_path();
            project
                .worktrees
                .iter()
                .map(|worktree| worktree.path.as_path())
                .chain(std::iter::once(repository))
                .chain(
                    repository
                        .file_name()
                        .is_some_and(|name| name == ".git")
                        .then(|| repository.parent())
                        .flatten(),
                )
                .map(move |path| (path, repository))
        })
    }

    /// `view_repository_paths`, owned, keeping each path's first authority.
    pub(super) fn owned_view_repositories(&self) -> HashMap<PathBuf, PathBuf> {
        let mut repositories = HashMap::new();
        for (path, repository) in self.view_repository_paths() {
            repositories
                .entry(path.to_owned())
                .or_insert_with(|| repository.to_owned());
        }
        repositories
    }

    #[cfg(test)]
    pub(super) fn record_topology_build(&self) {
        self.shared_views
            .topology_build_count
            .set(self.shared_views.topology_build_count.get() + 1);
    }

    /// Standalone immutable reads borrow path storage. In particular, repeated
    /// startup readiness checks must not clone every saved repository path.
    pub(super) fn borrowed_view_scope_topology(&self) -> ViewScopeTopology<'_> {
        #[cfg(test)]
        self.record_topology_build();
        let mut repositories = HashMap::new();
        for (path, repository) in self.view_repository_paths() {
            repositories.entry(path).or_insert(repository);
        }
        ViewScopeTopology {
            roots: self.indexed_worktree_roots(),
            authorities: ViewScopeAuthorities::Borrowed {
                repositories,
                projects: self
                    .sidebar_model
                    .projects
                    .iter()
                    .map(|project| project.repository.as_path())
                    .collect(),
            },
        }
    }

    /// Every scope this window shows, and the worktree each card outside a
    /// channel resolves to. A large workspace holds thousands of cards and
    /// historical worktrees, so each card and path is resolved by lookup
    /// rather than by comparing it with every root or project worktree, and a
    /// scope the registry already lists is borrowed rather than copied.
    pub(super) fn discover_view_scopes(&self) -> ScopeDiscovery<'_> {
        let topology = self.borrowed_view_scope_topology();
        self.discover_view_scopes_with(&topology)
    }

    /// As `discover_view_scopes`, over topology a reconciliation already
    /// built; membership is still read afresh.
    pub(super) fn discover_view_scopes_with<'a>(
        &'a self,
        topology: &ViewScopeTopology<'a>,
    ) -> ScopeDiscovery<'a> {
        #[cfg(test)]
        self.shared_views
            .scope_discovery_count
            .set(self.shared_views.scope_discovery_count.get() + 1);
        let cards = self.classify_scope_cards(
            &topology.roots,
            self.durable
                .cards
                .iter()
                .filter(|card| card.existence.is_open()),
        );
        let mut channels = HashSet::new();
        let mut scopes = self
            .durable
            .channels
            .iter()
            .filter(|channel| {
                !self.project_ui.channel_is_parked(channel) && channels.insert(channel.id)
            })
            .map(|channel| Cow::Owned(Scope::Channel(channel.id)))
            .collect::<Vec<_>>();
        // Worktree scopes are told apart by their repository and path, which
        // every candidate below borrows from this window or its topology.
        let mut worktrees = HashSet::<(&Path, &Path)>::new();
        for view in &self.workspace_model.views {
            if let Scope::Worktree { repository, path } = &view.scope
                && topology.authorities.contains_repository(repository)
                && worktrees.insert((repository.as_path(), path.as_path()))
            {
                scopes.push(Cow::Borrowed(&view.scope));
            }
        }
        for path in self
            .known_worktree_roots
            .iter()
            .map(PathBuf::as_path)
            .chain(self.active_workspace.as_deref())
            .chain(cards.worktree_cards.iter().map(|(_, path)| *path))
        {
            if let Some(repository) = topology.authorities.repository_for(path)
                && worktrees.insert((repository, path))
            {
                scopes.push(Cow::Owned(Scope::Worktree {
                    repository: repository.to_owned(),
                    path: path.to_owned(),
                }));
            }
        }
        ScopeDiscovery { scopes, cards }
    }

    pub(super) fn classify_scope_cards<'a>(
        &'a self,
        roots: &worktree_ui::WorktreeRoots<'a>,
        cards: impl Iterator<Item = &'a CardState>,
    ) -> ScopeCards<'a> {
        let channel_cards = self
            .durable
            .channels
            .iter()
            .flat_map(|channel| channel.cards.iter().copied())
            .collect::<HashSet<_>>();
        let mut channeled = HashMap::with_capacity(channel_cards.len());
        let mut worktree_cards = Vec::new();
        for card in cards {
            if !card.existence.is_open() {
                continue;
            }
            if channel_cards.contains(&card.id) {
                channeled.insert(card.id, card);
            } else if let Some(path) = self.unchanneled_card_worktree_indexed(card, roots) {
                worktree_cards.push((card, path));
            }
        }
        ScopeCards {
            worktree_cards,
            channeled,
        }
    }

    #[cfg(test)]
    /// The local views that list `card`, as `local_view_cards` would,
    /// without resolving every view's cards to find one.
    pub(super) fn local_scopes_listing(&self, card: CardId) -> Vec<Scope> {
        if self
            .card_state(card)
            .is_none_or(|card| !card.existence.is_open())
        {
            return Vec::new();
        }
        let topology = self.borrowed_view_scope_topology();
        self.local_scopes_listing_with_topology(card, &topology)
    }

    pub(super) fn local_scopes_listing_with_topology(
        &self,
        card: CardId,
        topology: &ViewScopeTopology<'_>,
    ) -> Vec<Scope> {
        if self
            .card_state(card)
            .is_none_or(|card| !card.existence.is_open())
        {
            return Vec::new();
        }
        let ScopeDiscovery { scopes, cards } = self.discover_view_scopes_with(topology);
        let worktree = cards
            .worktree_cards
            .iter()
            .find(|(state, _)| state.id == card)
            .filter(|(state, _)| shows_in_worktree(state))
            .map(|(_, path)| *path);
        scopes
            .into_iter()
            .filter(|scope| match &**scope {
                Scope::Channel(id) => self
                    .durable
                    .channels
                    .iter()
                    .any(|channel| channel.id == *id && channel.cards.contains(&card)),
                Scope::Worktree { path, .. } => worktree == Some(path.as_path()),
            })
            .map(Cow::into_owned)
            .collect()
    }

    pub(super) fn local_view_cards(&self, scope: &Scope) -> Vec<CardId> {
        match scope {
            Scope::Channel(id) => {
                let mounted = if self.active_workspace.is_some()
                    && self.durable.active_channel == Some(*id)
                {
                    self.active_channel_order().map(|(_, order)| order)
                } else {
                    None
                };
                let members = mounted
                    .or_else(|| {
                        self.durable
                            .channels
                            .iter()
                            .find(|channel| channel.id == *id)
                            .map(|channel| channel.cards.clone())
                    })
                    .unwrap_or_default();
                members
                    .into_iter()
                    .filter(|id| {
                        self.card_state(*id)
                            .is_some_and(|card| card.existence.is_open())
                    })
                    .collect()
            }
            Scope::Worktree { path, .. } => {
                let roots = self.indexed_worktree_roots();
                let channel_cards = self
                    .durable
                    .channels
                    .iter()
                    .flat_map(|channel| channel.cards.iter().copied())
                    .collect::<HashSet<_>>();
                self.durable
                    .cards
                    .iter()
                    .filter(|card| {
                        shows_in_worktree(card)
                            && !channel_cards.contains(&card.id)
                            && self.unchanneled_card_worktree_indexed(card, &roots)
                                == Some(path.as_path())
                    })
                    .map(|card| card.id)
                    .collect()
            }
        }
    }

    #[cfg(test)]
    pub(super) fn hold_reported_title(&self, scope: &Scope, pane: &mut Pane) {
        if let Some(title) = self.held_reported_title(scope, pane.id) {
            pane.title = title.to_owned();
        }
    }

    /// The shared card the person is actively edge-resizing in the current
    /// strip against the current shared workspace registry, if any.
    pub(super) fn resizing_shared_card(&self) -> Option<CardId> {
        let (resized, registry, ..) = self.workspace_resize.as_ref()?;
        (*registry == self.workspace_model.identity
            && self.workspace.resizing_card() == Some(*resized))
        .then_some(*resized)
    }

    /// Whether the person is actively edge-resizing `card` against the
    /// current shared workspace registry.
    pub(super) fn is_resizing_shared_card(&self, card: CardId) -> bool {
        self.resizing_shared_card() == Some(card)
    }

    /// An active edge resize is not published until the drag finishes: while
    /// dragging, the pane presents the latest pending or registry width (falling
    /// back to baseline) so an unrelated save or a remote `pane width` landing
    /// mid-drag updates the baseline cleanly without reverting an in-flight
    /// earlier drag or overwriting the active drag, and releasing commits
    /// `Change::Update { before, pane }` with the person's width winning.
    pub(super) fn held_resize_width(&self, scope: &Scope, card: CardId) -> Option<f32> {
        if !self.is_resizing_shared_card(card) {
            return None;
        }
        let pending_width = self
            .shared_views
            .pending
            .iter()
            .rev()
            .filter(|(operation, _, _)| {
                !self
                    .shared_views
                    .deferred_transfer_receipts
                    .contains(operation)
                    && !self
                        .shared_views
                        .deferred_view_conflicts
                        .iter()
                        .any(|conflict| conflict.operation == *operation)
            })
            .find_map(|(_, _, change)| match change {
                Change::Update { before, pane }
                | Change::UpdateTerminalSource { before, pane, .. }
                    if pane.id == card && before.width_fraction != pane.width_fraction =>
                {
                    Some(pane.width_fraction)
                }
                Change::Insert { pane, .. } | Change::InsertIfEmpty { pane } if pane.id == card => {
                    Some(pane.width_fraction)
                }
                _ => None,
            });
        if pending_width.is_some() {
            return pending_width;
        }
        self.workspace_model
            .views
            .iter()
            .find(|view| &view.scope == scope)
            .and_then(|view| view.panes.iter().find(|pane| pane.id == card))
            .or_else(|| {
                self.workspace_model
                    .views
                    .iter()
                    .flat_map(|view| &view.panes)
                    .find(|pane| pane.id == card)
            })
            .or_else(|| {
                let in_scope = self.shared_views.baseline.get(scope).into_iter();
                let elsewhere = self
                    .shared_views
                    .baseline
                    .iter()
                    .filter(|(other, _)| *other != scope)
                    .map(|(_, panes)| panes);
                in_scope
                    .chain(elsewhere)
                    .flatten()
                    .find(|shared| shared.id == card)
            })
            .map(|pane| pane.width_fraction)
    }

    /// A reported title waiting for its deferred save is not published yet:
    /// the pane keeps the title this window last shared for it, so neither an
    /// edit nor a captured baseline carries the newer one before that save.
    pub(super) fn held_reported_title(&self, scope: &Scope, card: CardId) -> Option<&str> {
        if !self.reported_title_save.cards.contains(&card) {
            return None;
        }
        // A pane moving to `scope` in this same save is still in its source's
        // baseline; a move publishes no title, so hold that one too.
        let in_scope = self.shared_views.baseline.get(scope).into_iter();
        let elsewhere = self
            .shared_views
            .baseline
            .iter()
            .filter(|(other, _)| *other != scope)
            .map(|(_, panes)| panes);
        in_scope
            .chain(elsewhere)
            .flatten()
            .find(|shared| shared.id == card)
            .map(|shared| shared.title.as_str())
    }

    /// `card` as a pane of `scope`, or `None` if the scope publishes no pane
    /// for it. `listed_pending` says whether a view lists its pane with a
    /// terminal start pending.
    pub(super) fn local_pane<'a>(
        &'a self,
        scope: &'a Scope,
        card: &'a CardState,
        listed_pending: impl FnOnce(CardId) -> bool,
    ) -> Option<LocalPane<'a>> {
        let id = card.id;
        if self.shared_views.retained.contains(&id)
            || self.shared_views.refused_creations.contains_key(&id)
            || self.chat_is_unused_default(id)
            || self.shared_views.defaults.contains_key(&id)
            // Published once it starts, under the identity it starts with.
            || self.reopen_pending(id)
            // What `Pane::from_card` publishes.
            || !card.existence.is_open()
            || card.kind.is_utility()
        {
            return None;
        }
        if let Some(held) = self.unsaved_terminal_pane(scope, id) {
            return Some(LocalPane::Held(held));
        }
        let first_send_kind = || {
            let source = self.shared_first_send_source(card)?;
            Some(
                self.workspace_model
                    .views
                    .iter()
                    .find(|view| &view.scope == scope)
                    .and_then(|view| view.panes.iter().find(|pane| pane.id == id))
                    .map_or(source, |pane| &pane.kind),
            )
        };
        Some(LocalPane::Card {
            card,
            kind: self
                .held_reopening_kind(scope, id)
                .or_else(first_send_kind)
                .unwrap_or(&card.kind),
            title: self
                .held_reported_title(scope, id)
                .unwrap_or(card.title.as_str()),
            width_fraction: self
                .held_resize_width(scope, id)
                .unwrap_or(card.width_fraction),
            user_title: self.chrome_ui.user_titles.get(&id),
            agent_title: self.chrome_ui.agent_names.get(&id),
            pending_terminal_start: matches!(card.kind, CardKind::Terminal(_))
                && (self.durable.pending_terminal_creations.contains(&id) || listed_pending(id)),
            scope: match scope {
                Scope::Worktree { path, .. } => Some(path.as_path()),
                Scope::Channel(_) => self.durable.card_scopes.get(&id).map(PathBuf::as_path),
            },
        })
    }

    pub(super) fn local_view_panes(&self, scope: &Scope) -> Vec<Pane> {
        self.local_view_cards(scope)
            .into_iter()
            .filter_map(|id| {
                self.local_pane(scope, self.card_state(id)?, |id| {
                    self.workspace_model
                        .views
                        .iter()
                        .flat_map(|view| &view.panes)
                        .any(|shared| shared.id == id && shared.pending_terminal_start)
                })
            })
            .map(|pane| pane.to_pane())
            .collect()
    }

    #[cfg(test)]
    pub(in crate::app) fn initialize_terminal_save_test_scope(&mut self, scope: Scope) {
        self.shared_views.initialized.insert(scope);
    }

    #[cfg(test)]
    pub(in crate::app) fn local_views_for_terminal_save_test(&self, scope: &Scope) -> Pane {
        let direct = self.local_view_panes(scope);
        let batched = self.local_views_in(Some(&HashSet::from([scope.clone()])));
        assert_eq!(direct, batched.panes[scope]);
        direct[0].clone()
    }

    pub(super) fn local_views(&self) -> LocalViews {
        self.local_views_in(None)
    }

    /// The local side of every discovered scope, or of those `selected`, that
    /// a publication can act on.
    ///
    /// Most scopes a long-lived window discovers are historical worktrees:
    /// already seeded, published empty and holding no card here. Publishing
    /// one diffs nothing against nothing, so it is left out, and a pass costs
    /// what the window shows rather than everything it ever showed. A scope
    /// is kept while it is not yet seeded, has no settled publication, still
    /// lists panes this window published, or holds a card here; in any of
    /// those a publication may seed it, change it or settle its baseline.
    pub(super) fn local_views_in(&self, selected: Option<&HashSet<Scope>>) -> LocalViews {
        let topology = self.borrowed_view_scope_topology();
        self.local_views_with_topology(selected, &topology)
    }

    pub(super) fn local_views_with_topology<'a>(
        &'a self,
        selected: Option<&HashSet<Scope>>,
        topology: &ViewScopeTopology<'a>,
    ) -> LocalViews {
        let mut phase = WorkspaceProjectionTiming::new(selected.is_none());
        let discovery = self.discover_view_scopes_with(topology);
        phase.mark("local_discover");
        self.project_local_views(selected, discovery, false, phase)
    }

    pub(super) fn scope_members<'a>(&'a self, cards: ScopeCards<'a>) -> ScopeMembers<'a> {
        let mut worktrees = HashMap::<&Path, Vec<&CardState>>::new();
        for (card, path) in cards.worktree_cards {
            if shows_in_worktree(card) {
                worktrees.entry(path).or_default().push(card);
            }
        }
        let channels = self
            .durable
            .channels
            .iter()
            .map(|channel| {
                // A closed card stays saved in its channel but is no pane.
                let members = channel
                    .cards
                    .iter()
                    .filter_map(|id| cards.channeled.get(id).copied())
                    .filter(|card| card.existence.is_open())
                    .collect::<Vec<_>>();
                (channel.id, members)
            })
            .collect();
        ScopeMembers {
            worktrees,
            channels,
        }
    }

    pub(super) fn listed_pending_terminal_starts(&self) -> HashSet<CardId> {
        self.workspace_model
            .views
            .iter()
            .flat_map(|view| &view.panes)
            .filter(|pane| pane.pending_terminal_start)
            .map(|pane| pane.id)
            .collect()
    }

    /// The local side of the `publishable` scopes among those discovered.
    /// With `settle`, a seeded scope whose panes equal its baseline is left
    /// out of `panes` and listed as settled instead.
    pub(super) fn project_local_views<'a>(
        &'a self,
        selected: Option<&HashSet<Scope>>,
        discovery: ScopeDiscovery<'a>,
        settle: bool,
        mut phase: WorkspaceProjectionTiming,
    ) -> LocalViews {
        #[cfg(test)]
        self.shared_views
            .local_projection_count
            .set(self.shared_views.local_projection_count.get() + 1);
        let ScopeDiscovery { scopes, cards } = discovery;
        let local = self.scope_members(cards);
        // Why each kept scope is kept, for the trace: unseeded, unsettled,
        // published panes, local cards.
        let mut kept = [0usize; 4];
        let mut publishable = |scope: &Scope| {
            let reason = if !self.shared_views.initialized.contains(scope) {
                0
            } else {
                match self.shared_views.baseline.get(scope) {
                    None => 1,
                    Some(published) if !published.is_empty() => 2,
                    Some(_) if local.get(scope).is_some_and(|cards| !cards.is_empty()) => 3,
                    Some(_) => return false,
                }
            };
            kept[reason] += 1;
            true
        };
        let discovered = scopes.len();
        let scopes = scopes
            .into_iter()
            .filter(|scope| selected.is_none_or(|selected| selected.contains(&**scope)))
            .filter(|scope| publishable(scope))
            .map(Cow::into_owned)
            .collect::<Vec<_>>();
        tracing::debug!(target: "cagents::workspace_pipeline", stage = "local_scopes",
            discovered, projected = scopes.len(), unseeded = kept[0], unsettled = kept[1],
            published = kept[2], local = kept[3], "Selected the scopes to project");
        let pending = self.listed_pending_terminal_starts();
        phase.mark("local_members");
        let mut members = HashMap::with_capacity(scopes.len());
        let mut panes = HashMap::with_capacity(scopes.len());
        let mut settled = HashSet::new();
        for scope in &scopes {
            let listed = local.get(scope).unwrap_or_default();
            let projected = || {
                listed
                    .iter()
                    .filter_map(|card| self.local_pane(scope, card, |id| pending.contains(&id)))
            };
            members.insert(scope.clone(), listed.iter().map(|card| card.id).collect());
            // An unseeded scope publishes its seed whatever its baseline. A
            // baseline listing a chat yet to be published is no settlement:
            // a shared projection takes that chat out of it to publish again.
            let settles = settle
                && self.shared_views.initialized.contains(scope)
                && self
                    .shared_views
                    .baseline
                    .get(scope)
                    .is_some_and(|baseline| {
                        LocalPane::all_match(projected(), baseline)
                            && !baseline.iter().any(|pane| self.unpublished_pane(pane.id))
                    });
            if settles {
                settled.insert(scope.clone());
            } else {
                panes.insert(
                    scope.clone(),
                    projected().map(|pane| pane.to_pane()).collect(),
                );
            }
        }
        tracing::debug!(target: "cagents::workspace_pipeline", stage = "local_settled",
            settled = settled.len(), projected = panes.len(),
            "Compared the projected scopes with their baselines");
        phase.mark("local_panes");
        LocalViews {
            scopes,
            cards: members,
            panes,
            settled,
        }
    }

    /// A selected projection is safe only while this window already holds the
    /// same membership and sources. Presentation may differ because local
    /// pending intent or a held reported title is layered over the shared row.
    pub(in crate::app) fn presentation_projection_ready(
        &self,
        before: &View,
        after: &View,
        pending_operation: Option<uuid::Uuid>,
    ) -> Result<(), &'static str> {
        let Scope::Channel(channel) = &before.scope else {
            return Err("derived worktree membership");
        };
        if before.scope != after.scope
            || after.revision < before.revision
            || (after.revision == before.revision && after != before)
            || before.retired != after.retired
            || before.panes.len() != after.panes.len()
            || !before.panes.iter().zip(&after.panes).all(|(a, b)| {
                a.id == b.id
                    && a.kind == b.kind
                    && a.scope == b.scope
                    && a.pending_terminal_start == b.pending_terminal_start
            })
        {
            return Err("scope structure or source changed");
        }
        if !self.shared_views.initialized.contains(&before.scope)
            || self.shared_views.blocked.contains(&before.scope)
            // A fenced pane keeps its local presentation, which only the
            // complete projection places.
            || before
                .panes
                .iter()
                .any(|pane| self.shared_views.quarantined.contains(&pane.id))
            || self.shared_views.seeding.contains(&before.scope)
            || self.shared_views.seed_failures.contains_key(&before.scope)
            || self.channel_ui.is_deleting(*channel)
            || self.channel_ui.was_deleted(*channel)
        {
            return Err("scope admission is unsettled");
        }
        let selected: HashSet<_> = before.panes.iter().map(|pane| pane.id).collect();
        // A snapshot still to be saved holds nothing a shared view reads.
        if self.navigation_save == Some(DeferredSave::Views)
            || self.shared_views.creating_default.is_some()
            || self.shared_views.deferred_default.is_some()
            || !self.shared_views.requested_transfers.is_empty()
            || self.shared_views.adoptions.iter().any(|adoption| {
                selected.contains(&adoption.alias) || selected.contains(&adoption.canonical)
            })
            || self
                .shared_views
                .restorations
                .iter()
                .any(|restoration| selected.contains(&restoration.canonical))
            || self
                .shared_views
                .chat_adoptions
                .keys()
                .chain(&self.shared_views.chat_returns)
                .any(|id| selected.contains(id))
            || self
                .durable
                .pending_terminal_creations
                .iter()
                .any(|id| selected.contains(id))
            || self
                .terminal_adoption
                .restored_agent_attaches
                .iter()
                .any(|id| selected.contains(id))
            || !self.channel_ui.retire_candidates.is_empty()
            || !self.channel_ui.retiring.is_empty()
            || !self.project_ui.closing.is_empty()
            || !self.project_ui.removing.is_empty()
            || !self.project_ui.reopening.is_empty()
            || !self.terminal_close_state.queued.is_empty()
            || self.workspace.pending_close().is_some()
        {
            return Err("workspace lifecycle is unsettled");
        }
        // These local chats still need membership published. An unrelated
        // draft explicitly retained by this window is not such an obligation.
        if self.holds_unpublished_local_chat() {
            return Err("an unpublished local chat needs reconciliation");
        }
        match pending_operation {
            Some(operation)
                if self.shared_views.pending.len() == 1
                    && self.shared_views.pending[0].0 == operation
                    && self.shared_views.pending[0].1 == before.scope => {}
            None if self.shared_views.pending.is_empty() => {}
            _ => return Err("unrelated pending intent"),
        }
        let Some(baseline) = self.shared_views.baseline.get(&before.scope) else {
            return Err("no settled publication baseline");
        };
        if baseline.len() != before.panes.len()
            || !baseline
                .iter()
                .zip(&before.panes)
                .all(|(a, b)| a.id == b.id && a.kind == b.kind && a.scope == b.scope)
        {
            return Err("publication membership is unsettled");
        }
        let Some(local) = self.durable.channels.iter().find(|row| row.id == *channel) else {
            return Err("channel is not projected");
        };
        let Some(shared) = self.workspace_model.channel(*channel) else {
            return Err("channel metadata is not held");
        };
        if !local.shared
            || local.title != shared.title
            || local.title_source != shared.title_source
            || shared.ordinal == crate::workspace_model::PENDING_ORDINAL
            || local.ordinal != shared.ordinal
            || self.project_for_repository(&shared.repository) != Some(local.project_id)
            || !self
                .workspace_model
                .projects
                .iter()
                .any(|project| project.repository == shared.repository)
        {
            return Err("channel metadata is unsettled");
        }
        // Canonical ownership alone cannot prove that an older local
        // placement has already been cleared. The complete projector repairs
        // that inconsistency before persisting; a selected pass must defer.
        if self
            .durable
            .channels
            .iter()
            .any(|other| other.id != *channel && other.cards.iter().any(|id| selected.contains(id)))
        {
            return Err("local pane placement is ambiguous");
        }
        let current: Vec<_> = local
            .cards
            .iter()
            .copied()
            .filter(|id| self.card_state(*id).is_some_and(shows_in_worktree))
            .collect();
        if current != before.panes.iter().map(|pane| pane.id).collect::<Vec<_>>() {
            return Err("local membership is unsettled");
        }
        for pane in &before.panes {
            let Some(card) = self.card_state(pane.id) else {
                return Err("pane is not projected");
            };
            if !card.existence.is_open()
                || views::shared_kind(&card.kind) != pane.kind
                || self.durable.card_scopes.get(&pane.id) != pane.scope.as_ref()
                || pane.pending_terminal_start
                || self.shared_views.retained.contains(&pane.id)
                || self.shared_views.defaults.contains_key(&pane.id)
                || self.pane_move_lifecycle_pending(pane.id)
                || self.chat_awaiting_admission(pane.id)
                || self.page_awaits_connection(pane.id)
                || self.saved_terminals.entries.contains_key(&pane.id)
                || !self.cards.contains_key(&pane.id)
                || matches!(self.cards.get(&pane.id), Some(CardRuntime::Loading))
                // A retained browser failure is a settled presentation: the
                // existing reducer preserves it while this exact source and
                // runtime remain present. Other failed surfaces may still owe
                // admission or recovery work.
                || (matches!(self.cards.get(&pane.id), Some(CardRuntime::Failed(_)))
                    && !matches!(pane.kind, CardKind::Browser(_)))
            {
                return Err("pane source or runtime is unsettled");
            }
        }
        // This census deliberately covers every canonical scope. A selected
        // channel cannot establish resource ownership or authorize alias
        // retirement from its own pane list alone.
        let mut owned = HashSet::new();
        let mut resources = HashSet::new();
        for pane in self
            .workspace_model
            .views
            .iter()
            .flat_map(|view| &view.panes)
        {
            if !owned.insert(pane.id)
                || self.shared_views.closed.contains(&pane.id)
                || projection_resource(&pane.kind)
                    .is_some_and(|resource| !resources.insert(resource))
            {
                return Err("canonical ownership is ambiguous");
            }
        }
        if self
            .durable
            .cards
            .iter()
            .filter(|card| card.existence.is_open() && !owned.contains(&card.id))
            .any(|card| {
                projection_resource(&card.kind)
                    .is_some_and(|resource| resources.contains(&resource))
            })
        {
            return Err("a local resource alias needs reconciliation");
        }
        Ok(())
    }

    pub(super) fn local_views_for(&self, projection: ViewProjection<'_>) -> LocalViews {
        match projection {
            ViewProjection::All => self.local_views(),
            ViewProjection::Structural(scopes) => self.local_views_in(Some(scopes)),
            ViewProjection::Selected(scopes) => {
                #[cfg(test)]
                self.shared_views
                    .selected_projection_count
                    .set(self.shared_views.selected_projection_count.get() + 1);
                let cards = scopes
                    .iter()
                    .map(|scope| (scope.clone(), self.local_view_cards(scope)))
                    .collect();
                let panes = scopes
                    .iter()
                    .map(|scope| (scope.clone(), self.local_view_panes(scope)))
                    .collect();
                LocalViews {
                    scopes: scopes.to_vec(),
                    cards,
                    panes,
                    settled: HashSet::new(),
                }
            }
        }
    }

    pub(in crate::app) fn pane_move_lifecycle_pending(&self, card: CardId) -> bool {
        self.pane_close_owned(card)
            || self.terminal_start_in_flight(card)
            || self.chat_start_pending(card)
            || self.reopen_pending(card)
    }

    /// Where `card` moves from, when it can move now.
    pub(super) fn pane_transfer_source(&self, card: CardId) -> Option<PaneSource<'_>> {
        if self.workspace_write_held() {
            return None;
        }
        if self.pane_move_lifecycle_pending(card)
            || self.focused_repository_is_saving()
            || self.cards.get(&card).is_some_and(CardRuntime::is_saving)
        {
            return None;
        }
        if !self.card_state(card).is_some_and(shows_in_worktree)
            || self
                .shared_views
                .requested_transfers
                .values()
                .any(|pending| pending.card == card)
            || self
                .shared_views
                .pending
                .iter()
                .any(|(_, _, change)| matches!(change, Change::Transfer { id, .. } if *id == card))
        {
            return None;
        }
        if self.shared_views.quarantined.contains(&card) {
            return None;
        }
        let Some(source) = self
            .workspace_model
            .views
            .iter()
            .find(|view| view.panes.iter().any(|pane| pane.id == card))
        else {
            return self.local_terminal_source(card);
        };
        if self.shared_views.blocked.contains(&source.scope)
            || self.shared_views.seed_failures.contains_key(&source.scope)
            || matches!(&source.scope, Scope::Channel(id) if self.channel_ui.is_deleting(*id) || self.channel_ui.was_deleted(*id))
        {
            return None;
        }
        let repository = match &source.scope {
            Scope::Channel(id) => &self.workspace_model.channel(*id)?.repository,
            Scope::Worktree { repository, .. } => repository,
        };
        Some(PaneSource {
            scope: Cow::Borrowed(&source.scope),
            revision: Some(source.revision),
            shown_in: repository,
        })
    }

    /// Where this window shows `card`, a running terminal it holds in a pane
    /// of its own, as it does one started from the command line (#5705).
    fn local_terminal_source(&self, card: CardId) -> Option<PaneSource<'_>> {
        if !self.shared_views.retained.contains(&card) {
            return None;
        }
        let CardKind::Terminal(session) = &self.card_state(card)?.kind else {
            return None;
        };
        session.continuity.live_proof()?;
        let channel = self
            .durable
            .channels
            .iter()
            .filter(|channel| channel.cards.contains(&card))
            .find_map(|channel| self.workspace_model.channel(channel.id));
        if let Some(channel) = channel {
            return Some(PaneSource {
                scope: Cow::Owned(Scope::Channel(channel.id)),
                revision: None,
                shown_in: &channel.repository,
            });
        }
        let (project, checkout) = self
            .worktree_paths
            .checkout_of(self.local_terminal_directory(card, session))?;
        let repository = &self.sidebar_model.project(project)?.repository;
        Some(PaneSource {
            scope: Cow::Owned(Scope::Worktree {
                repository: repository.clone(),
                path: checkout.to_path_buf(),
            }),
            revision: None,
            shown_in: repository,
        })
    }

    /// Where this window filed a terminal of its own: the workspace that was
    /// open when no project held its directory, else that directory.
    fn local_terminal_directory<'a>(
        &'a self,
        card: CardId,
        session: &'a TerminalSession,
    ) -> &'a Path {
        self.durable
            .card_scopes
            .get(&card)
            .unwrap_or(&session.launch.working_directory)
    }

    /// The shared pane a running terminal of this window's own gets when it
    /// moves to a channel. Under an identity of its own, it takes the place
    /// of every window's pane for that terminal, this one's included.
    fn shared_terminal_pane(&self, card: CardId) -> Option<Pane> {
        let state = self.card_state(card)?;
        let CardKind::Terminal(session) = &state.kind else {
            return None;
        };
        let checkout = self
            .worktree_paths
            .checkout_of(self.local_terminal_directory(card, session))
            .map(|(_, checkout)| checkout.to_path_buf());
        let mut pane = Pane::from_card(state, checkout)?;
        pane.id = CardId::new();
        pane.user_title = self.chrome_ui.user_titles.get(&card).cloned();
        Some(pane)
    }

    /// Any open channel but the pane's own: in any open project for a
    /// session or page, which keeps working where it did wherever it is
    /// shown, and in its own project for a view of that project's files.
    pub(super) fn pane_move_destination_allowed(
        &self,
        source: &Scope,
        shown_in: &Path,
        crosses: bool,
        destination: &crate::workspace_model::ModelChannel,
    ) -> bool {
        self.workspace_model
            .projects
            .iter()
            .any(|project| project.repository == destination.repository)
            && self.pane_move_destination_allowed_for_open_project(
                source,
                shown_in,
                crosses,
                destination,
            )
    }

    pub(super) fn pane_move_destination_allowed_for_open_project(
        &self,
        source: &Scope,
        shown_in: &Path,
        crosses: bool,
        destination: &crate::workspace_model::ModelChannel,
    ) -> bool {
        // An internal channel holds an automation's own sessions; nothing
        // the person works on moves there.
        !destination.internal
            && *source != Scope::Channel(destination.id)
            && (crosses || destination.repository == shown_in)
            && !self.project_ui.closed.contains(&destination.repository)
            && !self
                .workspace_model
                .closed_projects
                .contains(&destination.repository)
            && !self
                .shared_views
                .blocked
                .contains(&Scope::Channel(destination.id))
            && !self
                .shared_views
                .seed_failures
                .contains_key(&Scope::Channel(destination.id))
            && !self.channel_ui.is_deleting(destination.id)
            && !self.channel_ui.was_deleted(destination.id)
    }

    pub(super) fn pane_channel_transfer(
        &self,
        card: CardId,
        channel: crate::model::ChannelId,
    ) -> Option<PaneSource<'_>> {
        let source = self.pane_transfer_source(card)?;
        let destination = self.workspace_model.channel(channel)?;
        let crosses = self.pane_moves_across_projects(card);
        self.pane_move_destination_allowed(&source.scope, source.shown_in, crosses, destination)
            .then_some(source)
    }

    pub(in crate::app) fn pane_has_move_destination(&self, card: CardId) -> bool {
        let crosses = self.pane_moves_across_projects(card);
        self.pane_transfer_source(card).is_some_and(|source| {
            self.workspace_model.channels.iter().any(|channel| {
                self.pane_move_destination_allowed(&source.scope, source.shown_in, crosses, channel)
            })
        })
    }

    pub(super) fn pane_moves_across_projects(&self, card: CardId) -> bool {
        self.card_state(card)
            .is_some_and(|card| card.kind.moves_across_projects())
    }

    pub(super) fn open_project_names(&self) -> HashMap<&Path, &str> {
        let mut names = HashMap::with_capacity(self.workspace_model.projects.len());
        for project in &self.workspace_model.projects {
            names
                .entry(project.repository.as_path())
                .or_insert(project.name.as_str());
        }
        names
    }

    pub(super) fn pane_move_destinations_with_projects<'a>(
        &'a self,
        card: CardId,
        source: &Scope,
        shown_in: &Path,
        elsewhere: bool,
        open_projects: &HashMap<&Path, &str>,
    ) -> Vec<&'a crate::workspace_model::ModelChannel> {
        let crosses = self.pane_moves_across_projects(card);
        let works_in = self
            .card_state(card)
            .and_then(worktree_ui::card_directory)
            .and_then(|directory| self.worktree_paths.project_of(directory))
            .and_then(|project| self.sidebar_model.project(project))
            .map(|project| project.repository.as_path());
        let mut sidebar_order = HashMap::with_capacity(self.sidebar_model.projects.len());
        for (index, project) in self.sidebar_model.projects.iter().enumerate() {
            sidebar_order
                .entry(project.repository.as_path())
                .or_insert(index);
        }
        let rank = |repository: &Path| {
            if repository == shown_in {
                (0, 0)
            } else if Some(repository) == works_in {
                (1, 0)
            } else {
                let order = sidebar_order.get(repository).copied();
                (2, order.unwrap_or(usize::MAX))
            }
        };
        let mut channels: Vec<_> = self
            .workspace_model
            .channels
            .iter()
            .filter(|channel| {
                (!elsewhere || channel.repository.as_path() != shown_in)
                    && open_projects.contains_key(channel.repository.as_path())
                    && self.pane_move_destination_allowed_for_open_project(
                        source, shown_in, crosses, channel,
                    )
            })
            .map(|channel| (rank(&channel.repository), channel))
            .collect();
        channels
            .sort_by_key(|(rank, channel)| (*rank, std::cmp::Reverse(channel.ordinal), channel.id));
        channels.into_iter().map(|(_, channel)| channel).collect()
    }

    /// Authoritative channel metadata includes destinations this window has
    /// never opened. The pane can originate in either kind of shared view,
    /// and go to any project's channel (#6630): first those of the project
    /// it is shown in, then of the project it works in, so moving it back is
    /// near the top, then the others in Projects' order.
    #[cfg(test)]
    pub(in crate::app) fn pane_move_destinations(
        &self,
        card: CardId,
    ) -> Vec<&crate::workspace_model::ModelChannel> {
        let Some(PaneSource {
            scope, shown_in, ..
        }) = self.pane_transfer_source(card)
        else {
            return Vec::new();
        };
        let open_projects = self.open_project_names();
        self.pane_move_destinations_with_projects(card, &scope, shown_in, false, &open_projects)
    }

    /// Batch version of `pane_move_destinations` paired with each
    /// destination's `pane_move_destination_label`, resolving the
    /// source view, open project map, and duplicate channel titles once instead
    /// of scanning them for every channel.
    pub(in crate::app) fn pane_move_labeled_destinations(
        &self,
        card: CardId,
        elsewhere: bool,
    ) -> Vec<(&crate::workspace_model::ModelChannel, Cow<'_, str>)> {
        #[derive(Clone, Copy)]
        enum TitleSight {
            One(crate::model::ChannelId),
            Many,
        }

        let Some(PaneSource {
            scope, shown_in, ..
        }) = self.pane_transfer_source(card)
        else {
            return Vec::new();
        };
        let open_projects = self.open_project_names();
        let destinations = self.pane_move_destinations_with_projects(
            card,
            &scope,
            shown_in,
            elsewhere,
            &open_projects,
        );
        if destinations.is_empty() {
            return Vec::new();
        }
        let mut title_sights: HashMap<(&Path, &str), TitleSight> =
            HashMap::with_capacity(self.workspace_model.channels.len());
        for channel in &self.workspace_model.channels {
            title_sights
                .entry((channel.repository.as_path(), channel.title.as_str()))
                .and_modify(|sight| {
                    if let TitleSight::One(existing) = *sight
                        && existing != channel.id
                    {
                        *sight = TitleSight::Many;
                    }
                })
                .or_insert(TitleSight::One(channel.id));
        }
        destinations
            .into_iter()
            .map(|channel| {
                let title = if channel.title.is_empty() {
                    "New channel"
                } else {
                    &channel.title
                };
                let duplicate = matches!(
                    title_sights.get(&(channel.repository.as_path(), channel.title.as_str())),
                    Some(TitleSight::Many)
                );
                let mut label = if duplicate {
                    Cow::Owned(format!("{title} · {}", channel.ordinal))
                } else {
                    Cow::Borrowed(title)
                };
                if shown_in != channel.repository.as_path()
                    && let Some(project_name) = open_projects.get(channel.repository.as_path())
                {
                    label = Cow::Owned(format!("{label} in {project_name}"));
                }
                (channel, label)
            })
            .collect()
    }

    /// The project a movable pane is shown in: its destinations there are
    /// named by channel alone.
    pub(in crate::app) fn pane_move_shown_in(&self, card: CardId) -> Option<&Path> {
        self.pane_transfer_source(card)
            .map(|source| source.shown_in)
    }

    /// Creates a per-frame cache for resolving tab-menu move destinations
    /// across all shown tabs without rebuilding open-project and duplicate
    /// title maps per tab.
    pub(in crate::app) fn pane_move_menu_context(&self) -> PaneMoveMenuContext<'_> {
        PaneMoveMenuContext {
            none: std::rc::Rc::new(TabMoveMenuChoice::None),
            open_projects: None,
            duplicate_titles: None,
            cache: Vec::new(),
        }
    }
}

/// Tab context-menu move entries, shared across tabs that have the same
/// transfer scope, shown project, and cross-project permission.
#[derive(Clone, PartialEq, Eq)]
pub(in crate::app) enum TabMoveMenuChoice {
    None,
    Direct {
        here: Vec<(crate::model::ChannelId, String)>,
        elsewhere: bool,
    },
    Picker,
}

/// Per-frame memoization for tab move-menu destinations across shown tabs.
pub(in crate::app) struct PaneMoveMenuContext<'a> {
    none: std::rc::Rc<TabMoveMenuChoice>,
    open_projects: Option<HashMap<&'a Path, &'a str>>,
    duplicate_titles: Option<HashSet<(&'a Path, &'a str)>>,
    cache: Vec<(Scope, &'a Path, bool, std::rc::Rc<TabMoveMenuChoice>)>,
}

impl<'a> PaneMoveMenuContext<'a> {
    pub(in crate::app) fn for_card(
        &mut self,
        app: &'a Cagents,
        card: CardId,
    ) -> std::rc::Rc<TabMoveMenuChoice> {
        if app.workspace_model.channels.is_empty() {
            return std::rc::Rc::clone(&self.none);
        }
        let Some(PaneSource {
            scope, shown_in, ..
        }) = app.pane_transfer_source(card)
        else {
            return std::rc::Rc::clone(&self.none);
        };
        let crosses = app.pane_moves_across_projects(card);
        if let Some((_, _, _, cached)) = self
            .cache
            .iter()
            .find(|(s, p, c, _)| *s == *scope && *p == shown_in && *c == crosses)
        {
            return std::rc::Rc::clone(cached);
        }
        let open_projects = self
            .open_projects
            .get_or_insert_with(|| app.open_project_names());
        let mut here: Vec<&crate::workspace_model::ModelChannel> = Vec::new();
        let mut elsewhere = false;
        for channel in &app.workspace_model.channels {
            if !open_projects.contains_key(channel.repository.as_path())
                || !app.pane_move_destination_allowed_for_open_project(
                    &scope, shown_in, crosses, channel,
                )
            {
                continue;
            }
            if channel.repository.as_path() == shown_in {
                here.push(channel);
            } else {
                elsewhere = true;
            }
        }
        let choice = if here.is_empty() && !elsewhere {
            std::rc::Rc::clone(&self.none)
        } else if here.len() > 5 {
            std::rc::Rc::new(TabMoveMenuChoice::Picker)
        } else {
            here.sort_by_key(|channel| (std::cmp::Reverse(channel.ordinal), channel.id));
            let labeled = if here.is_empty() {
                Vec::new()
            } else {
                let duplicate_titles = self.duplicate_titles.get_or_insert_with(|| {
                    #[derive(Clone, Copy)]
                    enum TitleSight {
                        One(crate::model::ChannelId),
                        Many,
                    }
                    let mut sights: HashMap<(&'a Path, &'a str), TitleSight> =
                        HashMap::with_capacity(app.workspace_model.channels.len());
                    for channel in &app.workspace_model.channels {
                        sights
                            .entry((channel.repository.as_path(), channel.title.as_str()))
                            .and_modify(|sight| {
                                if let TitleSight::One(existing) = *sight
                                    && existing != channel.id
                                {
                                    *sight = TitleSight::Many;
                                }
                            })
                            .or_insert(TitleSight::One(channel.id));
                    }
                    sights
                        .into_iter()
                        .filter_map(|(key, sight)| matches!(sight, TitleSight::Many).then_some(key))
                        .collect()
                });
                here.into_iter()
                    .map(|channel| {
                        let title = if channel.title.is_empty() {
                            "New channel"
                        } else {
                            &channel.title
                        };
                        let label = if duplicate_titles
                            .contains(&(channel.repository.as_path(), channel.title.as_str()))
                        {
                            format!("{title} · {}", channel.ordinal)
                        } else {
                            title.to_owned()
                        };
                        (channel.id, label)
                    })
                    .collect()
            };
            std::rc::Rc::new(TabMoveMenuChoice::Direct {
                here: labeled,
                elsewhere,
            })
        };
        self.cache.push((
            scope.into_owned(),
            shown_in,
            crosses,
            std::rc::Rc::clone(&choice),
        ));
        choice
    }
}

impl Cagents {
    /// A destination's name in a move menu or picker: its title, numbered
    /// when another channel of its project shares it, and "in" its project
    /// when that is another than the one the pane is shown in.
    #[cfg(test)]
    pub(in crate::app) fn pane_move_destination_label<'a>(
        &self,
        card: CardId,
        channel: &'a crate::workspace_model::ModelChannel,
    ) -> Cow<'a, str> {
        let title = if channel.title.is_empty() {
            "New channel"
        } else {
            &channel.title
        };
        let mut label = if self.workspace_model.channels.iter().any(|other| {
            other.id != channel.id
                && other.repository == channel.repository
                && other.title == channel.title
        }) {
            Cow::Owned(format!("{title} · {}", channel.ordinal))
        } else {
            Cow::Borrowed(title)
        };
        if self.pane_move_shown_in(card) != Some(channel.repository.as_path())
            && let Some(project) = self
                .workspace_model
                .projects
                .iter()
                .find(|project| project.repository == channel.repository)
        {
            label = Cow::Owned(format!("{label} in {}", project.name));
        }
        label
    }

    /// The project a session or page works in, when it is shown in another
    /// open project's channel and its own is open too: where "Move back"
    /// takes it.
    pub(in crate::app) fn pane_move_back_project(&self, card: CardId) -> Option<ProjectId> {
        self.pane_move_back_target(card).map(|(project, _)| project)
    }

    /// The project and listed checkout `card` works in, when "Move back" can
    /// take it there.
    pub(super) fn pane_move_back_target(&self, card: CardId) -> Option<(ProjectId, PathBuf)> {
        if !self.pane_moves_across_projects(card)
            || self.pane_transfer_pending(card)
            || self
                .shared_views
                .moves_awaiting_channel
                .iter()
                .any(|awaited| awaited.card == card)
        {
            return None;
        }
        let shown_in = self.pane_move_shown_in(card)?;
        let (works_in, checkout) = self
            .card_state(card)
            .and_then(worktree_ui::card_directory)
            .and_then(|directory| self.worktree_paths.checkout_of(directory))?;
        let repository = &self.sidebar_model.project(works_in)?.repository;
        (repository != shown_in
            && !self.project_ui.closed.contains(repository)
            && !self.workspace_model.closed_projects.contains(repository)
            && self
                .workspace_model
                .projects
                .iter()
                .any(|project| &project.repository == repository))
        .then(|| (works_in, checkout.to_path_buf()))
    }

    /// Moves `card` back to the project it works in: into a channel there on
    /// its checkout, or into one made for it, named after it, once the
    /// registry has that. Its channel there may have closed when the pane
    /// moved away, as an emptied one does.
    pub(in crate::app) fn move_pane_back(
        &mut self,
        card: CardId,
        project: ProjectId,
    ) -> Task<Message> {
        if self.workspace_inputs_blocked() {
            return Task::none();
        }
        let Some((works_in, checkout)) = self.pane_move_back_target(card) else {
            return Task::none();
        };
        if works_in != project {
            return Task::none();
        }
        let existing = self
            .durable
            .channels
            .iter()
            .filter(|channel| channel.project_id == project)
            .filter(|channel| self.channel_directory(channel.id).as_ref() == Some(&checkout))
            .filter(|channel| self.can_move_pane_to_channel(card, channel.id))
            .min_by_key(|channel| channel.ordinal)
            .map(|channel| channel.id);
        if let Some(channel) = existing {
            return self.move_pane_to_channel(card, channel);
        }
        let Some(from) = self.pane_transfer_source(card) else {
            return Task::none();
        };
        let from = from.scope.into_owned();
        if self.is_chat_card(card)
            && let Some(open) = self.open_automation_pane_for_input(card, || {
                super::super::automation_pane::Interaction::Move {
                    source: from.clone(),
                    destination: super::super::automation_pane::MoveDestination::Project(project),
                }
            })
        {
            return open;
        }
        let Some(home) = self.sidebar_model.project(project) else {
            return Task::none();
        };
        let repository = home.repository.clone();
        let checkout = (worktree_ui::project_main_checkout(home) != checkout).then_some(checkout);
        if self
            .protect_channel_creation(project, checkout.as_deref())
            .is_none()
        {
            return Task::none();
        }
        let title = self
            .card_state(card)
            .map(|card| self.card_display_title(card).to_owned())
            .unwrap_or_default();
        let channel = crate::model::ChannelId::new();
        // The destination is only useful after the registry accepts it. Keep
        // the intent here without persisting an unpublished local channel.
        if !self.publish_model_edit(ModelEdit::CreateChannel {
            id: channel,
            repository,
            title,
            title_source: crate::model::ChannelTitleSource::Prompt,
            checkout,
        }) {
            self.report_move_refusal(
                "cagents can't reach its background service. Try again once it reconnects.".into(),
            );
            return Task::none();
        }
        self.sidebar_state.reveal_project(project);
        self.shared_views.moves_awaiting_channel.push(AwaitedMove {
            card,
            channel,
            from,
            published: None,
        });
        self.settle_moves_awaiting_channel()
            .unwrap_or_else(Task::none)
    }

    pub(in crate::app) fn reject_move_back_channel(
        &mut self,
        channel: crate::model::ChannelId,
        error: String,
    ) {
        let previous = self.shared_views.moves_awaiting_channel.len();
        self.shared_views
            .moves_awaiting_channel
            .retain(|awaited| awaited.channel != channel);
        if self.shared_views.moves_awaiting_channel.len() != previous {
            self.report_move_refusal(error);
        }
    }

    /// Moves each pane waiting for its channel once the registry publishes
    /// it. A channel the pane can no longer take, because it closed, moved
    /// elsewhere meanwhile or refuses the move, is retired again rather
    /// than left empty.
    pub(super) fn settle_moves_awaiting_channel(&mut self) -> Option<Task<Message>> {
        if self.shared_views.moves_awaiting_channel.is_empty() {
            return None;
        }
        let mut moves = Vec::new();
        for mut awaited in std::mem::take(&mut self.shared_views.moves_awaiting_channel) {
            let card = awaited.card;
            let channel = awaited.channel;
            let current = self.workspace_model.channel(channel).map(|row| {
                crate::workspace_model::ChannelIncarnation {
                    registry: self.workspace_model.identity,
                    channel,
                    creation_ordinal: row.ordinal,
                }
            });
            if awaited.published.is_some_and(|held| Some(held) != current) {
                self.report_move_refusal(
                    "The destination channel was removed before the move could start".into(),
                );
                continue;
            }
            awaited.published = current;
            // Wait out what holds every move for a moment.
            let Some(home) = current.filter(|_| {
                !self.workspace_write_held() && !self.pane_move_lifecycle_pending(card)
            }) else {
                self.shared_views.moves_awaiting_channel.push(awaited);
                continue;
            };
            let still_there = self
                .pane_transfer_source(card)
                .is_some_and(|source| *source.scope == awaited.from);
            if still_there {
                moves.push(self.start_pane_transfer(card, channel, Some(home)));
            }
            if !self
                .shared_views
                .requested_transfers
                .values()
                .any(|transfer| transfer.created_channel == Some(home))
            {
                self.retire_failed_move_channel(home);
            }
        }
        Some(Task::batch(moves))
    }

    pub(in crate::app) fn pane_transfer_pending(&self, card: CardId) -> bool {
        self.shared_views
            .requested_transfers
            .values()
            .any(|pending| pending.card == card)
    }

    #[cfg(test)]
    pub(in crate::app) fn mark_pane_moving(&mut self, card: CardId) {
        self.shared_views.requested_transfers.insert(
            uuid::Uuid::new_v4(),
            RequestedTransfer {
                card,
                created_channel: None,
            },
        );
    }

    pub(in crate::app) fn can_move_pane_to_channel(
        &self,
        card: CardId,
        channel: crate::model::ChannelId,
    ) -> bool {
        self.pane_moves_within_its_device(card, channel)
            && self.pane_channel_transfer(card, channel).is_some()
    }

    /// Whether `card` and `channel` are on the same device: a pane's
    /// terminal or conversation runs on its own device, which another
    /// device's channel doesn't hold.
    pub(super) fn pane_moves_within_its_device(
        &self,
        card: CardId,
        channel: crate::model::ChannelId,
    ) -> bool {
        let registry = crate::device::registry();
        registry.canonical(self.card_device(card))
            == registry.canonical(self.channel_device(channel))
    }

    pub(in crate::app) fn move_pane_to_channel(
        &mut self,
        card: CardId,
        channel: crate::model::ChannelId,
    ) -> Task<Message> {
        if self.workspace_inputs_blocked() {
            return Task::none();
        }
        self.start_pane_transfer(card, channel, None)
    }

    /// Asks the registry to move `card` into `channel`, the person having
    /// chosen it already.
    pub(super) fn start_pane_transfer(
        &mut self,
        card: CardId,
        channel: crate::model::ChannelId,
        created_channel: Option<crate::workspace_model::ChannelIncarnation>,
    ) -> Task<Message> {
        if self.refuse_workspace_write() {
            return Task::none();
        }
        // Every move comes here: a terminal or conversation runs on its own
        // device, which another device's channel doesn't hold.
        if !self.pane_moves_within_its_device(card, channel) {
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                super::super::device_refusals::pane_move_notice(self.card_device(card)),
            ));
            return Task::none();
        }
        if self.pane_move_lifecycle_pending(card) {
            self.report_wait(
                Wait::PaneChange(card),
                TransientNotice::warning(
                    Raised::Asked,
                    "Wait for this pane to finish opening, closing or changing views before moving it.",
                ),
            );
            return Task::none();
        }
        if self.shared_views.quarantined.contains(&card) {
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                "This pane can't move to another channel because cagents can't confirm its saved session. Close it instead.",
            ));
            return Task::none();
        }
        let Some((scope, revision)) = self
            .pane_channel_transfer(card, channel)
            .map(|source| (source.scope.into_owned(), source.revision))
        else {
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                "That channel can't take this pane right now; choose another",
            ));
            return Task::none();
        };
        if created_channel.is_none()
            && self.is_chat_card(card)
            && let Some(open) = self.open_automation_pane_for_input(card, || {
                super::super::automation_pane::Interaction::Move {
                    source: scope.clone(),
                    destination: super::super::automation_pane::MoveDestination::Channel(channel),
                }
            })
        {
            return open;
        }
        let operation = uuid::Uuid::new_v4();
        let destination = Scope::Channel(channel);
        let (scope, expected_revision, change) = if let Some(revision) = revision {
            let change = Change::Transfer {
                id: card,
                destination,
                before: None,
            };
            (scope, revision, change)
        } else {
            let Some(pane) = self.shared_terminal_pane(card) else {
                return Task::none();
            };
            let revision = self
                .workspace_model
                .views
                .iter()
                .find(|view| view.scope == destination)
                .map_or(0, |view| view.revision);
            (destination, revision, Change::Insert { pane, before: None })
        };
        self.shared_views.requested_transfers.insert(
            operation,
            RequestedTransfer {
                card,
                created_channel,
            },
        );
        if !self.publish_model_edit(ModelEdit::ChangeView {
            scope,
            expected_revision,
            operation,
            change,
        }) {
            self.reject_pane_transfer(
                operation,
                "cagents can't reach its background service. Try again once it reconnects.".into(),
            );
        }
        // Runtime and local placement remain authoritative until the daemon
        // acknowledges the atomic transfer. Reconciliation retains the actor.
        Task::none()
    }

    /// Continue a drop from the same view after the registry claimed its run
    /// pane. Another firing may already have replaced and republished it.
    pub(in crate::app) fn complete_automation_pane_move(
        &mut self,
        card: CardId,
        source: &Scope,
        destination: super::super::automation_pane::MoveDestination,
    ) -> Task<Message> {
        if !self
            .pane_transfer_source(card)
            .is_some_and(|from| from.scope.as_ref() == source)
        {
            self.report_move_refusal("The pane's location changed. Try moving it again.".into());
            return Task::none();
        }
        match destination {
            super::super::automation_pane::MoveDestination::Channel(channel) => {
                self.start_pane_transfer(card, channel, None)
            }
            super::super::automation_pane::MoveDestination::Project(project) => {
                self.move_pane_back(card, project)
            }
        }
    }

    pub(in crate::app) fn reject_pane_transfer(&mut self, operation: uuid::Uuid, error: String) {
        let Some(transfer) = self
            .shared_views
            .requested_transfers
            .get(&operation)
            .copied()
        else {
            return;
        };
        self.refuse_shared_operation(operation);
        if let Some(home) = transfer.created_channel {
            self.retire_failed_move_channel(home);
        }
        self.report_move_refusal(error);
    }

    pub(super) fn report_move_refusal(&mut self, error: String) {
        self.report_notice(
            TransientNotice::warning(Raised::Asked, "Could not move pane")
                .with_workspace_error(error),
        );
    }

    pub(in crate::app) fn publish_new_managed_pane(&mut self, scope: Scope, card: CardId) {
        if self.workspace_write_held()
            || !self.shared_views.initialized.contains(&scope)
            || self.shared_views.blocked.contains(&scope)
            || matches!(&scope, Scope::Channel(id) if self.channel_ui.was_deleted(*id) || self.channel_ui.is_deleting(*id))
            || self.workspace_model.views.iter().any(|view| {
                view.panes.iter().any(|pane| pane.id == card) || view.retired.contains(&card)
            })
        {
            return;
        }
        let Some(pane) = self
            .local_view_panes(&scope)
            .into_iter()
            .find(|pane| pane.id == card)
        else {
            return;
        };
        let baseline = self.shared_views.baseline.entry_or_default(scope.clone());
        if baseline.iter().any(|existing| existing.id == card) {
            return;
        }
        baseline.push(pane.clone());
        let revision = self
            .workspace_model
            .views
            .iter()
            .find(|view| view.scope == scope)
            .map(|view| view.revision)
            .unwrap_or(0);
        let operation = uuid::Uuid::new_v4();
        let change = Change::Insert { pane, before: None };
        self.shared_views
            .pending
            .push((operation, scope.clone(), change.clone()));
        if matches!(change, Change::Insert { ref pane, .. } if matches!(pane.kind, CardKind::Chat(_)))
        {
            self.shared_views.attached.insert(card);
        }
        self.publish_model_edit(ModelEdit::ChangeView {
            scope,
            expected_revision: revision,
            operation,
            change,
        });
    }

    /// Passive retention preserves work, but cannot authorize a provider start
    /// after another client retired the pane or the registry refused creation.
    pub(in crate::app) fn shared_chat_creation_revoked(
        &self,
        card: CardId,
        scope: Option<&Scope>,
    ) -> bool {
        // A pane kept here after its creation was refused starts in this
        // window alone, while the scope it was created in is still shared.
        if self.shared_views.retained.contains(&card)
            && !scope.is_some_and(|scope| {
                self.workspace_model
                    .views
                    .iter()
                    .any(|view| &view.scope == scope)
            })
        {
            return true;
        }
        if self.shared_views.closed.contains(&card) {
            return true;
        }
        let mut owners = self
            .workspace_model
            .views
            .iter()
            .filter(|view| view.panes.iter().any(|pane| pane.id == card));
        if let Some(owner) = owners.next() {
            // A transfer retires the source while preserving the exact current
            // destination. Only that unique owner can override old tombstones.
            return owners.next().is_some()
                || Some(&owner.scope) != scope
                || owner.retired.contains(&card);
        }
        self.workspace_model
            .views
            .iter()
            .any(|view| view.retired.contains(&card))
    }

    /// Whether the first message of `card`, a chat created in `scope`, may
    /// start its provider. The daemon starts a shared pane's first message
    /// only once the registry lists that pane, and a scope still loading,
    /// held back or refused has not published it. Its start waits for the
    /// reconcile that admits the scope (see `release_admitted_first_sends`).
    pub(in crate::app) fn first_send_admission(
        &self,
        card: CardId,
        scope: &Scope,
    ) -> FirstSendAdmission {
        if self
            .shared_views
            .refused_saved_checkouts
            .contains_key(scope)
        {
            return FirstSendAdmission::Refused;
        }
        // A retried seed keeps its refusal's reason until its receipt.
        if self.shared_views.seed_failures.contains_key(scope)
            && !self.shared_views.seeding.contains(scope)
        {
            return FirstSendAdmission::Refused;
        }
        let published = self.pane_is_shared(card);
        if self.shared_registry_connecting()
            || !self.shared_views.initialized.contains(scope)
            || self.shared_views.seeding.contains(scope)
            || self.shared_views.blocked.contains(scope)
            || matches!(scope, Scope::Channel(id) if self.channel_ui.was_deleted(*id) || self.channel_ui.is_deleting(*id))
            || !published
        {
            return FirstSendAdmission::Waiting;
        }
        FirstSendAdmission::Admitted
    }

    /// Whether the registry had listed `card` in `scope` when this window last
    /// settled that view, rather than this window having only offered it.
    pub(in crate::app) fn view_listed_pane(&self, scope: &Scope, card: CardId) -> bool {
        self.shared_views.initialized.contains(scope)
            && self
                .shared_views
                .baseline
                .get(scope)
                .is_some_and(|panes| panes.iter().any(|pane| pane.id == card))
            && !self.shared_views.pending.iter().any(|(_, _, change)| {
                matches!(change, Change::Insert { pane, .. } if pane.id == card)
                    || matches!(change, Change::Transfer { id, destination, .. }
                        if *id == card && destination == scope)
            })
    }

    /// Whether a new terminal's Insert went unqueued, which the next
    /// reconciliation derives again. One that can't be derived yet, as in a
    /// scope still seeding or held back, waits for the edge that changes
    /// that, which reconciles anyway.
    pub(in crate::app) fn holds_unqueued_creation(&self) -> bool {
        self.shared_views.unqueued_creations.iter().any(|&id| {
            self.unsent_creation(id)
                && !self.shared_views.refused_creations.contains_key(&id)
                && self
                    .card_state(id)
                    .is_some_and(|card| card.existence.is_open())
        })
    }

    /// Whether an open chat has work but no shared descriptor yet, which the
    /// next complete reconciliation publishes.
    pub(in crate::app) fn holds_unpublished_local_chat(&self) -> bool {
        self.durable.cards.iter().any(|card| {
            card.existence.is_open()
                && matches!(card.kind, CardKind::Chat(_))
                && !self.shared_views.attached.contains(&card.id)
                && !self.shared_views.retained.contains(&card.id)
                && !self.chat_is_unused_default(card.id)
                && !self.reopen_pending(card.id)
        })
    }

    /// An automatic empty composer has no shared descriptor yet. Once it has
    /// work, establish its one creation intent before an empty snapshot can
    /// mistake that unpublished source for a pane removed by another window.
    /// Already published, restored, refused and locally retained cards never
    /// gain fresh creation authority from absence in a snapshot.
    pub(super) fn publish_unpublished_local_chats(&mut self) {
        let candidates = self
            .durable
            .cards
            .iter()
            .filter_map(|card| {
                if !card.existence.is_open()
                    || !matches!(card.kind, CardKind::Chat(_))
                    || self.shared_views.attached.contains(&card.id)
                    || self.shared_views.retained.contains(&card.id)
                    || self.chat_is_unused_default(card.id)
                    || self.reopen_pending(card.id)
                {
                    return None;
                }
                let scope = self
                    .durable
                    .channels
                    .iter()
                    .find(|channel| channel.cards.contains(&card.id))
                    .map(|channel| Scope::Channel(channel.id))
                    .or_else(|| {
                        self.card_worktree(card)
                            .and_then(|path| self.worktree_view_scope(path))
                    })?;
                Some((scope, card.id))
            })
            .collect::<Vec<_>>();
        for (scope, card) in candidates {
            self.publish_new_managed_pane(scope, card);
        }
    }

    pub(in crate::app) fn publish_view_changes(&mut self) {
        let Some(admission) = self.workspace_write_admission() else {
            return;
        };
        if self.shared_views.applying
            || self.workspace_model.identity == crate::workspace_model::NO_REGISTRY
        {
            return;
        }
        let topology = self.view_topology_revision();
        if self.settled_publication_still_holds(topology) {
            tracing::debug!(target: "cagents::workspace_pipeline", stage = "publish_unchanged",
                "Reused a settled shared-view publication");
            return;
        }
        let projected = self.kept_local_views();
        let settled =
            self.publish_projected_view_changes(&admission, projected, ViewProjection::All);
        self.shared_views.settled_publication =
            settled.then(|| settled_publication::Inputs::capture(self, topology));
    }

    /// Builds the discovery complete passes keep, as the first one would.
    #[cfg(test)]
    pub(in crate::app) fn prime_view_discovery(&mut self) {
        drop(self.kept_local_views());
    }

    /// [`Self::local_views`] through the discovery kept between passes, with
    /// each seeded scope whose panes equal its baseline settled.
    pub(super) fn kept_local_views(&mut self) -> LocalViews {
        let mut discovery = std::mem::take(&mut self.shared_views.discovery);
        let settlement = discovery::Settlement {
            initialized: self.shared_views.initialized.take_changes(),
            baseline: self.shared_views.baseline.take_changes(),
        };
        let projected = self.discovered_local_views(&mut discovery, settlement);
        self.shared_views.discovery = discovery;
        projected
    }

    /// Takes what a reconciliation projected as the registry's view of each
    /// of `projected_scopes`, then publishes `projected` against that.
    pub(super) fn publish_reconciled_views(
        &mut self,
        projected: LocalViews,
        projection: ViewProjection<'_>,
        projected_scopes: Vec<Scope>,
    ) -> bool {
        let Some(admission) = self.workspace_write_admission() else {
            return false;
        };
        let mut phase = WorkspaceProjectionTiming::new(matches!(projection, ViewProjection::All));
        for scope in projected_scopes {
            // Its baseline already lists exactly its panes, none of them yet
            // to be published.
            if projected.settled.contains(&scope) {
                continue;
            }
            // The view this pass projected is what the registry holds. A
            // pane yet to be published is not in it, so the publication
            // below inserts it rather than taking it as already shared.
            let mut panes = projected.panes.get(&scope).cloned().unwrap_or_default();
            panes.retain(|pane| !self.unpublished_pane(pane.id));
            self.shared_views.baseline.insert(scope, panes);
        }
        phase.mark("save_rebase_baselines");
        self.publish_projected_view_changes(&admission, projected, projection)
    }

    pub(super) fn publish_projected_view_changes(
        &mut self,
        admission: &super::super::workspace_model_sync::WorkspaceWriteAdmission,
        projected: LocalViews,
        projection: ViewProjection<'_>,
    ) -> bool {
        if self.shared_views.applying
            || self.workspace_model.identity == crate::workspace_model::NO_REGISTRY
        {
            return false;
        }
        let mut phase = WorkspaceProjectionTiming::new(matches!(projection, ViewProjection::All));
        let LocalViews {
            mut scopes,
            cards,
            mut panes,
            mut settled,
        } = projected;
        // A channel being deleted publishes nothing. It and its baseline may
        // still hold a pane someone has since moved out of it, so it is no
        // end of a transfer either.
        let deleting = |scope: &Scope| {
            matches!(scope, Scope::Channel(id)
                if self.channel_ui.was_deleted(*id) || self.channel_ui.is_deleting(*id))
        };
        let unsettled = panes.len();
        scopes.retain(|scope| !deleting(scope));
        panes.retain(|scope, _| !deleting(scope));
        settled.retain(|scope| !deleting(scope));
        let withheld = panes.len() != unsettled;
        // Ownership is global even when only one destination is published: a
        // transfer's source can be outside the projected scopes.
        let previous_owners = self
            .shared_views
            .baseline
            .iter()
            .filter(|(scope, _)| !deleting(scope))
            .flat_map(|(scope, panes)| panes.iter().map(|pane| (pane.id, scope.clone())))
            .collect::<HashMap<_, _>>();
        // A settled scope's panes are its baseline. It publishes nothing
        // unless a transfer reads or writes that baseline: a pane in it that
        // another baseline also lists, or a pane leaving it for another
        // scope. Such a scope is published from its panes as any other.
        if !settled.is_empty() {
            let mut moving = HashSet::new();
            let desired = panes.iter().chain(
                settled
                    .iter()
                    .map(|scope| (scope, &self.shared_views.baseline[scope])),
            );
            for (destination, desired) in desired {
                for pane in desired {
                    if let Some(source) = previous_owners
                        .get(&pane.id)
                        .filter(|source| *source != destination)
                    {
                        moving.insert(source.clone());
                        moving.insert(destination.clone());
                    }
                }
            }
            for scope in moving {
                if settled.remove(&scope) {
                    #[cfg(test)]
                    {
                        self.shared_views.transfer_unsettled += 1;
                    }
                    panes.insert(scope.clone(), self.shared_views.baseline[&scope].clone());
                }
            }
        }
        #[cfg(test)]
        {
            self.shared_views.settled_publications += settled.len();
        }
        phase.mark("publish_owners");
        if matches!(projection, ViewProjection::All)
            && panes.is_empty()
            && !withheld
            && self.publication_has_no_outstanding_default_or_close()
        {
            return true;
        }
        // Only the projected scopes and the sources their panes may leave are
        // published, so only their canonical views are looked up: a complete
        // pass projects what the window shows, not every historical scope.
        let mut needed = scopes.iter().collect::<HashSet<_>>();
        // A settled scope's panes are in its own baseline, so they name no
        // other source.
        for pane in panes.values().flatten() {
            if let Some(source) = previous_owners.get(&pane.id) {
                needed.insert(source);
            }
        }
        // A stable presentation or seed acknowledgment needs only a few
        // equality lookups. Other passes can span many scopes, so index their
        // required destinations and transfer sources in one model pass. Both
        // preserve the first canonical view for each scope.
        let mut view_indices = HashMap::new();
        if matches!(projection, ViewProjection::Selected(_)) {
            for scope in needed {
                if let Some(index) = self.workspace_model.views.iter().position(|view| {
                    #[cfg(test)]
                    {
                        self.shared_views.publisher_scope_comparisons += 1;
                    }
                    &view.scope == scope
                }) {
                    #[cfg(test)]
                    {
                        self.shared_views.publisher_index_entries += 1;
                    }
                    view_indices.insert(scope.clone(), index);
                }
            }
        } else {
            let index = self
                .shared_views
                .view_index
                .refresh(&self.workspace_model.views);
            for scope in needed {
                if let Some(&index) = index.get(scope) {
                    #[cfg(test)]
                    {
                        self.shared_views.publisher_index_entries += 1;
                    }
                    view_indices.insert(scope.clone(), index);
                }
            }
        }
        phase.mark("publish_indices");
        // A fenced pane keeps its canonical descriptor and placement:
        // this client neither seeds, moves nor rewrites it. Closing it is the
        // one change it publishes, so it leaves the view like any closed pane.
        let fenced = self.fenced_panes();
        for (destination, desired) in &panes {
            for (index, pane) in desired.iter().enumerate() {
                if let Some(source) = previous_owners
                    .get(&pane.id)
                    .cloned()
                    .filter(|source| source != destination)
                {
                    if !self.shared_views.initialized.contains(&source)
                        || fenced.contains(&pane.id)
                        || self.shared_views.blocked.contains(&source)
                        || self.shared_views.blocked.contains(destination)
                        || self.shared_views.seed_failures.contains_key(&source)
                        || self.shared_views.seed_failures.contains_key(destination)
                    {
                        continue;
                    }
                    let before = desired.get(index + 1).map(|pane| pane.id);
                    let operation = uuid::Uuid::new_v4();
                    let change = Change::Transfer {
                        id: pane.id,
                        destination: destination.clone(),
                        before,
                    };
                    let expected_revision = view_indices
                        .get(&source)
                        .map(|&index| self.workspace_model.views[index].revision)
                        .unwrap_or(0);
                    self.shared_views
                        .pending
                        .push((operation, source.clone(), change.clone()));
                    self.publish_admitted_model_edit(
                        admission,
                        ModelEdit::ChangeView {
                            scope: source.clone(),
                            expected_revision,
                            operation,
                            change,
                        },
                    );
                    if let Some(previous) = self.shared_views.baseline.get_mut(&source) {
                        previous.retain(|item| item.id != pane.id);
                    }
                    let baseline = self
                        .shared_views
                        .baseline
                        .entry_or_default(destination.clone());
                    baseline.insert(index.min(baseline.len()), pane.clone());
                }
            }
        }
        phase.mark("publish_transfers");
        self.publish_detached_closes();
        // Prioritize the active/visible scope so its SeedView and edits are
        // queued ahead of background or historical scopes.
        if let Some(active) = self.active_view_scope()
            && let Some(index) = scopes.iter().position(|scope| *scope == active)
            && index > 0
        {
            let active_scope = scopes.remove(index);
            scopes.insert(0, active_scope);
        }
        for scope in scopes {
            if self.shared_views.blocked.contains(&scope)
                || self.shared_views.seed_failures.contains_key(&scope)
            {
                continue;
            }
            let settled = settled.contains(&scope);
            let panes = panes.remove(&scope).unwrap_or_default();
            if !settled && !self.shared_views.initialized.contains(&scope) {
                if self.shared_views.seeding.insert(scope.clone()) {
                    // Only close IDs belonging to this host view. The window
                    // store also records omissions, which are not deliberate
                    // closes, and closes it only inferred from an older model
                    // the registry's listing disproves. Other views' tombstones
                    // and utility panes are unrelated client state.
                    // A detached Close has its own scoped, bounded publication.
                    // A pane given another terminal or conversation since it
                    // closed here isn't what closed.
                    let closed: Vec<CardId> = view_indices
                        .get(&scope)
                        .map(|&index| &self.workspace_model.views[index])
                        .map(|view| {
                            view.panes
                                .iter()
                                .filter_map(|pane| {
                                    self.card_state(pane.id)
                                        .is_some_and(|card| {
                                            matches!(
                                                &card.existence,
                                                Existence::Closed { tombstone }
                                                    if tombstone.operation_id.is_none()
                                                        && !Self::closed_for_absence(tombstone)
                                            ) && !cagents_window_store::is_snapshot_absence(
                                                &card.existence,
                                            ) && holds_what_closed(&card.kind, &pane.kind)
                                        })
                                        .then_some(pane.id)
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    // Explicit creations replay as stable Insert operations
                    // after the seed acknowledgment, preserving their anchor.
                    // They must not migrate as append-only legacy panes.
                    let legacy = panes
                        .into_iter()
                        .filter(|pane| {
                            !fenced.contains(&pane.id)
                                && !self.durable.pending_terminal_creations.contains(&pane.id)
                        })
                        .collect::<Vec<_>>();
                    tracing::debug!(
                        ?scope,
                        panes = legacy.len(),
                        closed = closed.len(),
                        "Migrating a local workspace view"
                    );
                    self.publish_admitted_model_edit(
                        admission,
                        ModelEdit::SeedView {
                            scope: scope.clone(),
                            panes: legacy.clone(),
                            closed,
                        },
                    );
                    self.shared_views.attached.extend(
                        legacy
                            .iter()
                            .filter(|pane| matches!(pane.kind, CardKind::Chat(_)))
                            .map(|pane| pane.id),
                    );
                    self.shared_views.baseline.insert(scope.clone(), legacy);
                }
                continue;
            }
            let revision = view_indices
                .get(&scope)
                .map(|&index| self.workspace_model.views[index].revision)
                .unwrap_or(0);
            // A settled scope's panes equal its baseline: no change, and its
            // baseline stays as it is.
            let changes = if settled {
                Vec::new()
            } else {
                let previous = self
                    .shared_views
                    .baseline
                    .get(&scope)
                    .map_or(&[][..], Vec::as_slice);
                if fenced.is_empty() {
                    views::changes(previous, &panes)
                } else {
                    let unfenced = |panes: &[Pane]| {
                        panes
                            .iter()
                            .filter(|pane| !fenced.contains(&pane.id))
                            .cloned()
                            .collect::<Vec<_>>()
                    };
                    views::changes(&unfenced(previous), &unfenced(&panes))
                }
            };
            let mut unqueued = Vec::new();
            for change in changes {
                // A window never originates or clears a one-shot editor line
                // reveal on its own; skip reveal-only diffs rather than sending
                // a no-op round-trip to the daemon.
                if let Change::Update { before, pane } = &change
                    && before.id == pane.id
                    && before.title == pane.title
                    && before.user_title == pane.user_title
                    && before.agent_title == pane.agent_title
                    && before.pending_terminal_start == pane.pending_terminal_start
                    && before.width_fraction == pane.width_fraction
                    && before.scope == pane.scope
                    && views::same_editor_file(&before.kind, &pane.kind)
                {
                    continue;
                }
                if let Some(layout) = self.shared_views.seeded_alias_layouts.get_mut(&scope)
                    && layout.defers(&change)
                {
                    layout.changes.push(change);
                    continue;
                }
                // A Remove is every window's instruction to close the pane. A
                // pane still open here has only lost its local placement.
                if let Change::Remove { id } = &change
                    && self
                        .card_state(*id)
                        .is_some_and(|card| card.existence.is_open())
                {
                    tracing::warn!(card = %id, ?scope, "not retiring a shared pane that is still open");
                    continue;
                }
                let change = if let Change::Remove { id } = &change {
                    // Never turn a placement diff into source-free shared Close.
                    let Some(change) = self.shared_removal_change(*id, &scope) else {
                        continue;
                    };
                    change
                } else {
                    change
                };
                let change = match change {
                    Change::Update { before, mut pane }
                        if matches!((&before.kind, &pane.kind),
                            (CardKind::Terminal(a), CardKind::Terminal(b)) if a.same_terminal(b))
                            && before.kind != pane.kind =>
                    {
                        let worker = match self.cards.get(&pane.id) {
                            Some(CardRuntime::Terminal(handle)) => handle.execution_instance().zip(handle.host_proof())
                                .map(|(instance, owner)| views::TerminalRemovalBasis::Worker { owner, instance }),
                            _ => self.shared_views.terminal_source_workers.get(&pane.id)
                                .filter(|(id, _)| matches!(&pane.kind, CardKind::Terminal(s) if &s.id == id))
                                .map(|(_, worker)| worker.clone()),
                        };
                        if let Some(worker) = worker {
                            Change::UpdateTerminalSource {
                                before,
                                pane,
                                worker,
                            }
                        } else {
                            // A source without a surface receipt is saved locally,
                            // but cannot overwrite another worker's canonical state.
                            pane.kind = before.kind.clone();
                            Change::Update { before, pane }
                        }
                    }
                    change => change,
                };
                if let Err(card) = self.enqueue_view_change(admission, &scope, revision, change) {
                    unqueued.push(card);
                }
            }
            if !settled {
                let mut panes = panes;
                panes.retain(|pane| !unqueued.contains(&pane.id));
                self.shared_views.baseline.insert(scope.clone(), panes);
            }
            let defaults = cards[&scope]
                .iter()
                .copied()
                .filter(|id| self.shared_views.defaults.contains_key(id))
                .collect::<Vec<_>>();
            for id in defaults {
                if self.shared_views.default_requests.insert(id)
                    && let Some(mut pane) = self.card_state(id).and_then(|card| {
                        Pane::from_card(card, self.durable.card_scopes.get(&id).cloned())
                    })
                {
                    pane.pending_terminal_start = true;
                    let change = Change::InsertIfEmpty { pane };
                    if let Some(layout) = self.shared_views.seeded_alias_layouts.get_mut(&scope) {
                        layout.changes.push(change);
                    } else {
                        let _ = self.enqueue_view_change(admission, &scope, revision, change);
                    }
                }
            }
        }
        phase.mark("publish_scopes");
        false
    }

    pub(in crate::app) fn acknowledge_view_edit(
        &mut self,
        scope: Scope,
        operation: Option<uuid::Uuid>,
    ) {
        if let Some(operation) = operation {
            self.settle_detached_close(&scope, operation);
            if let Some(transfer) = self.shared_views.requested_transfers.remove(&operation) {
                if self.workspace.focused() == Some(transfer.card) {
                    self.input_focus.moved_away = Some(transfer.card);
                }
                if !self.pane_transfer_pending(transfer.card) {
                    self.resolve_close_kept_if(transfer.card, CloseKeptCondition::Transferring);
                }
            }
            if self.workspace_write_held()
                && self.shared_views.pending.iter().any(|(id, _, change)| {
                    *id == operation
                        && (matches!(change, Change::Update { pane, .. } | Change::UpdateTerminalSource { pane, .. }
                            if self.shared_views.deferred_transfer_updates.contains(&pane.id)
                                || self.shared_views.requested_transfers.values().any(|transfer| transfer.card == pane.id))
                            || (self.shared_views.peer_presentation.get(&operation) == Some(&PeerPresentation::Unapplied)
                                && peer_transfer_presentation(change).is_some_and(|card| {
                                self.workspace_model.views.iter().any(|view| {
                                    view.scope != scope && view.panes.iter().any(|pane| pane.id == card)
                                })
                            })))
                })
            {
                self.shared_views.deferred_transfer_receipts.insert(operation);
                return;
            }
            self.shared_views.peer_presentation.remove(&operation);
            self.shared_views.source_bases.remove(&operation);
            self.shared_views
                .pending
                .retain(|(id, _, _)| *id != operation);
        } else {
            self.shared_views.seeding.remove(&scope);
            self.shared_views.seed_attempts.remove(&scope);
            self.shared_views.seed_failures.remove(&scope);
            self.shared_views.transient_seed_failures.remove(&scope);
            self.shared_views.initialized.insert(scope.clone());
            if let Some(admission) = self.workspace_write_admission() {
                self.publish_seeded_view_changes(&admission, scope, &HashSet::new());
            } else {
                self.shared_views.deferred_seed_publications.insert(scope);
            }
        }
    }

    pub(super) fn enqueue_view_change(
        &mut self,
        admission: &super::super::workspace_model_sync::WorkspaceWriteAdmission,
        scope: &Scope,
        revision: u64,
        change: Change,
    ) -> Result<bool, CardId> {
        if let Change::Insert { pane, .. } = &change
            && matches!(pane.kind, CardKind::Chat(_))
        {
            self.shared_views.attached.insert(pane.id);
        }
        let creation = match &change {
            Change::Insert { pane, .. }
                if self.durable.pending_terminal_creations.contains(&pane.id) =>
            {
                Some(pane.id)
            }
            _ => None,
        };
        let operation = creation.map_or_else(uuid::Uuid::new_v4, |card| card.as_uuid());
        self.shared_views
            .pending
            .push((operation, scope.clone(), change.clone()));
        let queued = self.publish_admitted_model_edit(
            admission,
            ModelEdit::ChangeView {
                scope: scope.clone(),
                expected_revision: revision,
                operation,
                change,
            },
        );
        // A new terminal counts as sent only once its Insert is queued. An
        // unqueued creation keeps its pending reservation so it can retry.
        if let Some(card) = creation {
            if !queued {
                self.shared_views
                    .pending
                    .retain(|(id, _, _)| *id != operation);
                self.shared_views.unqueued_creations.insert(card);
                return Err(card);
            }
            self.shared_views.sent_creations.insert(card);
            self.shared_views.unqueued_creations.remove(&card);
        }
        Ok(queued)
    }

    pub(super) fn publish_seeded_view_changes(
        &mut self,
        admission: &super::super::workspace_model_sync::WorkspaceWriteAdmission,
        scope: Scope,
        unavailable: &HashSet<CardId>,
    ) {
        // The receipt admits only this scope. Other scopes retain their own
        // seed/baseline and pending edits until their receipts arrive.
        let mut cards = self.local_view_cards(&scope);
        let mut panes = self.local_view_panes(&scope);
        if !unavailable.is_empty() {
            cards.retain(|card| !unavailable.contains(card));
            panes.retain(|pane| !unavailable.contains(&pane.id));
            if let Some(baseline) = self.shared_views.baseline.get_mut(&scope) {
                baseline.retain(|pane| !unavailable.contains(&pane.id));
            }
        }
        self.rebase_seeded_panes(&scope, &panes);
        self.stage_seeded_alias_layout(&scope, &panes);
        self.publish_projected_view_changes(
            admission,
            LocalViews {
                scopes: vec![scope.clone()],
                cards: HashMap::from([(scope.clone(), cards)]),
                panes: HashMap::from([(scope.clone(), panes)]),
                settled: HashSet::new(),
            },
            ViewProjection::Selected(&[scope]),
        );
    }

    pub(super) fn stage_seeded_alias_layout(&mut self, scope: &Scope, panes: &[Pane]) {
        let Some(view) = self
            .workspace_model
            .views
            .iter()
            .find(|view| view.scope == *scope)
        else {
            return;
        };
        let resources: HashSet<_> = view
            .panes
            .iter()
            .filter_map(|pane| projection_resource(&pane.kind))
            .collect();
        let shared_ids: HashSet<_> = view.panes.iter().map(|pane| pane.id).collect();
        let aliases: HashSet<_> = panes
            .iter()
            .filter(|pane| {
                !shared_ids.contains(&pane.id)
                    && projection_resource(&pane.kind)
                        .is_some_and(|resource| resources.contains(&resource))
            })
            .map(|pane| pane.id)
            .collect();
        if !aliases.is_empty() {
            self.shared_views.seeded_alias_layouts.insert(
                scope.clone(),
                SeededAliasLayout {
                    aliases,
                    changes: Vec::new(),
                },
            );
        }
    }

    pub(super) fn publish_deferred_seed_changes(
        &mut self,
        admission: &super::super::workspace_model_sync::WorkspaceWriteAdmission,
        scope: Scope,
    ) {
        let Some(view) = self
            .workspace_model
            .views
            .iter()
            .find(|view| view.scope == scope)
        else {
            return;
        };
        // A prior receipt still admits this scope, but it does not grant the
        // old placement any authority over a newer move or close.
        let unavailable: HashSet<_> = view
            .retired
            .iter()
            .copied()
            .chain(self.shared_views.closed.iter().copied())
            .chain(
                self.workspace_model
                    .views
                    .iter()
                    .filter(|other| other.scope != scope)
                    .flat_map(|other| other.panes.iter().map(|pane| pane.id)),
            )
            .collect();
        self.publish_seeded_view_changes(admission, scope, &unavailable);
    }

    /// A seed's baseline is what this window saved, but the registry keeps the
    /// panes it already holds. Two of this window's differences from such a
    /// pane are based on the registry's record instead, so they are published:
    ///
    /// - A terminal attached while the seed was in flight has proved its same
    ///   session under the running daemon. Based on the saved record the
    ///   update is refused, and the record then stays behind the attachment
    ///   until another window writes.
    /// - A pane name the registry's pane lacks, and never held while this
    ///   window watched, never reached it, as one given before the registry
    ///   existed or whose publication failed. Unpublished, the registry's
    ///   pane differs from this window's on every start, which migrates the
    ///   view again (#3032). A name the registry held and lacks now was
    ///   cleared, in another window, and stays cleared (#3085). A name the
    ///   registry holds is newer and stays.
    pub(super) fn rebase_seeded_panes(&mut self, scope: &Scope, local: &[Pane]) {
        let Some(view) = self
            .workspace_model
            .views
            .iter()
            .find(|view| view.scope == *scope)
        else {
            return;
        };
        let Some(baseline) = self.shared_views.baseline.get_mut(scope) else {
            return;
        };
        for seeded in baseline {
            let same_id = |pane: &&Pane| pane.id == seeded.id;
            let (Some(current), Some(shared)) =
                (local.iter().find(same_id), view.panes.iter().find(same_id))
            else {
                continue;
            };
            if current.kind != seeded.kind
                && current.scope == shared.scope
                && current.pending_terminal_start == shared.pending_terminal_start
                && attached_to_same_terminal(&current.kind, &shared.kind)
                && surface_attached_under(self.cards.get(&seeded.id), &current.kind)
            {
                seeded.kind = shared.kind.clone();
                seeded.pending_terminal_start = shared.pending_terminal_start;
                seeded.scope = shared.scope.clone();
            }
            if shared.user_title.is_none()
                && seeded.user_title == current.user_title
                && !self.chrome_ui.published_titles.contains(&seeded.id)
            {
                seeded.user_title = None;
            }
            if self.chrome_ui.forgotten_titles.contains(&seeded.id) {
                if shared
                    .user_title
                    .as_deref()
                    .or(current.user_title.as_deref())
                    == Some(shared.title.as_str())
                    && (shared.user_title.is_none() || shared.user_title == current.user_title)
                    && seeded.title == current.title
                {
                    // The registry still carries the legacy user name in
                    // `pane.title` (whether `shared.user_title` was already
                    // published or not); rebase the seed baseline so the
                    // cleared own title is published once instead of
                    // overwritten back (#7854).
                    seeded.title = shared.title.clone();
                }
                self.chrome_ui.forgotten_titles.remove(&seeded.id);
            }
        }
    }

    /// Fenced cards for the model this client holds now. Installing a
    /// snapshot adds the panes it fences; projection recomputes the set with
    /// their local aliases.
    pub(super) fn fenced_panes(&self) -> HashSet<CardId> {
        self.shared_views
            .quarantined
            .union(&self.shared_views.held_editor_placements)
            .copied()
            .collect()
    }

    /// A peer move may inherit only the exact edit the publisher proved did not apply.
    pub(in crate::app) fn allow_peer_presentation_retry(&mut self, operation: uuid::Uuid) {
        if self
            .shared_views
            .pending
            .iter()
            .any(|(id, _, change)| *id == operation && peer_transfer_presentation(change).is_some())
        {
            self.shared_views
                .peer_presentation
                .insert(operation, PeerPresentation::Unapplied);
            self.retarget_transferred_pane_updates(None);
        }
    }

    /// Move queued metadata to its proved owner and give the retry a new identity.
    pub(in crate::app) fn retarget_transferred_pane_updates(
        &mut self,
        acknowledged: Option<CardId>,
    ) {
        if self.workspace_write_held() {
            self.shared_views
                .deferred_transfer_updates
                .extend(acknowledged);
            return;
        }
        let moving: HashSet<_> = self
            .shared_views
            .requested_transfers
            .values()
            .map(|transfer| transfer.card)
            .chain(acknowledged)
            .chain(self.shared_views.deferred_transfer_updates.iter().copied())
            .collect();
        let pending: HashSet<_> = self
            .shared_views
            .pending
            .iter()
            .filter_map(|(operation, _, change)| match change {
                Change::Update { pane, .. } | Change::UpdateTerminalSource { pane, .. }
                    if moving.contains(&pane.id) =>
                {
                    Some(pane.id)
                }
                _ if self.shared_views.peer_presentation.get(operation)
                    == Some(&PeerPresentation::Unapplied) =>
                {
                    peer_transfer_presentation(change)
                }
                _ => None,
            })
            .collect();
        let mut owners = HashMap::new();
        if !pending.is_empty() {
            for view in &self.workspace_model.views {
                for pane in view.panes.iter().filter(|pane| pending.contains(&pane.id)) {
                    owners
                        .entry(pane.id)
                        .and_modify(|owner| *owner = None)
                        .or_insert(Some((view, pane)));
                }
            }
        }
        self.shared_views.deferred_transfer_updates.clear();
        if owners.is_empty() {
            return;
        }
        let mut edits = Vec::new();
        let mut discarded = HashSet::new();
        let mut stale_actor = false;
        let fenced = self.fenced_panes();
        let fresh_operations: HashSet<_> = self
            .shared_views
            .pending
            .iter()
            .filter_map(|(operation, _, change)| {
                self.is_pending_fresh_chat_edit(change.pane_id(), *operation)
                    .then_some(*operation)
            })
            .collect();
        // The publisher can still be consuming old-scope writes while
        // earlier retries wait at the destination. Walk the local queue in
        // order and account only for already queued, conditional retries.
        let mut projected = HashMap::<CardId, Pane>::new();
        for (operation, scope, change) in &mut self.shared_views.pending {
            let presentation = self.shared_views.peer_presentation.get(operation).copied();
            let peer_edit = presentation == Some(PeerPresentation::Unapplied);
            let (Change::Update { before, pane }
            | Change::UpdateTerminalSource { before, pane, .. }) = change
            else {
                continue;
            };
            let card = pane.id;
            let owner = owners.get(&card).copied().flatten();
            if presentation == Some(PeerPresentation::Retargeted)
                && !fenced.contains(&card)
                && let Some((owner, current)) = owner
                && owner.scope == *scope
            {
                let projected = projected.entry(card).or_insert_with(|| current.clone());
                *projected = moved_presentation(before, pane, projected);
            }
            // Fresh is a checked replacement of this exact shared source.
            // Let its original receipt settle if the pane moves meanwhile.
            if (!moving.contains(&card) && !peer_edit) || fresh_operations.contains(operation) {
                continue;
            }
            if fenced.contains(&card) {
                // A fenced pane cannot replay this local descriptor.
                discarded.insert(*operation);
                continue;
            }
            let Some((owner, current)) = owner else {
                continue;
            };
            if owner.scope == *scope {
                continue;
            }
            let repository_for = |scope: &Scope| match scope {
                Scope::Channel(channel) => self
                    .workspace_model
                    .channel(*channel)
                    .map(|channel| channel.repository.clone()),
                Scope::Worktree { repository, .. } => Some(repository.clone()),
            };
            let source_verified = self.shared_views.source_bases.get(operation).is_some_and(
                |(identity, repository)| {
                    *identity == self.workspace_model.identity
                        && repository_for(scope).as_deref() == Some(repository.as_path())
                        // A session or page may have moved to another
                        // project's channel (#6630) and is still this pane.
                        && ((moving.contains(&card) && pane.kind.moves_across_projects())
                            || repository_for(&owner.scope).as_deref()
                                == Some(repository.as_path()))
                },
            );
            if !source_verified {
                // Unknown origin stays unknown: do not mint a retry whose
                // publication would capture unrelated current authority.
                discarded.insert(*operation);
                stale_actor = true;
                continue;
            }
            let retry_peer = peer_edit && !moving.contains(&card);
            if retry_peer {
                let current = projected.entry(card).or_insert_with(|| current.clone());
                *pane = moved_presentation(before, pane, current);
                *before = current.clone();
                *current = pane.clone();
            } else if crate::workspace_model::views::updates_source(before, pane)
                && !can_retry_source_fields(before, current)
            {
                before.kind = current.kind.clone();
                pane.kind = current.kind.clone();
                before.pending_terminal_start = current.pending_terminal_start;
                pane.pending_terminal_start = current.pending_terminal_start;
                before.scope = current.scope.clone();
                pane.scope = current.scope.clone();
                stale_actor = true;
            }
            if before == pane {
                discarded.insert(*operation);
                continue;
            }
            let source_basis = self.shared_views.source_bases.remove(operation);
            self.shared_views.peer_presentation.remove(operation);
            *operation = uuid::Uuid::new_v4();
            if retry_peer {
                self.shared_views
                    .peer_presentation
                    .insert(*operation, PeerPresentation::Retargeted);
            }
            if let Some(source_basis) = source_basis {
                self.shared_views
                    .source_bases
                    .insert(*operation, source_basis);
            }
            *scope = owner.scope.clone();
            if let Change::UpdateTerminalSource { before, pane, .. } = change
                && !views::updates_source(before, pane)
            {
                *change = Change::Update {
                    before: before.clone(),
                    pane: pane.clone(),
                };
            }
            edits.push((
                ModelEdit::ChangeView {
                    scope: scope.clone(),
                    expected_revision: owner.revision,
                    operation: *operation,
                    change: change.clone(),
                },
                retry_peer,
            ));
        }
        self.shared_views
            .pending
            .retain(|(operation, _, _)| !discarded.contains(operation));
        self.shared_views
            .source_bases
            .retain(|operation, _| !discarded.contains(operation));
        self.shared_views
            .peer_presentation
            .retain(|operation, _| !discarded.contains(operation));
        for (edit, retry_peer) in edits {
            if retry_peer {
                self.publish_peer_presentation_retry(edit);
            } else {
                self.publish_model_edit(edit);
            }
        }
        if stale_actor {
            self.notices.record(TransientNotice::warning(
                Raised::Background,
                "Kept a pane as it was, because an update to it couldn't be checked",
            ));
        }
    }

    #[cfg(test)]
    /// A full canonical snapshot already supplies view authority. A seed is
    /// needed only when local migration could change that view, not as a
    /// per-client handshake. Keep exact membership and field equality here:
    /// omitted defaults/retained cards and uncommitted intentions must still
    /// take the ordinary migration path.
    pub(super) fn admit_existing_views_without_migration(&mut self) {
        self.admit_existing_views_in(None);
    }

    #[cfg(test)]
    pub(super) fn admit_existing_views_in(&mut self, selected: Option<&HashSet<Scope>>) {
        self.admit_existing_views_with_topology(selected, None);
    }

    pub(super) fn admit_existing_views_with_topology(
        &mut self,
        selected: Option<&HashSet<Scope>>,
        topology: Option<&ViewScopeTopology<'_>>,
    ) {
        if self.workspace_model.identity == crate::workspace_model::NO_REGISTRY {
            return;
        }
        let mut candidates = self
            .workspace_model
            .views
            .iter()
            .enumerate()
            .filter(|(_, view)| {
                selected.is_none_or(|selected| selected.contains(&view.scope))
                    && !self.shared_views.initialized.contains(&view.scope)
                    && !self.shared_views.seeding.contains(&view.scope)
                    && !self.shared_views.seed_failures.contains_key(&view.scope)
                    && !self.shared_views.blocked.contains(&view.scope)
                    && self
                        .shared_views
                        .baseline
                        .get(&view.scope)
                        .is_none_or(Vec::is_empty)
            })
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        if candidates.is_empty() {
            return;
        }
        let borrowed;
        let topology = if let Some(topology) = topology {
            topology
        } else {
            borrowed = self.borrowed_view_scope_topology();
            &borrowed
        };
        // Admission already has the canonical list of candidate scopes. Read
        // their local membership without building a publication for every
        // historical worktree or cloning the descriptors just to compare them.
        let open_cards = self
            .durable
            .cards
            .iter()
            .filter(|card| card.existence.is_open());
        let local = self.scope_members(self.classify_scope_cards(&topology.roots, open_cards));
        let visible_channels = self
            .durable
            .channels
            .iter()
            .filter(|channel| !self.project_ui.channel_is_parked(channel))
            .map(|channel| channel.id)
            .collect::<HashSet<_>>();
        let pending = self.listed_pending_terminal_starts();
        let mut pending_scopes = HashSet::new();
        for (_, source, change) in &self.shared_views.pending {
            pending_scopes.insert(source);
            if let Change::Transfer { destination, .. } = change {
                pending_scopes.insert(destination);
            }
        }
        let candidate_count = candidates.len();
        candidates.retain(|&index| {
            let view = &self.workspace_model.views[index];
            let scope = &view.scope;
            let discovered = match scope {
                Scope::Channel(id) => {
                    visible_channels.contains(id)
                        && !self.channel_ui.was_deleted(*id)
                        && !self.channel_ui.is_deleting(*id)
                }
                Scope::Worktree { repository, .. } => {
                    topology.authorities.contains_repository(repository)
                }
            };
            if !discovered || pending_scopes.contains(scope) {
                return false;
            }
            let members = local.get(scope).unwrap_or_default();
            if members.len() != view.panes.len() {
                return false;
            }
            let active = match scope {
                Scope::Channel(id) => self.durable.active_channel == Some(*id),
                Scope::Worktree { path, .. } => {
                    self.durable.active_channel.is_none()
                        && self.active_workspace.as_ref() == Some(path)
                }
            };
            // Matching saved descriptors do not establish that an active
            // strip already shows this scope. Preserve its current focus until
            // ordinary migration settles a still-transitioning presentation.
            if active
                && !members.is_empty()
                && !self
                    .workspace
                    .focused()
                    .is_some_and(|id| members.iter().any(|card| card.id == id))
            {
                return false;
            }
            let ordered;
            // Only the mounted channel can have a newer order than its saved
            // membership. An unrelated repository does not read that strip.
            let listed = if active
                && matches!(scope, Scope::Channel(_))
                && self.active_workspace.is_some()
                && let Some((_, order)) = self.active_channel_order()
            {
                let open = members
                    .iter()
                    .map(|&card| (card.id, card))
                    .collect::<HashMap<_, _>>();
                ordered = order
                    .iter()
                    .filter_map(|id| open.get(id).copied())
                    .collect::<Vec<_>>();
                if ordered.len() != members.len() {
                    return false;
                }
                ordered.as_slice()
            } else {
                members
            };
            listed.iter().zip(&view.panes).all(|(card, pane)| {
                self.local_pane(scope, card, |id| pending.contains(&id))
                    .is_some_and(|local| local.matches_for_admission(pane))
            })
        });
        let admitted = candidates.len();
        for index in candidates {
            let View { scope, panes, .. } = &self.workspace_model.views[index];
            self.shared_views.attached.extend(
                panes
                    .iter()
                    .filter(|pane| matches!(pane.kind, CardKind::Chat(_)))
                    .map(|pane| pane.id),
            );
            for pane in panes {
                self.chrome_ui.forgotten_titles.remove(&pane.id);
            }
            self.shared_views
                .baseline
                .insert(scope.clone(), panes.clone());
            self.shared_views.initialized.insert(scope.clone());
        }
        tracing::debug!(
            admitted,
            candidates = candidate_count,
            "Admitted existing workspace views without migration"
        );
    }

    #[cfg(test)]
    /// A repository load changes ownership boundaries, not registry authority.
    /// Follow pane ownership across local, baseline and canonical scopes so a
    /// discovered child root, transfer or rekeyed alias settles both ends.
    pub(super) fn repository_view_scopes(
        &self,
        repository: &Path,
        additional: &HashSet<Scope>,
    ) -> HashSet<Scope> {
        let topology = self.borrowed_view_scope_topology();
        self.repository_view_scopes_with_topology(&[repository], additional, &topology)
    }

    /// The scopes [`Self::repository_view_scopes`] selects for each of
    /// `repositories`, followed through ownership together.
    pub(super) fn repository_view_scopes_with_topology(
        &self,
        repositories: &[&Path],
        additional: &HashSet<Scope>,
        topology: &ViewScopeTopology<'_>,
    ) -> HashSet<Scope> {
        let discovery = self.discover_view_scopes_with(topology);
        let repositories = repositories.iter().copied().collect::<HashSet<_>>();
        let projects = self
            .sidebar_model
            .projects
            .iter()
            .filter(|project| repositories.contains(project.repository.as_path()))
            .map(|project| project.id)
            .collect::<HashSet<_>>();
        let channels = self
            .durable
            .channels
            .iter()
            .filter(|channel| projects.contains(&channel.project_id))
            .map(|channel| channel.id)
            .chain(
                self.workspace_model
                    .channels
                    .iter()
                    .filter(|channel| repositories.contains(channel.repository.as_path()))
                    .map(|channel| channel.id),
            )
            .collect::<HashSet<_>>();
        let belongs = |scope: &Scope| match scope {
            Scope::Worktree {
                repository: owner, ..
            } => repositories.contains(owner.as_path()),
            Scope::Channel(id) => channels.contains(id),
        };
        let mut selected = discovery
            .scopes
            .iter()
            .map(|scope| &**scope)
            .chain(self.workspace_model.views.iter().map(|view| &view.scope))
            .filter(|scope| belongs(scope))
            .cloned()
            .collect::<HashSet<_>>();
        let mut owners = HashMap::<CardId, HashSet<Scope>>::new();
        for channel in &self.durable.channels {
            for id in &channel.cards {
                owners
                    .entry(*id)
                    .or_default()
                    .insert(Scope::Channel(channel.id));
            }
        }
        // Only paths that hold a local pane can contribute an ownership
        // edge. Most discovered worktrees are empty historical views.
        let mut local_cards_by_path = HashMap::<&Path, Vec<CardId>>::new();
        for (card, path) in discovery.cards.worktree_cards {
            if shows_in_worktree(card) {
                local_cards_by_path.entry(path).or_default().push(card.id);
            }
        }
        for scope in discovery.scopes.iter().map(|scope| &**scope) {
            if let Scope::Worktree { path, .. } = scope
                && let Some(cards) = local_cards_by_path.get(path.as_path())
            {
                for id in cards {
                    owners.entry(*id).or_default().insert(scope.clone());
                }
            }
        }
        for (scope, panes) in &self.shared_views.baseline {
            for pane in panes {
                owners.entry(pane.id).or_default().insert(scope.clone());
            }
        }
        let owned = self
            .workspace_model
            .views
            .iter()
            .flat_map(|view| view.panes.iter().map(|pane| pane.id))
            .collect::<HashSet<_>>();
        let alias_candidates = unowned_aliases(self.durable.cards.iter(), &owned);
        for view in &self.workspace_model.views {
            for pane in &view.panes {
                owners
                    .entry(pane.id)
                    .or_default()
                    .insert(view.scope.clone());
                // A canonical rekey can retire an unowned local alias in a
                // different scope; its source baseline must settle too.
                for alias in projection_resource(&pane.kind)
                    .and_then(|resource| alias_candidates.get(&resource))
                    .into_iter()
                    .flatten()
                {
                    let aliases = owners.get(&alias.id).cloned().unwrap_or_default();
                    owners.entry(pane.id).or_default().extend(aliases);
                }
            }
        }
        for (_, scope, change) in &self.shared_views.pending {
            let entries = owners.entry(change.pane_id()).or_default();
            entries.insert(scope.clone());
            if let Change::Transfer { destination, .. } = change {
                entries.insert(destination.clone());
            }
        }
        selected.extend(additional.iter().cloned());
        let mut cards_by_scope = HashMap::<&Scope, Vec<CardId>>::new();
        for (id, scopes) in &owners {
            for scope in scopes {
                cards_by_scope.entry(scope).or_default().push(*id);
            }
        }
        let mut queued = selected.iter().cloned().collect::<VecDeque<_>>();
        let mut visited = HashSet::new();
        while let Some(scope) = queued.pop_front() {
            for id in cards_by_scope.get(&scope).into_iter().flatten() {
                if !visited.insert(*id) {
                    continue;
                }
                for owner in &owners[id] {
                    if selected.insert(owner.clone()) {
                        queued.push_back(owner.clone());
                    }
                }
            }
        }
        selected
    }
}

/// Whether a view's pane `held` still holds the terminal or conversation the
/// card `closed` did when it closed.
fn holds_what_closed(closed: &CardKind, held: &CardKind) -> bool {
    views::same_resource(closed, held) || !matches!(held, CardKind::Terminal(_) | CardKind::Chat(_))
}
