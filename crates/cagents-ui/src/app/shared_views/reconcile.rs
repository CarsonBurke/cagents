//! Shared-view reconciliation, workspace reopening attachment, and alias layout publication.

use super::*;

/// The name a person gave a pane of this window's own, for the shared pane
/// that takes its place.
#[derive(Clone)]
pub(super) struct CarriedName {
    card: CardId,
    name: String,
}

impl Cagents {
    pub(in crate::app) fn reconcile_shared_views(&mut self) -> Task<Message> {
        let _timing = Pass::start(
            "all",
            self.durable.cards.len(),
            self.workspace_model.views.len(),
        );
        let projected = self.reconcile_shared_views_in(None);
        // Acknowledging a move releases the blocker before projecting its
        // destination. Cleanup must use membership after that projection.
        match self.resume_project_channel_deletions() {
            Some(resumed) => Task::batch([projected, resumed]),
            None => projected,
        }
    }

    /// Called only after the presentation-only proof has established unchanged
    /// global ownership, settled local membership and no admission obligations.
    pub(in crate::app) fn reconcile_shared_presentation(
        &mut self,
        scopes: &[Scope],
    ) -> Task<Message> {
        // Channel membership is an explicit local row. Worktree membership is
        // still derived from root discovery and requires the complete pass.
        if scopes
            .iter()
            .any(|scope| !matches!(scope, Scope::Channel(_)))
        {
            return self.reconcile_shared_views();
        }
        let _timing = Pass::start(
            "presentation",
            self.durable.cards.len(),
            self.workspace_model.views.len(),
        );
        self.reconcile_shared_views_with(ViewProjection::Selected(scopes), None)
    }

    #[cfg(test)]
    pub(in crate::app) fn reconcile_shared_views_for_repository(
        &mut self,
        repository: &Path,
        adopted: &HashSet<Scope>,
    ) -> Task<Message> {
        self.reconcile_shared_views_for_repositories(&[repository], adopted)
    }

    /// One structural pass over the scopes of every repository in
    /// `repositories`, as each would select alone.
    pub(in crate::app) fn reconcile_shared_views_for_repositories(
        &mut self,
        repositories: &[&Path],
        adopted: &HashSet<Scope>,
    ) -> Task<Message> {
        let _timing = Pass::start(
            "structural",
            self.durable.cards.len(),
            self.workspace_model.views.len(),
        );
        self.reconcile_shared_views_in(Some((repositories, adopted)))
    }

    pub(super) fn reconcile_shared_views_in(
        &mut self,
        repository: Option<(&[&Path], &HashSet<Scope>)>,
    ) -> Task<Message> {
        if let Some(admission) = self.workspace_write_admission() {
            self.resume_deferred_view_publications(&admission);
            self.publish_unpublished_local_chats();
        }
        #[cfg(test)]
        self.shared_views
            .structural_pass_count
            .set(self.shared_views.structural_pass_count.get() + 1);
        // Roots and repository authority stay fixed for this whole pass, so
        // admission, alias repair, projection and release share one index.
        // The one discovery keeps, built again only when the projects or
        // the known roots changed; the save after this pass refreshes the same.
        let mut phase = WorkspaceProjectionTiming::new(true);
        let kept = self.kept_view_topology();
        let topology = kept.scope_topology();
        phase.mark("shared_topology");
        let selected = repository.map(|(repository, adopted)| {
            self.repository_view_scopes_with_topology(repository, adopted, &topology)
        });
        let projected = self.reconcile_shared_views_with(
            selected
                .as_ref()
                .map_or(ViewProjection::All, ViewProjection::Structural),
            Some(&topology),
        );
        match self.settle_moves_awaiting_channel() {
            Some(moved) => Task::batch([projected, moved]),
            None => projected,
        }
    }

    pub(super) fn resume_deferred_view_publications(
        &mut self,
        admission: &super::super::workspace_model_sync::WorkspaceWriteAdmission,
    ) {
        let conflicts = std::mem::take(&mut self.shared_views.deferred_view_conflicts);
        let settle = |app: &mut Self, follows_transfer| {
            for conflict in conflicts
                .iter()
                .filter(|conflict| conflict.follows_transfer == follows_transfer)
            {
                app.settle_conflicting_view_change(
                    &conflict.scope,
                    conflict.operation,
                    &conflict.change,
                    &conflict.error,
                );
            }
        };
        settle(self, false);
        // A watcher snapshot can announce the destination before the explicit
        // transfer response arrives. Rebase before selecting either owner.
        self.retarget_transferred_pane_updates(None);
        settle(self, true);
        let receipts = std::mem::take(&mut self.shared_views.deferred_transfer_receipts);
        if !receipts.is_empty() {
            self.shared_views
                .peer_presentation
                .retain(|id, _| !receipts.contains(id));
            self.shared_views
                .pending
                .retain(|(id, _, _)| !receipts.contains(id));
            self.shared_views
                .source_bases
                .retain(|id, _| !receipts.contains(id));
        }
        for scope in std::mem::take(&mut self.shared_views.deferred_seed_publications) {
            self.publish_deferred_seed_changes(admission, scope);
        }
    }

    pub(in crate::app) fn set_workspace_reopening(&mut self, status: Option<WorkspaceReopening>) {
        if self.shared_views.reopening != status {
            self.shared_views.reopening = status;
            self.shared_views.reopening_chats.clear();
            self.forget_reopening_chat_starts();
            // Reopening holds workspace writes, so pause/reset the view-unready
            // timer and clear any cached settled publication so ending reopening
            // immediately runs publish_reconciled_views().
            self.startup_gate.reset_views_unready();
            self.shared_views.settled_publication = None;
        }
    }

    pub(in crate::app) fn reopening_chat_scope(
        &self,
        card: CardId,
        source: &crate::chat::Session,
    ) -> Option<&Scope> {
        let proof = self.shared_views.reopening.as_ref()?.proof()?;
        if self.durable.workspace_model_identity != Some(self.workspace_model.identity)
            || !source.native_continuity.is_retained_actor()
            || !source.has_valid_native_continuity()
            || source
                .launch
                .session_id
                .as_ref()
                .is_none_or(String::is_empty)
            || source.proof.as_ref().is_none_or(|old| {
                !old.is_complete() || old == proof || old.boot_id != proof.boot_id
            })
            || !self
                .startup_gate
                .initial_panes
                .existing_only(card, source.id)
            || self.durable.pending_chat_admissions.get(&card) != Some(source)
            || !self.shared_views.attached.contains(&card)
            || self.durable.local_only_cards.contains(&card)
            || self.shared_views.quarantined.contains(&card)
            || self.shared_views.closed.contains(&card)
            || self.pane_close_owned(card)
            || self.pane_transfer_pending(card)
            || self
                .shared_views
                .pending
                .iter()
                .any(|(_, _, change)| change.pane_id() == card)
            || !self.card_state(card).is_some_and(|state| {
                state.existence.is_open()
                    && matches!(&state.kind, CardKind::Chat(local) if local == source)
            })
        {
            return None;
        }
        let mut listed = self.workspace_model.views.iter().flat_map(|view| {
            view.panes
                .iter()
                .filter(move |pane| pane.id == card)
                .map(move |pane| (view, pane))
        });
        let (view, pane) = listed.next()?;
        if listed.next().is_some()
            || view.retired.contains(&card)
            || !matches!(&pane.kind, CardKind::Chat(canonical) if canonical == source)
            || pane.scope.as_ref() != self.durable.card_scopes.get(&card)
            || self.shared_views.blocked.contains(&view.scope)
            || self.shared_views.seed_failures.contains_key(&view.scope)
            || matches!(&view.scope, Scope::Channel(id)
                if self.channel_ui.is_deleting(*id) || self.channel_ui.was_deleted(*id))
        {
            return None;
        }
        let topology = self.borrowed_view_scope_topology();
        (self
            .local_scopes_listing_with_topology(card, &topology)
            .as_slice()
            == std::slice::from_ref(&view.scope))
        .then_some(&view.scope)
    }

    pub(in crate::app) fn reopening_chat_retry(
        &self,
        card: CardId,
    ) -> Option<(
        &crate::chat::Session,
        &Scope,
        &crate::model::HostSessionProof,
    )> {
        if !self.shared_views.reopening_chats.contains(&card)
            || !self.chat_awaiting_admission(card)
            || self.chat_start_pending(card)
            || self.holds_reopen(card)
            || self.chat_retry_blocked(card)
            || self.deleting_card_reason(card).is_some()
        {
            return None;
        }
        let source = self.durable.pending_chat_admissions.get(&card)?;
        let scope = self.reopening_chat_scope(card, source)?;
        let proof = self.shared_views.reopening.as_ref()?.proof()?;
        Some((source, scope, proof))
    }

    pub(super) fn attach_reopening_chats(&mut self) -> Task<Message> {
        let Some(proof) = self
            .shared_views
            .reopening
            .as_ref()
            .and_then(WorkspaceReopening::proof)
        else {
            return Task::none();
        };
        let candidates = self
            .durable
            .pending_chat_admissions
            .iter()
            .filter_map(|(&card, source)| {
                if self.shared_views.reopening_chats.contains(&card)
                    || !self.chat_awaiting_admission(card)
                    || self.chat_start_pending(card)
                {
                    return None;
                }
                let scope = self.reopening_chat_scope(card, source)?;
                Some((card, source.clone(), scope.clone(), proof.clone()))
            })
            .collect::<Vec<_>>();
        Task::batch(
            candidates
                .into_iter()
                .map(|(card, source, scope, proof)| {
                    self.shared_views.reopening_chats.insert(card);
                    self.attach_reopening_chat(card, source, scope, proof)
                })
                .collect::<Vec<_>>(),
        )
    }

    /// A structural pass reads roots and authority from its caller's
    /// `topology`; a presentation-only pass needs none.
    pub(super) fn reconcile_shared_views_with(
        &mut self,
        projection: ViewProjection<'_>,
        topology: Option<&ViewScopeTopology<'_>>,
    ) -> Task<Message> {
        self.validate_reopening_chat_panes();
        // Capture before alias or canonical removal can detach a pane. All
        // views in this snapshot share one final camera/visibility projection.
        let front = self.workspace.focused();
        let viewport = self.workspace.capture_viewport_anchor();
        let presentation = matches!(projection, ViewProjection::Selected(_));
        debug_assert_eq!(
            topology.is_none(),
            presentation,
            "only a structural pass shares its caller's topology"
        );
        let selected = match projection {
            ViewProjection::Structural(scopes) => Some(scopes),
            _ => None,
        };
        // Both startup admission and projection use raw registry membership.
        // Withdraw hidden automation panes before trying to seed local cards
        // into a scope the daemon already says does not hold them.
        let listed = self.registry_listed_panes();
        if !presentation {
            self.detach_hidden_automation_panes(selected, &listed);
        }
        // A selected pass reports its own stages; a structural pass reports
        // finer ones, since it is the one every changing edge pays.
        let mut phase = WorkspaceProjectionTiming::new(true);
        let stage = |selected: &'static str, structural: &'static str| {
            if presentation { selected } else { structural }
        };
        if !presentation {
            {
                let _admission = measure(Stage::Admission);
                self.shared_views.prune_restoration_requests(&self.durable);
                self.admit_existing_views_with_topology(selected, topology);
            }
            phase.mark("shared_admit");
            // A delayed tombstone must not borrow a newer local actor's identity.
            // Record only raw authoritative panes, never the pending overlay below.
            let local_cards = self
                .durable
                .cards
                .iter()
                .filter(|card| card.existence.is_open())
                .map(|card| card.id)
                .collect::<HashSet<_>>();
            self.shared_views
                .observed_chats
                .retain(|id, _| local_cards.contains(id));
            self.shared_views
                .closed_chats
                .retain(|id, _| local_cards.contains(id));
            let mut seen = HashSet::new();
            let mut ambiguous = HashSet::new();
            for pane in self
                .workspace_model
                .views
                .iter()
                .flat_map(|view| &view.panes)
                .filter(|pane| local_cards.contains(&pane.id))
            {
                if !seen.insert(pane.id) {
                    ambiguous.insert(pane.id);
                }
                if let CardKind::Chat(session) = &pane.kind {
                    if self.shared_views.observed_chats.get(&pane.id) != Some(session) {
                        self.shared_views
                            .observed_chats
                            .insert(pane.id, session.clone());
                    }
                } else {
                    self.shared_views.observed_chats.remove(&pane.id);
                }
            }
            for id in ambiguous {
                self.shared_views.observed_chats.remove(&id);
            }
            phase.mark("shared_observe");
        } else if let ViewProjection::Selected(scopes) = projection {
            // Preserve the same raw source evidence the complete pass records
            // for a future close, without scanning unrelated local history.
            for pane in self
                .workspace_model
                .views
                .iter()
                .filter(|view| scopes.contains(&view.scope))
                .flat_map(|view| &view.panes)
            {
                if let CardKind::Chat(session) = &pane.kind {
                    self.shared_views
                        .observed_chats
                        .insert(pane.id, session.clone());
                } else {
                    self.shared_views.observed_chats.remove(&pane.id);
                }
            }
        }
        self.shared_views.applying = true;
        let mut tasks = Vec::new();
        if !presentation {
            tasks.push(self.attach_reopening_chats());
        }
        // The first authoritative snapshot of an original scope still belongs
        // to startup even if the gate already reported incomplete recovery.
        // Capture before optimistic edits or alias projection add local panes.
        // A selected pass changed only its scopes; the rest were seen before.
        // Keep the first complete pass for a changed view revision live. A
        // later complete pass at that revision can warm the canonical rows.
        let canonical_rows = (matches!(projection, ViewProjection::All)
            && self
                .shared_views
                .projection_view_facts
                .observe_revision(self.workspace_model.views_revision()))
        .then(|| self.workspace_model.views.len());
        let mut views = match projection {
            ViewProjection::All | ViewProjection::Structural(_) => {
                self.workspace_model.views.clone()
            }
            ViewProjection::Selected(scopes) => self
                .workspace_model
                .views
                .iter()
                .filter(|view| scopes.contains(&view.scope))
                .cloned()
                .collect(),
        };
        // A scoped read can reach the destination before the source edge.
        // Its proof suppresses only that older copy of the same card.
        let mut predecessors = HashMap::new();
        for view in &self.workspace_model.views {
            for source in &view.chat_pane_successions {
                predecessors
                    .entry((source.pane, source.previous))
                    .and_modify(|held| *held = u64::max(*held, view.revision))
                    .or_insert(view.revision);
            }
        }
        if !predecessors.is_empty() {
            for view in &mut views {
                view.panes.retain(|pane| {
                    !matches!(&pane.kind, CardKind::Chat(chat)
                        if predecessors.get(&(pane.id, chat.id)).is_some_and(|proof| *proof > view.revision))
                });
            }
        }
        self.startup_gate
            .initial_panes
            .observe_initial_views(&views, &self.durable.cards);
        if let Some(topology) = topology {
            self.refresh_held_editor_placements(&views, topology);
        }
        for (_, source, change) in &self.shared_views.pending {
            if let Change::Transfer {
                id,
                destination,
                before,
            } = change
            {
                if !views.iter().any(|view| &view.scope == destination) {
                    views.push(View::empty(destination.clone()));
                }
                let _ = views::transfer(&mut views, source, *id, destination, *before);
            }
        }
        // Snapshot each scope's ordered overlay once. Projection below mutates
        // local state, so this pass owns its changes rather than borrowing the
        // pending queue across those mutations.
        let refused: HashSet<_> = self
            .shared_views
            .deferred_view_conflicts
            .iter()
            .map(|conflict| conflict.operation)
            .collect();
        let mut pending_by_scope = HashMap::<Scope, Vec<Change>>::new();
        for (operation, scope, change) in &self.shared_views.pending {
            if !matches!(change, Change::Transfer { .. })
                && !self.is_pending_fresh_chat_edit(change.pane_id(), *operation)
                && !refused.contains(operation)
                && !self
                    .shared_views
                    .deferred_transfer_receipts
                    .contains(operation)
            {
                pending_by_scope
                    .entry(scope.clone())
                    .or_default()
                    .push(change.clone());
            }
        }
        // Each pending edit is overlaid exactly once. One that no longer fits
        // the observed view, such as a Close of a pane its agent has already
        // retired, is left out: the registry answers every pending edit, and
        // that answer is what the person is told about if anything was lost.
        for view in &mut views {
            for change in pending_by_scope.get(&view.scope).into_iter().flatten() {
                if let Err(error) = view.apply(change) {
                    tracing::debug!(scope = ?view.scope, %error, "a pending pane edit no longer fits the observed view");
                }
            }
        }
        if !presentation {
            phase.mark("shared_overlay");
        }
        // A scoped read or a deferred receipt may prove a close beyond the
        // snapshot that supplied a descriptor. Exact closed identity wins over
        // both that older descriptor and a pending local insertion overlay.
        // So does this window's own close: a card it closed stays closed
        // under its identity, whatever a view still lists. Storage holds its
        // tombstone and would refuse it reopened (#2093, #2444). A chat a save
        // only left out isn't closed here.
        self.index_cards();
        for view in &mut views {
            let closed: Vec<_> = view
                .panes
                .iter()
                .filter(|pane| {
                    self.shared_views.closed.contains(&pane.id)
                        || self.closed_here_for(pane.id, &pane.kind)
                })
                .map(|pane| pane.id)
                .collect();
            if closed.is_empty() {
                continue;
            }
            view.panes.retain(|pane| !closed.contains(&pane.id));
            for id in closed {
                if !view.retired.contains(&id) {
                    view.retired.push(id);
                }
            }
        }
        let mut owned = if !presentation {
            views
                .iter()
                .flat_map(|view| view.panes.iter().map(|pane| pane.id))
                .collect::<HashSet<_>>()
        } else {
            self.workspace_model
                .views
                .iter()
                .flat_map(|view| view.panes.iter().map(|pane| pane.id))
                .collect::<HashSet<_>>()
        };
        // Panes that took over what another pane of their chat left unsent.
        let mut took_unsent = Vec::new();
        // A view read on its own can show where a pane went before the edit
        // that took it out of the view it left. Shown in both, the pane would
        // be published as moving back.
        if !presentation && views.iter().map(|view| view.panes.len()).sum::<usize>() > owned.len() {
            self.keep_newest_placements(&mut views);
        }
        if let Some(topology) = topology {
            let adoptions = self.prepare_shared_aliases_in(
                &views,
                &owned,
                selected,
                topology,
                &mut took_unsent,
            );
            self.publish_adopted_seed_layouts(&mut views, &mut owned, selected, &adoptions);
            // A seed's layout already carries its panes' names.
            self.publish_carried_names(&mut views);
        }
        if !presentation {
            phase.mark("shared_aliases");
        }
        // Root discovery is immutable during this projection, so index it once
        // over owned paths that outlive each mutable view update. Keep only
        // owned card paths too, and refresh the panes each view changes before
        // visiting the next one.
        let unindexed;
        let roots = match topology {
            Some(topology) => &topology.roots,
            None => {
                unindexed = worktree_ui::WorktreeRoots::new(std::iter::empty());
                &unindexed
            }
        };
        let mut local_worktrees = CardWorktrees::new(canonical_rows.is_some());
        if !presentation {
            for card in self
                .durable
                .cards
                .iter()
                .filter(|card| card.existence.is_open())
            {
                if let Some(path) = self.unchanneled_card_worktree_indexed(card, roots) {
                    local_worktrees.insert(card.id, path);
                }
            }
        }
        phase.mark(stage("selected_prepare", "shared_worktrees"));
        let projection_timing = measure(Stage::Projection);
        // A full overlay leaves existing views in canonical order. A pending
        // transfer can append a scope, which uses the live checks.
        let mut facts = canonical_rows.map(|count| {
            let mut facts = std::mem::take(&mut self.shared_views.projection_view_facts);
            facts.begin(count, &self.shared_views.initialized, &local_worktrees);
            facts
        });
        let mut projected_scopes = Vec::new();
        for (view_index, view) in views.into_iter().enumerate() {
            if selected.is_some_and(|selected| !selected.contains(&view.scope)) {
                continue;
            }
            if self.shared_views.blocked.contains(&view.scope) {
                continue;
            }
            let initialized = &self.shared_views.initialized;
            let initialized = match &mut facts {
                Some(facts) => facts.initialized(view_index, &view.scope, initialized),
                None => initialized.contains(&view.scope),
            };
            if !initialized
                || self.shared_views.seeding.contains(&view.scope)
                // The seed has settled. Keep its local differences until
                // writable reconciliation can publish them against the view.
                || self.shared_views.deferred_seed_publications.contains(&view.scope)
                || self.shared_views.seed_failures.contains_key(&view.scope)
            {
                continue;
            }
            let current = match &view.scope {
                Scope::Channel(_) => self.local_view_cards(&view.scope),
                Scope::Worktree { path, .. } => {
                    let occupied = match &mut facts {
                        Some(facts) => facts.occupied(view_index, path, &local_worktrees),
                        None => local_worktrees.holds(path),
                    };
                    // Most views are historical: no card resolves to them.
                    if occupied {
                        self.worktree_strip_cards(&local_worktrees, path)
                    } else {
                        Vec::new()
                    }
                }
            };
            #[cfg(test)]
            self.shared_views
                .view_projection_count
                .set(self.shared_views.view_projection_count.get() + 1);
            // A historical worktree view, with no pane listed and no card
            // resolving to it, projects nothing unless it is the active strip.
            let historical = match &view.scope {
                Scope::Worktree { path, .. } => {
                    current.is_empty()
                        && view.panes.is_empty()
                        && !(self.durable.active_channel.is_none()
                            && self.active_workspace.as_ref() == Some(path))
                }
                Scope::Channel(_) => false,
            };
            if historical {
                projected_scopes.push(view.scope);
                continue;
            }
            tasks.push(self.project_shared_view_with_cards(&view, &owned, &listed, current));
            if !view.panes.is_empty() {
                for pane in &view.panes {
                    if let Some(path) = self
                        .card_state(pane.id)
                        .and_then(|card| self.unchanneled_card_worktree_indexed(card, roots))
                    {
                        local_worktrees.insert(pane.id, path);
                    } else {
                        local_worktrees.remove(pane.id);
                    }
                }
            }
            projected_scopes.push(view.scope);
        }
        if let Some(facts) = facts {
            self.shared_views.projection_view_facts = facts;
        }
        drop(projection_timing);
        if !presentation {
            phase.mark("shared_project");
        }
        // Projecting a view can put a pane back to connecting, and one that
        // connects asks by itself, so only now is it known which are to ask.
        for card in took_unsent {
            tasks.push(self.ask_moved_unconfirmed(card));
        }
        tasks.push(self.finish_shared_viewport_projection(front, viewport));
        phase.mark(stage("selected_project", "shared_viewport"));
        self.shared_views.applying = false;
        // Capture after the active strip snapshot, then share this immutable
        // pass between settled baselines and publication. Uninitialized scopes
        // and local/default intentions still use the ordinary publisher.
        // Held reported titles stay held: publishing them on every view
        // acknowledgment would publish each title again as its own echo.
        let save_timing = measure(Stage::Save);
        let _ = self.save_projected_workspace_with_durability(
            presentation,
            crate::session::WriteDurability::Reconstructible,
            |app, _| {
            let revision =
                matches!(projection, ViewProjection::All).then(|| app.view_topology_revision());
            if revision.is_some_and(|revision| app.reconciled_publication_still_holds(revision)) {
                tracing::debug!(target: "cagents::workspace_pipeline", stage = "publish_reconciled_unchanged",
                    "Reused a settled reconciled shared-view publication");
                return;
            }
            // A complete pass discovers through what the last pass kept and
            // settles the scopes whose panes it left unchanged, rather than
            // copying and comparing every scope's panes again.
            let projected = match (projection, topology) {
                (ViewProjection::All, Some(_)) => app.kept_local_views(),
                (ViewProjection::Structural(scopes), Some(topology)) => {
                    app.local_views_with_topology(Some(scopes), topology)
                }
                _ => app.local_views_for(projection),
            };
            let settled = app.publish_reconciled_views(projected, projection, projected_scopes);
            if let Some(revision) = revision {
                app.shared_views.settled_publication = (settled
                    && app.can_reuse_reconciled_publication())
                .then(|| settled_publication::Inputs::capture(app, revision).reconciled());
            }
        });
        drop(save_timing);
        phase.mark(stage("selected_save", "shared_save"));
        tasks.push(self.run_deferred_default_pane());
        // A closed pane a view brought back after its conversation stopped
        // goes again, now that the views it is removed from are settled.
        tasks.push(self.remove_returned_chats());
        // A closed pane a view put back while its conversation stops stays
        // out of sight, now that the strip holds it.
        tasks.push(self.hide_returned_closes());
        // Presentation-only projection preserves every notification attribution
        // input: source, membership, ownership, placement and project identity.
        // Journal snapshots attribute their own new evidence independently.
        if !presentation {
            phase.mark("shared_deferred");
            self.reproject_notification_unread();
            self.reproject_automation_requests();
            phase.mark("shared_unread");
        }
        tasks.push(self.release_held_terminals_with_topology(topology));
        phase.mark(stage("selected_terminals", "shared_terminals"));
        // Every change to a scope's admission (a seed receipt or refusal, or
        // the blocked set rebuilt above) is followed by this pass, after the
        // pane's Insert was queued above.
        tasks.push(self.release_admitted_first_sends());
        phase.mark(stage("selected_first_sends", "shared_first_sends"));
        // Restored shared panes queued for an attach wait for the registry.
        tasks.push(self.attach_next_restored_agent());
        phase.mark(stage("selected_postlude", "shared_postlude"));
        Task::batch(tasks)
    }

    /// Leaves a pane that several `views` list only in the newest, when that
    /// one was read after the last complete model. Every view's revision comes
    /// from the registry's one clock.
    fn keep_newest_placements(&self, views: &mut [View]) {
        let mut newest = HashMap::new();
        for view in views
            .iter()
            .filter(|view| self.shared_views.view_sequences.contains_key(&view.scope))
        {
            for pane in &view.panes {
                newest
                    .entry(pane.id)
                    .and_modify(|held| *held = u64::max(*held, view.revision))
                    .or_insert(view.revision);
            }
        }
        for view in views {
            view.panes.retain(|pane| {
                newest
                    .get(&pane.id)
                    .is_none_or(|held| *held <= view.revision)
            });
        }
    }

    #[cfg(test)]
    pub(super) fn prepare_shared_aliases(&mut self, views: &[View], owned: &HashSet<CardId>) {
        let kept = self.kept_view_topology();
        let _ = self.prepare_shared_aliases_in(
            views,
            owned,
            None,
            &kept.scope_topology(),
            &mut Vec::new(),
        );
        // Outside a reconciliation, no projection follows to take the
        // detached aliases out of the strip.
        self.remove_detached_from_strip();
    }

    /// Adds each pane that takes over an alias's unsent text and messages to
    /// `took_unsent`.
    pub(super) fn prepare_shared_aliases_in(
        &mut self,
        views: &[View],
        owned: &HashSet<CardId>,
        selected: Option<&HashSet<Scope>>,
        topology: &ViewScopeTopology<'_>,
        took_unsent: &mut Vec<CardId>,
    ) -> HashMap<Scope, HashMap<CardId, CardId>> {
        self.shared_views.reset_blocked_scopes();
        let display_index = views::ManagedDisplayIndex::new(&self.workspace_model);
        let fenced_before = std::mem::replace(
            &mut self.shared_views.quarantined,
            quarantined_managed_panes(&self.workspace_model, views, &display_index),
        );
        let mut attention_owners: HashMap<_, usize> = HashMap::new();
        for pane in views.iter().flat_map(|view| &view.panes) {
            if let Some(resource) = attention_resource(&pane.kind) {
                *attention_owners.entry(resource).or_default() += 1;
            }
        }
        // Decide which whole views can project before retiring any local alias.
        // Otherwise a later blocked pane could leave an earlier adoption without
        // the canonical descriptor required by its persistence checkpoint.
        let alias_candidates = unowned_aliases(self.durable.cards.iter(), owned);
        let mut adoptions = Vec::new();
        // Panes that already take one alias's draft this pass: a second
        // alias's text must not replace it.
        let mut drafted = HashSet::new();
        for view in views {
            for shared in &view.panes {
                let aliases = projection_resource(&shared.kind)
                    .and_then(|resource| alias_candidates.get(&resource))
                    .into_iter()
                    .flatten()
                    .map(|card| card.id)
                    .collect::<Vec<_>>();
                if self.shared_views.quarantined.contains(&shared.id) {
                    // A fenced canonical pane cannot replace its local alias.
                    self.shared_views.quarantined.extend(aliases);
                    continue;
                }
                for alias in aliases {
                    // A kept copy of a draft is this window's own and is never
                    // admitted, so nothing waits on it and it holds nothing back.
                    let copy = self.is_retained_chat_copy(alias);
                    let ready = self.shared_views.initialized.contains(&view.scope)
                        && !self.shared_views.seeding.contains(&view.scope)
                        && !self
                            .shared_views
                            .deferred_seed_publications
                            .contains(&view.scope)
                        && self.view_scope_open_here(&view.scope);
                    if !ready {
                        if copy {
                            continue;
                        }
                        for scope in self.local_scopes_listing_with_topology(alias, topology) {
                            if scope != view.scope {
                                self.shared_views
                                    .block_scope(scope, ScopeBlocker::View(view.scope.clone()));
                            }
                        }
                        continue;
                    }
                    let taken = drafted.contains(&shared.id);
                    let resolution = self.alias_resolution(alias, shared, copy, taken);
                    if resolution == AliasResolution::MoveDraft {
                        drafted.insert(shared.id);
                    }
                    match resolution {
                        AliasResolution::Adopt | AliasResolution::MoveDraft => {
                            if selected.is_none_or(|selected| selected.contains(&view.scope)) {
                                adoptions.push((
                                    view.scope.clone(),
                                    alias,
                                    shared.clone(),
                                    resolution == AliasResolution::MoveDraft,
                                ));
                            }
                        }
                        // The copy stays beside the pane, saying what it is,
                        // until the reader closes it.
                        AliasResolution::Keep => {}
                        AliasResolution::Fence => {
                            // Only this alias stays as it is; the view's
                            // other panes, its canonical one included, go on.
                            self.shared_views.quarantined.insert(alias);
                            if !fenced_before.contains(&alias) {
                                let pane = self.alias_name(alias);
                                self.status = Some(TransientNotice::warning(
                                    Raised::Background,
                                    format!(
                                        "{pane} is open twice, and both panes have unsent text. cagents kept the older one as a copy: copy what you need from it, then close it."
                                    ),
                                ));
                            }
                        }
                        AliasResolution::Block => {
                            // Projecting the view would attach what the alias
                            // still runs to a second pane beside it, so the
                            // whole view waits for it.
                            let blocker = ScopeBlocker::Pane {
                                alias,
                                shared: shared.id,
                                taken,
                            };
                            self.shared_views
                                .block_scope(view.scope.clone(), blocker.clone());
                            for scope in self.local_scopes_listing_with_topology(alias, topology) {
                                self.shared_views.block_scope(scope, blocker.clone());
                            }
                            let pane = self.alias_name(alias);
                            self.status = Some(TransientNotice::warning(
                                Raised::Background,
                                format!(
                                    "{pane} was replaced in another window, and holds back the panes beside it. Send or discard what you wrote there, and they open."
                                ),
                            ));
                        }
                    }
                }
            }
        }
        let mut adopted_for_layout = HashMap::<Scope, HashMap<CardId, CardId>>::new();
        for (scope, alias, shared, move_draft) in adoptions {
            if self.shared_views.blocked.contains(&scope) {
                continue;
            }
            if move_draft {
                if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&shared.id) {
                    runtime.restore_unsent_after_recall();
                }
                self.move_unsent_chat(alias, shared.id);
                took_unsent.push(shared.id);
            }
            if let CardKind::Terminal(session) = &shared.kind {
                if !self.rekey_shared_terminal_draft(alias, shared.id) {
                    continue;
                }
                if shared.user_title.is_none()
                    && let Some(name) = self.chrome_ui.user_titles.get(&alias)
                {
                    self.shared_views.carried_names.push(CarriedName {
                        card: shared.id,
                        name: name.clone(),
                    });
                }
                self.shared_views
                    .adoptions
                    .push(crate::persistence::TerminalPaneAdoption {
                        alias,
                        canonical: shared.id,
                        terminal: session.id,
                    });
            }
            // ID equality alone is not a conversation proof. Preserve unread
            // only for the exact logical/native source being rekeyed; a
            // replacement process/thread must not inherit an old actor's read
            // state. Runtime activity awaits its own fresh observation.
            if attention_resource(&shared.kind)
                .is_some_and(|resource| attention_owners.get(&resource) == Some(&1))
                && self
                    .card_state(alias)
                    .is_some_and(|card| same_attention_update_source(&card.kind, &shared.kind))
            {
                self.sidebar_state.transfer_card_update(alias, shared.id);
            }
            if matches!(shared.kind, CardKind::Chat(_)) {
                self.refresh_adopted_chat_prompts(alias, shared.id);
                self.carry_draft_model(alias, shared.id);
                self.forget_adopted_chat_alias(alias);
            }
            self.replace_slot_pane(alias, shared.id);
            self.detach_shared_pane(alias);
            self.remove_shared_channel_member(alias);
            if self.shared_views.seeded_alias_layouts.contains_key(&scope) {
                adopted_for_layout
                    .entry(scope)
                    .or_default()
                    .insert(alias, shared.id);
            }
        }
        adopted_for_layout
    }

    /// Gives shared panes the names a person gave this window's own panes for
    /// the same terminals, which they took the place of.
    fn publish_carried_names(&mut self, views: &mut [View]) {
        if self.shared_views.carried_names.is_empty() {
            return;
        }
        let Some(admission) = self.workspace_write_admission() else {
            return;
        };
        for carried in std::mem::take(&mut self.shared_views.carried_names) {
            // By its pane, which may have moved on while writes were held.
            let shows = |view: &View| view.panes.iter().any(|pane| pane.id == carried.card);
            let Some(view) = views.iter_mut().find(|view| shows(view)) else {
                // This pass may leave its view out.
                if self.workspace_model.views.iter().any(shows) {
                    self.shared_views.carried_names.push(carried);
                }
                continue;
            };
            let CarriedName { card, name } = carried;
            let scope = view.scope.clone();
            let revision = view.revision;
            let Some(pane) = view
                .panes
                .iter_mut()
                .find(|pane| pane.id == card && pane.user_title.is_none())
            else {
                continue;
            };
            let before = pane.clone();
            pane.user_title = Some(name);
            let change = Change::Update {
                before,
                pane: pane.clone(),
            };
            let _ = self.enqueue_view_change(&admission, &scope, revision, change);
        }
    }

    pub(super) fn publish_adopted_seed_layouts(
        &mut self,
        views: &mut [View],
        owned: &mut HashSet<CardId>,
        selected: Option<&HashSet<Scope>>,
        adoptions: &HashMap<Scope, HashMap<CardId, CardId>>,
    ) {
        if self.shared_views.seeded_alias_layouts.is_empty() {
            return;
        }
        let Some(admission) = self.workspace_write_admission() else {
            return;
        };
        for view in views {
            if selected.is_some_and(|scopes| !scopes.contains(&view.scope)) {
                continue;
            }
            let Some(layout) = self.shared_views.seeded_alias_layouts.remove(&view.scope) else {
                continue;
            };
            for change in &layout.changes {
                let Some(change) =
                    layout.canonical_change(change, view, adoptions.get(&view.scope))
                else {
                    continue;
                };
                let mut projected = view.clone();
                let Ok(changed) = projected.apply(&change) else {
                    continue;
                };
                // Even an insertion already reflected by the view needs its
                // ordinary receipt to settle a pending creation or default.
                if !changed
                    && !matches!(change, Change::Insert { .. } | Change::InsertIfEmpty { .. })
                {
                    continue;
                }
                let inserted = match &change {
                    Change::Insert { pane, .. } | Change::InsertIfEmpty { pane } if changed => {
                        Some(pane.id)
                    }
                    _ => None,
                };
                match self.enqueue_view_change(&admission, &view.scope, view.revision, change) {
                    Ok(true) => {
                        if let Some(card) = inserted {
                            owned.insert(card);
                        }
                        *view = projected;
                    }
                    Ok(false) => {}
                    Err(card) => {
                        if let Some(panes) = self.shared_views.baseline.get_mut(&view.scope) {
                            panes.retain(|pane| pane.id != card);
                        }
                    }
                }
            }
        }
    }

    /// A chat alias a view's pane replaced keeps nothing this window saves
    /// or waits on: no saved draft, no local custody, no pending admission.
    pub(super) fn forget_adopted_chat_alias(&mut self, alias: CardId) {
        self.forget_saved_chat_draft(alias);
        self.shared_views.retained.remove(&alias);
        if self.durable.local_only_cards.contains(&alias)
            || self.durable.pending_chat_admissions.contains_key(&alias)
        {
            let durable = Arc::make_mut(&mut self.durable);
            durable.local_only_cards.remove(&alias);
            durable.pending_chat_admissions.remove(&alias);
        }
    }

    /// What becomes of a local `alias` of the view's `shared` pane. `copy` is
    /// whether it is a kept copy of a draft, and `taken` whether another
    /// alias's draft already goes to the shared pane.
    fn alias_resolution(
        &self,
        alias: CardId,
        shared: &Pane,
        copy: bool,
        taken: bool,
    ) -> AliasResolution {
        if !matches!(shared.kind, CardKind::Terminal(_)) {
            self.chat_alias_resolution(alias, shared, copy, taken)
        } else if self.can_rekey_shared_terminal_draft(alias, shared.id) {
            AliasResolution::Adopt
        } else {
            AliasResolution::Block
        }
    }

    /// The pane that still keeps `alias` from giving way to `shared`, and with
    /// what. None once the next pass would let it: this asks what that pass
    /// asks, so the two agree between passes too.
    pub(in crate::app) fn pane_holding(
        &self,
        alias: CardId,
        shared: CardId,
        taken: bool,
    ) -> Option<(CardId, PaneHold)> {
        if !self.card_state(alias)?.existence.is_open() {
            return None;
        }
        let pane = self
            .workspace_model
            .views
            .iter()
            .flat_map(|view| &view.panes)
            .find(|pane| pane.id == shared)?;
        let copy = self.is_retained_chat_copy(alias);
        if self.alias_resolution(alias, pane, copy, taken) != AliasResolution::Block {
            None
        } else if matches!(pane.kind, CardKind::Terminal(_)) {
            self.shared_terminal_hold(alias, shared)
        } else {
            // Without work of its own the alias would give way at once.
            self.chat_local_work(alias).map(|hold| (alias, hold))
        }
    }

    /// What becomes of a local chat `alias` of the view's `shared` pane.
    fn chat_alias_resolution(
        &self,
        alias: CardId,
        shared: &Pane,
        copy: bool,
        taken: bool,
    ) -> AliasResolution {
        if !self.shared_chat_has_local_work(alias) {
            return AliasResolution::Adopt;
        }
        let same_conversation = match (self.card_state(alias).map(|card| &card.kind), &shared.kind)
        {
            (Some(CardKind::Chat(local)), CardKind::Chat(canonical)) => {
                super::super::chat_ui::same_conversation(local, canonical)
            }
            _ => false,
        };
        // Text and attachments can move to the pane that now holds the same
        // conversation, when it has none of its own. Anything else in flight
        // stays with the runtime that started it.
        if same_conversation
            && !self.chat_alias_busy(alias)
            && !taken
            && !self.shared_chat_has_local_work(shared.id)
        {
            return AliasResolution::MoveDraft;
        }
        if copy {
            AliasResolution::Keep
        } else if self.chat_awaiting_admission(alias) && !self.chat_alias_busy(alias) {
            // Saved, not running: it can stay beside the view's pane as is.
            AliasResolution::Fence
        } else {
            AliasResolution::Block
        }
    }

    /// Why the view of channel pane `card` is held back, said to the pane's
    /// reader, when its view has reached this window but can't open yet.
    pub(in crate::app) fn channel_pane_view_hold(&self, card: CardId) -> Option<&'static str> {
        let channel = self
            .durable
            .channels
            .iter()
            .find(|channel| channel.cards.contains(&card))?;
        let scope = Scope::Channel(channel.id);
        if self.shared_views.seeding.contains(&scope) {
            Some("This pane opens once cagents finishes restoring its channel.")
        } else if self.shared_views.seed_failures.contains_key(&scope) {
            Some("cagents couldn't restore this channel, so this pane can't open yet.")
        } else if self.shared_views.blocked.contains(&scope) {
            Some(
                "This pane opens once cagents finishes restoring another view that shares a chat with this channel.",
            )
        } else {
            None
        }
    }

    /// Whether this window has `scope`'s channel or project.
    pub(in crate::app) fn view_scope_open_here(&self, scope: &Scope) -> bool {
        match scope {
            Scope::Channel(id) => self
                .durable
                .channels
                .iter()
                .any(|channel| channel.id == *id),
            Scope::Worktree { repository, .. } => self
                .sidebar_model
                .projects
                .iter()
                .any(|project| &project.repository == repository),
        }
    }

    /// How a notice names local pane `alias`.
    pub(in crate::app) fn alias_name(&self, alias: CardId) -> String {
        self.card_state(alias)
            .map(|card| self.card_display_title(card).trim())
            .filter(|title| !title.is_empty())
            .map_or_else(
                || "A pane".to_owned(),
                |title| format!("\u{201c}{title}\u{201d}"),
            )
    }
}
