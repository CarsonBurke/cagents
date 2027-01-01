//! Visibility, warmth/cooling, find-disclosure restore, footer menus, and transition blockers for [`Runtime`].

use super::*;

impl Runtime {
    /// How many running subagents cancelling the turn would also stop.
    pub(in crate::app) fn interrupt_casualties(&self) -> usize {
        self.snapshot
            .subagents
            .iter()
            .filter(|agent| agent.stopped_by_interrupt(&self.snapshot.capabilities))
            .count()
    }

    pub(in crate::app) fn restore_find_disclosures(&mut self) {
        self.find_navigation.revealed = None;
        self.restore_failure_find();
        let mut collapsed =
            self.find_disclosure
                .restore(&mut self.expanded, &mut self.unfolded, &mut self.opened);
        // Restoring reads a child's disclosures before it writes them; an
        // absent child has nothing to restore, so give it no entry.
        let mut no_items = Revised::default();
        let mut no_parts = Revised::default();
        let mut child_collapsed = Vec::new();
        for (child, mut disclosure) in self.child_find_disclosure.drain() {
            let restored = disclosure.restore(
                self.child_expanded.get_mut(&child).unwrap_or(&mut no_items),
                self.child_unfolded.get_mut(&child).unwrap_or(&mut no_parts),
                &mut Revised::default(),
            );
            if self.selected_subagent.as_ref() == Some(&child) {
                child_collapsed = restored;
            }
        }
        if !self.find_unfolded_rows.is_empty() {
            self.find_unfolded_rows.edit().clear();
        }
        let drained_find_expanded: Vec<_> = if self.find_expanded_rows.is_empty() {
            Vec::new()
        } else {
            self.find_expanded_rows.edit().drain().collect()
        };
        for row in drained_find_expanded {
            let Some(item) = row.item.upgrade() else {
                continue;
            };
            let (keys, cache, collapsed) = match &row.child {
                None => (&self.parent_cache_keys, &*self.cache, &mut collapsed),
                Some(child) if self.selected_subagent.as_ref() == Some(child) => (
                    &self.child_cache_keys,
                    &self.child_cache,
                    &mut child_collapsed,
                ),
                Some(_) => continue,
            };
            let key = row_cache_key(keys, &item);
            if cache
                .get(key)
                .and_then(|cached| cached.item.as_ref())
                .is_some_and(|cached| Arc::ptr_eq(cached, &item))
            {
                collapsed.push(key.to_owned());
            }
        }
        // So does a report folded into a launch it revealed.
        let folded: Vec<String> = collapsed
            .iter()
            .filter_map(|id| self.reports.get(id))
            .filter_map(|&(_, report)| self.snapshot.items.get(report))
            .map(|report| row_cache_key(&self.parent_cache_keys, report).to_owned())
            .collect();
        collapsed.extend(folded);
        // A temporary Find reveal owns the report's parsed body too. Drop it
        // again for each report this restore collapsed; manual disclosures
        // retain both their state and their prepared body. Only those reports
        // are visited, so a keystroke costs what it revealed, not the cache.
        fn collapse_reports(
            cache: &mut HashMap<String, CachedItem>,
            collapsed: Vec<String>,
            theme: crate::settings::SyntaxTheme,
        ) {
            for id in collapsed {
                #[cfg(test)]
                REPORT_COLLAPSE_VISITS.with(|visits| visits.set(visits.get() + 1));
                let Some(item) = cache
                    .get(&id)
                    .filter(|cached| cached.report_expanded == Some(true))
                    .and_then(|cached| cached.item.clone())
                else {
                    continue;
                };
                let previous = cache.remove(&id);
                let mut cached =
                    CachedItem::updated(&item.content, theme, previous, false, false, None);
                cached.item = Some(item);
                cache.insert(id, cached);
            }
        }
        if !collapsed.is_empty() {
            collapse_reports(self.cache.edit(), collapsed, self.syntax_theme);
        }
        collapse_reports(&mut self.child_cache, child_collapsed, self.syntax_theme);
    }

    pub(in crate::app) fn find_anchor(&self, key: &str) -> iced::advanced::widget::Id {
        iced::advanced::widget::Id::new(match &self.selected_subagent {
            // Length framing keeps opaque child/item IDs collision-free.
            Some(child) => format!(
                "chat-child-item-{}-{}:{child}{key}",
                self.target.card,
                child.len()
            ),
            None => format!("chat-turn-{}-{key}", self.target.card),
        })
    }

    pub(in crate::app) fn refresh_find(&mut self) {
        self.refresh_failure_previews();
        self.refresh_find_work();
    }
    pub(in crate::app) fn is_visible(&self) -> bool {
        self.visible.load(Ordering::Relaxed)
    }
    /// This chat, where it is on screen with messages of the provider's
    /// `conversation` that Find can go through.
    pub(in crate::app) fn shows_conversation(&self, conversation: &str) -> Option<Target> {
        (self.is_visible()
            && self.session.launch.session_id.as_deref() == Some(conversation)
            && self.selected_subagent.is_none()
            && !self.awaiting_admission()
            && !self.snapshot.items.is_empty()
            && self.can_page())
        .then_some(self.target)
    }

    /// What waits to be sent stays, for as long as the chat reconnects quietly;
    /// see [`Cagents::give_up_put_off`].
    pub(in crate::app) fn set_disconnected(&mut self, disconnected: bool) {
        let was_disconnected = self.disconnected;
        self.disconnected = disconnected;
        if disconnected {
            self.deferred_hold = false;
            // Reconnecting comes before any other send.
            self.withdraw_send_answer();
            if !was_disconnected {
                self.stop_on_return = None;
            }
        } else {
            self.saved_view = None;
            self.connect = saved_view::Connect::default();
        }
    }

    /// The conversation's own transcript goes out of the reader's sight, with
    /// the chat or behind a subagent's, or comes into it as it was a while
    /// ago.
    pub(super) fn look_away(&self) {
        if let Some(last) = self.snapshot.items.last() {
            self.scroll_memory.look_away(Some(scroll::Seen {
                last: last.id.clone(),
                token: ChangeToken::of(&last.content),
                later: view::later_history(&self.snapshot),
            }));
        }
    }

    /// Where the reader sees all there is of that transcript, what comes next
    /// comes in their sight. How its turns end is said behind a subagent's
    /// transcript too.
    pub(super) fn look_back(&self) {
        if self.is_visible()
            && self.reader().is_some_and(|handle| !handle.is_behind())
            && self.shows_publication()
        {
            self.ending.borrow_mut().catch_up();
            if self.selected_subagent.is_none() && self.kept_place.is_none() {
                self.scroll_memory.look_away(None);
            }
        }
    }

    pub(in crate::app) fn set_visible(&mut self, visible: bool) -> Result<(), String> {
        if !visible {
            self.file_suggestions.hide();
            // Rows that are no longer drawn hear no pointer leave them, so
            // the hold the pointer took on them ends here instead.
            self.agents_hold = None;
            self.scroll_memory.let_go();
            self.find_navigation.hide();
            self.preparation.clear_local();
            self.forget_local_presentations();
            // Whoever comes back is told of nothing that is there already.
            *self.ending.get_mut() = Default::default();
            self.own_message_said.1 = None;
        }
        let changed = self.visible.swap(visible, Ordering::Relaxed) != visible;
        if changed && visible {
            self.forget_heard_limit();
            // An open viewer reads its picture again.
            self.read_pictures = self.image_viewer.is_some();
            // What came while it was hidden is only looked at now.
            self.history_space.window_granted();
            self.scroll_memory.shown_again();
        }
        if !visible {
            self.drop_kept_place();
        }
        if changed && !visible {
            self.history_space.drop_overdue();
            self.find_navigation.reader_left();
            // Behind a subagent's transcript it was out of sight already.
            if self.selected_subagent.is_none() {
                self.look_away();
            }
        }
        let rewarmed = visible && self.warm.take().is_some();
        if !visible && changed {
            self.held_since = Some(warm::stamp());
            if self.warm.is_none() && self.keeps_warm() {
                self.warm = Some(warm::stamp());
            }
        }
        images::sync(self);
        let result = self.present();
        if visible {
            let mut pass = TranscriptPass::Skipped;
            if changed {
                // Times read while it was hidden may have moved on.
                self.relabel_times(&crate::ui_controls::Calendar::now());
                pass = self.refresh_transcript();
                // One attached out of sight went on where nobody was reading
                // too. What it held is the first they see of it.
                if self.selected_subagent.is_none()
                    && self.reader().is_some_and(|handle| handle.is_behind())
                {
                    self.look_away();
                }
                if self.presentation_evicted
                    && (self.snapshot.error.is_some() || self.error.is_some())
                {
                    // A disconnected cold chat may retain only current error
                    // metadata and will never send a hydration wake.
                    self.refresh_failure_ui();
                }
                self.observe_visible_limit();
            }
            if rewarmed
                && (self.folded_report_unprepared()
                    || pass == TranscriptPass::Skipped && self.owes_return_pass())
            {
                // Work that waited while hidden, such as items still loading
                // when the chat hid or a syntax theme changed meanwhile.
                // Everything else is already prepared, and what was published
                // meanwhile was prepared as it was installed.
                let snapshot = self.snapshot.clone();
                drop(self.prepare_transcript_cache(&snapshot));
            }
            if changed {
                self.settle_opening();
            }
        } else if result.is_err() {
            // The client could not be told to keep the body, so this chat is
            // not warm whatever it was before.
            self.warm = None;
            self.release_hidden(changed, false);
        } else if self.warm.is_none() {
            self.release_hidden(changed, true);
        }
        result
    }

    /// Show or hide a chat that was just attached, whose agent reports to be in
    /// `state`. A hidden one holds the messages that came with its connection.
    pub(in crate::app) fn show_attached(&mut self, visible: bool, state: ActivityState) {
        self.held_since = Some(warm::stamp());
        self.followed = ActivityState::Unknown;
        self.show(visible);
        // It may have gone on since it was attached.
        self.follow_activity(state);
    }

    /// Take in what the agent reports to be doing. One that comes to rest,
    /// finished or held up until the person answers it, is likely to be opened
    /// next: a hidden chat's messages are then read once, and held as if it
    /// had been left just now.
    pub(in crate::app) fn follow_activity(&mut self, state: ActivityState) {
        let changed = std::mem::replace(&mut self.followed, state) != state;
        let rests = state.waits_on_user() || state.at_rest();
        if !changed || !rests || self.is_visible() {
            return;
        }
        self.held_since = Some(warm::stamp());
        if let Err(error) = self.present() {
            self.error = Some(error);
        } else if let Some(handle) = self.handle() {
            // A connection lost meanwhile is reported as that, by itself.
            let _ = handle.read_ahead();
        }
    }

    /// Hold a hidden chat's messages no longer, until it is left or its agent
    /// comes to rest again.
    pub(in crate::app) fn stop_holding(&mut self) {
        if self.held_since.take().is_some()
            && !self.is_visible()
            && let Err(error) = self.present()
        {
            self.error = Some(error);
        }
    }

    /// Since when this chat's messages are held, and their size, while nothing
    /// else keeps them.
    pub(in crate::app) fn held(&self) -> Option<(u64, usize)> {
        let since = self.held_since.filter(|_| !self.presents())?;
        let bytes = self.reader().map_or(0, |handle| handle.body_bytes());
        Some((since, bytes))
    }

    /// Whether something here acts on the chat's metadata while it is hidden.
    pub(in crate::app) fn sends_while_hidden(&self) -> bool {
        // A message asked back returns only on the provider's word, and what
        // woke the chat, or was put off, goes once its provider is ready.
        self.queued.is_some()
            || !self.followups.is_empty()
            || self.awaits_recall()
            || self.idle_resume.is_some()
            || self.stop_on_return.is_some()
            || self.commands.awaits_chat()
            || self.send_under_way()
    }

    /// Whether something the person sent or chose has yet to leave this window
    /// because it waits: for an account, for a look at what its start would
    /// use, for an attachment or the last dictated words, or for its chat's
    /// provider (including a provider command). It goes by
    /// itself wherever the chat is, but not without this window. A message
    /// edited while its provider comes up no longer goes.
    pub(in crate::app) fn send_under_way(&self) -> bool {
        self.send_waits
            || self.draft_permission.checking_start.is_some()
            || self.attachment_inserts.admission.has_pending_send()
            || self.has_deferred_dictation_send()
            || self.action_waits_for_provider()
            || self.holds_until_connected()
    }

    /// Whether something the person asked of the chat goes once the start
    /// under way has brought its provider up: a message (unless edited
    /// meanwhile), or a provider command.
    fn action_waits_for_provider(&self) -> bool {
        self.send_waits_for_provider()
            || matches!(
                self.idle_resume,
                Some((_, IdleResumeAction::Command(_) | IdleResumeAction::Edit(_)))
            )
    }

    /// Whether the message in the composer goes once the start under way has
    /// brought its chat's provider up.
    pub(in crate::app::chat_ui) fn send_waits_for_provider(&self) -> bool {
        matches!(
            self.idle_resume,
            Some((_, IdleResumeAction::Submit { revision, .. })) if revision == self.revision
        )
    }

    /// Whether a Stop pressed while this chat was disconnected is waiting for
    /// its connection to come back.
    #[cfg(test)]
    pub(in crate::app::chat_ui) fn stop_waits_for_return(&self) -> bool {
        self.stop_on_return.is_some()
    }

    /// Whether a Stop is on its way to the provider, either over the live
    /// connection or waiting for this chat's connection to come back.
    pub(in crate::app::chat_ui) fn stopping(&self) -> bool {
        self.commands.stopping() || self.stop_on_return.is_some()
    }

    /// Clears a Stop waiting for reconnect without raising a refusal note.
    pub(in crate::app::chat_ui) fn clear_stop_on_return(&mut self) {
        if self.stop_on_return.take().is_some() {
            let _ = self.present();
        }
    }

    /// Takes a Stop waiting for reconnect and refreshes the pane presentation.
    pub(in crate::app::chat_ui) fn take_stop_on_return(&mut self) -> Option<StopOnReturn> {
        let stop = self.stop_on_return.take()?;
        let _ = self.present();
        Some(stop)
    }

    /// Takes what waits for the start `attempted` to have its provider up.
    pub(in crate::app::chat_ui) fn take_idle_resume(
        &mut self,
        attempted: Target,
    ) -> Option<IdleResumeAction> {
        let (_, pending) = self
            .idle_resume
            .take_if(|(waits_for, _)| *waits_for == Some(attempted))?;
        let _ = self.present();
        Some(pending)
    }

    /// Whether this chat's presentation stays in place while it is hidden.
    pub(in crate::app) fn presents(&self) -> bool {
        self.visible.load(Ordering::Relaxed) || self.warm.is_some()
    }

    /// Whether the widgets of this chat's pane stay while the strip doesn't
    /// show it. They are costly to build, and go when the chat goes cold. Those
    /// of a chat with pictures go at once: they would hold on to the pixels
    /// that hiding it gives back.
    pub(in crate::app) fn keeps_pane(&self) -> bool {
        self.presents() && !self.read_pictures
    }

    /// Whether hiding this chat may keep its disposable presentation. A
    /// frozen source owns its one projected window; other chats also need
    /// their client to retain the body they can refresh.
    pub(in crate::app) fn keeps_warm(&self) -> bool {
        !self.presentation_evicted
            && (self.retains_source_body()
                || self.reader().is_some_and(|handle| {
                    handle.is_connected() && handle.resident_snapshot_with_clock().is_some()
                }))
            && self.warm_bytes() <= warm::CHAT_BYTES
    }

    /// The heap this chat holds while warm: its widgets, its transcript, and
    /// what was prepared from it, with parsed documents estimated from their
    /// size (see [`warm::NODE_BYTES`]). Constant work per item.
    pub(in crate::app) fn warm_bytes(&self) -> usize {
        warm::WIDGET_BYTES
            + self.snapshot.transcript_bytes()
            + self
                .cache
                .values()
                .chain(self.child_cache.values())
                .map(CachedItem::estimated_heap_bytes)
                .sum::<usize>()
            + self
                .kept_children
                .iter()
                .map(|child| child.bytes)
                .sum::<usize>()
    }

    /// The order this chat was hidden in, while it is warm.
    pub(in crate::app) fn warm_stamp(&self) -> Option<u64> {
        self.warm
    }

    /// Release a warm hidden chat's disposable presentation. Its connection may
    /// go on holding the messages; see [`Self::held`]. A frozen source keeps
    /// its one projected window after cooling; its actor cannot reload it.
    /// A visible or cold chat is unchanged.
    pub(in crate::app) fn cool(&mut self) {
        if self.warm.take().is_none() || self.visible.load(Ordering::Relaxed) {
            return;
        }
        let told = self.present();
        self.release_hidden(true, told.is_ok());
        if let Err(error) = told {
            self.error = Some(error);
        }
    }

    /// Shed a cold hidden chat's presentation: all of it when the daemon can
    /// hydrate it again, or only its render caches when it cannot, including
    /// when the client was not `told` it is hidden.
    pub(in crate::app) fn release_hidden(&mut self, changed: bool, told: bool) {
        if self.retains_source_body() {
            // Keep the sole projected publication, not amplification or old
            // read subscriptions. A connected socket need not own its actor.
            self.release_transcript_caches();
            self.logical_prose.release();
            self.saved_shown = None;
            self.history.release_if_idle();
            tracing::trace!(target: "cagents::memory", process_id = std::process::id(), owner = "chat_runtime", chat_id = %self.session.id,
                resident_bytes = self.snapshot.transcript_bytes(), cache_entries = 0usize,
                exposed_presentation_bytes = 0usize);
            return;
        }
        if told
            && self.reader().is_some_and(|handle| {
                // Notice suppression is not permission to discard the last
                // body: a lost client may already have installed metadata.
                // A live daemon can hydrate again; a disconnected resident
                // publication is also sufficient to restore this presentation.
                handle.is_connected() || handle.resident_snapshot_with_clock().is_some()
            })
            && (changed
                || !self.cache.is_empty()
                || !self.child_cache.is_empty()
                || !self.kept_children.is_empty()
                || !self.snapshot.items.is_empty()
                || self
                    .snapshot
                    .subagents
                    .iter()
                    .any(|child| !child.items.is_empty()))
        {
            self.release_transcript_presentation();
        } else if self.reader().is_some()
            && (!self.cache.is_empty()
                || !self.child_cache.is_empty()
                || !self.kept_children.is_empty()
                || !self.selection_document.borrow().is_empty())
        {
            // An unreachable daemon cannot restore its body yet. Keep that
            // last readable publication, but shed render-ready amplification.
            self.release_transcript_caches();
            tracing::trace!(target: "cagents::memory", process_id = std::process::id(), owner = "chat_runtime", chat_id = %self.session.id,
                resident_bytes = self.snapshot.transcript_bytes(), cache_entries = 0usize,
                exposed_presentation_bytes = 0usize);
        }
    }
    pub(in crate::app) fn release_transcript_caches(&mut self) {
        // Diagnostic metadata retains exact source Arcs. Release these while
        // the snapshot still owns its items, keeping only small disclosure
        // choices for the authoritative rehydration.
        self.failure_ui.release_presentation();
        self.provider_queue.borrow_mut().clear();
        self.forget_local_presentations();
        self.preparation.clear();
        self.cache = Revised::default();
        self.child_cache = HashMap::new();
        self.kept_children.clear();
        self.row_owners.clear();
        self.child_cache_context = None;
        self.selection_document.get_mut().clear();
        self.scroll_aliases.get_mut().take();
        *self.transcript_memo.get_mut() = view::TranscriptMemo::default();
        self.dirty_transcript_items.get_mut().mark_all();
        *self.snapshot_synced.get_mut() = Weak::new();
        self.parent_item_ids_stamp = revised::Stamp::fresh();
        self.cache_synced_stamp.set(None);
        self.disclosure_synced_stamp.set(None);
        self.presentation_revision = self.presentation_revision.wrapping_add(1);
        self.find_navigation.changed_document();
        self.presentation_evicted = true;
        self.evictions += 1;
        // An open viewer keeps only the image it shows.
        images::sync_viewer(self);
    }

    /// Evict disposable body/presentation owners while keeping the small
    /// interaction state needed by either a live or archived rehydration.
    pub(in crate::app) fn release_transcript_presentation(&mut self) {
        let bytes = self.snapshot.transcript_bytes();
        let cache_entries = self.cache.len();
        self.release_transcript_caches();
        self.logical_prose.release();
        self.saved_shown = None;
        Snapshot::evict_shared_transcript(&mut self.snapshot);
        self.prose_layout = Arc::default();
        self.history.release_if_idle();
        tracing::trace!(target: "cagents::memory", process_id = std::process::id(), owner = "chat_runtime", chat_id = %self.session.id,
            resident_bytes = 0usize, cache_entries = 0usize, evicted_bytes = bytes,
            evicted_cache_entries = cache_entries, exposed_presentation_bytes = 0usize);
    }

    /// Resume can retire the old actor before its replacement answers. Keep
    /// the last source body until an actual attachment replaces it, including
    /// when that start fails while the old IPC stream remains open.
    pub(in crate::app) fn retains_source_body(&self) -> bool {
        self.resume_source_pinned
    }

    pub(in crate::app) fn freeze_resume_source(&mut self) {
        self.resume_source_pinned = true;
        self.drop_kept_place();
        // The frozen snapshot is already the visible logical projection.
        // Raw parts, complete-read budgets and their subscriptions no longer
        // belong to an actor Resume can retire before its reply arrives.
        self.logical_prose.release();
        self.saved_shown = None;
        self.history.release_if_idle();
        // Dropping the old client's interest also drops its resident body
        // synchronously. A concurrent disconnect is handled by Resume itself.
        let _ = self.present();
        if self
            .prose_layout
            .missing_prefix
            .values()
            .any(|status| *status == logical_prose::MissingPrefix::Reading)
        {
            for status in Arc::make_mut(&mut self.prose_layout)
                .missing_prefix
                .values_mut()
            {
                *status = logical_prose::MissingPrefix::Unavailable;
            }
            self.prepare_again();
        }
    }

    /// Tells the connection whether to keep the card's snapshot current.
    ///
    /// A first message waiting to be sent keeps it current while the card is
    /// hidden, since its provider becoming ready, and the models it lists,
    /// reach the card only through that snapshot.
    ///
    /// A frozen source has already taken readability from the connection and
    /// releases its raw body even if the reader died before its UI wake. Ordinary
    /// closed cards keep the client's final body as their cold readable fallback.
    ///
    /// A hidden chat, warm or not, keeps its body without reading further:
    /// it shows at once when it is opened, and what it missed arrives as one
    /// change, or nothing. Only one that others have taken the room from
    /// gives it up; see [`Self::held`].
    pub(in crate::app) fn present(&self) -> Result<(), String> {
        let frozen = self.retains_source_body();
        let retain_body = !frozen && (self.presents() || self.held_since.is_some());
        let interested =
            !frozen && (self.visible.load(Ordering::Relaxed) || self.sends_while_hidden());
        match self.reader() {
            Some(handle) if frozen || handle.is_connected() => {
                let result = if frozen {
                    handle.hand_off_source_body()
                } else if self.reads_saved_view() {
                    handle.set_interest(interested, retain_body)
                } else {
                    // The daemon's courier waits while the person has
                    // messages lined up here, so they go before its own.
                    handle
                        .set_holds_followups(self.holds_messages())
                        .and_then(|()| handle.set_interest(interested, retain_body))
                };
                match result {
                    // The connection can drop between the check and the call, and
                    // is then as lost as one found lost: not this pass's to report.
                    Err(_) if !handle.is_connected() => Ok(()),
                    result => result,
                }
            }
            _ => Ok(()),
        }
    }

    /// Whether the person has a message here for the conversation's next
    /// turn: one lined up that goes by itself, one whose Send still waits for
    /// an account to go to, or one they sent that nothing could take.
    /// The daemon asks a conversation it is moving to another account to go
    /// on by itself only where they have none.
    pub(in crate::app::chat_ui) fn holds_messages(&self) -> bool {
        (!self.followups_stopped && self.going_followups().next().is_some())
            || self.send_waits
            || (self.send_refused && self.composer_has_draft() && self.takes_no_send())
    }

    fn takes_no_send(&self) -> bool {
        self.provider_stopped() || self.provider_coming_up() || self.reported_account_limit()
    }

    /// The person pressed Send and what they wrote stays here.
    pub(in crate::app::chat_ui) fn keep_refused_send(&mut self) {
        self.send_refused = self.takes_no_send();
        if self.send_refused {
            self.note_written();
        }
        let _ = self.present();
    }

    /// Forgets a Send refused while the provider could take none, once it can:
    /// what is left of it is a draft like any other, which holds nothing back.
    pub(in crate::app::chat_ui) fn release_refused_send(&mut self) {
        if self.send_refused && !self.takes_no_send() {
            self.send_refused = false;
            let _ = self.present();
        }
    }

    /// The person wrote a message this window now holds, which the daemon is
    /// told of with the next [`Self::present`].
    pub(in crate::app::chat_ui) fn note_written(&self) {
        if let Some(handle) = self.handle() {
            let _ = handle.note_written();
        }
    }

    pub(in crate::app) fn show(&mut self, visible: bool) {
        let shown_already = self.is_visible();
        if let Err(error) = self.set_visible(visible) {
            self.error = Some(error);
        }
        // Coming into view already refreshed it.
        if visible && shown_already {
            self.refresh();
        }
    }

    /// The named control that should receive the keyboard for this card.
    pub(in crate::app) fn focus_control(&self) -> &'static str {
        if self.model_picker.is_some() {
            SearchPicker::Model.search_control()
        } else if self.account_picker && self.account_query.is_some() {
            SearchPicker::Account.search_control()
        } else if self
            .scope_picker
            .as_ref()
            .is_some_and(|picker| picker.query.is_some())
        {
            SearchPicker::Scope.search_control()
        } else {
            "chat-composer"
        }
    }

    /// Whether a menu or picker of this card is open over the workspace.
    /// Resting the pointer on another pane then leaves focus where it is,
    /// rather than moving the keyboard away from the menu still showing.
    pub(in crate::app) fn has_open_menu(&self) -> bool {
        self.model_picker.is_some()
            || self.permission_picker
            || self.account_picker
            || self.scope_picker.is_some()
            || self.composer_actions
            || self.branch_picker
    }

    /// Whether the other answers of a request's card are shown in the
    /// conversation. The composer keeps its keys meanwhile: what is written
    /// there has nothing to do with them.
    pub(in crate::app) fn shows_other_answers(&self) -> bool {
        self.request_cards.open_choices().is_some()
    }

    /// Closes the composer footer's menus, for another to open in their
    /// place.
    pub(in crate::app) fn close_footer_menus(&mut self) {
        self.composer_actions = false;
        self.branch_picker = false;
    }

    /// How a picker opened from its own `control` closes: Escape returns
    /// the keyboard to where it was when the picker opened, the control
    /// unless a shortcut or command opened it from elsewhere, and a press
    /// outside leaves it where the press put it.
    pub(in crate::app) fn picker_close(
        &self,
        control: &str,
        outside: Action,
    ) -> crate::ui_controls::Close<Message> {
        let target = self.target;
        crate::ui_controls::Close::new(
            Message::ChatUi(outside),
            self.picker_opener
                .clone()
                .unwrap_or_else(|| card_control_id(target.card, control)),
            move |opener| Message::ChatUi(Action::DismissPicker(target, opener)),
        )
    }

    /// Where the open account, model or permission picker returns the
    /// keyboard on Escape, when one is open.
    pub(in crate::app) fn open_picker_opener(&self) -> Option<widget::Id> {
        let control = if self.account_picker {
            ACCOUNT_PICKER_CONTROL
        } else if self.model_picker.is_some() {
            MODEL_PICKER_CONTROL
        } else if self.permission_picker {
            PERMISSION_PICKER_CONTROL
        } else if let Some(picker) = &self.scope_picker {
            picker.kind.control()
        } else {
            return None;
        };
        Some(
            self.picker_opener
                .clone()
                .unwrap_or_else(|| card_control_id(self.target.card, control)),
        )
    }

    /// What the window calls the computer the conversation runs on.
    pub(in crate::app::chat_ui) fn computer(&self) -> String {
        self.files_elsewhere
            .clone()
            .unwrap_or_else(conversation_place)
    }

    /// The source this runtime can identify, including provider identity
    /// learned after its durable descriptor was installed.
    pub(in crate::app) fn return_session(&self) -> chat::Session {
        let mut session = self.session.clone();
        if let Some(handle) = self.handle() {
            let observed = handle.session();
            if let Some(id) = &observed.launch.session_id {
                session.launch.session_id = Some(id.clone());
            }
            session.learn_native_continuity_from(&observed);
        }
        session
    }

    /// Explicit Fresh is available after a permanent refusal or when the
    /// provider ended before loading the requested conversation, and is the
    /// only way on from one the update stopped before it was recorded. Its
    /// recipe must independently support a fresh start; retirement is checked
    /// later.
    pub(in crate::app) fn offers_fresh_conversation(&self) -> bool {
        let source = self.return_session();
        let offered = if source.launch.session_id.is_some() {
            self.start_blocked.map_or(
                self.snapshot.exited && self.snapshot.session_id != source.launch.session_id,
                blocked_recovery::Reopen::offers_fresh,
            )
        } else {
            self.start_blocked.is_none() && self.has_connected_saved_history(&self.snapshot)
        };
        offered && source.fresh_start().is_some()
    }
    /// Whether this card reads what was captured of a conversation that the
    /// update stopped before its provider named it. The daemon has nothing to
    /// resume it by.
    pub(in crate::app) fn reads_unrecorded_chat(&self) -> bool {
        self.session.launch.session_id.is_none() && self.is_saved_history_snapshot(&self.snapshot)
    }
    /// Whether this card can ask its daemon to resume the stopped actor.
    /// Retained Claude communicates exit through its attachment. A failed
    /// account or terminal handoff confirms the stop in its refusal. Any other
    /// provider that stopped by itself resumes only where its daemon says so.
    pub(in crate::app) fn resumes_in_place(&self) -> bool {
        self.session.proof.is_some()
            && !self.lost_attachment()
            && !self.has_connected_saved_history(&self.snapshot)
            && (self.terminal_handoff_stopped
                || self.resume_failed
                || (self.connected()
                    && self.snapshot.exited
                    && (self.snapshot.provider_parked
                        || self.resumes_after_stop()
                        || self.stopped_at_sign_in()
                        || self.session.native_continuity.is_retained_actor())))
    }
    /// Whether an ACP agent ended because its sign-in was refused. Its daemon
    /// starts it again on the same conversation, or on an empty one where it
    /// never got as far as naming it. A message it refused may be in neither;
    /// see `keep_unanswered_over_restart`.
    fn stopped_at_sign_in(&self) -> bool {
        let provider = self.session.launch.provider;
        provider.speaks_acp()
            && self.session.terminal.is_none()
            && self
                .snapshot
                .error
                .as_deref()
                .is_some_and(|error| chat::requires_sign_in(provider, error))
    }
    /// Whether this runtime still has a daemon connection to its own actor.
    pub(in crate::app) fn connected(&self) -> bool {
        self.handle().is_some() && !self.disconnected
    }
    /// Whether the daemon can hand this chat to its exact terminal: it is
    /// connected, and the provider has named its session.
    pub(in crate::app) fn connected_and_named(&self) -> bool {
        self.connected()
            && self
                .handle()
                .is_some_and(|handle| handle.snapshot().session_id.is_some())
    }
    /// Whether a message of this window's is on its way to the provider, so
    /// that ending the conversation now would lose it. One that waits here
    /// for its turn is not: it is kept with the chat.
    pub(in crate::app) fn message_on_its_way(&self) -> bool {
        self.queued.is_some() || self.commands.unsent().next().is_some() || self.followups_sending()
    }
    /// Whether the person has answered all that the chat asks them, though it
    /// goes on saying that it waits until the answers reach it.
    pub(in crate::app) fn answers_on_their_way(&self) -> bool {
        let snapshot = self.latest_snapshot();
        !snapshot.requests.is_empty()
            && snapshot
                .requests
                .iter()
                .all(|request| self.commands.answering(&request.id))
    }
    /// Ownership can become durable after the initial attachment, including
    /// while the pane is hidden. Preserve that confirmed capability before
    /// any reconnect or saved-descriptor update.
    pub(in crate::app) fn refresh_session(&mut self) {
        let Some(handle) = self.handle() else { return };
        let observed = handle.session();
        if self.session.launch.provider == Provider::Omp {
            self.select_recovery_source(Self::recovery_source(
                &observed,
                observed.launch.session_id.as_deref(),
            ));
        }
        if let Some(id) = &observed.launch.session_id {
            self.session.launch.session_id = Some(id.clone());
        }
        self.session.learn_native_continuity_from(&observed);
    }
    /// Why this chat cannot be swapped for its terminal view right now.
    ///
    /// An unsent draft is deliberately absent: `Cagents::chat_forget` stashes
    /// it and a returning runtime restores it, so typing a single character no
    /// longer makes the card impossible to leave. Attached files and managed
    /// image receipts are stashed alongside it, and so are the messages that
    /// wait here for their turn. An image with a malformed receipt still needs
    /// this runtime, and so does an answer begun, since a choice or a secret
    /// is nothing a draft can keep.
    pub(in crate::app) fn transition_blocker(&self) -> Option<&'static str> {
        self.pending_blocker().or_else(|| {
            self.answer_begun()
                .then_some("Submit or clear the answer you started first.")
        })
    }
    /// What only this runtime has, beside the answers begun.
    fn pending_blocker(&self) -> Option<&'static str> {
        if self.choosing_attachments() {
            self.unfinished_input()
        } else if self.attachment_inserts.count() != 0 {
            Some("Wait for the image attachment to finish first.")
        } else if !self.commands.is_idle() {
            Some("Wait for the pending chat command to finish first.")
        } else if self.queued.is_some() {
            Some(QUEUED_BLOCKER)
        } else {
            self.unfinished_input()
        }
    }

    /// The part of [`Self::transition_blocker`] that stays until the reader
    /// deals with it, beside the answers begun.
    pub(in crate::app) fn unfinished_input(&self) -> Option<&'static str> {
        if self.choosing_attachments() {
            Some("Finish or cancel the file chooser first.")
        } else if self
            .attachments
            .iter()
            .chain(self.unsent_attachments())
            .chain(
                self.followups
                    .iter()
                    .flat_map(|followup| followup.attachments.iter()),
            )
            .any(|attachment| {
                attachment
                    .reference
                    .as_ref()
                    .is_some_and(|reference| reference.validate().is_err())
            })
        {
            Some("Send or remove the attached images first.")
        } else {
            None
        }
    }
    /// Whether a permission mode chosen here is still on its way to the
    /// provider, so that a terminal could start in the one before it.
    fn permission_blocker(&self) -> Option<&'static str> {
        (self.connected()
            && (self.commands.permission_mode_coming()
                || self.snapshot.next_permission_mode.is_some()))
        .then(|| {
            use chat::permission_mode::GrantHolder;
            let Some(next) = self.permission_mode_from_next_turn() else {
                return PERMISSION_BLOCKER;
            };
            let Some(access) = &self.snapshot.granted_access else {
                return if self.snapshot.permission_mode.is_none() {
                    PERMISSION_GRANT_BLOCKER
                } else {
                    PERMISSION_TURN_BLOCKER
                };
            };
            match access.holder {
                GrantHolder::Turn => PERMISSION_TURN_BLOCKER,
                GrantHolder::Both => PERMISSION_BOTH_BLOCKER,
                GrantHolder::Subagents
                    if access.turn_mode.as_deref().is_some_and(|mode| mode != next) =>
                {
                    PERMISSION_BOTH_BLOCKER
                }
                GrantHolder::Subagents => PERMISSION_SUBAGENT_BLOCKER,
            }
        })
    }
    /// Why this chat cannot be replaced by a terminal right now, where the
    /// daemon has no conversation of it to hand over.
    pub(in crate::app) fn local_return_blocker(&self) -> Option<&'static str> {
        self.transition_blocker()
            .or_else(|| self.permission_blocker())
    }
    /// Why this chat cannot give its conversation back to its terminal right
    /// now.
    ///
    /// A Codex thread keeps running across the handoff, with whatever command
    /// it was answering, so only a first message still waiting for its
    /// conversation, or a queued one on its way, holds it back; the terminal
    /// would never send it. So does a permission change on its way.
    pub(in crate::app) fn handoff_blocker(&self) -> Option<&'static str> {
        if let Some(reason) = self.permission_blocker() {
            return Some(reason);
        }
        if self.session.launch.provider == Provider::Codex {
            if self.queued.is_some() {
                Some(QUEUED_BLOCKER)
            } else if self.followups_sending() {
                Some("Wait for the queued message to be sent first.")
            } else {
                None
            }
        } else {
            self.transition_blocker()
        }
    }
    /// Why this chat cannot survive the process restarting.
    ///
    /// Beside what [`Self::unfinished_blocker`] waits for, an attachment only
    /// this window can still send to a device needs a live UI.
    pub(in crate::app) fn restart_blocker(&self) -> Option<&'static str> {
        self.unfinished_blocker().or_else(|| {
            self.attachment_inserts
                .owes_device()
                .then_some(UNSENT_ATTACHMENT_BLOCKER)
        })
    }
    /// As [`Self::restart_blocker`], for an update after which the window has
    /// what it `carries` of the attachments.
    pub(in crate::app) fn update_blocker(
        &self,
        carries: impl Fn(&attachment_inserts::Owed<'_>) -> bool,
    ) -> Option<&'static str> {
        self.unfinished_blocker().or_else(|| {
            let owed = self.owed_to_device()?;
            (!carries(&owed)).then_some(UNSENT_ATTACHMENT_BLOCKER)
        })
    }
    /// What is under way here that a restart would cut off.
    ///
    /// Composer text, attached files, managed image receipts, the messages
    /// waiting for their turn and the answers begun are included in the
    /// workspace snapshot flushed before the window goes. For a chat behind
    /// its terminal, what was typed as an answer is in the draft kept for that
    /// terminal, and what was chosen is with the other answers. A secret is in
    /// neither. It and an image whose receipt is malformed still need a live
    /// UI, as does in-flight work: a message on its way out would come back as
    /// an unsent draft, and the text of one on its way back would be lost.
    pub(in crate::app) fn unfinished_blocker(&self) -> Option<&'static str> {
        self.pending_blocker().or_else(|| {
            if self.stop_on_return.is_some() && self.reconnects_quietly() {
                Some("Wait for the pending chat command to finish first.")
            } else if self.send_under_way() {
                Some(
                    if matches!(
                        self.idle_resume,
                        Some((_, IdleResumeAction::Command(_) | IdleResumeAction::Edit(_)))
                    ) {
                        "Wait for the pending chat command to finish first."
                    } else {
                        "Wait for your message to be sent first."
                    },
                )
            } else if self.text_returning() {
                Some("Wait for the message you took back first.")
            } else if self.secret_answer_begun() {
                Some(SECRET_ANSWER_BLOCKER)
            } else {
                None
            }
        })
    }
}
