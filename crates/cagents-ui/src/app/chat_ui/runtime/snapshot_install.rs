//! Snapshot refresh, presentation installation, and plan observation for [`Runtime`].

use super::*;

impl Runtime {
    pub(in crate::app) fn refresh(&mut self) {
        self.refresh_transcript();
    }

    /// [`Self::refresh`], saying whether it passed over the transcript.
    pub(super) fn refresh_transcript(&mut self) -> TranscriptPass {
        self.prepare_local_prompt();
        self.refresh_session();
        let pass = self.refresh_snapshot();
        self.look_back();
        self.release_refused_send();
        self.settle_draft_echo();
        // The draft they join may have waited for that.
        self.put_answers_back();
        pass
    }

    /// [`Self::refresh`] unless the client's publication is the one already
    /// installed. The messages of a long chat that opens finish parsing over
    /// many updates, and each would otherwise look through the whole window
    /// and copy the session to find that nothing had been published.
    pub(in crate::app::chat_ui) fn refresh_if_published(&mut self) {
        if !self.shows_publication() {
            self.refresh();
        }
    }

    /// Whether this shows the client's publication as it stands.
    pub(in crate::app::chat_ui) fn shows_publication(&self) -> bool {
        !self.presentation_evicted
            && !self.retains_source_body()
            && self
                .reader()
                .and_then(|handle| handle.resident_snapshot_with_clock())
                .is_some_and(|(snapshot, _)| {
                    self.over_saved_view_already(&snapshot).is_some_and(|read| {
                        self.logical_prose.has_projected(self.with_kept_place(read))
                    })
                })
    }

    pub(in crate::app) fn refresh_snapshot(&mut self) -> TranscriptPass {
        if self.retains_source_body() {
            // Warmth only owns disposable rendering. The retired source can
            // no longer hydrate this window, so neither eviction nor later
            // metadata from its connected client may replace it or its clock.
            if self.visible.load(Ordering::Relaxed) && self.presentation_evicted {
                return self.install_presented_snapshot(self.snapshot.clone(), self.source_clock);
            }
            return TranscriptPass::Skipped;
        }
        if self.warm.is_some()
            && self
                .reader()
                .is_some_and(|handle| handle.resident_snapshot_with_clock().is_none())
        {
            // The client gave up the body it was keeping (a resync, or the
            // connection ended), so this presentation can no longer follow it.
            self.cool();
        }
        if self.warm.is_some()
            && !self.visible.load(Ordering::Relaxed)
            && self.reader().is_some_and(|handle| {
                handle
                    .resident_snapshot_with_clock()
                    .is_some_and(|(snapshot, _)| snapshot.generation != self.snapshot.generation)
            })
        {
            // Nothing it reads is prepared where nobody sees it. A chat only
            // waiting for an answer shows what it read once it is shown.
            if !self.sends_while_hidden() {
                return TranscriptPass::Skipped;
            }
            // One with queued work acts on its metadata meanwhile. It goes
            // cold for that, as only then nothing is prepared along with it.
            self.cool();
        }
        if !self.presents() {
            if let Some((snapshot, clock)) = self
                .reader()
                .and_then(|handle| handle.hidden_snapshot_with_clock())
            {
                return self.install_snapshot(snapshot, clock);
            }
            return TranscriptPass::Skipped;
        }
        let Some(handle) = self.reader() else {
            return TranscriptPass::Skipped;
        };
        if let Some((snapshot, source_clock)) = handle.resident_snapshot_with_clock() {
            self.install_snapshot(snapshot, source_clock)
        } else if !handle.is_connected() && self.presentation_evicted {
            // A failed hide can leave the client with metadata while this
            // runtime still owns its last already-presented publication.
            self.install_presented_snapshot(self.snapshot.clone(), self.source_clock)
        } else {
            TranscriptPass::Skipped
        }
    }

    /// Install an authoritative hydrated publication without replacing reader
    /// interaction state. Archived conversations use the same presentation path.
    pub(in crate::app) fn install_snapshot(
        &mut self,
        snapshot: Arc<Snapshot>,
        source_clock: Option<chat::client::SourceClock>,
    ) -> TranscriptPass {
        let snapshot = self.over_saved_view(snapshot);
        self.send_now_unanswered = self.leaves_send_now_unanswered(&snapshot);
        if self.outlived_error(&snapshot) {
            self.error = None;
        }
        let (mut snapshot, landing) = self.over_kept_place(snapshot);
        // Hidden publications number new children too, so a child keeps the
        // number it first appeared with for as long as it stays listed.
        self.child_ordinals.observe(&snapshot.subagents);
        self.observe_stopped_followups(&snapshot);
        self.time_send_now(&snapshot);
        self.observe_access_failure(&snapshot);
        self.reveal_draft(&snapshot);
        self.follow_placed_offer(&snapshot);
        // The turn that was told to stop has ended. An agent started again
        // here counts its turns anew, so a later one could share its number.
        if self.snapshot.busy && !snapshot.busy {
            self.stopped_turn = None;
        }
        self.task_stops.follow(&self.snapshot, &snapshot);
        let now = chat::now_ms().unwrap_or_default();
        // Details of a run that is no longer scheduled are not shown again
        // should another of its name be.
        if self
            .schedule_shown
            .as_ref()
            .is_some_and(|shown| !shown.scheduled(&snapshot.schedule, now))
        {
            self.schedule_shown = None;
        }
        if !snapshot.exited {
            if std::mem::take(&mut self.after_stop) == AfterStop::Known(true) {
                self.restarted_after_stop = true;
            } else if self.snapshot.busy && !snapshot.busy {
                self.restarted_after_stop = false;
            }
        }
        // cagents drops a stopped item from the schedule itself; only a
        // stop the agent was asked to carry out can end with it kept.
        if !snapshot.capabilities.stops_schedule
            && self.snapshot.busy
            && !snapshot.busy
            && snapshot.queued_messages.is_empty()
            && self.commands.outgoing().next().is_none()
            && !self.commands.carrying_followups()
        {
            // The turn that was to stop them has ended, with no request
            // waiting to start another; what it left scheduled can be
            // stopped again.
            self.schedule_stops.clear();
        } else {
            self.schedule_stops
                .retain(|stop| stop.scheduled(&snapshot.schedule, now));
        }
        if !self.presents() {
            self.settle_recalls(&snapshot);
            self.observe_plan(&snapshot);
            self.put_message_back(&snapshot);
            self.keep_answers_of_gone_questions(&snapshot);
            self.release_transcript_presentation();
            self.settle_commands(&snapshot, false);
            self.observe_turn_start(&snapshot);
            Snapshot::evict_shared_transcript(&mut snapshot);
            // Evicted, its agents have no transcripts to scan.
            self.agent_work.observe(&snapshot.subagents);
            if self
                .snapshot
                .error
                .as_deref()
                .is_some_and(|error| chat::requires_sign_in(self.session.launch.provider, error))
                && snapshot.error.is_none()
                && !self.snapshot.busy
                && !snapshot.busy
                && snapshot.ready
                && !snapshot.exited
                && snapshot.turn_generation == self.snapshot.turn_generation
                && snapshot.session_id == self.snapshot.session_id
                && self.error.as_deref().is_some_and(|error| {
                    Self::access_failure_kind(self.session.launch.provider, error)
                        == Some(chat::failure::FailureKind::Authentication)
                })
            {
                self.error = None;
            }
            self.snapshot = snapshot;
            self.set_source_clock(source_clock);
            self.follow_agents_hold();
            return TranscriptPass::Skipped;
        }
        self.observe_requested_page(&snapshot);
        let snapshot = self.logical_prose.project(snapshot);
        self.prose_layout = self.logical_prose.layout();
        // A publication installed again projects to the one already shown,
        // whose work is already named.
        if !Arc::ptr_eq(&self.snapshot, &snapshot) {
            self.agent_work.observe(&snapshot.subagents);
            self.pull_request_tooled
                .observe(self.session.id, &self.snapshot, &snapshot);
            self.observe_turn_start(&snapshot);
        }
        let pass = self.install_presented_snapshot(snapshot, source_clock);
        if let Some((row, at)) = landing {
            if self.selected_subagent.is_none() {
                self.open_fold_holding(&row);
            }
            self.scroll_memory.go_to(&row, at);
        }
        // A subagent that appeared under a resting pointer keeps the row it
        // appeared in until the pointer leaves.
        self.follow_agents_hold();
        pass
    }

    /// Whether this window's own error is about an earlier turn than the one
    /// `snapshot` has begun. The daemon drops its copy then, and this one
    /// would have every later turn end with an error. One that the daemon
    /// still reports stays, as does one that keeps the chat from going on.
    fn outlived_error(&self, snapshot: &Snapshot) -> bool {
        self.error.is_some()
            && self.error != snapshot.error
            && snapshot.turn_generation > self.snapshot.turn_generation
            && snapshot.session_id.is_some()
            && snapshot.session_id == self.snapshot.session_id
            && self.connected()
            && self.start_blocked.is_none()
            && !self.capacity_refused()
            && !self.missing_cli_failed()
            && !self.identity_refused()
    }

    /// Note the turn in which `snapshot`'s plan changed, returning whether the
    /// installed snapshot's plan was shown. Uses the host's `plan_turn` when
    /// reported, falling back to local change tracking for older daemons.
    pub(in crate::app) fn observe_plan(&mut self, snapshot: &Snapshot) -> bool {
        let pinned = self.snapshot.pinned_plan(self.plan_turn).is_some();
        let was_finished = !self.snapshot.plan.is_empty()
            && self
                .snapshot
                .plan
                .iter()
                .all(|step| step.status == chat::PlanState::Done);
        let replaced = snapshot.plan != self.snapshot.plan
            && (was_finished
                || !snapshot
                    .plan
                    .iter()
                    .any(|step| self.snapshot.plan.iter().any(|prev| prev.text == step.text)));
        if let Some(turn) = snapshot.plan_turn {
            self.plan_turn = turn;
        } else if snapshot.plan != self.snapshot.plan {
            self.plan_turn = snapshot.turn_generation;
        }
        if !pinned || snapshot.pinned_plan(self.plan_turn).is_none() || replaced {
            self.plan_finished_shown = false;
        }
        pinned
    }

    /// Note when the turn `snapshot` is in was asked for. An agent can also
    /// begin one by itself, long after the newest message, and that message
    /// may have been stopped before it had any answer. So only one that is
    /// seen to arrive counts, and no longer than the turn it arrived for.
    fn observe_turn_start(&mut self, snapshot: &Snapshot) {
        let before = &self.snapshot;
        if !snapshot.busy || snapshot.turn_generation != before.turn_generation {
            self.turn_began = None;
        }
        if !snapshot.busy || snapshot.has_later || before.has_later {
            return;
        }
        // Work done in the background is reported as the person's too, but
        // begins nothing they asked for.
        let items = &snapshot.items;
        let newest = items
            .iter()
            .rposition(|item| item.reader_message() && !item.steered());
        let Some(at) = newest else { return };
        let asked = &items[at];
        let arrived = match before.items.last() {
            // An older page brings messages too, but above what was shown.
            Some(last) => {
                snapshot.turn_generation <= before.turn_generation.saturating_add(1)
                    && before.items.iter().rev().all(|item| item.id != asked.id)
                    && items[..at].iter().rev().any(|item| item.id == last.id)
            }
            // Nothing was here to compare with, unless the chat only begins.
            None => items.len() == 1 && !snapshot.has_earlier && snapshot.turn_generation <= 1,
        };
        if arrived {
            self.turn_began = asked.started_at.or(asked.at);
        }
    }

    /// Rebuild disposable presentation from a publication that is already
    /// projected. In particular a frozen Resume source has no raw-part owner
    /// or cache-only read subscription left to recreate.
    ///
    /// A publication already shown, with every message prepared or on its way,
    /// skips the pass over the transcript.
    pub(in crate::app) fn install_presented_snapshot(
        &mut self,
        mut snapshot: Arc<Snapshot>,
        source_clock: Option<chat::client::SourceClock>,
    ) -> TranscriptPass {
        let plan_was_pinned = self.observe_plan(&snapshot);
        self.observe_other_readers(&snapshot);
        self.observe_history_returning(&snapshot);
        let page_requested = self.page_request.is_some();
        self.scroll_memory.latest_source(
            self.page_request
                .filter(|(page, _)| *page == view::Page::Latest)
                .map(|(_, generation)| generation),
            snapshot.generation,
            snapshot.has_later,
            snapshot.history_loading,
        );
        let mut refusal = None;
        if self.page_request.is_some_and(|(_, generation)| {
            snapshot.generation > generation && !snapshot.history_loading
        }) && self.commands.iter().all(|pending| pending.page.is_none())
        {
            refusal = self
                .page_request
                .take()
                .filter(|(page, _)| *page == view::Page::Earlier)
                .and_then(|_| self.refusal_in(&snapshot));
            self.earlier_asked = None;
            self.later_asked = None;
        }
        let selected_items = self
            .selected_subagent
            .as_ref()
            .and_then(|id| snapshot.subagents.iter().find(|agent| &agent.id == id))
            .map_or(snapshot.items.as_slice(), |agent| agent.items.as_slice());
        if !self.presentation_evicted
            && self.snapshot.generation == snapshot.generation
            && Arc::ptr_eq(&self.snapshot, &snapshot)
            && selected_items
                .iter()
                .all(|item| self.presentation_cache().contains_key(self.cache_key(item)))
        {
            // It was reported before the request itself was answered.
            if let Some(error) = refusal {
                self.earlier_page_refused(error);
                self.refresh_failure_ui();
            }
            return TranscriptPass::Skipped;
        }
        if self.finished_stamp.as_ref().map(|stamp| stamp.at) != snapshot.finished_at {
            let outcome = view::TurnOutcome::of(&snapshot);
            let calendar = crate::ui_controls::Calendar::now();
            self.finished_stamp = snapshot.finished_at.and_then(|at| {
                let (when, full, changes) = FinishedStamp::read(at, &calendar)?;
                self.stamps_change_at = sooner(self.stamps_change_at, changes);
                Some(FinishedStamp {
                    at,
                    when,
                    full,
                    outcome,
                })
            });
        } else if let Some(stamp) = &mut self.finished_stamp {
            stamp.outcome = stamp.outcome.since(&snapshot);
        }
        let last_active = (snapshot.finished_at.is_none() && !snapshot.busy)
            .then(|| chat::turn_outcome::last_active(&snapshot.items))
            .flatten();
        if self.last_active.as_ref().map(|active| active.at) != last_active {
            self.last_active = last_active.and_then(|at| {
                let calendar = crate::ui_controls::Calendar::now();
                let (when, full, changes) = FinishedStamp::read(at, &calendar)?;
                self.stamps_change_at = sooner(self.stamps_change_at, changes);
                Some(LastActive { at, when, full })
            });
        }
        self.follow_resolved_subagent(&snapshot);
        if self.snapshot.session_id != snapshot.session_id {
            self.kept_children.clear();
        } else {
            self.kept_children.retain(|kept| {
                self.selected_subagent.as_ref() != Some(&kept.id)
                    && snapshot.subagents.iter().any(|child| child.id == kept.id)
            });
        }
        self.subagent_scroll
            .retain(|id, _| snapshot.subagents.iter().any(|agent| &agent.id == id));
        self.observed_scroll.borrow_mut().retain(|id, _| {
            id.as_ref()
                .is_none_or(|id| snapshot.subagents.iter().any(|agent| &agent.id == id))
        });
        self.selection_bookmarks.get_mut().retain(|id, _| {
            id.as_ref()
                .is_none_or(|id| snapshot.subagents.iter().any(|agent| &agent.id == id))
        });
        self.scroll_memory.retain_children(&snapshot.subagents);
        self.settle_recalls(&snapshot);
        if self.settle_commands(&snapshot, true) {
            self.prepare_local_prompt();
        }
        self.taken_back.retain(|id| {
            snapshot
                .queued_messages
                .iter()
                .any(|message| &message.id == id)
        });
        if snapshot.permission_mode.is_none()
            && snapshot.session_id.is_none()
            && let Some(mode) = &self.snapshot.permission_mode
        {
            Arc::make_mut(&mut snapshot).permission_mode = Some(mode.clone());
        }
        // A window held on what the reader is reading has the turn's new
        // items after it rather than at its end.
        let held_activity = self.window_held
            && snapshot.has_later
            && self
                .last_presented_start
                .as_ref()
                .zip(snapshot.items.first())
                .is_some_and(|((start, later), first)| {
                    *start == first.id && view::later_history(&snapshot) > *later
                })
            && self
                .last_presented_tail
                .as_ref()
                .zip(snapshot.items.last())
                .is_some_and(|((tail, _), last)| tail == &last.id);
        // A window coming back to the end presents its newest item for the
        // first time, however long ago that arrived.
        let reached_end = self
            .last_presented_start
            .as_ref()
            .is_some_and(|(_, later)| *later > 0);
        if !self.parent_scroll().at_bottom()
            && (held_activity
                || !snapshot.has_later
                    && !reached_end
                    && self.page_request.is_none()
                    && !snapshot.history_loading
                    && snapshot.items.last().is_some_and(|item| {
                        let token = ChangeToken::of(&item.content);
                        self.cache
                            .get(row_cache_key(&self.parent_cache_keys, item))
                            .map_or_else(
                                || {
                                    self.last_presented_tail.as_ref().is_some_and(
                                        |(id, previous)| id != &item.id || *previous != token,
                                    )
                                },
                                |cached| cached.token != token,
                            )
                    }))
        {
            self.unseen_activity = true;
        }
        // One the end left at the first line of a long message reads on from
        // there as one who scrolled away does, so what comes after it must not
        // push it out of the window. Out of their sight the chat moves on.
        if let Some(rest) = self.scroll_memory.resting() {
            let went_on = view::went_on_since(&snapshot, &rest.message);
            if let Some(seen) = self.scroll_memory.away() {
                if went_on != Some(false) && view::arrived_since(&snapshot, &seen) {
                    self.scroll_memory.catch_up();
                    // Held for them to read in, the window stayed behind.
                    if self.window_held || snapshot.has_later {
                        self.deferred_page = Some(HistoryNavigation::CatchUp);
                    }
                }
            } else if went_on == Some(true)
                && self.is_visible()
                && !self.window_held
                && !snapshot.has_later
                && !self.disconnected
            {
                self.defer_history_hold();
            }
        }
        let same_ids = |old: &[Arc<chat::Item>], new: &[Arc<chat::Item>]| {
            old.len() == new.len() && old.iter().zip(new).all(|(old, new)| old.id == new.id)
        };
        let same_parent = same_ids(&self.snapshot.items, &snapshot.items);
        let user_items_unchanged = same_parent
            && !self.presentation_evicted
            && self
                .snapshot
                .items
                .iter()
                .zip(&snapshot.items)
                .all(|(old, new)| {
                    Arc::ptr_eq(old, new)
                        || (old.role != chat::Role::User && new.role != chat::Role::User)
                });
        if !self.history.is_synced_for(self.session.launch.provider) || !user_items_unchanged {
            self.history
                .refresh(self.session.launch.provider, &snapshot.items);
        }
        if self
            .selected_subagent
            .as_ref()
            .is_some_and(|id| !snapshot.subagents.iter().any(|agent| &agent.id == id))
        {
            self.restore_find_disclosures();
            self.find_navigation.whole.clear();
            self.selected_subagent = None;
            self.row_owners.clear();
            self.dirty_transcript_items.borrow_mut().mark_all();
            // The selected identity disappeared even when parent IDs did not
            // change. Its separate prepared owners cannot survive fallback.
            self.child_cache.clear();
            self.child_cache_context = None;
            self.find_matches.edit().clear();
            self.find_index = 0;
        }
        let selected = self
            .selected_subagent
            .as_ref()
            .and_then(|id| snapshot.subagents.iter().find(|agent| &agent.id == id));
        let previous_selected = self
            .selected_subagent
            .as_ref()
            .and_then(|id| self.snapshot.subagents.iter().find(|agent| &agent.id == id));
        let same_child = same_ids(
            previous_selected.map_or(&[], |agent| agent.items.as_slice()),
            selected.map_or(&[], |agent| agent.items.as_slice()),
        );
        self.ensure_snapshot_synced();
        if !same_parent {
            self.parent_item_ids_stamp = revised::Stamp::fresh();
        }
        if !same_parent || !same_child {
            // Index each transcript's presentation keys once per window
            // change. Distinct rows can share a provider item ID.
            let retain_listed = |cache: &mut HashMap<String, CachedItem>,
                                 aliases: &HashMap<usize, String>,
                                 items: &[Arc<chat::Item>]| {
                if !cache.is_empty() {
                    let listed: HashSet<_> = items
                        .iter()
                        .map(|item| row_cache_key(aliases, item))
                        .collect();
                    cache.retain(|id, _| listed.contains(id.as_str()));
                }
            };
            if !same_parent && !self.cache.is_empty() {
                let listed: HashSet<_> = snapshot
                    .items
                    .iter()
                    .map(|item| row_cache_key(&self.parent_cache_keys, item))
                    .collect();
                if self.cache.keys().any(|id| !listed.contains(id.as_str())) {
                    self.cache
                        .edit()
                        .retain(|id, _| listed.contains(id.as_str()));
                }
            }
            retain_listed(
                &mut self.child_cache,
                &self.child_cache_keys,
                selected.map_or(&[], |agent| agent.items.as_slice()),
            );
            self.presentation_revision = self.presentation_revision.wrapping_add(1);
            self.find_navigation.changed_document();
        }
        let before = self.snapshot.as_ref();
        if self.presentation_evicted
            || before.session_id != snapshot.session_id
            || before.has_earlier != snapshot.has_earlier
            || before.has_later != snapshot.has_later
        {
            self.row_owners.clear();
            self.dirty_transcript_items.borrow_mut().mark_all();
        } else {
            let follows_latest = !page_requested
                && !before.has_later
                && !before.history_loading
                && !snapshot.history_loading
                && before.history.before == snapshot.history.before;
            let rows = match (previous_selected, selected) {
                (Some(old), Some(next)) => Some((
                    same_child,
                    old.items.as_slice(),
                    next.items.as_slice(),
                    before
                        .text_copy_sources
                        .children
                        .get(&old.id)
                        .map(Vec::as_slice),
                    snapshot
                        .text_copy_sources
                        .children
                        .get(&next.id)
                        .map(Vec::as_slice),
                )),
                (None, None) => Some((
                    same_parent,
                    before.items.as_slice(),
                    snapshot.items.as_slice(),
                    Some(before.text_copy_sources.conversation.as_slice()),
                    Some(snapshot.text_copy_sources.conversation.as_slice()),
                )),
                _ => None,
            };
            if let Some((same_order, old, next, old_sources, next_sources)) = rows
                && (same_order || follows_latest && row_owners::is_tail_extension(old, next))
            {
                let handle = self.reader().cloned();
                self.row_owners.observe(
                    old,
                    next,
                    |index| {
                        old_sources
                            .and_then(|s| s.get(index))
                            .and_then(Option::as_ref)
                            == next_sources
                                .and_then(|s| s.get(index))
                                .and_then(Option::as_ref)
                    },
                    |old, next| {
                        handle
                            .as_ref()
                            .is_some_and(|handle| handle.known_timestamp_update(old, next))
                    },
                );
            } else {
                self.row_owners.clear();
                self.dirty_transcript_items.borrow_mut().mark_all();
            }
        }
        let child_ids: HashSet<&str> = snapshot
            .subagents
            .iter()
            .map(|agent| agent.id.as_str())
            .collect();
        self.child_expanded
            .retain(|id, _| child_ids.contains(id.as_str()));
        self.child_unfolded
            .retain(|id, _| child_ids.contains(id.as_str()));
        // A child's identity can outlive many bounded transcript windows.
        // Share the history budget across children instead of retaining every
        // previously expanded item for each long-running child indefinitely.
        let child_disclosures: usize = self
            .child_expanded
            .values()
            .map(|choices| choices.len())
            .chain(self.child_unfolded.values().map(|choices| choices.len()))
            .sum();
        if child_disclosures > 4096 {
            for child in &snapshot.subagents {
                let live: HashSet<_> = child.items.iter().map(|item| item.id.as_str()).collect();
                if let Some(expanded) = self.child_expanded.get_mut(&child.id)
                    && expanded.iter().any(|id| !live.contains(id.as_str()))
                {
                    expanded.edit().retain(|id| live.contains(id.as_str()));
                }
                if let Some(unfolded) = self.child_unfolded.get_mut(&child.id) {
                    // The final separator belongs to the part name; opaque
                    // item IDs may themselves contain '#'.
                    let live = |key: &String| {
                        key.rsplit_once('#')
                            .is_some_and(|(id, _)| live.contains(id))
                    };
                    if !unfolded.iter().all(live) {
                        unfolded.edit().retain(live);
                    }
                }
            }
            self.child_expanded.retain(|_, choices| !choices.is_empty());
            self.child_unfolded.retain(|_, choices| !choices.is_empty());
            let empty = HashSet::new();
            let no_turns = HashMap::new();
            for (child, disclosure) in &mut self.child_find_disclosure {
                disclosure.retain(
                    self.child_expanded.get(child).map_or(&empty, |set| &**set),
                    self.child_unfolded.get(child).map_or(&empty, |set| &**set),
                    &no_turns,
                );
            }
        }
        // Keep disclosure choices across page eviction, with a bounded budget.
        // Question anchors only describe the currently loaded window.
        let parent_items_pruned = self.expanded.len() > 4096;
        if parent_items_pruned || !self.asked_after.is_empty() {
            let live_ids: HashSet<&str> = snapshot
                .items
                .iter()
                .chain(
                    snapshot
                        .subagents
                        .iter()
                        .flat_map(|agent| agent.items.iter()),
                )
                .map(|item| item.id.as_str())
                .collect();
            if parent_items_pruned
                && self
                    .expanded
                    .iter()
                    .any(|id| !live_ids.contains(id.as_str()))
            {
                self.expanded
                    .edit()
                    .retain(|id| live_ids.contains(id.as_str()));
            }
            self.asked_after.retain(|id| live_ids.contains(id.as_str()));
        }
        let retired_metadata = self.prepare_transcript_cache(&snapshot);
        if self.selected_subagent.is_some() {
            // Parent payload preparation stays lazy while a child is selected,
            // but accepted recorded-time metadata also belongs to retained
            // parent footers. Updating a stamp never examines the body.
            let calendar = crate::ui_controls::Calendar::now();
            for item in &snapshot.items {
                let cache_key = row_cache_key(&self.parent_cache_keys, item);
                if self
                    .cache
                    .get(cache_key)
                    .is_some_and(|cached| cached.stamp.as_ref().map(|stamp| stamp.0) != item.at)
                    && let Some(cached) = self.cache.edit().get_mut(cache_key)
                {
                    let stamp = item.at.and_then(|at| recorded_message_stamp(at, &calendar));
                    self.stamps_change_at = sooner(
                        self.stamps_change_at,
                        stamp.as_ref().and_then(|(_, changes)| *changes),
                    );
                    cached.stamp = stamp.map(|(stamp, _)| stamp);
                }
            }
        }
        self.keep_answers_of_gone_questions(&snapshot);
        for request in &snapshot.requests {
            for field in &request.fields {
                self.answers
                    .entry((request.id.clone(), field.id.clone()))
                    .or_insert_with(|| FieldValue::initial(field));
            }
        }
        self.request_cards
            .follow(&snapshot.requests, self.syntax_theme);
        self.leave_gone_request();
        self.aim_empty_draft();
        self.put_message_back(&snapshot);
        if snapshot.session_id.is_some() || self.snapshot.session_id.is_some() {
            self.session.launch.session_id = snapshot.session_id.clone();
        }
        // Each question's boundary is recorded once, against whatever item was
        // newest when it arrived, so it lands where the reader was actually
        // asked. The daemon coalesces presentation, so a request delivered in
        // the same batch as the work it interrupted can be recorded one item
        // late; that costs a step its group, never the disclosure state of one.
        self.asked
            .retain(|id| snapshot.requests.iter().any(|request| &request.id == id));
        let mut grouping_dirty = false;
        for request in &snapshot.requests {
            if self.asked.insert(request.id.clone())
                && let Some(last) = snapshot.items.last()
            {
                grouping_dirty |= self.asked_after.insert(last.id.clone());
            }
        }
        self.set_source_clock(source_clock);
        // Against the turn last presented rather than the last snapshot, as
        // one can begin while nothing is.
        if snapshot.turn_generation != self.settled_generation {
            self.settled_generation = snapshot.turn_generation;
            self.settled_folds = self
                .turns
                .iter()
                .filter_map(|turn| Some(turn.fold.as_ref()?.key.clone()))
                .collect();
        }
        let turns = (grouping_dirty
            || plan_was_pinned != snapshot.pinned_plan(self.plan_turn).is_some()
            || working_on_newest(&self.snapshot) != working_on_newest(&snapshot)
            || at_rest_on_newest(&self.snapshot) != at_rest_on_newest(&snapshot)
            || self.asked_steps()
                != asked_steps::AskedSteps::read(&snapshot, self.session.launch.provider)
            || !turn::same_structure(&self.snapshot.items, &snapshot.items)
            || !same_agents(&self.snapshot.subagents, &snapshot.subagents))
        .then(|| {
            let mut turns = self.transcript_turns(&snapshot);
            self.keep_folds_in_view(&mut turns, &snapshot.items);
            turns
        });
        if let Some(turns) = &turns {
            carry_step_disclosures(
                &mut self.opened,
                &mut self.kept_previews,
                &mut self.find_disclosure,
                &self.turns,
                &self.snapshot.items,
                turns,
                &snapshot.items,
            );
            open_folded_messages(
                &mut self.opened,
                &mut self.find_disclosure,
                &self.expanded,
                &self.unfolded,
                &self.turns,
                turns,
                &snapshot.items,
            );
            self.keep_read_preview(turns);
        }
        let current_anchor = self.notice_anchor(&self.snapshot, &self.turns);
        let next_anchor = self.notice_anchor(&snapshot, turns.as_deref().unwrap_or(&self.turns));
        if self
            .snapshot
            .error
            .as_deref()
            .is_some_and(|error| chat::requires_sign_in(self.session.launch.provider, error))
            && snapshot.error.is_none()
            && !self.snapshot.busy
            && !snapshot.busy
            && snapshot.ready
            && !snapshot.exited
            && snapshot.turn_generation == self.snapshot.turn_generation
            && snapshot.session_id == self.snapshot.session_id
            && failure::same_prompt(self.session.launch.provider, current_anchor, next_anchor)
        {
            let provider = self.session.launch.provider;
            self.signed_in_turn = Some(snapshot.turn_generation);
            self.signed_in_at = chat::now_ms();
            if self.error.as_deref().is_some_and(|error| {
                Self::access_failure_kind(provider, error)
                    == Some(chat::failure::FailureKind::Authentication)
            }) {
                self.error = None;
            }
            if self.is_visible() {
                self.ending.get_mut().watch();
            }
            self.failures.retain(|note| {
                !failure::same_prompt(provider, note.message.as_deref(), current_anchor)
                    || !chat::requires_sign_in(provider, &note.text)
            });
        }
        let next_anchor = next_anchor.map(str::to_owned);
        let next_after = failure::closing_item(&snapshot, turns.as_deref().unwrap_or(&self.turns))
            .map(str::to_owned);
        let parent_turns_pruned = self.opened.len() > 4096;
        if let Some(turns) = turns {
            self.reports = reports_by_launch(&turns, &snapshot.items);
            self.turns = turns.into();
            reconcile_disclosure(&mut self.opened, &self.turns);
            reconcile_disclosure(&mut self.kept_previews, &self.turns);
        }
        if parent_items_pruned || parent_turns_pruned {
            self.find_disclosure
                .retain(&self.expanded, &self.unfolded, &self.opened);
        }
        // Presentation refreshes below, once the snapshot is installed.
        if snapshot.error != self.snapshot.error
            && let Some(previous) = &self.snapshot.error
            && chat::failure::actor_transport::timed_out(previous).is_some()
        {
            // The agent's process didn't answer a read; it said nothing about
            // the conversation, and a read that succeeds withdraws it.
            self.failures.retain(|note| note.text != *previous);
            self.unplaced_failures.retain(|notice| notice != previous);
        }
        if !snapshot.exited
            && !snapshot
                .error
                .as_deref()
                .is_some_and(failure::says_agent_ended)
        {
            // Its agent is back, so how the last one ended is over.
            self.failures
                .retain(|note| !failure::says_agent_ended(&note.text));
            self.unplaced_failures
                .retain(|notice| !failure::says_agent_ended(notice));
        }
        if snapshot.error != self.snapshot.error
            && let Some(previous) = &self.snapshot.error
        {
            // That the permission mode is still to come is true only while the
            // chat says so, so its note keeps only what the provider reported.
            let reported = chat::failure::without_mode_notice(previous);
            let waited = reported != Some(previous.as_str());
            // As it begins to wait, one note says both.
            let begins = !waited
                && snapshot.error.as_deref().is_some_and(|error| {
                    error != previous && chat::failure::without_mode_notice(error) == reported
                });
            if waited || begins {
                let stays = reported.filter(|_| waited);
                if let Some(index) = self
                    .failures
                    .iter()
                    .rposition(|note| note.text == *previous)
                {
                    match stays {
                        Some(reported) => self.failures[index].text = reported.to_owned(),
                        None => drop(self.failures.remove(index)),
                    }
                }
                let mut unplaced = self.unplaced_failures.iter();
                if let Some(index) = unplaced.position(|notice| notice == previous) {
                    match stays {
                        Some(reported) => self.unplaced_failures[index] = reported.to_owned(),
                        None => drop(self.unplaced_failures.remove(index)),
                    }
                }
            }
        }
        // Told only now that its agent ended, the chat says why at its end.
        let why_it_ended =
            snapshot.exited && self.page_refusal.is_some() && self.page_refusal == snapshot.error;
        if why_it_ended {
            self.page_refusal = None;
        }
        if self.page_refusal.is_some()
            && self.page_refusal != snapshot.error
            && (self.page_refusal == self.snapshot.error
                || snapshot.turn_generation != self.snapshot.turn_generation)
        {
            self.page_refusal = None;
        }
        if (snapshot.error != self.snapshot.error || why_it_ended)
            && let Some(error) = &snapshot.error
            && self.page_refusal.as_ref() != Some(error)
        {
            if snapshot.has_later {
                self.defer_note(error.clone());
            } else {
                self.note_at(next_anchor.clone(), next_after.clone(), error.clone());
            }
        }
        if !snapshot.has_later {
            for notice in std::mem::take(&mut self.unplaced_failures) {
                self.note_at(next_anchor.clone(), next_after.clone(), notice);
            }
        }
        // A cancel armed for one turn must not carry over to the next.
        if !snapshot.busy || snapshot.turn_generation != self.snapshot.turn_generation {
            self.interrupt_armed = None;
        }
        // The turn may have rewritten an image the transcript shows.
        if self.snapshot.busy && !snapshot.busy {
            images::figure::turn_finished(self);
        }
        {
            let mut dirty = self.dirty_transcript_items.borrow_mut();
            if same_parent {
                for (index, (old, new)) in
                    self.snapshot.items.iter().zip(&snapshot.items).enumerate()
                {
                    if !Arc::ptr_eq(old, new) {
                        dirty.mark_item(index);
                    }
                }
            } else if snapshot.items.len() > self.snapshot.items.len()
                && self
                    .snapshot
                    .items
                    .iter()
                    .zip(&snapshot.items)
                    .all(|(old, new)| Arc::ptr_eq(old, new))
            {
                if let Some(prev_last) = self.snapshot.items.len().checked_sub(1) {
                    dirty.mark_item(prev_last);
                }
                for index in self.snapshot.items.len()..snapshot.items.len() {
                    dirty.mark_item(index);
                }
            } else {
                dirty.mark_all();
            }
        }
        self.last_presented_tail = snapshot
            .items
            .last()
            .map(|item| (item.id.clone(), ChangeToken::of(&item.content)));
        self.last_presented_start = snapshot
            .items
            .first()
            .map(|item| (item.id.clone(), view::later_history(&snapshot)));
        self.snapshot = snapshot;
        self.mark_snapshot_synced();
        self.put_answers_back();
        self.unfold_emptied_queue();
        drop(retired_metadata);
        self.presentation_evicted = false;
        tracing::trace!(target: "cagents::memory", process_id = std::process::id(), owner = "chat_runtime", chat_id = %self.session.id, resident_bytes = self.snapshot.transcript_bytes(), cache_entries = self.cache.len(), exposed_presentation_bytes = self.cache.values().map(CachedItem::retained_bytes).sum::<usize>());
        if let Some(error) = refusal {
            self.earlier_page_refused(error);
        }
        self.refresh_failure_ui();
        images::sync(self);
        self.refresh_find();
        TranscriptPass::Made
    }

    /// The draft that the provider suggests, with any hidden characters
    /// written out.
    pub(in crate::app::chat_ui) fn provider_draft(&self) -> Option<&str> {
        let text = self.snapshot.composer.as_deref()?;
        Some(self.revealed_draft.as_deref().unwrap_or(text))
    }

    /// Reads a new draft for hidden characters once, not on every frame.
    fn reveal_draft(&mut self, snapshot: &Snapshot) {
        if snapshot.composer != self.snapshot.composer {
            let text = snapshot.composer.as_deref();
            self.revealed_draft = text.and_then(crate::hidden_text::reveal);
        }
    }

    /// The message that the person goes back to before by choosing `point`.
    /// Only OMP gives it back.
    pub(in crate::app::chat_ui) fn back_to_before(&self, point: &str) -> Option<GoingBack> {
        if self.session.launch.provider != Provider::Omp {
            return None;
        }
        let points = &self.snapshot.branch_points;
        let label = points
            .iter()
            .find(|branch| branch.id == point)?
            .label
            .clone();
        let said = self.snapshot.items.iter().filter_map(|item| {
            let chat::ItemContent::Text { text, .. } = &item.content else {
                return None;
            };
            let chosen = account::clean_label(text).as_ref() == Some(&label);
            (chosen && chat::asked::typed(item, text, 0)).then(|| text.trim().to_owned())
        });
        let said = said.collect();
        Some(GoingBack { label, said })
    }

    /// Puts what the person wrote back in an empty box: a message the provider
    /// dropped unread, and the one they chose, here, to go back to before. A
    /// draft the provider sends of its own accord is only offered above the
    /// box: put there, one Enter would send it as the person's words, whether
    /// they had seen it or not.
    fn put_message_back(&mut self, snapshot: &Snapshot) {
        let gone_back_to = self.gone_back_to(snapshot);
        let before = self.snapshot.returned_draft.as_deref().unwrap_or_default();
        let returned = (snapshot.returned_draft.as_deref())
            .and_then(|text| newly_returned(before, text))
            .filter(|text| crate::hidden_text::reveal(text).is_none());
        if !self.composer.is_blank() {
            return;
        }
        let texts = [returned, gone_back_to].into_iter().flatten();
        let text = texts.collect::<Vec<_>>().join("\n");
        if !text.trim().is_empty() {
            // A picture may still be loading into the empty draft.
            self.insert_in_draft(
                text_editor::Content::with_text(&text),
                0,
                attachment_draft::Side::Before,
            );
            self.placed_offer = Some(text);
        }
    }

    /// The message that `snapshot` brings because the person went back to
    /// before it.
    fn gone_back_to<'a>(&mut self, snapshot: &'a Snapshot) -> Option<&'a str> {
        let going_back = self.going_back.as_ref()?;
        // Going back opens another conversation, and the message comes with it.
        // OMP can also cancel that, which nothing says: the conversation stays,
        // and a draft that comes in it is the agent's own.
        let went_back = snapshot.session_id != self.snapshot.session_id;
        let text = suggested_part(snapshot).filter(|text| {
            went_back && suggested_part(&self.snapshot) != Some(*text) && going_back.is_of(text)
        });
        // What was refused or done without a message is over by the next turn.
        // Between the two conversations a snapshot can name neither, and the
        // message is still to come.
        if text.is_some()
            || (went_back && snapshot.session_id.is_some())
            || snapshot.turn_generation != self.snapshot.turn_generation
        {
            self.going_back = None;
        }
        text
    }
}

/// What of the returned messages in `text` came since those in `before`, which
/// the person may have cleared or sent in other words. A new one is added at
/// the end. Where some went and others stayed, what is new can't be told, so
/// all of it is only offered.
fn newly_returned<'a>(before: &str, text: &'a str) -> Option<&'a str> {
    if let Some(rest) = text.strip_prefix(before)
        && !before.is_empty()
        && (rest.is_empty() || rest.starts_with('\n'))
    {
        return rest.strip_prefix('\n');
    }
    let stayed = |line: &str| !line.trim().is_empty() && before.lines().any(|old| old == line);
    (!text.lines().any(stayed)).then_some(text)
}

/// What the provider suggests, without the person's own words before it.
fn suggested_part(snapshot: &Snapshot) -> Option<&str> {
    let offer = snapshot.composer.as_deref()?;
    match snapshot.returned_draft.as_deref() {
        Some(returned) => offer.strip_prefix(returned)?.strip_prefix('\n'),
        None => Some(offer),
    }
}

/// A message the person chose to go back to before.
pub(in crate::app::chat_ui) struct GoingBack {
    /// How it was offered to them: its start, on one line.
    label: String,
    /// What they wrote that starts so, as far as it was here.
    said: Vec<String>,
}

impl GoingBack {
    /// Whether `text`, which the provider gives back, is that message. One
    /// longer than a label can differ after it, so it has to be here whole,
    /// with no other that starts alike.
    fn is_of(&self, text: &str) -> bool {
        // The label they chose it by shows nothing of hidden characters, and
        // neither does the box.
        if crate::hidden_text::reveal(text).is_some() {
            return false;
        }
        let text = text.trim();
        account::clean_label(text).as_ref() == Some(&self.label)
            && self.said.iter().all(|said| said == text)
            && (!self.said.is_empty()
                || (text.chars().count() < account::LABEL_LIMIT
                    // Files sent with it are named beneath it.
                    && !chat::quotation::parts(text).iter().any(|part| part.quoted)
                    && !chat::worded_by_cagents(text)
                    && !crate::agent_execution::mailbox::opens_as_frame(text)))
    }
}
